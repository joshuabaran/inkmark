//! Where a followed link leads, from its destination as written.

use std::path::{Path, PathBuf};

use percent_encoding::percent_decode_str;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// Opened in the default app: `http(s)` and `mailto` only.
    External(String),
    /// A heading in the open document (`#anchor`).
    Anchor(String),
    /// A file of a safe type that isn't Markdown (an image, a PDF…), opened
    /// in the default app.
    Document(PathBuf),
    /// A Markdown file, opened in inkmark, maybe at a heading.
    File {
        path: PathBuf,
        anchor: Option<String>,
    },
    /// Not followed; the reason, for the status bar.
    Refused(String),
}

/// Resolves `dest` (as written in the link). Relative paths are relative to
/// `base`, the open file's folder (or the browsed folder for a new file).
pub fn resolve(dest: &str, base: &Path) -> Target {
    let dest = dest.trim();
    if let Some(anchor) = dest.strip_prefix('#') {
        return Target::Anchor(decode(anchor));
    }
    // `//host/path` is a URL without a scheme, not an absolute path.
    if dest.starts_with("//") {
        return Target::Refused("Links to other hosts aren't opened".into());
    }
    if let Some(scheme) = scheme(dest) {
        return match scheme.to_ascii_lowercase().as_str() {
            "http" | "https" | "mailto" => Target::External(dest.to_owned()),
            "file" => file_url(&dest[scheme.len() + 1..], base),
            _ => Target::Refused(format!("{scheme}: links aren't opened")),
        };
    }
    local(dest, base)
}

/// The part of a `file:` URL after the colon. `file:///p` and
/// `file://localhost/p` are the local `/p` (RFC 8089); `file:/p` too. A
/// file on another host isn't opened.
fn file_url(rest: &str, base: &Path) -> Target {
    let Some(authority_and_path) = rest.strip_prefix("//") else {
        return local(rest, base);
    };
    let (host, path) = match authority_and_path.find('/') {
        Some(i) => authority_and_path.split_at(i),
        None => (authority_and_path, ""),
    };
    if !(host.is_empty() || host.eq_ignore_ascii_case("localhost")) || path.is_empty() {
        return Target::Refused(format!("file: links to {host} aren't opened"));
    }
    local(path, base)
}

fn local(dest: &str, base: &Path) -> Target {
    let (path, anchor) = match dest.split_once('#') {
        Some((path, anchor)) => (path, Some(decode(anchor))),
        None => (dest, None),
    };
    if path.is_empty() {
        return Target::Refused("Empty link".into());
    }
    let path = PathBuf::from(decode(path));
    let path = if path.is_absolute() {
        path
    } else {
        base.join(path)
    };
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.is_dir() {
            return Target::Refused(format!("{} is a folder", path.display()));
        }
        if !meta.is_file() {
            return Target::Refused(format!("{} isn't a regular file", path.display()));
        }
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    if inkmark_files::is_markdown_name(name) {
        return Target::File { path, anchor };
    }
    // Opened by whatever app the desktop has for it: only types that are
    // documents, never anything that could run.
    if !is_safe_document(name) {
        return Target::Refused(format!("{name} isn't a type inkmark opens"));
    }
    let canon = match std::fs::canonicalize(&path) {
        Ok(canon) => canon,
        Err(_) => return Target::Refused(format!("{name} doesn't exist")),
    };
    let canon_name = canon
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    if !is_safe_document(canon_name) {
        return Target::Refused(format!("{canon_name} isn't a type inkmark opens"));
    }
    match std::fs::metadata(&canon) {
        Err(_) => Target::Refused(format!("{name} doesn't exist")),
        Ok(meta) if meta.is_dir() => Target::Refused(format!("{} is a folder", canon.display())),
        Ok(meta) if !meta.is_file() => Target::Refused(format!("{name} isn't a regular file")),
        Ok(meta) if is_executable(&meta) => {
            Target::Refused(format!("{name} is executable, so it isn't opened"))
        }
        Ok(_) => Target::Document(canon),
    }
}

/// File types that are documents, opened with `xdg-open`: images, PDF,
/// plain text, audio, video, office documents.
const SAFE_DOCUMENTS: &[&str] = &[
    // No SVG: its default app is often a browser, which runs SVG script.
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "tif", "tiff", "avif", "heic", "ico", "pdf", "txt",
    "log", "csv", "tsv", "mp3", "ogg", "oga", "flac", "wav", "m4a", "opus", "mp4", "mkv", "webm",
    "mov", "avi", "odt", "ods", "odp", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "rtf", "epub",
];

fn is_safe_document(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| SAFE_DOCUMENTS.iter().any(|s| e.eq_ignore_ascii_case(s)))
}

fn is_executable(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}

