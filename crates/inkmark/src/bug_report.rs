use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::session;

const MAX_LOG_LINES: usize = 80;
const MAX_LOG_BYTES: usize = 8 * 1024;
const MAX_TAIL_READ_BYTES: u64 = 64 * 1024;

const RENDERER_ENV_VARS: &[&str] = &[
    "INKMARK_RENDERER",
    "WGPU_BACKEND",
    "WGPU_POWER_PREF",
    "WGPU_ADAPTER_NAME",
    "MESA_LOADER_DRIVER_OVERRIDE",
    "LIBGL_ALWAYS_SOFTWARE",
];

const COMPOSITOR_HINTS: &[(&str, &str)] = &[
    ("HYPRLAND_INSTANCE_SIGNATURE", "Hyprland"),
    ("SWAYSOCK", "sway"),
    ("NIRI_SOCKET", "niri"),
    ("I3SOCK", "i3"),
    ("WAYFIRE_CONFIG_FILE", "wayfire"),
];

#[derive(Debug, PartialEq, Eq)]
struct RendererInfo {
    active: &'static str,
    glow_compiled: bool,
    ignored_glow_request: bool,
    env_overrides: Vec<(String, String)>,
}

#[derive(Debug, PartialEq, Eq)]
struct DisplaySession {
    session_type: Option<String>,
    desktop: Option<String>,
    session_desktop: Option<String>,
    wayland_display: Option<String>,
    x11_display: Option<String>,
    compositors: Vec<&'static str>,
}

#[derive(Debug, PartialEq, Eq)]
enum LogTail {
    Missing,
    Empty,
    Unreadable(String),
    Lines {
        text: String,
        shown_lines: usize,
        truncated: bool,
    },
}

#[derive(Debug, PartialEq, Eq)]
struct BugReportData {
    version: &'static str,
    target_os: &'static str,
    target_arch: &'static str,
    distro: Option<String>,
    kernel: Option<String>,
    renderer: RendererInfo,
    session: DisplaySession,
    log_path: Option<PathBuf>,
    log_tail: LogTail,
    home_dir: Option<PathBuf>,
}

pub fn renderer_uses_glow(env_val: Option<&str>) -> bool {
    env_val == Some("glow")
}

pub fn collect_and_format() -> String {
    let env = |key: &str| std::env::var(key).ok();
    let log_path = session::log_path();
    let log_tail = match log_path.as_deref() {
        Some(path) => read_log_tail(path, MAX_LOG_LINES, MAX_LOG_BYTES),
        None => LogTail::Missing,
    };
    let data = BugReportData {
        version: env!("CARGO_PKG_VERSION"),
        target_os: std::env::consts::OS,
        target_arch: std::env::consts::ARCH,
        distro: read_distro(),
        kernel: read_kernel(),
        renderer: resolve_renderer(cfg!(feature = "glow"), env),
        session: collect_display_session(env),
        log_path,
        log_tail,
        home_dir: std::env::var_os("HOME").map(PathBuf::from),
    };
    format_report(&data)
}

fn read_distro() -> Option<String> {
    for path in ["/etc/os-release", "/usr/lib/os-release"] {
        if let Ok(content) = fs::read_to_string(path)
            && let Some(distro) = parse_os_release(&content)
        {
            return Some(distro);
        }
    }
    None
}

fn read_kernel() -> Option<String> {
    let content = fs::read_to_string("/proc/sys/kernel/osrelease").ok()?;
    first_non_empty_line(&content)
}

fn first_non_empty_line(content: &str) -> Option<String> {
    content
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_owned)
}

fn parse_os_release(content: &str) -> Option<String> {
    let mut pretty_name = None;
    let mut name = None;
    let mut version_id = None;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, raw_val)) = line.split_once('=') else {
            continue;
        };
        let value = unquote_os_release_value(raw_val.trim());
        if value.is_empty() {
            continue;
        }
        match key.trim() {
            "PRETTY_NAME" => pretty_name = Some(value),
            "NAME" => name = Some(value),
            "VERSION_ID" => version_id = Some(value),
            _ => {}
        }
    }

    let base = pretty_name.or(name)?;
    match version_id {
        Some(ver) if !base.contains(&ver) => Some(format!("{base} {ver}")),
        _ => Some(base),
    }
}

