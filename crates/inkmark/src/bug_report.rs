use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};

use crate::session;

const MAX_LOG_LINES: usize = 80;
const MAX_LOG_BYTES: usize = 8 * 1024;
const MAX_TAIL_READ_BYTES: u64 = 64 * 1024;
const ROTATION_MARKER: &str = "--- rotated to current session.log ---";

const USER_PATH_PREFIXES: &[&str] = &["/run/media/", "/media/", "/home/"];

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
enum SingleLogTail {
    Missing,
    Empty,
    Unreadable(String),
    Lines { lines: Vec<String>, truncated: bool },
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
        includes_backup: bool,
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
    inkmark_log_override: bool,
}

pub fn renderer_uses_glow(env_val: Option<&str>) -> bool {
    env_val == Some("glow")
}

pub fn write_to_stdout(report: &str) -> std::io::Result<()> {
    write_report(std::io::stdout().lock(), report)
}

fn write_report(mut writer: impl std::io::Write, report: &str) -> std::io::Result<()> {
    match writer
        .write_all(report.as_bytes())
        .and_then(|()| writer.flush())
    {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::BrokenPipe => Ok(()),
        Err(err) => Err(err),
    }
}

pub fn collect_and_format() -> String {
    let env = |key: &str| std::env::var(key).ok();
    let inkmark_log_override = std::env::var_os("INKMARK_LOG").is_some();
    let xdg_state_home = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute());
    let log_path = session::log_path();
    let log_tail = match log_path.as_deref() {
        Some(path) => read_log_tail(path, MAX_LOG_LINES, MAX_LOG_BYTES),
        None => LogTail::Missing,
    };
    let home_dir = resolve_home_dir(
        std::env::var_os("HOME").map(PathBuf::from),
        xdg_state_home.as_deref(),
        log_path.as_deref(),
        read_passwd_home(),
    );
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
        home_dir,
        inkmark_log_override,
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

fn is_utc_timestamp(token: &str) -> bool {
    let b = token.as_bytes();
    b.len() == 20
        && b.iter().enumerate().all(|(idx, &byte)| match idx {
            4 | 7 => byte == b'-',
            10 => byte == b'T',
            13 | 16 => byte == b':',
            19 => byte == b'Z',
            _ => byte.is_ascii_digit(),
        })
}

fn is_alive_line(line: &str) -> bool {
    let Some((ts, rest)) = line.split_once(' ') else {
        return false;
    };
    is_utc_timestamp(ts) && (rest == "alive" || rest.starts_with("alive "))
}

fn collapse_alive_lines(lines: &[&str]) -> Vec<String> {
    let mut out = Vec::with_capacity(lines.len());
    let mut i = 0;
    while i < lines.len() {
        if !is_alive_line(lines[i]) {
            out.push(lines[i].to_owned());
            i += 1;
            continue;
        }
        let run_start = i;
        while i < lines.len() && is_alive_line(lines[i]) {
            i += 1;
        }
        let run_len = i - run_start;
        if run_len <= 3 {
            for line in &lines[run_start..i] {
                out.push((*line).to_owned());
            }
        } else {
            out.push(lines[run_start].to_owned());
            out.push(format!("... ({} alive heartbeats omitted)", run_len - 2));
            out.push(lines[i - 1].to_owned());
        }
    }
    out
}

