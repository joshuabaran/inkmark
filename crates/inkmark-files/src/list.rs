//! One directory, read once. The tree decides when, and does not recurse.

use std::cmp::Ordering;
use std::fs::{self, DirEntry};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use crate::sort::natural_cmp;

/// Extensions listed without "show all".
pub const MARKDOWN_EXTENSIONS: &[&str] = &["md", "markdown", "mdown", "mkd", "mdc"];

/// Dot-directories shown even when "show all" is off (agent config folders).
pub const VISIBLE_DOT_DIRS: &[&str] = &[
    ".agent",
    ".agents",
    ".claude",
    ".codex",
    ".cursor",
    ".gemini",
    ".github",
    ".grok",
    ".opencode",
    ".windsurf",
];

/// Plain-text and data extensions that open in an editable single-pane tab when
/// "show all" is enabled (or via Open / CLI / `Ctrl+,`).
pub const EDITABLE_TEXT_EXTENSIONS: &[&str] = &["json", "jsonc", "yaml", "yml", "toml", "mdx"];

/// Plain-text and data extensions that open in a read-only single-pane tab when
/// "show all" is enabled (or via Open / CLI). Other non-binary UTF-8 text and
/// source files also open read-only; this list stays for file-dialog filters.
pub const READ_ONLY_TEXT_EXTENSIONS: &[&str] =
    &["xml", "txt", "csv", "tsv", "ini", "conf", "cfg", "log"];

/// Extensions known to be binary or non-text formats. These stay non-openable
/// in the sidebar (`FileKind::Other`) and are routed to the system opener only
/// when allowed by link safety rules.
pub const KNOWN_BINARY_EXTENSIONS: &[&str] = &[
    // Images
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "tif", "tiff", "avif", "heic", "psd",
    // Documents and ebooks
    "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "odt", "ods", "odp", "epub", "rtf",
    // Archives and compressed streams
    "zip", "tar", "gz", "tgz", "bz2", "xz", "zst", "7z", "rar", "lz4", "br",
    // Executables, libraries, and compiled objects
    "exe", "dll", "so", "dylib", "a", "o", "obj", "wasm", "class", "pyc", "pyo", "rlib", "rmeta",
    "bin", "elf", "deb", "rpm", "appimage", "iso", "img", "dmg", "msi",
    // Audio and video
    "mp3", "wav", "ogg", "oga", "flac", "m4a", "aac", "opus", "mp4", "mkv", "webm", "avi", "mov",
    // Fonts
    "ttf", "otf", "woff", "woff2", "eot", // Databases
    "db", "sqlite", "sqlite3",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    Markdown,
    PlainText { read_only: bool },
    Other,
}

impl FileKind {
    pub fn is_plain_text(self) -> bool {
        matches!(self, Self::PlainText { .. })
    }

    pub fn is_read_only(self) -> bool {
        matches!(self, Self::PlainText { read_only: true })
    }

    pub fn is_openable(self) -> bool {
        matches!(self, Self::Markdown | Self::PlainText { .. })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub path: PathBuf,
    pub kind: Kind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// `unreadable` and `looped` are set when the folder can't be listed.
    /// A loop is a symlink cycle, not a permissions error.
    Dir { unreadable: bool, looped: bool },
    /// Non-Markdown files only appear with show-all; previewable text files
    /// are `openable: true`, while other files stay `openable: false`.
    File { openable: bool },
}

impl Kind {
    pub fn is_dir(self) -> bool {
        matches!(self, Self::Dir { .. })
    }

    pub fn openable(self) -> bool {
        matches!(self, Self::File { openable: true })
    }

    pub fn looped(self) -> bool {
        matches!(self, Self::Dir { looped: true, .. })
    }