fn unquote_os_release_value(raw: &str) -> String {
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        let inner = &raw[1..raw.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some(escaped @ ('"' | '\\' | '$' | '`')) => out.push(escaped),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(ch);
            }
        }
        out
    } else if raw.len() >= 2 && raw.starts_with('\'') && raw.ends_with('\'') {
        raw[1..raw.len() - 1].to_owned()
    } else {
        raw.to_owned()
    }
}

fn resolve_renderer(glow_compiled: bool, env: impl Fn(&str) -> Option<String>) -> RendererInfo {
    let renderer_env = env("INKMARK_RENDERER");
    let requested_glow = renderer_uses_glow(renderer_env.as_deref());
    let active = if glow_compiled && requested_glow {
        "glow"
    } else {
        "wgpu"
    };
    let ignored_glow_request = !glow_compiled && requested_glow;
    let env_overrides = RENDERER_ENV_VARS
        .iter()
        .filter_map(|&key| {
            let val = env(key)?;
            (!val.is_empty()).then(|| (key.to_owned(), val))
        })
        .collect();
    RendererInfo {
        active,
        glow_compiled,
        ignored_glow_request,
        env_overrides,
    }
}

fn collect_display_session(env: impl Fn(&str) -> Option<String>) -> DisplaySession {
    let non_empty = |key: &str| env(key).filter(|val| !val.is_empty());
    let compositors = COMPOSITOR_HINTS
        .iter()
        .filter_map(|&(key, label)| non_empty(key).map(|_| label))
        .collect();
    DisplaySession {
        session_type: non_empty("XDG_SESSION_TYPE"),
        desktop: non_empty("XDG_CURRENT_DESKTOP"),
        session_desktop: non_empty("XDG_SESSION_DESKTOP"),
        wayland_display: non_empty("WAYLAND_DISPLAY"),
        x11_display: non_empty("DISPLAY"),
        compositors,
    }
}

fn read_log_tail(path: &Path, max_lines: usize, max_bytes: usize) -> LogTail {
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return LogTail::Missing,
        Err(err) => return LogTail::Unreadable(err.to_string()),
    };
    if !meta.is_file() {
        return LogTail::Unreadable("not a regular file".to_owned());
    }

    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return LogTail::Missing,
        Err(err) => return LogTail::Unreadable(err.to_string()),
    };
    let meta = match file.metadata() {
        Ok(meta) => meta,
        Err(err) => return LogTail::Unreadable(err.to_string()),
    };
    if !meta.is_file() {
        return LogTail::Unreadable("not a regular file".to_owned());
    }

    let len = meta.len();
    let mut truncated = false;
    if len > MAX_TAIL_READ_BYTES {
        if let Err(err) = file.seek(SeekFrom::Start(len - MAX_TAIL_READ_BYTES)) {
            return LogTail::Unreadable(err.to_string());
        }
        truncated = true;
    }

    let mut raw = Vec::new();
    if let Err(err) = file.take(MAX_TAIL_READ_BYTES).read_to_end(&mut raw) {
        return LogTail::Unreadable(err.to_string());
    }
    if truncated
        && let Some(pos) = raw.iter().position(|&b| b == b'\n')
        && raw[pos + 1..].iter().any(|b| !b.is_ascii_whitespace())
    {
        raw.drain(..=pos);
    }

    let decoded = String::from_utf8_lossy(&raw);
    if decoded.trim().is_empty() {
        return LogTail::Empty;
    }

    let trimmed = decoded.trim_end_matches(['\r', '\n']);
    let all_lines: Vec<&str> = trimmed.lines().collect();
    let line_slice = if all_lines.len() > max_lines {
        truncated = true;
        &all_lines[all_lines.len() - max_lines..]
    } else {
        &all_lines[..]
    };

    if line_slice.is_empty() || max_bytes == 0 {
        return LogTail::Lines {
            text: String::new(),
            shown_lines: 0,
            truncated: true,
        };
    }

    let last = line_slice[line_slice.len() - 1];
    if last.len() > max_bytes {
        let mut start = last.len() - max_bytes;
        while start < last.len() && !last.is_char_boundary(start) {
            start += 1;
        }
        return LogTail::Lines {
            text: last[start..].to_owned(),
            shown_lines: 1,
            truncated: true,
        };
    }

    let mut kept_start = line_slice.len();
    let mut total_bytes = 0usize;
    for (idx, line) in line_slice.iter().enumerate().rev() {
        let needed = line.len() + usize::from(kept_start < line_slice.len());
        if total_bytes + needed > max_bytes {
            truncated = true;
            break;
        }
        total_bytes += needed;
        kept_start = idx;
    }

    let kept = &line_slice[kept_start..];
    LogTail::Lines {
        text: kept.join("\n"),
        shown_lines: kept.len(),
        truncated,
    }
}