fn read_single_log_tail(path: &Path, max_lines: usize, max_bytes: usize) -> SingleLogTail {
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return SingleLogTail::Missing,
        Err(err) => return SingleLogTail::Unreadable(err.to_string()),
    };
    if !meta.is_file() {
        return SingleLogTail::Unreadable("not a regular file".to_owned());
    }

    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return SingleLogTail::Missing,
        Err(err) => return SingleLogTail::Unreadable(err.to_string()),
    };
    let meta = match file.metadata() {
        Ok(meta) => meta,
        Err(err) => return SingleLogTail::Unreadable(err.to_string()),
    };
    if !meta.is_file() {
        return SingleLogTail::Unreadable("not a regular file".to_owned());
    }

    let len = meta.len();
    let mut truncated = false;
    if len > MAX_TAIL_READ_BYTES {
        if let Err(err) = file.seek(SeekFrom::Start(len - MAX_TAIL_READ_BYTES)) {
            return SingleLogTail::Unreadable(err.to_string());
        }
        truncated = true;
    }

    let mut raw = Vec::new();
    if let Err(err) = file.take(MAX_TAIL_READ_BYTES).read_to_end(&mut raw) {
        return SingleLogTail::Unreadable(err.to_string());
    }
    if truncated
        && let Some(pos) = raw.iter().position(|&b| b == b'\n')
        && raw[pos + 1..].iter().any(|b| !b.is_ascii_whitespace())
    {
        raw.drain(..=pos);
    }

    let decoded = String::from_utf8_lossy(&raw);
    if decoded.trim().is_empty() {
        return SingleLogTail::Empty;
    }

    let trimmed = decoded.trim_end_matches(['\r', '\n']);
    let raw_lines: Vec<&str> = trimmed.lines().collect();
    let collapsed = collapse_alive_lines(&raw_lines);
    let line_slice = if collapsed.len() > max_lines {
        truncated = true;
        &collapsed[collapsed.len() - max_lines..]
    } else {
        &collapsed[..]
    };

    if line_slice.is_empty() || max_bytes == 0 {
        return SingleLogTail::Lines {
            lines: Vec::new(),
            truncated: true,
        };
    }

    let last = &line_slice[line_slice.len() - 1];
    if last.len() > max_bytes {
        let mut start = last.len() - max_bytes;
        while start < last.len() && !last.is_char_boundary(start) {
            start += 1;
        }
        return SingleLogTail::Lines {
            lines: vec![last[start..].to_owned()],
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

    SingleLogTail::Lines {
        lines: line_slice[kept_start..].to_vec(),
        truncated,
    }
}

fn read_log_tail(path: &Path, max_lines: usize, max_bytes: usize) -> LogTail {
    let current = read_single_log_tail(path, max_lines, max_bytes);
    let backup_path = session::backup_path(path);

    match current {
        SingleLogTail::Unreadable(err) => LogTail::Unreadable(err),
        SingleLogTail::Missing | SingleLogTail::Empty => {
            if let SingleLogTail::Lines { lines, truncated } =
                read_single_log_tail(&backup_path, max_lines, max_bytes)
                && !lines.is_empty()
            {
                return LogTail::Lines {
                    shown_lines: lines.len(),
                    text: lines.join("\n"),
                    truncated,
                    includes_backup: true,
                };
            }
            if matches!(current, SingleLogTail::Missing) {
                LogTail::Missing
            } else {
                LogTail::Empty
            }
        }
        SingleLogTail::Lines { lines, truncated } => {
            let current_text = lines.join("\n");
            let current_len = lines.len();
            if !truncated && current_len <= max_lines / 2 {
                let rem_lines = max_lines.saturating_sub(current_len + 1);
                let marker_overhead = ROTATION_MARKER.len() + 2;
                let rem_bytes = max_bytes.saturating_sub(current_text.len() + marker_overhead);
                if rem_lines > 0
                    && rem_bytes > 0
                    && let SingleLogTail::Lines {
                        lines: backup_lines,
                        truncated: backup_truncated,
                    } = read_single_log_tail(&backup_path, rem_lines, rem_bytes)
                    && !backup_lines.is_empty()
                {
                    let shown_lines = backup_lines.len() + 1 + current_len;
                    let mut combined = backup_lines.join("\n");
                    combined.push('\n');
                    combined.push_str(ROTATION_MARKER);
                    combined.push('\n');
                    combined.push_str(&current_text);
                    return LogTail::Lines {
                        text: combined,
                        shown_lines,
                        truncated: backup_truncated,
                        includes_backup: true,
                    };
                }
            }
            LogTail::Lines {
                text: current_text,
                shown_lines: current_len,
                truncated,
                includes_backup: false,
            }
        }
    }
}

fn is_usable_home(path: &Path) -> bool {
    let Some(s) = path.to_str() else {
        return false;
    };
    !s.trim_end_matches('/').is_empty() && path.is_absolute()
}

fn strip_suffix_components(path: &Path, suffix: &[&str]) -> Option<PathBuf> {
    let mut cur = path;
    for &expected in suffix.iter().rev() {
        let name = cur.file_name()?.to_str()?;
        if name != expected {
            return None;
        }
        cur = cur.parent()?;
    }
    is_usable_home(cur).then(|| cur.to_path_buf())
}

fn home_prefix_of(path: &Path) -> Option<PathBuf> {
    let mut components = path.components();
    if components.next()? != Component::RootDir {
        return None;
    }
    let first = components.next()?;
    let second = components.next()?;
    if first.as_os_str() != "home" {
        return None;
    }
    let user = second.as_os_str().to_str()?;
    if user.is_empty() || user == "." || user == ".." {
        return None;
    }
    Some(PathBuf::from("/home").join(user))
}

fn infer_home_from_paths(
    xdg_state_home: Option<&Path>,
    log_path: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(state) = xdg_state_home
        && let Some(root) = strip_suffix_components(state, &[".local", "state"])
    {
        return Some(root);
    }
    if let Some(log) = log_path {
        if let Some(parent) = log.parent()
            && let Some(root) = strip_suffix_components(parent, &[".local", "state", "inkmark"])
        {
            return Some(root);
        }
        if let Some(root) = home_prefix_of(log) {
            return Some(root);
        }
    }
    if let Some(state) = xdg_state_home
        && let Some(root) = home_prefix_of(state)
    {
        return Some(root);
    }
    None
}

fn resolve_home_dir(
    env_home: Option<PathBuf>,
    xdg_state_home: Option<&Path>,
    log_path: Option<&Path>,
    passwd_home: Option<PathBuf>,
) -> Option<PathBuf> {
    if let Some(home) = env_home.filter(|p| is_usable_home(p)) {
        return Some(home);
    }
    let passwd_home = passwd_home.filter(|p| is_usable_home(p));
    if let Some(ref home) = passwd_home
        && log_path.is_none_or(|log| log.starts_with(home))
    {
        return Some(home.clone());
    }
    if let Some(inferred) = infer_home_from_paths(xdg_state_home, log_path) {
        return Some(inferred);
    }
    passwd_home
}

#[cfg(unix)]
fn read_passwd_home() -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let uid = fs::metadata("/proc/self").ok()?.uid();
    let content = fs::read_to_string("/etc/passwd").ok()?;
    parse_passwd_home(&content, uid)
}

