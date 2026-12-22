//! Every Markdown note under a folder. The sidebar lists one directory at a
//! time; a search has to walk the whole tree, and it does that off the UI
//! thread. Symlink cycles and symlinks escaping the folder root are skipped.

use std::collections::{HashSet, VecDeque};
use std::fs::{self, Metadata};
use std::io::{self, ErrorKind};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use crate::list::{file_kind, is_markdown_name, is_symlink_loop, is_visible_dot_dir};
use crate::sort::natural_cmp;

/// Maximum directory nesting depth walked from `root` (depth 0).
const MAX_DEPTH: usize = 64;
/// Maximum directory entries inspected during a single walk.
const MAX_ENTRIES: usize = 100_000;

/// A Markdown file the sidebar would treat as openable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoteFile {
    /// The file name, as the sidebar shows it.
    pub name: String,
    /// Path relative to the folder root, with `/` between parts.
    pub relative: String,
    pub path: PathBuf,
}

/// Result of walking a folder for Markdown notes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalkResult {
    pub notes: Vec<NoteFile>,
    /// `true` when the walk stopped early due to the depth or entry cap.
    pub truncated: bool,
}

/// Markdown files under `root`. Dot-files and dot-directories outside
/// [`crate::VISIBLE_DOT_DIRS`] are left out unless `show_all`, matching the
/// sidebar. Symlinks pointing outside `root` are skipped, and symlink cycles
/// are walked once.
///
/// `cancel` stops the walk when the search has moved on. Pass `None` to
/// always finish.
pub fn walk_notes(
    root: &Path,
    show_all: bool,
    cancel: Option<(&AtomicU64, u64)>,
) -> io::Result<Vec<NoteFile>> {
    walk_notes_bounded(root, show_all, cancel).map(|result| result.notes)
}

#[derive(Clone, Copy)]
enum FileFilter {
    /// Only Markdown files (used by folder search).
    MarkdownOnly,
    /// Openable files matching `FileBrowser` visibility rules: Markdown files
    /// when `show_all` is false, and all openable files (`FileKind::is_openable`,
    /// excluding known binaries) when `show_all` is true.
    Openable,
}

impl FileFilter {
    fn includes(self, name: &str, dotted: bool, show_all: bool) -> bool {
        if dotted && !show_all {
            return false;
        }
        match self {
            Self::MarkdownOnly => is_markdown_name(name),
            Self::Openable => {
                if show_all {
                    file_kind(name).is_openable()
                } else {
                    is_markdown_name(name)
                }
            }
        }
    }
}

/// Like [`walk_notes`], also reporting whether the walk hit its depth or entry
/// limits.
pub fn walk_notes_bounded(
    root: &Path,
    show_all: bool,
    cancel: Option<(&AtomicU64, u64)>,
) -> io::Result<WalkResult> {
    walk_with_limits(
        root,
        show_all,
        FileFilter::MarkdownOnly,
        cancel,
        MAX_DEPTH,
        MAX_ENTRIES,
    )
}

/// Openable files under `root`, matching the sidebar's visibility rules.
/// Without `show_all`, lists Markdown files in regular folders and
/// [`crate::VISIBLE_DOT_DIRS`]. With `show_all`, lists every openable file
/// (`FileKind::Markdown` and `FileKind::PlainText`, excluding known binaries)
/// including dot-files and dot-directories.
pub fn walk_openable_bounded(
    root: &Path,
    show_all: bool,
    cancel: Option<(&AtomicU64, u64)>,
) -> io::Result<WalkResult> {
    walk_with_limits(
        root,
        show_all,
        FileFilter::Openable,
        cancel,
        MAX_DEPTH,
        MAX_ENTRIES,
    )
}