    pub fn unreadable(self) -> bool {
        matches!(
            self,
            Self::Dir {
                unreadable: true,
                ..
            }
        )
    }
}

/// Whether a directory name is one of the dot-directories shown without
/// "show all" (`VISIBLE_DOT_DIRS`).
pub fn is_visible_dot_dir(name: &str) -> bool {
    VISIBLE_DOT_DIRS.contains(&name)
}

/// Whether a file name has a Markdown extension (`MARKDOWN_EXTENSIONS`).
pub fn is_markdown_name(name: &str) -> bool {
    has_extension(name, MARKDOWN_EXTENSIONS)
}

/// Whether a file name has an editable plain-text extension
/// (`EDITABLE_TEXT_EXTENSIONS`).
pub fn is_editable_text_name(name: &str) -> bool {
    has_extension(name, EDITABLE_TEXT_EXTENSIONS)
}

/// Whether a file name has a read-only plain-text extension
/// (`READ_ONLY_TEXT_EXTENSIONS`).
pub fn is_read_only_text_name(name: &str) -> bool {
    has_extension(name, READ_ONLY_TEXT_EXTENSIONS)
}

/// Whether a file name has a known binary extension (`KNOWN_BINARY_EXTENSIONS`).
pub fn is_known_binary_name(name: &str) -> bool {
    has_extension(name, KNOWN_BINARY_EXTENSIONS)
}

/// Classifies a file name for browser visibility and plain-text tab handling.
///
/// Markdown and editable plain-text extensions keep their explicit categories;
/// known binary formats stay `Other`; any other file name is treated as a
/// read-only plain-text/source preview candidate (validated as non-binary UTF-8
/// within the size cap when opened).
pub fn file_kind(name: &str) -> FileKind {
    if is_markdown_name(name) {
        FileKind::Markdown
    } else if is_editable_text_name(name) {
        FileKind::PlainText { read_only: false }
    } else if is_known_binary_name(name) {
        FileKind::Other
    } else {
        FileKind::PlainText { read_only: true }
    }
}

fn has_extension(name: &str, extensions: &[&str]) -> bool {
    Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            extensions
                .iter()
                .any(|candidate| ext.eq_ignore_ascii_case(candidate))
        })
}

/// Lists `dir` itself. Dot-files, dot-directories outside `VISIBLE_DOT_DIRS`,
/// and non-Markdown files are left out unless `show_all`. Folders sort first,
/// then natural order (`natural_cmp`), then the raw name so the order is total
/// when case is the only difference.
///
/// `epoch` / `ticket` let a slow listing stop when the browser has moved on
/// (a new root, or a collapsed folder). Pass `None` to always finish.
pub fn list_dir(
    dir: &Path,
    show_all: bool,
    cancel: Option<(&AtomicU64, u64)>,
) -> io::Result<Vec<Entry>> {
    if cancelled(cancel) {
        return Err(ErrorKind::Interrupted.into());
    }
    let mut entries = Vec::new();
    for (n, ent) in fs::read_dir(dir)?.enumerate() {
        if n % 64 == 0 && cancelled(cancel) {
            return Err(ErrorKind::Interrupted.into());
        }
        let Ok(ent) = ent else { continue };
        if let Some(entry) = classify(&ent, show_all) {
            entries.push(entry);
        }
    }
    entries.sort_by(cmp_entry);
    Ok(entries)
}

fn cancelled(cancel: Option<(&AtomicU64, u64)>) -> bool {
    cancel.is_some_and(|(epoch, ticket)| epoch.load(AtomicOrdering::Acquire) != ticket)
}

fn cmp_entry(a: &Entry, b: &Entry) -> Ordering {
    // false < true, so folders (is_dir) sort first.
    b.kind
        .is_dir()
        .cmp(&a.kind.is_dir())
        .then_with(|| natural_cmp(&a.name, &b.name))
        .then_with(|| a.name.cmp(&b.name))
}

fn classify(ent: &DirEntry, show_all: bool) -> Option<Entry> {
    let name = ent.file_name().to_string_lossy().into_owned();
    if name == "." || name == ".." {
        return None;
    }
    let dotted = name.starts_with('.');
    if dotted && !show_all && !is_visible_dot_dir(&name) {
        return None;
    }
    // Use `d_type` from `read_dir` first so regular files and directories
    // avoid per-entry `stat` syscalls. Only symlinks (or unknown types) fall
    // through to `fs::metadata` / `fs::symlink_metadata`.
    if let Ok(ft) = ent.file_type() {
        if ft.is_dir() {
            return Some(Entry {
                name,
                path: ent.path(),
                kind: Kind::Dir {
                    unreadable: false,
                    looped: false,
                },
            });
        }
        if ft.is_file() {
            return file_entry(name, ent.path(), dotted, show_all);
        }
        if !ft.is_symlink() {
            return other_entry(name, ent.path(), show_all);
        }
    }
    let path = ent.path();
    match fs::metadata(&path) {
        Ok(meta) if meta.is_dir() => Some(Entry {
            name,
            path,
            kind: Kind::Dir {
                unreadable: false,
                looped: false,
            },
        }),
        Ok(meta) if meta.is_file() => file_entry(name, path, dotted, show_all),
        Ok(_) => other_entry(name, path, show_all),
        Err(error) => match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() && is_symlink_loop(&error) => {
                // A cycle can't be listed; show it so expanding doesn't spin.
                Some(Entry {
                    name,
                    path,
                    kind: Kind::Dir {
                        unreadable: false,
                        looped: true,
                    },
                })
            }
            Ok(meta) if meta.file_type().is_symlink() => {
                // Dangling link: there is no target to classify, so the name
                // decides, the same as a file.
                file_entry(name, path, dotted, show_all)
            }
            Ok(meta) if meta.is_dir() => Some(Entry {
                name,
                path,
                kind: Kind::Dir {
                    unreadable: true,
                    looped: false,
                },
            }),
            Ok(_) => file_entry(name, path, dotted, show_all),
            Err(_) => None,
        },
    }
}