fn is_path_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')
}

fn sanitize_home(text: &str, home: Option<&Path>) -> String {
    let Some(home) = home.and_then(Path::to_str) else {
        return text.to_owned();
    };
    let home = home.trim_end_matches('/');
    if home.is_empty() {
        return text.to_owned();
    }

    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while let Some(rel) = text[cursor..].find(home) {
        let start = cursor + rel;
        let end = start + home.len();
        let before_ok =
            start == 0 || (!is_path_word_byte(bytes[start - 1]) && bytes[start - 1] != b'/');
        let after_ok = end == bytes.len() || !is_path_word_byte(bytes[end]);
        if before_ok && after_ok {
            out.push_str(&text[cursor..start]);
            out.push('~');
            cursor = end;
        } else {
            let step = text[start..].chars().next().map_or(1, char::len_utf8);
            out.push_str(&text[cursor..start + step]);
            cursor = start + step;
        }
    }
    out.push_str(&text[cursor..]);
    out
}

fn code_fence_for(text: &str) -> String {
    let mut max_run = 0usize;
    let mut run = 0usize;
    for byte in text.bytes() {
        if byte == b'`' {
            run += 1;
            max_run = max_run.max(run);
        } else {
            run = 0;
        }
    }
    "`".repeat(max_run.max(2) + 1)
}