/// `https` in `https://…`: letters first, then letters, digits, `+-.`,
/// then a colon. A Windows drive (`C:`) or a plain path has none.
fn scheme(dest: &str) -> Option<&str> {
    let (scheme, _) = dest.split_once(':')?;
    let mut chars = scheme.chars();
    (scheme.len() > 1
        && chars.next()?.is_ascii_alphabetic()
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')))
    .then_some(scheme)
}

fn decode(s: &str) -> String {
    percent_decode_str(s).decode_utf8_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destinations_resolve_to_targets() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        std::fs::create_dir(base.join("sub")).unwrap();
        let file = |p: &str, a: Option<&str>| Target::File {
            path: base.join(p),
            anchor: a.map(str::to_owned),
        };
        assert_eq!(resolve("other.md", base), file("other.md", None));
        assert_eq!(
            resolve("sub/my%20note.md#Set-up", base),
            file("sub/my note.md", Some("Set-up"))
        );
        assert_eq!(
            resolve("../up.markdown", base),
            file("../up.markdown", None)
        );
        assert_eq!(
            resolve("/abs/x.md", base),
            Target::File {
                path: "/abs/x.md".into(),
                anchor: None
            }
        );
        assert_eq!(resolve("#intro", base), Target::Anchor("intro".into()));
        assert_eq!(
            resolve("https://x.org/a?b#c", base),
            Target::External("https://x.org/a?b#c".into())
        );
        assert_eq!(
            resolve("mailto:me@x.org", base),
            Target::External("mailto:me@x.org".into())
        );
        assert_eq!(
            resolve("file:///abs/y.md", base),
            Target::File {
                path: "/abs/y.md".into(),
                anchor: None
            }
        );
        // Review of #24: a host in a file: URL, and protocol-relative links.
        assert_eq!(
            resolve("file://localhost/abs/z.md#h", base),
            Target::File {
                path: "/abs/z.md".into(),
                anchor: Some("h".into())
            }
        );
        assert_eq!(
            resolve("file:/abs/w.md", base),
            Target::File {
                path: "/abs/w.md".into(),
                anchor: None
            }
        );
        assert!(matches!(
            resolve("file://example.com/a.md", base),
            Target::Refused(_)
        ));
        assert!(matches!(
            resolve("//example.com/a.md", base),
            Target::Refused(_)
        ));
        assert!(matches!(
            resolve("javascript:alert(1)", base),
            Target::Refused(_)
        ));
        // Non-Markdown files: safe types that exist open in the default
        // app; anything else, or anything executable, is refused.
        std::fs::write(base.join("photo.png"), "").unwrap();
        assert_eq!(
            resolve("photo.png", base),
            Target::Document(base.join("photo.png"))
        );
        assert!(
            matches!(resolve("missing.png", base), Target::Refused(r) if r.contains("doesn't exist"))
        );
        std::fs::write(base.join("run.sh"), "").unwrap();
        assert!(
            matches!(resolve("run.sh", base), Target::Refused(r) if r.contains("isn't a type"))
        );
        std::fs::write(base.join("app.desktop"), "").unwrap();
        assert!(matches!(resolve("app.desktop", base), Target::Refused(_)));
        std::fs::write(base.join("diagram.svg"), "").unwrap();
        assert!(
            matches!(resolve("diagram.svg", base), Target::Refused(_)),
            "SVG can run script"
        );
        {
            use std::os::unix::fs::PermissionsExt;
            let sneaky = base.join("sneaky.pdf");
            std::fs::write(&sneaky, "").unwrap();
            std::fs::set_permissions(&sneaky, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert!(
                matches!(resolve("sneaky.pdf", base), Target::Refused(r) if r.contains("executable"))
            );
        }
        assert!(matches!(resolve("sub", base), Target::Refused(_)));
    }

    #[test]
    fn symlinks_cannot_bypass_allowlist_or_open_non_regular_files() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();

        // Symlinks from allowed extensions to disallowed types must be refused.
        let svg = base.join("payload.svg");
        let desktop = base.join("app.desktop");
        let html = base.join("exploit.html");
        std::fs::write(&svg, "<svg/>").unwrap();
        std::fs::write(&desktop, "[Desktop Entry]\n").unwrap();
        std::fs::write(&html, "<script/>").unwrap();
        symlink(&svg, base.join("diagram.png")).unwrap();
        symlink(&desktop, base.join("note.txt")).unwrap();
        symlink(&html, base.join("doc.pdf")).unwrap();

        assert!(matches!(
            resolve("diagram.png", base),
            Target::Refused(r) if r.contains("isn't a type")
        ));
        assert!(matches!(
            resolve("note.txt", base),
            Target::Refused(r) if r.contains("isn't a type")
        ));
        assert!(matches!(
            resolve("doc.pdf", base),
            Target::Refused(r) if r.contains("isn't a type")
        ));

        // Symlink to another safe regular file resolves to the canonical path.
        let real_png = base.join("real.png");
        std::fs::write(&real_png, "").unwrap();
        symlink(&real_png, base.join("alias.png")).unwrap();
        assert_eq!(
            resolve("alias.png", base),
            Target::Document(real_png.canonicalize().unwrap())
        );

        // Non-regular files (e.g. character devices) are refused for both
        // Markdown and non-Markdown links.
        symlink("/dev/zero", base.join("zero.md")).unwrap();
        symlink("/dev/zero", base.join("zero.pdf")).unwrap();
        assert!(matches!(
            resolve("zero.md", base),
            Target::Refused(r) if r.contains("regular file")
        ));
        assert!(matches!(
            resolve("zero.pdf", base),
            Target::Refused(r) if r.contains("regular file")
        ));

        // Leading-dash filenames resolve to canonical absolute paths so
        // xdg-open never sees an option flag.
        let dash = base.join("--help.pdf");
        std::fs::write(&dash, "").unwrap();
        match resolve("--help.pdf", base) {
            Target::Document(path) => {
                assert!(path.is_absolute());
                assert_eq!(path, dash.canonicalize().unwrap());
            }
            other => panic!("expected canonical Target::Document, got {other:?}"),
        }
    }
}
