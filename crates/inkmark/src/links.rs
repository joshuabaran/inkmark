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
    /// A Markdown or previewable plain-text file, opened in inkmark
    /// (Markdown may also include a heading anchor).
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
        .map(|n| n.to_string_lossy())
        .unwrap_or_default();
    let kind = path
        .file_name()
        .and_then(|n| n.to_str())
        .map(inkmark_files::file_kind)
        .unwrap_or(inkmark_files::FileKind::Other);
    match kind {
        inkmark_files::FileKind::Markdown => Target::File { path, anchor },
        inkmark_files::FileKind::PlainText { .. } => {
            let canon = match std::fs::canonicalize(&path) {
                Ok(canon) => canon,
                Err(_) => return Target::Refused(format!("{name} doesn't exist")),
            };
            let canon_kind = canon
                .file_name()
                .and_then(|n| n.to_str())
                .map(inkmark_files::file_kind)
                .unwrap_or(inkmark_files::FileKind::Other);
            if !canon_kind.is_plain_text() {
                return refused_target_type(&name, &canon);
            }
            match std::fs::metadata(&canon) {
                Err(_) => Target::Refused(format!("{name} doesn't exist")),
                Ok(meta) if meta.is_dir() => {
                    Target::Refused(format!("{} is a folder", canon.display()))
                }
                Ok(meta) if !meta.is_file() => {
                    Target::Refused(format!("{name} isn't a regular file"))
                }
                Ok(_) => Target::File {
                    path: canon,
                    anchor: None,
                },
            }
        }
        inkmark_files::FileKind::Other => {
            if !is_safe_document(&path) {
                return Target::Refused(format!("{name} isn't a type inkmark opens"));
            }
            // Canonicalize so symlinks cannot disguise disallowed types (e.g.
            // `diagram.png -> payload.svg`) and so `xdg-open` receives an absolute path.
            // This guards static untrusted repos; a concurrent local writer swapping a
            // path before `xdg-open` re-resolves it is outside the path-based launch model.
            let canon = match std::fs::canonicalize(&path) {
                Ok(canon) => canon,
                Err(_) => return Target::Refused(format!("{name} doesn't exist")),
            };
            if !is_safe_document(&canon) {
                return refused_target_type(&name, &canon);
            }
            match std::fs::metadata(&canon) {
                Err(_) => Target::Refused(format!("{name} doesn't exist")),
                Ok(meta) if meta.is_dir() => {
                    Target::Refused(format!("{} is a folder", canon.display()))
                }
                Ok(meta) if !meta.is_file() => {
                    Target::Refused(format!("{name} isn't a regular file"))
                }
                Ok(meta) if is_executable(&meta) => {
                    Target::Refused(format!("{name} is executable, so it isn't opened"))
                }
                Ok(_) => Target::Document(canon),
            }
        }
    }
}

fn refused_target_type(name: &str, canon: &Path) -> Target {
    let target_label = canon
        .file_name()
        .map(|n| n.to_string_lossy())
        .unwrap_or_else(|| canon.to_string_lossy());
    Target::Refused(if target_label == name {
        format!("{name} isn't a type inkmark opens")
    } else {
        format!("{name} points to {target_label}, which isn't a type inkmark opens")
    })
}

/// Returns the canonical path when a previewable text file that couldn't be
/// opened in inkmark (non-UTF-8 or over the size limit) is safe to open in the
/// default app.
pub fn external_fallback(path: &Path) -> Option<PathBuf> {
    let canon = std::fs::canonicalize(path).ok()?;
    if !is_safe_document(&canon) {
        return None;
    }
    let meta = std::fs::metadata(&canon).ok()?;
    if !meta.is_file() || is_executable(&meta) {
        return None;
    }
    Some(canon)
}

const SAFE_DOCUMENTS: &[&str] = &[
    // No SVG: its default app is often a browser, which runs SVG script.
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "tif", "tiff", "avif", "heic", "ico", "pdf", "mp3",
    "ogg", "oga", "flac", "wav", "m4a", "opus", "mp4", "mkv", "webm", "mov", "avi", "odt", "ods",
    "odp", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "rtf", "epub", "txt", "log", "csv", "tsv",
];