#[cfg(not(unix))]
fn read_passwd_home() -> Option<PathBuf> {
    None
}

fn parse_passwd_home(content: &str, uid: u32) -> Option<PathBuf> {
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split(':');
        let (Some(_), Some(_), Some(uid_str), Some(_), Some(_), Some(home)) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) else {
            continue;
        };
        if uid_str.parse::<u32>().ok() == Some(uid) {
            let path = PathBuf::from(home);
            if is_usable_home(&path) {
                return Some(path);
            }
        }
    }
    None
}

fn is_path_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')
}

fn is_path_prefix_boundary(bytes: &[u8], start: usize) -> bool {
    if start == 0 {
        return true;
    }
    let prev = bytes[start - 1];
    if prev == b'/' {
        start >= 3 && &bytes[start - 3..start] == b"://"
    } else {
        !is_path_word_byte(prev)
    }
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
        let before_ok = is_path_prefix_boundary(bytes, start);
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

fn redact_user_prefix(text: &str, prefix: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while let Some(rel) = text[cursor..].find(prefix) {
        let start = cursor + rel;
        let user_start = start + prefix.len();
        if !is_path_prefix_boundary(bytes, start) {
            let step = text[start..].chars().next().map_or(1, char::len_utf8);
            out.push_str(&text[cursor..start + step]);
            cursor = start + step;
            continue;
        }
        let mut user_end = user_start;
        while user_end < bytes.len() && is_path_word_byte(bytes[user_end]) {
            user_end += 1;
        }
        let segment = &text[user_start..user_end];
        if !segment.is_empty() && segment != "." && segment != ".." {
            out.push_str(&text[cursor..user_start]);
            out.push_str("<user>");
            cursor = user_end;
        } else {
            out.push_str(&text[cursor..user_start]);
            cursor = user_start;
        }
    }
    out.push_str(&text[cursor..]);
    out
}

fn sanitize_text(text: &str, home: Option<&Path>) -> String {
    let mut current = sanitize_home(text, home);
    for &prefix in USER_PATH_PREFIXES {
        current = redact_user_prefix(&current, prefix);
    }
    current
}

fn flatten_single_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last_was_space = false;
    for ch in text.chars() {
        if ch.is_control() {
            if !last_was_space {
                out.push(' ');
                last_was_space = true;
            }
        } else {
            out.push(ch);
            last_was_space = false;
        }
    }
    out.trim().to_owned()
}

