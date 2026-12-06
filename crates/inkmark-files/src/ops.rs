//! Renaming, moving and trashing files and folders from the browser. None
//! of these overwrite anything: an existing name is refused, atomically.

use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use rustix::fs::{AtFlags, CWD, RenameFlags, linkat, renameat_with};
use rustix::io::Errno;

#[derive(Debug, PartialEq, Eq)]
pub enum OpError {
    /// No name, or a name that is a path (`a/b`, `..`).
    Invalid,
    /// Something already has the new name.
    Exists(PathBuf),
    /// A folder can't move into itself or a folder inside it.
    IntoItself,
    /// Moving to another filesystem would mean copying; not done.
    OtherFilesystem,
    NotFound,
    Io(String),
}

impl std::fmt::Display for OpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid => write!(f, "that isn't a valid name"),
            Self::Exists(path) => write!(
                f,
                "{} already exists",
                path.file_name().unwrap_or_default().to_string_lossy()
            ),
            Self::IntoItself => write!(f, "a folder can't move into itself"),
            Self::OtherFilesystem => write!(f, "moving to another drive isn't supported"),
            Self::NotFound => write!(f, "it no longer exists"),
            Self::Io(message) => f.write_str(message),
        }
    }
}

/// Renames `path` within its folder to exactly `new_name`. (The prompt
/// offers the whole name with the part before the extension selected, so
/// typing keeps the extension; guessing one here can't tell `my.notes`
/// from a name with an extension.) Returns the new path.
pub fn rename(path: &Path, new_name: &str) -> Result<PathBuf, OpError> {
    let name = valid_name(new_name)?;
    let dir = path.parent().ok_or(OpError::Invalid)?;
    let to = dir.join(name);
    if to == path {
        std::fs::symlink_metadata(path).map_err(io_error)?;
        return Ok(to);
    }
    rename_no_replace(path, &to)?;
    Ok(to)
}

/// Moves `path` into the folder `dir`, keeping its name. Moving into the
/// folder it's already in does nothing.
pub fn move_into(path: &Path, dir: &Path) -> Result<PathBuf, OpError> {
    let name = path.file_name().ok_or(OpError::Invalid)?;
    let to = dir.join(name);
    // Already there, however the folder is spelled (`dir/.`, a symlink to
    // it): nothing to do. renameat2 would call that "exists".
    let same = |a: &Path, b: &Path| {
        a == b
            || a.canonicalize()
                .ok()
                .is_some_and(|a| Some(a) == b.canonicalize().ok())
    };
    let parent = path.parent().map(|parent| {
        if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        }
    });
    if parent.is_some_and(|parent| same(parent, dir)) {
        return Ok(path.to_path_buf());
    }
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()) {
        let from = path.canonicalize().map_err(io_error)?;
        let into = dir.canonicalize().map_err(io_error)?;
        if into.starts_with(&from) {
            return Err(OpError::IntoItself);
        }
    }
    rename_no_replace(path, &to)?;
    Ok(to)
}

/// Where deleted files go. The app uses [`SystemTrash`]; tests use a
/// folder of their own so they never touch the user's trash.
pub trait Trash {
    fn trash(&self, path: &Path) -> io::Result<()>;
}

/// The freedesktop trash (`~/.local/share/Trash`, or a `.Trash-$uid` at
/// the top of another filesystem), restorable from a file manager.
pub struct SystemTrash;

impl Trash for SystemTrash {
    fn trash(&self, path: &Path) -> io::Result<()> {
        trash::delete(path).map_err(io::Error::other)
    }
}

fn valid_name(name: &str) -> Result<&str, OpError> {
    let name = name.trim();
    if name.is_empty() || name.contains(['/', '\0']) || name == "." || name == ".." {
        return Err(OpError::Invalid);
    }
    Ok(name)
}

fn is_into_itself(from: &Path, to: &Path) -> bool {
    let Ok(from_canon) = from.canonicalize() else {
        return false;
    };
    let Some(parent) = to.parent() else {
        return false;
    };
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    parent
        .canonicalize()
        .is_ok_and(|into| into.starts_with(&from_canon))
}

fn rename_no_replace(from: &Path, to: &Path) -> Result<(), OpError> {
    match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
        Ok(()) => Ok(()),
        Err(Errno::EXIST) => Err(OpError::Exists(to.to_path_buf())),
        Err(Errno::XDEV) => Err(OpError::OtherFilesystem),
        Err(Errno::NOENT) => Err(OpError::NotFound),
        // `EINVAL` can mean either unsupported `RENAME_NOREPLACE` or a real
        // invalid rename (such as moving a directory into itself). Check for
        // self-nesting before falling back so real `EINVAL` is not masked.
        Err(Errno::INVAL) => {
            if std::fs::symlink_metadata(from).is_ok_and(|m| m.is_dir()) && is_into_itself(from, to)
            {
                return Err(OpError::IntoItself);
            }
            rename_no_replace_fallback(from, to)
        }
        Err(Errno::NOSYS | Errno::OPNOTSUPP) => rename_no_replace_fallback(from, to),
        Err(errno) => Err(OpError::Io(io::Error::from(errno).to_string())),
    }
}