/// `ErrorKind::FilesystemLoop` is still unstable; check the platform `ELOOP`.
pub(crate) fn is_symlink_loop(error: &io::Error) -> bool {
    rustix::io::Errno::from_io_error(error) == Some(rustix::io::Errno::LOOP)
}

fn file_entry(name: String, path: PathBuf, dotted: bool, show_all: bool) -> Option<Entry> {
    let kind = file_kind(&name);
    if !show_all && (dotted || kind != FileKind::Markdown) {
        return None;
    }
    let openable = kind.is_openable();
    Some(Entry {
        name,
        path,
        kind: Kind::File { openable },
    })
}

fn other_entry(name: String, path: PathBuf, show_all: bool) -> Option<Entry> {
    if !show_all {
        return None;
    }
    Some(Entry {
        name,
        path,
        kind: Kind::File { openable: false },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_symlink_loop_distinguishes_eloop_from_etime() {
        assert!(is_symlink_loop(&io::Error::from(rustix::io::Errno::LOOP)));
        assert!(!is_symlink_loop(&io::Error::from(rustix::io::Errno::TIME)));
    }

    #[test]
    fn file_kind_and_plain_text_matching_are_case_insensitive() {
        for ext in MARKDOWN_EXTENSIONS {
            let lower = format!("note.{ext}");
            let upper = format!("NOTE.{}", ext.to_ascii_uppercase());
            assert_eq!(file_kind(&lower), FileKind::Markdown);
            assert_eq!(file_kind(&upper), FileKind::Markdown);
            assert!(file_kind(&lower).is_openable());
            assert!(!file_kind(&lower).is_plain_text());
            assert!(!file_kind(&lower).is_read_only());
            assert!(!is_editable_text_name(&lower));
            assert!(!is_read_only_text_name(&lower));
        }
        for ext in EDITABLE_TEXT_EXTENSIONS {
            let lower = format!("data.{ext}");
            let upper = format!("DATA.{}", ext.to_ascii_uppercase());
            assert!(is_editable_text_name(&lower));
            assert!(is_editable_text_name(&upper));
            assert!(!is_read_only_text_name(&lower));
            assert_eq!(file_kind(&lower), FileKind::PlainText { read_only: false });
            assert_eq!(file_kind(&upper), FileKind::PlainText { read_only: false });
            assert!(file_kind(&lower).is_plain_text());
            assert!(!file_kind(&lower).is_read_only());
            assert!(file_kind(&lower).is_openable());
        }
        for ext in READ_ONLY_TEXT_EXTENSIONS {
            let lower = format!("data.{ext}");
            let upper = format!("DATA.{}", ext.to_ascii_uppercase());
            assert!(is_read_only_text_name(&lower));
            assert!(is_read_only_text_name(&upper));
            assert!(!is_editable_text_name(&lower));
            assert_eq!(file_kind(&lower), FileKind::PlainText { read_only: true });
            assert_eq!(file_kind(&upper), FileKind::PlainText { read_only: true });
            assert!(file_kind(&lower).is_plain_text());
            assert!(file_kind(&lower).is_read_only());
            assert!(file_kind(&lower).is_openable());
        }
        for source in [
            "main.rs",
            "app.tsx",
            "script.sh",
            "Makefile",
            "LICENSE",
            ".json",
            ".env",
            ".gitignore",
        ] {
            assert!(!is_editable_text_name(source));
            assert!(!is_read_only_text_name(source));
            assert!(!is_known_binary_name(source));
            assert_eq!(file_kind(source), FileKind::PlainText { read_only: true });
            assert!(file_kind(source).is_plain_text());
            assert!(file_kind(source).is_read_only());
            assert!(file_kind(source).is_openable());
        }
        for binary in [
            "photo.png",
            "PHOTO.PNG",
            "app.exe",
            "report.pdf",
            "archive.zip",
        ] {
            assert!(!is_editable_text_name(binary));
            assert!(!is_read_only_text_name(binary));
            assert!(is_known_binary_name(binary));
            assert_eq!(file_kind(binary), FileKind::Other);
            assert!(!file_kind(binary).is_plain_text());
            assert!(!file_kind(binary).is_read_only());
            assert!(!file_kind(binary).is_openable());
        }
        assert!(is_editable_text_name(".eslintrc.json"));
        assert_eq!(
            file_kind(".eslintrc.json"),
            FileKind::PlainText { read_only: false }
        );
    }
}