fn is_safe_document(path: &Path) -> bool {
    path.extension()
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
        // Source/text files open in-app as read-only preview (never via external
        // opener); known binaries outside SAFE_DOCUMENTS and executable external
        // documents are refused.
        let run_sh = base.join("run.sh");
        std::fs::write(&run_sh, "#!/bin/sh\necho hi\n").unwrap();
        assert_eq!(
            resolve("run.sh", base),
            Target::File {
                path: run_sh.canonicalize().unwrap(),
                anchor: None,
            }
        );
        assert_eq!(external_fallback(&run_sh), None);
        let diagram_svg = base.join("diagram.svg");
        std::fs::write(&diagram_svg, "<svg/>").unwrap();
        assert_eq!(
            resolve("diagram.svg", base),
            Target::File {
                path: diagram_svg.canonicalize().unwrap(),
                anchor: None,
            }
        );
        assert_eq!(
            external_fallback(&diagram_svg),
            None,
            "SVG must never fall back to external opener"
        );
        let page_html = base.join("page.html");
        std::fs::write(&page_html, "<html></html>\n").unwrap();
        assert_eq!(
            resolve("page.html", base),
            Target::File {
                path: page_html.canonicalize().unwrap(),
                anchor: None,
            }
        );
        assert_eq!(external_fallback(&page_html), None);
        {
            use std::os::unix::fs::PermissionsExt;
            let desktop = base.join("app.desktop");
            std::fs::write(&desktop, "[Desktop Entry]\n").unwrap();
            std::fs::set_permissions(&desktop, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(
                resolve("app.desktop", base),
                Target::File {
                    path: desktop.canonicalize().unwrap(),
                    anchor: None,
                }
            );
            assert_eq!(
                external_fallback(&desktop),
                None,
                ".desktop must never fall back to external opener"
            );
        }
        std::fs::write(base.join("app.exe"), "").unwrap();
        assert!(
            matches!(resolve("app.exe", base), Target::Refused(r) if r.contains("isn't a type"))
        );
        std::fs::write(base.join("archive.zip"), "").unwrap();
        assert!(
            matches!(resolve("archive.zip", base), Target::Refused(r) if r.contains("isn't a type"))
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
        let exe = base.join("app.exe");
        let html = base.join("exploit.html");
        let desktop = base.join("app.desktop");
        let photo = base.join("photo.png");
        std::fs::write(&svg, "<svg/>").unwrap();
        std::fs::write(&exe, "MZ").unwrap();
        std::fs::write(&html, "<script/>").unwrap();
        std::fs::write(&desktop, "[Desktop Entry]\n").unwrap();
        std::fs::write(&photo, "").unwrap();
        symlink(&svg, base.join("diagram.png")).unwrap();
        symlink(&exe, base.join("note.txt")).unwrap();
        symlink(&html, base.join("doc.pdf")).unwrap();
        symlink(&desktop, base.join("photo_to_desktop.png")).unwrap();
        symlink(&desktop, base.join("doc_to_desktop.pdf")).unwrap();
        symlink(&photo, base.join("via.desktop")).unwrap();
        symlink(&desktop, base.join("note_to_desktop.txt")).unwrap();

        assert!(matches!(
            resolve("diagram.png", base),
            Target::Refused(r) if r.contains("diagram.png") && r.contains("payload.svg") && r.contains("isn't a type")
        ));
        assert!(matches!(
            resolve("note.txt", base),
            Target::Refused(r) if r.contains("note.txt") && r.contains("app.exe") && r.contains("isn't a type")
        ));
        assert!(matches!(
            resolve("doc.pdf", base),
            Target::Refused(r) if r.contains("doc.pdf") && r.contains("exploit.html") && r.contains("isn't a type")
        ));
        assert!(matches!(
            resolve("photo_to_desktop.png", base),
            Target::Refused(r) if r.contains("photo_to_desktop.png") && r.contains("app.desktop") && r.contains("isn't a type")
        ));
        assert!(matches!(
            resolve("doc_to_desktop.pdf", base),
            Target::Refused(r) if r.contains("doc_to_desktop.pdf") && r.contains("app.desktop") && r.contains("isn't a type")
        ));
        assert!(matches!(
            resolve("via.desktop", base),
            Target::Refused(r) if r.contains("via.desktop") && r.contains("photo.png") && r.contains("isn't a type")
        ));
        assert_eq!(
            resolve("note_to_desktop.txt", base),
            Target::File {
                path: desktop.canonicalize().unwrap(),
                anchor: None,
            }
        );
        assert_eq!(external_fallback(&base.join("note_to_desktop.txt")), None);

        // Dangling symlink with a safe extension is refused as missing.
        symlink(base.join("missing.png"), base.join("dangling.png")).unwrap();
        assert!(matches!(
            resolve("dangling.png", base),
            Target::Refused(r) if r.contains("dangling.png") && r.contains("doesn't exist")
        ));

        // Non-UTF-8 symlink target: disallowed extension still reports a non-empty
        // target label; allowed extension still resolves cleanly.
        {
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt;
            let bad_svg = base.join(OsStr::from_bytes(b"bad_\xff.svg"));
            std::fs::write(&bad_svg, "<svg/>").unwrap();
            symlink(&bad_svg, base.join("nonutf8_bad.png")).unwrap();
            assert!(matches!(
                resolve("nonutf8_bad.png", base),
                Target::Refused(r) if r.contains("nonutf8_bad.png points to ") && r.contains(".svg")
            ));

            let good_png = base.join(OsStr::from_bytes(b"good_\xff.png"));
            std::fs::write(&good_png, "").unwrap();
            symlink(&good_png, base.join("nonutf8_good.png")).unwrap();
            assert_eq!(
                resolve("nonutf8_good.png", base),
                Target::Document(good_png.canonicalize().unwrap())
            );
        }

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

    #[test]
    fn preview_text_links_resolve_to_file_and_enforce_guards() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();

        for name in [
            "settings.json",
            "config.yaml",
            "Cargo.toml",
            "notes.txt",
            "app.log",
        ] {
            let file = base.join(name);
            std::fs::write(&file, "content\n").unwrap();
            let canon = file.canonicalize().unwrap();
            assert_eq!(
                resolve(name, base),
                Target::File {
                    path: canon.clone(),
                    anchor: None,
                }
            );
            assert_eq!(
                resolve(&format!("{name}#section"), base),
                Target::File {
                    path: canon,
                    anchor: None,
                }
            );
        }

        assert!(matches!(
            resolve("missing.json", base),
            Target::Refused(r) if r.contains("doesn't exist")
        ));
        symlink(base.join("absent.json"), base.join("dangling.json")).unwrap();
        assert!(matches!(
            resolve("dangling.json", base),
            Target::Refused(r) if r.contains("dangling.json") && r.contains("doesn't exist")
        ));

        let exe = base.join("app.exe");
        let archive = base.join("bundle.zip");
        std::fs::write(&exe, "MZ").unwrap();
        std::fs::write(&archive, "PK").unwrap();
        symlink(&exe, base.join("sneaky.json")).unwrap();
        symlink(&archive, base.join("archive.json")).unwrap();
        assert!(matches!(
            resolve("sneaky.json", base),
            Target::Refused(r) if r.contains("sneaky.json") && r.contains("app.exe") && r.contains("isn't a type")
        ));
        assert!(matches!(
            resolve("archive.json", base),
            Target::Refused(r) if r.contains("archive.json") && r.contains("bundle.zip") && r.contains("isn't a type")
        ));

        symlink("/dev/zero", base.join("zero.json")).unwrap();
        assert!(matches!(
            resolve("zero.json", base),
            Target::Refused(r) if r.contains("regular file")
        ));

        let target_json = base.join("real.json");
        std::fs::write(&target_json, "{}\n").unwrap();
        symlink(&target_json, base.join("alias.json")).unwrap();
        assert_eq!(
            resolve("alias.json#ignored", base),
            Target::File {
                path: target_json.canonicalize().unwrap(),
                anchor: None,
            }
        );

        let upper = base.join("UPPER.JSON");
        std::fs::write(&upper, "{}\n").unwrap();
        assert_eq!(
            resolve("UPPER.JSON", base),
            Target::File {
                path: upper.canonicalize().unwrap(),
                anchor: None,
            }
        );

        let spaced = base.join("my notes.txt");
        std::fs::write(&spaced, "hi\n").unwrap();
        assert_eq!(
            resolve("my%20notes.txt", base),
            Target::File {
                path: spaced.canonicalize().unwrap(),
                anchor: None,
            }
        );

        let file_url = format!("file://{}", target_json.display());
        assert_eq!(
            resolve(&file_url, base),
            Target::File {
                path: target_json.canonicalize().unwrap(),
                anchor: None,
            }
        );

        let dir_json = base.join("dir.json");
        std::fs::create_dir(&dir_json).unwrap();
        assert!(matches!(
            resolve("dir.json", base),
            Target::Refused(r) if r.contains("is a folder")
        ));

        let md = base.join("note.md");
        std::fs::write(&md, "# Note\n").unwrap();
        symlink(&md, base.join("to_md.json")).unwrap();
        assert!(matches!(
            resolve("to_md.json", base),
            Target::Refused(r) if r.contains("to_md.json") && r.contains("note.md")
        ));
    }

    #[test]
    fn external_fallback_allows_only_non_executable_safe_text_documents() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();

        for name in ["legacy.csv", "table.tsv", "notes.txt", "app.log"] {
            let file = base.join(name);
            std::fs::write(&file, b"\xff\xfe").unwrap();
            assert_eq!(external_fallback(&file), Some(file.canonicalize().unwrap()));
        }

        let json = base.join("corrupt.json");
        std::fs::write(&json, b"\xff\xfe").unwrap();
        assert_eq!(external_fallback(&json), None);

        let exec_txt = base.join("script.txt");
        std::fs::write(&exec_txt, b"\xff\xfe").unwrap();
        std::fs::set_permissions(&exec_txt, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(external_fallback(&exec_txt), None);
    }
}