fn rename_no_replace_fallback(from: &Path, to: &Path) -> Result<(), OpError> {
    let meta = std::fs::symlink_metadata(from).map_err(io_error)?;
    if meta.is_dir() {
        if is_into_itself(from, to) {
            return Err(OpError::IntoItself);
        }
        if std::fs::symlink_metadata(to).is_ok() {
            return Err(OpError::Exists(to.to_path_buf()));
        }
        return std::fs::rename(from, to).map_err(io_error);
    }
    // Non-directory (file or symlink): atomic `linkat` + `unlink` avoids the
    // TOCTOU overwrite race on mounts without `RENAME_NOREPLACE`.
    match linkat(CWD, from, CWD, to, AtFlags::empty()) {
        Ok(()) => match std::fs::remove_file(from) {
            Ok(()) => Ok(()),
            // If another process already removed `from`, `to` holds the only
            // remaining copy—treat the move as complete instead of deleting it.
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => {
                // Only roll back `to` if it is still the exact inode we linked.
                if std::fs::symlink_metadata(to)
                    .is_ok_and(|m| m.dev() == meta.dev() && m.ino() == meta.ino())
                {
                    let _ = std::fs::remove_file(to);
                }
                Err(io_error(error))
            }
        },
        Err(Errno::EXIST) => Err(OpError::Exists(to.to_path_buf())),
        Err(Errno::XDEV) => Err(OpError::OtherFilesystem),
        Err(Errno::NOENT) => Err(OpError::NotFound),
        // Mounts without hard-link support (e.g. FUSE/SMB/virtual mounts):
        // fall back as a last resort.
        Err(Errno::PERM | Errno::OPNOTSUPP | Errno::NOSYS) => {
            if std::fs::symlink_metadata(to).is_ok() {
                return Err(OpError::Exists(to.to_path_buf()));
            }
            std::fs::rename(from, to).map_err(io_error)
        }
        Err(errno) => Err(OpError::Io(io::Error::from(errno).to_string())),
    }
}

fn io_error(error: io::Error) -> OpError {
    match error.kind() {
        io::ErrorKind::NotFound => OpError::NotFound,
        _ => OpError::Io(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn fallback_moves_files_and_symlinks_atomically_without_overwriting() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.md");
        let b = dir.path().join("b.md");
        let c = dir.path().join("c.md");
        fs::write(&a, "alpha").unwrap();
        fs::write(&b, "beta").unwrap();

        // Refuses existing destination without overwriting it.
        assert_eq!(
            rename_no_replace_fallback(&a, &b),
            Err(OpError::Exists(b.clone()))
        );
        assert_eq!(fs::read_to_string(&a).unwrap(), "alpha");
        assert_eq!(fs::read_to_string(&b).unwrap(), "beta");

        // Moves file via hard_link + unlink when destination is free.
        rename_no_replace_fallback(&a, &c).unwrap();
        assert!(!a.exists());
        assert_eq!(fs::read_to_string(&c).unwrap(), "alpha");

        // Moves a dangling symlink without following it, and refuses existing target.
        let link = dir.path().join("dangling.md");
        let moved_link = dir.path().join("moved.md");
        symlink(dir.path().join("missing.md"), &link).unwrap();
        assert_eq!(
            rename_no_replace_fallback(&link, &b),
            Err(OpError::Exists(b.clone()))
        );
        rename_no_replace_fallback(&link, &moved_link).unwrap();
        assert!(fs::symlink_metadata(&link).is_err());
        assert!(
            fs::symlink_metadata(&moved_link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn rename_no_replace_reports_into_itself_without_masking_einval() {
        let dir = tempfile::tempdir().unwrap();
        let notes = dir.path().join("notes");
        let child = notes.join("child");
        fs::create_dir_all(&child).unwrap();
        // `renameat2(notes, notes/new_child, NOREPLACE)` returns kernel EINVAL;
        // it must surface IntoItself rather than falling through to raw rename.
        assert_eq!(
            rename_no_replace(&notes, &notes.join("new_child")),
            Err(OpError::IntoItself)
        );
        // On mounts without RENAME_NOREPLACE, the fallback also surfaces
        // IntoItself even when the destination already exists.
        assert_eq!(
            rename_no_replace_fallback(&notes, &child),
            Err(OpError::IntoItself)
        );
    }
}