fn max_backtick_run(text: &str) -> usize {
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
    max_run
}

fn format_inline_code(text: &str) -> String {
    let single = flatten_single_line(text);
    let delim = "`".repeat(max_backtick_run(&single) + 1);
    let needs_pad = single.starts_with('`')
        || single.ends_with('`')
        || (single.starts_with(' ') && single.ends_with(' ') && single.bytes().any(|b| b != b' '));
    if needs_pad {
        format!("{delim} {single} {delim}")
    } else {
        format!("{delim}{single}{delim}")
    }
}

fn escape_html_inline(text: &str) -> String {
    let single = flatten_single_line(text);
    let mut out = String::with_capacity(single.len());
    for ch in single.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '`' => out.push_str("&#96;"),
            _ => out.push(ch),
        }
    }
    out
}

fn code_fence_for(text: &str) -> String {
    "`".repeat(max_backtick_run(text).max(2) + 1)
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

    let distro = escape_html_inline(data.distro.as_deref().unwrap_or("unknown"));
    let kernel = escape_html_inline(data.kernel.as_deref().unwrap_or("unknown"));
    let _ = writeln!(out, "- **OS**: {distro} (kernel {kernel})");

    let mut renderer_details = vec![
        "eframe backend selection; GPU adapter not queried".to_owned(),
        format!(
            "glow feature: {}",
            if data.renderer.glow_compiled {
                "enabled"
            } else {
                "disabled"
            }
        ),
    ];
    if data.renderer.ignored_glow_request {
        renderer_details
            .push("INKMARK_RENDERER=glow ignored because glow feature is disabled".to_owned());
    }
    if !data.renderer.env_overrides.is_empty() {
        let pairs: Vec<String> = data
            .renderer
            .env_overrides
            .iter()
            .map(|(k, v)| format_inline_code(&format!("{k}={}", sanitize_text(v, home))))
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
        session_parts.push(format_inline_code(&sanitize_text(session_type, home)));
    }
    if let Some(desktop) = &data.session.desktop {
        session_parts.push(format_inline_code(&format!(
            "desktop={}",
            sanitize_text(desktop, home)
        )));
    }
    if let Some(session_desktop) = &data.session.session_desktop
        && data.session.desktop.as_deref() != Some(session_desktop.as_str())
    {
        session_parts.push(format_inline_code(&format!(
            "session_desktop={}",
            sanitize_text(session_desktop, home)
        )));
    }
    if let Some(wayland) = &data.session.wayland_display {
        session_parts.push(format_inline_code(&format!(
            "WAYLAND_DISPLAY={}",
            sanitize_text(wayland, home)
        )));
    }
    if let Some(x11) = &data.session.x11_display {
        session_parts.push(format_inline_code(&format!(
            "DISPLAY={}",
            sanitize_text(x11, home)
        )));
    }
    if !data.session.compositors.is_empty() {
        session_parts.push(format_inline_code(&format!(
            "compositor={}",
            data.session.compositors.join(", ")
        )));
    }
    let session_summary = if session_parts.is_empty() {
        "unknown".to_owned()
    } else {
        session_parts.join(" | ")
    };
    let _ = writeln!(out, "- **Session**: {session_summary}");

    if let Some(log_path) = &data.log_path {
        let display_path = sanitize_text(&log_path.to_string_lossy(), home);
        let code_path = format_inline_code(&display_path);

        match &data.log_tail {
            LogTail::Missing => {
                let _ = writeln!(out, "- **Session log**: {code_path} (not found)");
            }
            LogTail::Empty => {
                let _ = writeln!(out, "- **Session log**: {code_path} (empty)");
            }
            LogTail::Unreadable(err) => {
                let sanitized_err = format_inline_code(&sanitize_text(err, home));
                let _ = writeln!(
                    out,
                    "- **Session log**: {code_path} (unreadable: {sanitized_err})"
                );
            }
            LogTail::Lines {
                text,
                shown_lines,
                truncated,
                includes_backup,
            } => {
                let sanitized_text = sanitize_text(text, home);
                let fence = code_fence_for(&sanitized_text);
                let unit = if *shown_lines == 1 { "line" } else { "lines" };
                let suffix = if *truncated { ", truncated" } else { "" };
                let label = if *includes_backup {
                    "session.log + session.log.1"
                } else {
                    "session.log"
                };
                let summary_path = escape_html_inline(&display_path);

                let _ = writeln!(out);
                let _ = writeln!(out, "<details>");
                let _ = writeln!(
                    out,
                    "<summary>{label} ({summary_path}, last {shown_lines} {unit}{suffix})</summary>"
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
    } else {
        let _ = writeln!(
            out,
            "- **Session log**: unavailable (no state directory configured)"
        );
    }

    let _ = writeln!(out);
    if data.inkmark_log_override {
        let _ = writeln!(
            out,
            "> Review this report and redact any private file names or paths before posting it in a public issue. `INKMARK_LOG` is set, so this report includes that file."
        );
    } else {
        let _ = writeln!(
            out,
            "> Review this report and redact any private file names or paths before posting it in a public issue."
        );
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
    fn sanitize_home_respects_path_boundaries_and_uri_schemes() {
        let home = Some(Path::new("/home/alice/"));
        assert_eq!(sanitize_home("/home/alice", home), "~");
        assert_eq!(
            sanitize_home("/home/alice/.local/state/inkmark/session.log", home),
            "~/.local/state/inkmark/session.log"
        );
        assert_eq!(
            sanitize_home("file:///home/alice/Secret/notes.md", home),
            "file://~/Secret/notes.md"
        );
        assert_eq!(sanitize_home("file:///home/alice", home), "file://~");
        assert_eq!(
            sanitize_home("log=/home/alice/session.log", home),
            "log=~/session.log"
        );
        assert_eq!(
            sanitize_home(r#"args=["/home/alice/notes.md"]"#, home),
            r#"args=["~/notes.md"]"#
        );
        assert_eq!(
            sanitize_home("'/home/alice/notes.md'", home),
            "'~/notes.md'"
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
            sanitize_home("/mnt//home/alice/notes.md", home),
            "/mnt//home/alice/notes.md"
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
    fn sanitize_text_redacts_removable_media_and_other_home_users() {
        let home = Some(Path::new("/home/alice"));
        assert_eq!(
            sanitize_text("/run/media/alice/USB/private.md", home),
            "/run/media/<user>/USB/private.md"
        );
        assert_eq!(
            sanitize_text("file:///run/media/alice/USB/private.md", home),
            "file:///run/media/<user>/USB/private.md"
        );
        assert_eq!(
            sanitize_text("/media/alice/Backup/notes.md", home),
            "/media/<user>/Backup/notes.md"
        );
        assert_eq!(
            sanitize_text("/home/bob/notes.md", home),
            "/home/<user>/notes.md"
        );
        assert_eq!(sanitize_text("/home/alice/notes.md", home), "~/notes.md");
        assert_eq!(
            sanitize_text("/mnt/home/alice/notes.md", home),
            "/mnt/home/alice/notes.md"
        );
        assert_eq!(
            sanitize_text("/mnt/media/alice/disk", home),
            "/mnt/media/alice/disk"
        );
        assert_eq!(
            sanitize_text("https://example.com/home/alice/doc", home),
            "https://example.com/home/alice/doc"
        );
        assert_eq!(
            sanitize_text("/run/media/ /home/. /home/../etc", home),
            "/run/media/ /home/. /home/../etc"
        );
        let once = sanitize_text("/run/media/alice/USB /home/bob/a.md", home);
        assert_eq!(sanitize_text(&once, home), once);
    }

    #[test]
    fn resolve_home_dir_falls_back_when_home_env_is_unset() {
        assert_eq!(
            resolve_home_dir(
                None,
                Some(Path::new("/srv/alice/.local/state")),
                Some(Path::new("/srv/alice/.local/state/inkmark/session.log")),
                None,
            ),
            Some(PathBuf::from("/srv/alice"))
        );

        assert_eq!(
            resolve_home_dir(
                None,
                None,
                Some(Path::new("/home/alice/custom/session.log")),
                None,
            ),
            Some(PathBuf::from("/home/alice"))
        );

        assert_eq!(
            resolve_home_dir(
                None,
                Some(Path::new("/home/yosh/custom-state")),
                Some(Path::new("/home/yosh/custom-state/inkmark/session.log")),
                Some(PathBuf::from("/home/yosh")),
            ),
            Some(PathBuf::from("/home/yosh"))
        );

        assert_eq!(
            resolve_home_dir(
                None,
                Some(Path::new("/tmp/fake/.local/state")),
                Some(Path::new("/tmp/fake/.local/state/inkmark/session.log")),
                Some(PathBuf::from("/home/yosh")),
            ),
            Some(PathBuf::from("/tmp/fake"))
        );

        let passwd = "# comment\nmalformed\nroot:x:0:0:root:/root:/bin/bash\nalice:x:1000:1000::/home/alice:/bin/zsh\n";
        assert_eq!(
            parse_passwd_home(passwd, 1000),
            Some(PathBuf::from("/home/alice"))
        );
        assert_eq!(parse_passwd_home(passwd, 9999), None);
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
                includes_backup: false,
            }
        );

        assert_eq!(
            read_log_tail(&short, 2, 8192),
            LogTail::Lines {
                text: "two\nthree".to_owned(),
                shown_lines: 2,
                truncated: true,
                includes_backup: false,
            }
        );

        assert_eq!(
            read_log_tail(&short, 80, 8),
            LogTail::Lines {
                text: "three".to_owned(),
                shown_lines: 1,
                truncated: true,
                includes_backup: false,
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
                includes_backup: false,
            }
        );
    }

    #[test]
    fn read_log_tail_collapses_alive_heartbeats_and_preserves_panic() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.log");
        {
            let mut f = File::create(&path).unwrap();
            writeln!(f, "2026-01-01T00:00:00Z start pid=1").unwrap();
            writeln!(f, "2026-01-01T00:00:01Z panic renderer failed").unwrap();
            for i in 0..100 {
                let mins = i / 6;
                let secs = (i % 6) * 10;
                writeln!(
                    f,
                    "2026-01-01T00:{mins:02}:{secs:02}Z alive focused=true dirty=false path=/home/alice/notes.md"
                )
                .unwrap();
            }
        }

        match read_log_tail(&path, 80, 8192) {
            LogTail::Lines {
                text,
                shown_lines,
                truncated,
                includes_backup,
            } => {
                assert!(!truncated);
                assert!(!includes_backup);
                assert_eq!(shown_lines, 5);
                assert!(text.contains("panic renderer failed"), "{text}");
                assert!(text.contains("... (98 alive heartbeats omitted)"), "{text}");
                assert!(text.contains("2026-01-01T00:00:00Z alive"), "{text}");
                assert!(text.contains("2026-01-01T00:16:30Z alive"), "{text}");
            }
            other => panic!("expected Lines, got {other:?}"),
        }
    }

    #[test]
    fn read_log_tail_includes_bounded_backup_after_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.log");
        let backup = session::backup_path(&path);

        fs::write(
            &backup,
            "2026-01-01T00:00:00Z old-1\n2026-01-01T00:00:01Z panic before rotation\n",
        )
        .unwrap();
        fs::write(&path, "2026-01-01T00:00:02Z start after rotation\n").unwrap();

        match read_log_tail(&path, 10, 8192) {
            LogTail::Lines {
                text,
                shown_lines,
                truncated,
                includes_backup,
            } => {
                assert!(!truncated);
                assert!(includes_backup);
                assert_eq!(shown_lines, 4);
                assert!(text.contains("panic before rotation"), "{text}");
                assert!(text.contains(ROTATION_MARKER), "{text}");
                assert!(text.contains("start after rotation"), "{text}");
            }
            other => panic!("expected Lines, got {other:?}"),
        }

        // Empty current log still surfaces backup tail.
        fs::write(&path, "").unwrap();
        match read_log_tail(&path, 10, 8192) {
            LogTail::Lines {
                text,
                shown_lines,
                includes_backup,
                ..
            } => {
                assert!(includes_backup);
                assert_eq!(shown_lines, 2);
                assert!(text.contains("panic before rotation"));
            }
            other => panic!("expected Lines, got {other:?}"),
        }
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
                includes_backup,
            } => {
                assert!(truncated);
                assert!(!includes_backup);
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
                includes_backup,
            } => {
                assert!(truncated);
                assert!(!includes_backup);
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
                includes_backup,
            } => {
                assert!(!truncated);
                assert!(!includes_backup);
                assert_eq!(shown_lines, 2);
                assert!(text.contains("ok\nbad-"));
                assert!(text.contains('\u{FFFD}'));
                assert!(text.ends_with("-end"));
            }
            other => panic!("expected Lines, got {other:?}"),
        }
    }

    #[test]
    fn write_report_ignores_broken_pipe_and_propagates_other_errors() {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        assert!(write_report(writer, "diagnostic report").is_ok());

        struct FailingWriter;
        impl std::io::Write for FailingWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(
                    ErrorKind::PermissionDenied,
                    "write denied",
                ))
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let err = write_report(FailingWriter, "diagnostic report").unwrap_err();
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);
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
                includes_backup: false,
            },
            home_dir: Some(PathBuf::from("/home/alice")),
            inkmark_log_override: false,
        };

        let rendered = format_report(&data);
        assert!(rendered.contains("### Environment\n"));
        assert!(rendered.contains("- **Inkmark**: 0.6.0 (linux/x86_64)\n"));
        assert!(rendered.contains("- **OS**: Arch Linux (kernel 6.12.0)\n"));
        assert!(rendered.contains(
            "- **Renderer**: wgpu (eframe backend selection; GPU adapter not queried; glow feature: disabled; INKMARK_RENDERER=glow ignored because glow feature is disabled; env: `INKMARK_RENDERER=glow`, `MESA_LOADER_DRIVER_OVERRIDE=~/mesa`)\n"
        ));
        assert!(rendered.contains(
            "- **Session**: `wayland` | `desktop=Hyprland` | `WAYLAND_DISPLAY=wayland-1` | `compositor=Hyprland`\n"
        ));
        assert!(!rendered.contains("session_desktop="));
        assert!(rendered.contains(
            "<summary>session.log (~/.local/state/inkmark/session.log, last 2 lines, truncated)</summary>\n"
        ));
        assert!(rendered.contains("````text\n... (earlier lines omitted)\n"));
        assert!(rendered.contains("log=~/.local/state/inkmark/session.log\n```panic```\n````\n"));
        assert!(!rendered.contains("/home/alice"));
        assert!(rendered.contains("Review this report and redact any private file names or paths"));
        assert!(!rendered.contains("INKMARK_LOG` is set"));
    }

    #[test]
    fn format_report_escapes_markdown_and_html_in_paths_and_env_values() {
        let data = BugReportData {
            version: "0.6.0",
            target_os: "linux",
            target_arch: "x86_64",
            distro: Some("Arch\n<script>".to_owned()),
            kernel: Some("6.12`0".to_owned()),
            renderer: RendererInfo {
                active: "wgpu",
                glow_compiled: false,
                ignored_glow_request: false,
                env_overrides: vec![(
                    "WGPU_ADAPTER_NAME".to_owned(),
                    "GPU`name\n- **Fake**: </details>".to_owned(),
                )],
            },
            session: DisplaySession {
                session_type: Some("wayland\n# injected".to_owned()),
                desktop: Some("`Hypr`</summary>".to_owned()),
                session_desktop: None,
                wayland_display: None,
                x11_display: None,
                compositors: Vec::new(),
            },
            log_path: Some(PathBuf::from("/tmp/</summary>`evil`\nline2/session.log")),
            log_tail: LogTail::Lines {
                text: "ok".to_owned(),
                shown_lines: 1,
                truncated: false,
                includes_backup: true,
            },
            home_dir: None,
            inkmark_log_override: true,
        };

        let rendered = format_report(&data);
        assert!(rendered.contains("- **OS**: Arch &lt;script&gt; (kernel 6.12&#96;0)\n"));
        assert!(rendered.contains("``WGPU_ADAPTER_NAME=GPU`name - **Fake**: </details>``"));
        assert!(rendered.contains("`wayland # injected`"));
        assert!(rendered.contains("``desktop=`Hypr`</summary>``"));
        assert!(rendered.contains(
            "<summary>session.log + session.log.1 (/tmp/&lt;/summary&gt;&#96;evil&#96; line2/session.log, last 1 line)</summary>\n"
        ));
        assert!(rendered.contains("`INKMARK_LOG` is set, so this report includes that file."));

        let missing_with_backtick = format_report(&BugReportData {
            log_tail: LogTail::Missing,
            ..data
        });
        assert!(missing_with_backtick.contains(
            "- **Session log**: ``/tmp/</summary>`evil` line2/session.log`` (not found)\n"
        ));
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
            inkmark_log_override: false,
        };

        let rendered = format_report(&data);
        assert!(rendered.contains("- **OS**: unknown (kernel unknown)\n"));
        assert!(rendered.contains(
            "- **Renderer**: wgpu (eframe backend selection; GPU adapter not queried; glow feature: enabled)\n"
        ));
        assert!(rendered.contains("- **Session**: unknown\n"));
        assert!(
            rendered
                .contains("- **Session log**: `~/.local/state/inkmark/session.log` (not found)\n")
        );
        assert!(!rendered.contains("<details>"));
        assert!(rendered.contains("Review this report and redact any private file names or paths"));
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
            inkmark_log_override: false,
        };

        let no_path = format_report(&base);
        assert!(no_path.contains(
            "- **Session**: `wayland` | `desktop=ubuntu:GNOME` | `session_desktop=ubuntu` | `WAYLAND_DISPLAY=wayland-0` | `DISPLAY=:0`\n"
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
            inkmark_log_override: false,
        });
        assert!(unreadable.contains(
            "- **Session log**: `~/session.log` (unreadable: `permission denied: ~/session.log`)\n"
        ));
        assert!(!unreadable.contains("/home/alice"));
    }
}
