//! Recently opened files, most recent first, kept in
//! `$XDG_STATE_HOME/inkmark/recent` (default `~/.local/state`).

use std::path::{Path, PathBuf};

const MAX_ENTRIES: usize = 10;
const HEADER_V2: &str = "# inkmark-recent 2";

pub struct Recent {
    /// Where the list is stored; `None` if there's no home to store it in.
    store: Option<PathBuf>,
    entries: Vec<PathBuf>,
}

impl Recent {
    pub fn load() -> Self {
        let state = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")));
        Self::from_store(state.map(|s| s.join("inkmark/recent")))
    }

    pub(crate) fn from_store(store: Option<PathBuf>) -> Self {
        let entries = store
            .as_deref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|s| parse_entries(&s))
            .unwrap_or_default();
        Self { store, entries }
    }

    pub fn entries(&self) -> &[PathBuf] {
        &self.entries
    }

    /// The file the list is stored in, when there is somewhere to put it.
    pub(crate) fn store_path(&self) -> Option<&Path> {
        self.store.as_deref()
    }

    /// Moves `path` to the front and saves. Failures to save are ignored:
    /// the list is a convenience.
    pub fn add(&mut self, path: &Path) {
        let path = canonical(path);
        self.entries.retain(|p| *p != path);
        self.entries.insert(0, path);
        self.entries.truncate(MAX_ENTRIES);
        self.save();
    }

    fn save(&self) {
        let Some(store) = &self.store else { return };
        if let Some(dir) = store.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let paths: Vec<&str> = self.entries.iter().filter_map(|p| p.to_str()).collect();
        let escaped = paths
            .iter()
            .any(|p| crate::session_tabs::needs_escape(p) || *p == HEADER_V2);
        let mut text = String::new();
        if escaped {
            text.push_str(HEADER_V2);
            text.push('\n');
        }
        for path in paths {
            if escaped {
                text.push_str(&crate::session_tabs::escape_path(path));
            } else {
                text.push_str(path);
            }
            text.push('\n');
        }
        let _ = std::fs::write(store, text);
    }

    /// `old` (a file or a folder) was renamed or moved to `new`: entries
    /// at or below it follow.
    pub fn moved(&mut self, old: &Path, new: &Path) {
        let (old, new) = (canonical(old), canonical(new));
        let mut changed = false;
        for entry in &mut self.entries {
            if let Ok(rest) = entry.strip_prefix(&old) {
                *entry = if rest.as_os_str().is_empty() {
                    new.clone()
                } else {
                    new.join(rest)
                };
                changed = true;
            }
        }
        if changed {
            self.save();
        }
    }
}

fn parse_entries(text: &str) -> Vec<PathBuf> {
    let mut lines = text.lines();
    let Some(first) = lines.next() else {
        return Vec::new();
    };
    if first == HEADER_V2 {
        lines
            .filter(|l| !l.is_empty())
            .filter_map(crate::session_tabs::unescape_path)
            .map(PathBuf::from)
            .take(MAX_ENTRIES)
            .collect()
    } else {
        std::iter::once(first)
            .chain(lines)
            .filter(|l| !l.is_empty())
            .map(PathBuf::from)
            .take(MAX_ENTRIES)
            .collect()
    }
}

/// `path` in one spelling, so a file is listed once. A file that doesn't
/// exist yet (a new file) is its folder's canonical path plus its name.
fn canonical(path: &Path) -> PathBuf {
    if let Ok(path) = std::fs::canonicalize(path) {
        return path;
    }
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    match (absolute.parent(), absolute.file_name()) {
        (Some(dir), Some(name)) => std::fs::canonicalize(dir)
            .map(|dir| dir.join(name))
            .unwrap_or(absolute),
        _ => absolute,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn most_recent_first_deduplicated_capped_and_persisted() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("state/inkmark/recent");
        let files: Vec<PathBuf> = (0..12)
            .map(|i| {
                let f = dir.path().join(format!("{i}.md"));
                std::fs::write(&f, "").unwrap();
                f
            })
            .collect();
        let mut recent = Recent::from_store(Some(store.clone()));
        assert!(recent.entries().is_empty());
        for f in &files {
            recent.add(f);
        }
        recent.add(&files[3]);
        assert_eq!(recent.entries().len(), MAX_ENTRIES);
        assert_eq!(recent.entries()[0], files[3].canonicalize().unwrap());
        assert_eq!(recent.entries()[1], files[11].canonicalize().unwrap());
        // A fresh load sees the same list.
        let reloaded = Recent::from_store(Some(store));
        assert_eq!(reloaded.entries(), recent.entries());
    }

    #[test]
    fn a_new_file_is_listed_once_however_it_was_named() {
        // From the first review: a path added before the file existed kept
        // its spelling, so the file could be listed twice.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let mut recent = Recent::from_store(None);
        recent.add(&dir.path().join("sub/../new.md"));
        std::fs::write(dir.path().join("new.md"), "").unwrap();
        recent.add(&dir.path().join("new.md"));
        assert_eq!(recent.entries().len(), 1, "{:?}", recent.entries());
        assert_eq!(
            recent.entries()[0],
            dir.path().join("new.md").canonicalize().unwrap()
        );
    }

    #[test]
    fn paths_with_newlines_carriage_returns_and_backslashes_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("recent");
        let p_nl = dir.path().join("line1\nline2.md");
        let p_cr = dir.path().join("cr\rfile.md");
        let p_bs = dir.path().join("back\\slash\\n.md");
        std::fs::write(&p_nl, "").unwrap();
        std::fs::write(&p_cr, "").unwrap();
        std::fs::write(&p_bs, "").unwrap();

        let mut recent = Recent::from_store(Some(store.clone()));
        recent.add(&p_nl);
        recent.add(&p_cr);
        recent.add(&p_bs);

        let reloaded = Recent::from_store(Some(store.clone()));
        assert_eq!(reloaded.entries(), recent.entries());
        assert!(
            std::fs::read_to_string(&store)
                .unwrap()
                .starts_with(HEADER_V2)
        );

        let plain_store = dir.path().join("recent_plain");
        let plain_file = dir.path().join("plain.md");
        std::fs::write(&plain_file, "").unwrap();
        let mut plain_recent = Recent::from_store(Some(plain_store.clone()));
        plain_recent.add(&plain_file);
        assert!(
            !std::fs::read_to_string(&plain_store)
                .unwrap()
                .starts_with(HEADER_V2)
        );
    }

    #[test]
    fn legacy_unescaped_recent_file_still_loads() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("recent");
        std::fs::write(&store, "/notes/a.md\n/notes/b\\c.md\n").unwrap();
        let loaded = Recent::from_store(Some(store));
        assert_eq!(
            loaded.entries(),
            &[
                PathBuf::from("/notes/a.md"),
                PathBuf::from("/notes/b\\c.md")
            ]
        );
    }
}
