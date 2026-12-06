//! One directory, read once. The tree decides when, and does not recurse.

use std::cmp::Ordering;
use std::fs::{self, DirEntry};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use crate::sort::natural_cmp;

/// Extensions listed without "show all".
pub const MARKDOWN_EXTENSIONS: &[&str] = &["md", "markdown", "mdown", "mkd"];

/// Plain-text and data extensions that open in a read-only preview tab when
/// "show all" is enabled (or via Open / CLI).
pub const PREVIEW_TEXT_EXTENSIONS: &[&str] = &[
    "json", "jsonc", "yaml", "yml", "xml", "toml", "txt", "csv", "tsv", "ini", "conf", "cfg", "log",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    Markdown,
    PreviewText,
    Other,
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

/// Whether a file name has a Markdown extension (`MARKDOWN_EXTENSIONS`).
pub fn is_markdown_name(name: &str) -> bool {
    has_extension(name, MARKDOWN_EXTENSIONS)
}

/// Whether a file name has a previewable plain-text extension
/// (`PREVIEW_TEXT_EXTENSIONS`).
pub fn is_preview_text_name(name: &str) -> bool {
    has_extension(name, PREVIEW_TEXT_EXTENSIONS)
}

/// Classifies a file name for browser visibility and read-only preview.
pub fn file_kind(name: &str) -> FileKind {
    if is_markdown_name(name) {
        FileKind::Markdown
    } else if is_preview_text_name(name) {
        FileKind::PreviewText
    } else {
        FileKind::Other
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

/// Lists `dir` itself. Dot-files and non-Markdown files are left out unless
/// `show_all`. Folders sort first, then natural order (`natural_cmp`), then the raw name
/// so the order is total when case is the only difference.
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
    if dotted && !show_all {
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
    let openable = matches!(kind, FileKind::Markdown | FileKind::PreviewText);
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
    fn file_kind_and_preview_text_matching_are_case_insensitive() {
        for ext in MARKDOWN_EXTENSIONS {
            let lower = format!("note.{ext}");
            let upper = format!("NOTE.{}", ext.to_ascii_uppercase());
            assert_eq!(file_kind(&lower), FileKind::Markdown);
            assert_eq!(file_kind(&upper), FileKind::Markdown);
            assert!(!is_preview_text_name(&lower));
            assert!(!is_preview_text_name(&upper));
        }
        for ext in PREVIEW_TEXT_EXTENSIONS {
            let lower = format!("data.{ext}");
            let upper = format!("DATA.{}", ext.to_ascii_uppercase());
            assert!(is_preview_text_name(&lower));
            assert!(is_preview_text_name(&upper));
            assert_eq!(file_kind(&lower), FileKind::PreviewText);
            assert_eq!(file_kind(&upper), FileKind::PreviewText);
        }
        for other in [
            "photo.png",
            "app.exe",
            "script.sh",
            "Makefile",
            "LICENSE",
            ".json",
            ".env",
            ".gitignore",
        ] {
            assert!(!is_preview_text_name(other));
            assert_eq!(file_kind(other), FileKind::Other);
        }
        assert!(is_preview_text_name(".eslintrc.json"));
        assert_eq!(file_kind(".eslintrc.json"), FileKind::PreviewText);
    }
}