fn walk_with_limits(
    root: &Path,
    show_all: bool,
    filter: FileFilter,
    cancel: Option<(&AtomicU64, u64)>,
    max_depth: usize,
    max_entries: usize,
) -> io::Result<WalkResult> {
    let root_canon = root.canonicalize()?;
    let root_meta = fs::metadata(&root_canon)?;
    let mut seen_dirs = HashSet::new();
    seen_dirs.insert(file_id(&root_meta));

    let mut candidates = Vec::new();
    let mut queue = VecDeque::from([Dir {
        path: root.to_path_buf(),
        relative: String::new(),
        depth: 0,
    }]);
    let mut scanned = 0usize;
    let mut truncated = false;

    'walk: while let Some(dir) = queue.pop_front() {
        if cancelled(cancel) {
            return Err(ErrorKind::Interrupted.into());
        }
        let read = match fs::read_dir(&dir.path) {
            Ok(entries) => entries,
            // A nested folder that cannot be listed is skipped. The root is
            // the search itself, so its error is the result.
            Err(error) if dir.relative.is_empty() => return Err(error),
            Err(_) => continue,
        };

        let mut entries = Vec::new();
        for ent in read {
            scanned += 1;
            if scanned.is_multiple_of(64) && cancelled(cancel) {
                return Err(ErrorKind::Interrupted.into());
            }
            if scanned > max_entries {
                truncated = true;
                break;
            }
            let Ok(ent) = ent else { continue };
            let name = ent.file_name().to_string_lossy().into_owned();
            let dotted = name.starts_with('.');
            if name == "." || name == ".." || (dotted && !show_all && !is_visible_dot_dir(&name)) {
                continue;
            }
            let Ok(ft) = ent.file_type() else { continue };
            let is_symlink = ft.is_symlink();
            // Skip excluded regular files before sorting or stat'ing.
            if ft.is_file() && !filter.includes(&name, dotted, show_all) {
                continue;
            }
            if !ft.is_dir() && !ft.is_file() && !is_symlink {
                continue;
            }
            entries.push(RawEntry {
                name,
                ent,
                is_dir: ft.is_dir(),
                is_symlink,
            });
        }

        // Sort deterministically (real entries before symlinks, then natural
        // name order) so symlink-vs-direct deduplication never depends on
        // filesystem `read_dir` order.
        entries.sort_by(|a, b| {
            a.is_symlink
                .cmp(&b.is_symlink)
                .then_with(|| natural_cmp(&a.name, &b.name))
                .then_with(|| a.name.cmp(&b.name))
        });

        for raw in entries {
            if cancelled(cancel) {
                return Err(ErrorKind::Interrupted.into());
            }
            let path = raw.ent.path();
            if raw.is_symlink {
                let meta = match fs::metadata(&path) {
                    Ok(meta) => meta,
                    Err(error) if is_symlink_loop(&error) => continue,
                    Err(_) => continue,
                };
                let dotted = raw.name.starts_with('.');
                if !meta.is_dir()
                    && !(meta.is_file() && filter.includes(&raw.name, dotted, show_all))
                {
                    continue;
                }
                let canon = match path.canonicalize() {
                    Ok(canon) => canon,
                    Err(error) if is_symlink_loop(&error) => continue,
                    Err(_) => continue,
                };
                if !canon.starts_with(&root_canon) {
                    continue;
                }
                let id = file_id(&meta);
                if meta.is_dir() {
                    if dir.depth >= max_depth {
                        truncated = true;
                    } else if seen_dirs.insert(id) {
                        queue.push_back(Dir {
                            path,
                            relative: join_rel(&dir.relative, &raw.name),
                            depth: dir.depth + 1,
                        });
                    }
                } else {
                    candidates.push(Candidate {
                        note: NoteFile {
                            relative: join_rel(&dir.relative, &raw.name),
                            name: raw.name,
                            path,
                        },
                        id,
                    });
                }
            } else if raw.is_dir {
                if dir.depth >= max_depth {
                    truncated = true;
                    continue;
                }
                let Ok(meta) = raw.ent.metadata() else {
                    continue;
                };
                if seen_dirs.insert(file_id(&meta)) {
                    queue.push_back(Dir {
                        path,
                        relative: join_rel(&dir.relative, &raw.name),
                        depth: dir.depth + 1,
                    });
                }
            } else {
                // Regular Markdown file: `ent.metadata()` uses `lstat` with no
                // `canonicalize()` path walk.
                let Ok(meta) = raw.ent.metadata() else {
                    continue;
                };
                candidates.push(Candidate {
                    note: NoteFile {
                        relative: join_rel(&dir.relative, &raw.name),
                        name: raw.name,
                        path,
                    },
                    id: file_id(&meta),
                });
            }
        }
        if scanned > max_entries {
            break 'walk;
        }
    }

    candidates.sort_by(|a, b| {
        natural_cmp(&a.note.relative, &b.note.relative)
            .then_with(|| a.note.relative.cmp(&b.note.relative))
    });
    // Two links to one file are one note. The first path in sort order stays.
    let mut seen_files = HashSet::with_capacity(candidates.len());
    let mut notes = Vec::with_capacity(candidates.len());
    for (i, candidate) in candidates.into_iter().enumerate() {
        if i.is_multiple_of(64) && cancelled(cancel) {
            return Err(ErrorKind::Interrupted.into());
        }
        if seen_files.insert(candidate.id) {
            notes.push(candidate.note);
        }
    }
    Ok(WalkResult { notes, truncated })
}

struct Dir {
    path: PathBuf,
    relative: String,
    depth: usize,
}

struct RawEntry {
    name: String,
    ent: fs::DirEntry,
    is_dir: bool,
    is_symlink: bool,
}

struct Candidate {
    note: NoteFile,
    id: (u64, u64),
}

fn file_id(meta: &Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

fn join_rel(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}/{name}")
    }
}

fn cancelled(cancel: Option<(&AtomicU64, u64)>) -> bool {
    cancel.is_some_and(|(epoch, ticket)| epoch.load(AtomicOrdering::Acquire) != ticket)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walk_respects_depth_and_entry_caps() {
        let dir = tempfile::tempdir().unwrap();
        let deep = dir.path().join("a/b/c");
        fs::create_dir_all(&deep).unwrap();
        fs::write(dir.path().join("top.md"), "0\n").unwrap();
        fs::write(dir.path().join("a/one.md"), "1\n").unwrap();
        fs::write(dir.path().join("a/b/two.md"), "2\n").unwrap();
        fs::write(deep.join("three.md"), "3\n").unwrap();

        let full = walk_with_limits(
            dir.path(),
            false,
            FileFilter::MarkdownOnly,
            None,
            MAX_DEPTH,
            MAX_ENTRIES,
        )
        .unwrap();
        assert!(!full.truncated);
        assert_eq!(full.notes.len(), 4);

        let shallow = walk_with_limits(
            dir.path(),
            false,
            FileFilter::MarkdownOnly,
            None,
            1,
            MAX_ENTRIES,
        )
        .unwrap();
        assert!(shallow.truncated);
        let rels: Vec<&str> = shallow.notes.iter().map(|n| n.relative.as_str()).collect();
        assert_eq!(rels, vec!["a/one.md", "top.md"]);

        let capped = walk_with_limits(
            dir.path(),
            false,
            FileFilter::MarkdownOnly,
            None,
            MAX_DEPTH,
            2,
        )
        .unwrap();
        assert!(capped.truncated);
        assert!(capped.notes.len() < full.notes.len());
    }
}
