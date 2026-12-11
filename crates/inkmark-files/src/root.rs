//! Which folder the file browser roots at, from the command line.

use std::path::{Path, PathBuf};

/// What `inkmark [FILE... | FOLDER]` should open. A missing path is a file:
/// the editor treats that as a new file, and the browser roots at its parent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Launch {
    /// Browse `root` and open `files` in order.
    Files { root: PathBuf, files: Vec<PathBuf> },
    /// Browse `root` with no file open.
    Folder { root: PathBuf },
}

/// `args` are the positional command-line paths. `cwd` is the process's current
/// directory, used when there is no argument and when a relative path has
/// no parent (`inkmark notes.md`).
pub fn choose_root(args: &[PathBuf], cwd: &Path) -> Result<Launch, String> {
    if args.is_empty() {
        return Ok(Launch::Folder {
            root: cwd.to_path_buf(),
        });
    }

    let mut folders = Vec::new();
    let mut files = Vec::new();
    for arg in args {
        let path = if arg.is_absolute() {
            arg.clone()
        } else {
            cwd.join(arg)
        };
        // `is_dir` follows symlinks, so a link to a folder browses that folder.
        // Anything else, including a path that does not exist yet, is a file.
        if path.is_dir() {
            folders.push(path);
        } else {
            files.push(path);
        }
    }

    if folders.len() > 1 {
        return Err("only one folder can be opened".into());
    }

    match (folders.into_iter().next(), files.is_empty()) {
        (Some(root), true) => Ok(Launch::Folder { root }),
        (Some(root), false) => Ok(Launch::Files { root, files }),
        (None, false) => {
            let root = match files[0].parent() {
                Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
                _ => cwd.to_path_buf(),
            };
            Ok(Launch::Files { root, files })
        }
        (None, true) => Ok(Launch::Folder {
            root: cwd.to_path_buf(),
        }),
    }
}