fn format_report(data: &BugReportData) -> String {
    let home = data.home_dir.as_deref();
    let mut out = String::new();

    let _ = writeln!(out, "### Environment");
    let _ = writeln!(
        out,
        "- **Inkmark**: {} ({}/{})",
        data.version, data.target_os, data.target_arch
    );

    let distro = data.distro.as_deref().unwrap_or("unknown");
    let kernel = data.kernel.as_deref().unwrap_or("unknown");
    let _ = writeln!(out, "- **OS**: {distro} (kernel {kernel})");

    let mut renderer_details = vec![format!(
        "glow feature: {}",
        if data.renderer.glow_compiled {
            "enabled"
        } else {
            "disabled"
        }
    )];
    if data.renderer.ignored_glow_request {
        renderer_details
            .push("INKMARK_RENDERER=glow ignored because glow feature is disabled".to_owned());
    }
    if !data.renderer.env_overrides.is_empty() {
        let pairs: Vec<String> = data
            .renderer
            .env_overrides
            .iter()
            .map(|(k, v)| format!("{k}={}", sanitize_home(v, home)))
            .collect();
        renderer_details.push(format!("env: {}", pairs.join(", ")));
    }
    let _ = writeln!(
        out,
        "- **Renderer**: {} ({})",
        data.renderer.active,
        renderer_details.join("; ")
    );

    let mut session_parts = Vec::new();
    if let Some(session_type) = &data.session.session_type {
        session_parts.push(sanitize_home(session_type, home));
    }
    if let Some(desktop) = &data.session.desktop {
        session_parts.push(format!("desktop={}", sanitize_home(desktop, home)));
    }
    if let Some(session_desktop) = &data.session.session_desktop
        && data.session.desktop.as_deref() != Some(session_desktop.as_str())
    {
        session_parts.push(format!(
            "session_desktop={}",
            sanitize_home(session_desktop, home)
        ));
    }
    if let Some(wayland) = &data.session.wayland_display {
        session_parts.push(format!("WAYLAND_DISPLAY={}", sanitize_home(wayland, home)));
    }
    if let Some(x11) = &data.session.x11_display {
        session_parts.push(format!("DISPLAY={}", sanitize_home(x11, home)));
    }
    if !data.session.compositors.is_empty() {
        session_parts.push(format!(
            "compositor={}",
            data.session.compositors.join(", ")
        ));
    }
    let session_summary = if session_parts.is_empty() {
        "unknown".to_owned()
    } else {
        session_parts.join(" | ")
    };
    let _ = writeln!(out, "- **Session**: {session_summary}");

    let Some(log_path) = &data.log_path else {
        let _ = writeln!(
            out,
            "- **Session log**: unavailable (no state directory configured)"
        );
        return out;
    };
    let display_path = sanitize_home(&log_path.to_string_lossy(), home);

    match &data.log_tail {
        LogTail::Missing => {
            let _ = writeln!(out, "- **Session log**: `{display_path}` (not found)");
        }
        LogTail::Empty => {
            let _ = writeln!(out, "- **Session log**: `{display_path}` (empty)");
        }
        LogTail::Unreadable(err) => {
            let sanitized_err = sanitize_home(err, home);
            let _ = writeln!(
                out,
                "- **Session log**: `{display_path}` (unreadable: {sanitized_err})"
            );
        }
        LogTail::Lines {
            text,
            shown_lines,
            truncated,
        } => {
            let sanitized_text = sanitize_home(text, home);
            let fence = code_fence_for(&sanitized_text);
            let unit = if *shown_lines == 1 { "line" } else { "lines" };
            let suffix = if *truncated { ", truncated" } else { "" };

            let _ = writeln!(out);
            let _ = writeln!(out, "<details>");
            let _ = writeln!(
                out,
                "<summary>session.log ({display_path}, last {shown_lines} {unit}{suffix})</summary>"
            );
            let _ = writeln!(out);
            let _ = writeln!(out, "{fence}text");
            if *truncated {
                let _ = writeln!(out, "... (earlier lines omitted)");
            }
            let _ = writeln!(out, "{sanitized_text}");
            let _ = writeln!(out, "{fence}");
            let _ = writeln!(out);
            let _ = writeln!(out, "</details>");
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::io::Write;

    use super::*;

    fn env_from<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        let map: HashMap<&str, &str> = pairs.iter().copied().collect();
        move |key| map.get(key).map(|v| (*v).to_owned())
    }

    #[test]
    fn parse_os_release_prefers_pretty_name_and_appends_missing_version_id() {
        let arch = r#"
# Arch Linux release file
NAME="Arch Linux"
PRETTY_NAME="Arch Linux"
ID=arch
"#;
        assert_eq!(parse_os_release(arch).as_deref(), Some("Arch Linux"));

        let ubuntu = r#"
NAME="Ubuntu"
VERSION_ID="24.04"
PRETTY_NAME="Ubuntu 24.04.1 LTS"
"#;
        assert_eq!(
            parse_os_release(ubuntu).as_deref(),
            Some("Ubuntu 24.04.1 LTS")
        );

        let debian = r#"
NAME="Debian GNU/Linux"
PRETTY_NAME="Debian GNU/Linux"
VERSION_ID="12"
"#;
        assert_eq!(
            parse_os_release(debian).as_deref(),
            Some("Debian GNU/Linux 12")
        );
    }

    #[test]
    fn parse_os_release_falls_back_to_name_and_unescapes_quotes() {
        let single_quoted = "NAME='Alpine Linux'\nVERSION_ID=3.20\n";
        assert_eq!(
            parse_os_release(single_quoted).as_deref(),
            Some("Alpine Linux 3.20")
        );

        let escaped = r#"PRETTY_NAME="Custom \"OS\" \\ \$1 \`test\`""#;
        assert_eq!(
            parse_os_release(escaped).as_deref(),
            Some(r#"Custom "OS" \ $1 `test`"#)
        );

        assert_eq!(parse_os_release("# empty\nVERSION_ID=1\n"), None);
    }

    #[test]
    fn resolve_renderer_covers_defaults_glow_and_overrides() {
        let default_info = resolve_renderer(false, env_from(&[]));
        assert_eq!(default_info.active, "wgpu");
        assert!(!default_info.glow_compiled);
        assert!(!default_info.ignored_glow_request);
        assert!(default_info.env_overrides.is_empty());

        let glow_active = resolve_renderer(true, env_from(&[("INKMARK_RENDERER", "glow")]));
        assert_eq!(glow_active.active, "glow");
        assert!(glow_active.glow_compiled);
        assert!(!glow_active.ignored_glow_request);
        assert_eq!(
            glow_active.env_overrides,
            vec![("INKMARK_RENDERER".to_owned(), "glow".to_owned())]
        );

        let glow_ignored = resolve_renderer(
            false,
            env_from(&[
                ("INKMARK_RENDERER", "glow"),
                ("WGPU_BACKEND", "vulkan"),
                ("WGPU_POWER_PREF", ""),
            ]),
        );
        assert_eq!(glow_ignored.active, "wgpu");
        assert!(!glow_ignored.glow_compiled);
        assert!(glow_ignored.ignored_glow_request);
        assert_eq!(
            glow_ignored.env_overrides,
            vec![
                ("INKMARK_RENDERER".to_owned(), "glow".to_owned()),
                ("WGPU_BACKEND".to_owned(), "vulkan".to_owned()),
            ]
        );
    }

    #[test]
    fn collect_display_session_handles_wayland_x11_empty_and_redacts_compositor_values() {
        let wayland = collect_display_session(env_from(&[
            ("XDG_SESSION_TYPE", "wayland"),
            ("XDG_CURRENT_DESKTOP", "Hyprland"),
            ("XDG_SESSION_DESKTOP", "Hyprland"),
            ("WAYLAND_DISPLAY", "wayland-1"),
            ("HYPRLAND_INSTANCE_SIGNATURE", "secret-token-9999"),
            ("NIRI_SOCKET", "/run/user/1000/niri-secret.sock"),
        ]));
        assert_eq!(wayland.session_type.as_deref(), Some("wayland"));
        assert_eq!(wayland.desktop.as_deref(), Some("Hyprland"));
        assert_eq!(wayland.session_desktop.as_deref(), Some("Hyprland"));
        assert_eq!(wayland.wayland_display.as_deref(), Some("wayland-1"));
        assert_eq!(wayland.x11_display, None);
        assert_eq!(wayland.compositors, vec!["Hyprland", "niri"]);

        let x11 = collect_display_session(env_from(&[
            ("XDG_SESSION_TYPE", "x11"),
            ("XDG_CURRENT_DESKTOP", "i3"),
            ("DISPLAY", ":0"),
            ("I3SOCK", "/run/user/1000/i3/ipc-socket.1234"),
        ]));
        assert_eq!(x11.session_type.as_deref(), Some("x11"));
        assert_eq!(x11.x11_display.as_deref(), Some(":0"));
        assert_eq!(x11.compositors, vec!["i3"]);

        let empty =
            collect_display_session(env_from(&[("XDG_SESSION_TYPE", ""), ("SWAYSOCK", "")]));
        assert_eq!(empty.session_type, None);
        assert_eq!(empty.desktop, None);
        assert_eq!(empty.session_desktop, None);
        assert_eq!(empty.wayland_display, None);
        assert_eq!(empty.x11_display, None);
        assert!(empty.compositors.is_empty());
    }

    #[test]
    fn sanitize_home_respects_path_boundaries() {
        let home = Some(Path::new("/home/alice/"));
        assert_eq!(sanitize_home("/home/alice", home), "~");
        assert_eq!(
            sanitize_home("/home/alice/.local/state/inkmark/session.log", home),
            "~/.local/state/inkmark/session.log"
        );
        assert_eq!(
            sanitize_home("log=/home/alice/session.log", home),
            "log=~/session.log"
        );
        assert_eq!(
            sanitize_home(r#"args=["/home/alice/notes.md"]"#, home),
            r#"args=["~/notes.md"]"#
        );
        assert_eq!(
            sanitize_home("/home/alice2/notes.md", home),
            "/home/alice2/notes.md"
        );
        assert_eq!(
            sanitize_home("/mnt/home/alice/notes.md", home),
            "/mnt/home/alice/notes.md"
        );
        assert_eq!(
            sanitize_home("/mnt/home/alice /home/alice/ok", home),
            "/mnt/home/alice ~/ok"
        );
        assert_eq!(
            sanitize_home("/home/alice/file", Some(Path::new("/"))),
            "/home/alice/file"
        );
        assert_eq!(sanitize_home("/home/alice/file", None), "/home/alice/file");
    }

    #[test]
    fn read_log_tail_handles_missing_empty_whitespace_and_directory() {
        let dir = tempfile::tempdir().unwrap();

        let missing = dir.path().join("nope.log");
        assert_eq!(read_log_tail(&missing, 80, 8192), LogTail::Missing);

        let empty = dir.path().join("empty.log");
        File::create(&empty).unwrap();
        assert_eq!(read_log_tail(&empty, 80, 8192), LogTail::Empty);

        let ws = dir.path().join("ws.log");
        fs::write(&ws, "   \n\t\n").unwrap();
        assert_eq!(read_log_tail(&ws, 80, 8192), LogTail::Empty);

        assert!(matches!(
            read_log_tail(dir.path(), 80, 8192),
            LogTail::Unreadable(_)
        ));
    }

    #[test]
    fn read_log_tail_handles_short_line_cap_and_byte_cap() {
        let dir = tempfile::tempdir().unwrap();

        let short = dir.path().join("short.log");
        fs::write(&short, "one\ntwo\nthree\n").unwrap();
        assert_eq!(
            read_log_tail(&short, 80, 8192),
            LogTail::Lines {
                text: "one\ntwo\nthree".to_owned(),
                shown_lines: 3,
                truncated: false,
            }
        );

        assert_eq!(
            read_log_tail(&short, 2, 8192),
            LogTail::Lines {
                text: "two\nthree".to_owned(),
                shown_lines: 2,
                truncated: true,
            }
        );

        assert_eq!(
            read_log_tail(&short, 80, 8),
            LogTail::Lines {
                text: "three".to_owned(),
                shown_lines: 1,
                truncated: true,
            }
        );

        let long_line = dir.path().join("long_line.log");
        fs::write(&long_line, "prefix\nαβγδε\n").unwrap();
        assert_eq!(
            read_log_tail(&long_line, 80, 5),
            LogTail::Lines {
                text: "δε".to_owned(),
                shown_lines: 1,
                truncated: true,
            }
        );
    }

    #[test]
    fn read_log_tail_seeks_large_files_and_handles_invalid_utf8() {
        let dir = tempfile::tempdir().unwrap();

        let huge = dir.path().join("huge.log");
        {
            let mut f = File::create(&huge).unwrap();
            for i in 0..4000 {
                writeln!(f, "line-{i:04} padding-padding-padding-padding").unwrap();
            }
        }
        assert!(fs::metadata(&huge).unwrap().len() > MAX_TAIL_READ_BYTES);
        match read_log_tail(&huge, 3, 8192) {
            LogTail::Lines {
                text,
                shown_lines,
                truncated,
            } => {
                assert!(truncated);
                assert_eq!(shown_lines, 3);
                let lines: Vec<&str> = text.lines().collect();
                assert_eq!(lines.len(), 3);
                assert!(lines[0].starts_with("line-3997 "));
                assert!(lines[2].starts_with("line-3999 "));
            }
            other => panic!("expected Lines, got {other:?}"),
        }

        let huge_single_line = dir.path().join("huge_single_line.log");
        let mut single = "x".repeat(MAX_TAIL_READ_BYTES as usize + 1024);
        single.push_str("TAIL_END\n");
        fs::write(&huge_single_line, single).unwrap();
        match read_log_tail(&huge_single_line, 80, 32) {
            LogTail::Lines {
                text,
                shown_lines,
                truncated,
            } => {
                assert!(truncated);
                assert_eq!(shown_lines, 1);
                assert_eq!(text.len(), 32);
                assert!(text.ends_with("TAIL_END"));
            }
            other => panic!("expected Lines, got {other:?}"),
        }

        let invalid = dir.path().join("invalid.log");
        fs::write(&invalid, b"ok\nbad-\xff-\xfe-end\n").unwrap();
        match read_log_tail(&invalid, 80, 8192) {
            LogTail::Lines {
                text,
                shown_lines,
                truncated,
            } => {
                assert!(!truncated);
                assert_eq!(shown_lines, 2);
                assert!(text.contains("ok\nbad-"));
                assert!(text.contains('\u{FFFD}'));
                assert!(text.ends_with("-end"));
            }
            other => panic!("expected Lines, got {other:?}"),
        }
    }

    #[test]
    fn format_report_renders_full_report_with_sanitization_and_fence_escaping() {
        let data = BugReportData {
            version: "0.6.0",
            target_os: "linux",
            target_arch: "x86_64",
            distro: Some("Arch Linux".to_owned()),
            kernel: Some("6.12.0".to_owned()),
            renderer: RendererInfo {
                active: "wgpu",
                glow_compiled: false,
                ignored_glow_request: true,
                env_overrides: vec![
                    ("INKMARK_RENDERER".to_owned(), "glow".to_owned()),
                    (
                        "MESA_LOADER_DRIVER_OVERRIDE".to_owned(),
                        "/home/alice/mesa".to_owned(),
                    ),
                ],
            },
            session: DisplaySession {
                session_type: Some("wayland".to_owned()),
                desktop: Some("Hyprland".to_owned()),
                session_desktop: Some("Hyprland".to_owned()),
                wayland_display: Some("wayland-1".to_owned()),
                x11_display: None,
                compositors: vec!["Hyprland"],
            },
            log_path: Some(PathBuf::from("/home/alice/.local/state/inkmark/session.log")),
            log_tail: LogTail::Lines {
                text: "2026-01-01T00:00:00Z start log=/home/alice/.local/state/inkmark/session.log\n```panic```".to_owned(),
                shown_lines: 2,
                truncated: true,
            },
            home_dir: Some(PathBuf::from("/home/alice")),
        };

        let rendered = format_report(&data);
        assert!(rendered.contains("### Environment\n"));
        assert!(rendered.contains("- **Inkmark**: 0.6.0 (linux/x86_64)\n"));
        assert!(rendered.contains("- **OS**: Arch Linux (kernel 6.12.0)\n"));
        assert!(rendered.contains(
            "- **Renderer**: wgpu (glow feature: disabled; INKMARK_RENDERER=glow ignored because glow feature is disabled; env: INKMARK_RENDERER=glow, MESA_LOADER_DRIVER_OVERRIDE=~/mesa)\n"
        ));
        assert!(rendered.contains(
            "- **Session**: wayland | desktop=Hyprland | WAYLAND_DISPLAY=wayland-1 | compositor=Hyprland\n"
        ));
        assert!(!rendered.contains("session_desktop="));
        assert!(rendered.contains(
            "<summary>session.log (~/.local/state/inkmark/session.log, last 2 lines, truncated)</summary>\n"
        ));
        assert!(rendered.contains("````text\n... (earlier lines omitted)\n"));
        assert!(rendered.contains("log=~/.local/state/inkmark/session.log\n```panic```\n````\n"));
        assert!(!rendered.contains("/home/alice"));
        assert!(rendered.ends_with("</details>\n"));
    }

    #[test]
    fn format_report_handles_missing_log_and_unknown_environment() {
        let data = BugReportData {
            version: "0.6.0",
            target_os: "linux",
            target_arch: "aarch64",
            distro: None,
            kernel: None,
            renderer: RendererInfo {
                active: "wgpu",
                glow_compiled: true,
                ignored_glow_request: false,
                env_overrides: Vec::new(),
            },
            session: DisplaySession {
                session_type: None,
                desktop: None,
                session_desktop: None,
                wayland_display: None,
                x11_display: None,
                compositors: Vec::new(),
            },
            log_path: Some(PathBuf::from(
                "/home/alice/.local/state/inkmark/session.log",
            )),
            log_tail: LogTail::Missing,
            home_dir: Some(PathBuf::from("/home/alice")),
        };

        let rendered = format_report(&data);
        assert!(rendered.contains("- **OS**: unknown (kernel unknown)\n"));
        assert!(rendered.contains("- **Renderer**: wgpu (glow feature: enabled)\n"));
        assert!(rendered.contains("- **Session**: unknown\n"));
        assert!(
            rendered
                .contains("- **Session log**: `~/.local/state/inkmark/session.log` (not found)\n")
        );
        assert!(!rendered.contains("<details>"));
    }

    #[test]
    fn format_report_handles_empty_unreadable_missing_path_and_distinct_session_desktop() {
        let base = BugReportData {
            version: "0.6.0",
            target_os: "linux",
            target_arch: "x86_64",
            distro: Some("Ubuntu 24.04 LTS".to_owned()),
            kernel: Some("6.8.0".to_owned()),
            renderer: RendererInfo {
                active: "glow",
                glow_compiled: true,
                ignored_glow_request: false,
                env_overrides: vec![("INKMARK_RENDERER".to_owned(), "glow".to_owned())],
            },
            session: DisplaySession {
                session_type: Some("wayland".to_owned()),
                desktop: Some("ubuntu:GNOME".to_owned()),
                session_desktop: Some("ubuntu".to_owned()),
                wayland_display: Some("wayland-0".to_owned()),
                x11_display: Some(":0".to_owned()),
                compositors: Vec::new(),
            },
            log_path: None,
            log_tail: LogTail::Missing,
            home_dir: Some(PathBuf::from("/home/alice")),
        };

        let no_path = format_report(&base);
        assert!(no_path.contains(
            "- **Session**: wayland | desktop=ubuntu:GNOME | session_desktop=ubuntu | WAYLAND_DISPLAY=wayland-0 | DISPLAY=:0\n"
        ));
        assert!(
            no_path.contains("- **Session log**: unavailable (no state directory configured)\n")
        );

        let empty_log = format_report(&BugReportData {
            log_path: Some(PathBuf::from("/home/alice/session.log")),
            log_tail: LogTail::Empty,
            ..base
        });
        assert!(empty_log.contains("- **Session log**: `~/session.log` (empty)\n"));

        let unreadable = format_report(&BugReportData {
            version: "0.6.0",
            target_os: "linux",
            target_arch: "x86_64",
            distro: None,
            kernel: None,
            renderer: RendererInfo {
                active: "wgpu",
                glow_compiled: false,
                ignored_glow_request: false,
                env_overrides: Vec::new(),
            },
            session: DisplaySession {
                session_type: None,
                desktop: None,
                session_desktop: None,
                wayland_display: None,
                x11_display: None,
                compositors: Vec::new(),
            },
            log_path: Some(PathBuf::from("/home/alice/session.log")),
            log_tail: LogTail::Unreadable("permission denied: /home/alice/session.log".to_owned()),
            home_dir: Some(PathBuf::from("/home/alice")),
        });
        assert!(unreadable.contains(
            "- **Session log**: `~/session.log` (unreadable: permission denied: ~/session.log)\n"
        ));
        assert!(!unreadable.contains("/home/alice"));
    }
}
