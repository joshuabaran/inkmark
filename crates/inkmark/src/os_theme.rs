//! The desktop's colors. Precedence is:
//! `INKMARK_THEME` > `config.toml [theme]` > Omarchy's current theme
//! (`colors.toml`, reloaded live when `omarchy theme set` switches it) >
//! inkmark's built-in dark or light theme following the desktop's light/dark
//! setting. `INKMARK_THEME` accepts a palette file path, `"dark"`, `"light"`,
//! or any bundled theme name.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32};
use inkmark_view::theme::{self, BundledTheme, Palette, Theme};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};

use crate::config::ThemePreference;

/// A theme switch rewrites several files; wait for it to finish.
const SETTLE: Duration = Duration::from_millis(150);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EnvTheme {
    Dark,
    Light,
    Bundled(BundledTheme),
    File(PathBuf),
}

impl EnvTheme {
    pub fn from_env() -> Option<Self> {
        std::env::var_os("INKMARK_THEME").and_then(|v| Self::parse(&v))
    }

    pub fn parse(raw: &OsStr) -> Option<Self> {
        if raw.is_empty() || raw.to_str().is_some_and(|s| s.trim().is_empty()) {
            return None;
        }
        if let Some(text) = raw.to_str() {
            let trimmed = text.trim();
            if !trimmed.chars().any(std::path::is_separator) {
                if trimmed.eq_ignore_ascii_case("dark") {
                    return Some(Self::Dark);
                }
                if trimmed.eq_ignore_ascii_case("light") {
                    return Some(Self::Light);
                }
                if let Some(bundled) = BundledTheme::parse(trimmed) {
                    return Some(Self::Bundled(bundled));
                }
            }
        }
        Some(Self::File(PathBuf::from(raw)))
    }
}

struct ResolvedTheme {
    theme: Theme,
    follow_omarchy: bool,
    system: Option<Option<egui::Theme>>,
    fell_back_to_auto: bool,
    warnings: Vec<String>,
    stderr: Vec<String>,
}

impl ResolvedTheme {
    fn fixed(theme: Theme, warnings: Vec<String>, stderr: Vec<String>) -> Self {
        Self {
            theme,
            follow_omarchy: false,
            system: None,
            fell_back_to_auto: false,
            warnings,
            stderr,
        }
    }
}

fn resolve_env(env: &EnvTheme) -> Result<Theme, (String, String)> {
    match env {
        EnvTheme::Dark => Ok(Theme::dark()),
        EnvTheme::Light => Ok(Theme::light()),
        EnvTheme::Bundled(bundled) => Ok(bundled.theme()),
        EnvTheme::File(path) => load_palette(path)
            .map(|palette| Theme::from_palette(&palette))
            .map_err(|e| {
                (
                    format!("inkmark: {}: {e}", path.display()),
                    format!("Couldn't load INKMARK_THEME {}: {e}", path.display()),
                )
            }),
    }
}

fn resolve_theme(
    env_override: Option<&EnvTheme>,
    preference: &ThemePreference,
    omarchy: Option<&Path>,
    system_theme: Option<egui::Theme>,
) -> ResolvedTheme {
    let mut warnings = Vec::new();
    let mut stderr = Vec::new();
    if let Some(env) = env_override {
        match resolve_env(env) {
            Ok(theme) => return ResolvedTheme::fixed(theme, warnings, stderr),
            Err((stderr_line, warning)) => {
                stderr.push(stderr_line);
                warnings.push(warning);
            }
        }
    }

    let mut fell_back_to_auto = false;
    match preference {
        ThemePreference::Auto => {}
        ThemePreference::Dark => return ResolvedTheme::fixed(Theme::dark(), warnings, stderr),
        ThemePreference::Light => return ResolvedTheme::fixed(Theme::light(), warnings, stderr),
        ThemePreference::Bundled(bundled) => {
            return ResolvedTheme::fixed(bundled.theme(), warnings, stderr);
        }
        ThemePreference::File(path) => match load_palette(path) {
            Ok(palette) => {
                return ResolvedTheme::fixed(Theme::from_palette(&palette), warnings, stderr);
            }
            Err(e) => {
                fell_back_to_auto = true;
                warnings.push(format!(
                    "Couldn't load theme {}: {e} (falling back to auto)",
                    path.display()
                ));
            }
        },
    }

    if let Some(path) = omarchy.filter(|p| p.exists()) {
        match load_palette(path) {
            Ok(palette) => {
                return ResolvedTheme {
                    theme: Theme::from_palette(&palette),
                    follow_omarchy: true,
                    system: None,
                    fell_back_to_auto,
                    warnings,
                    stderr,
                };
            }
            Err(e) => stderr.push(format!("inkmark: {}: {e}", path.display())),
        }
    }

    let theme = match system_theme {
        Some(egui::Theme::Light) => Theme::light(),
        _ => Theme::dark(),
    };
    ResolvedTheme {
        theme,
        follow_omarchy: true,
        system: Some(system_theme),
        fell_back_to_auto,
        warnings,
        stderr,
    }
}

pub struct OsTheme {
    env_theme: Option<Theme>,
    preference: ThemePreference,
    omarchy: Option<PathBuf>,
    /// Keeps the watch on Omarchy's `current` folder alive.
    _watcher: Option<RecommendedWatcher>,
    changes: Option<Receiver<()>>,
    /// The last change seen, until things settle.
    changed_at: Option<Instant>,
    follow_omarchy: bool,
    /// The desktop light/dark setting the built-in theme was chosen for.
    system: Option<Option<egui::Theme>>,
    following: bool,
}

impl OsTheme {
    /// Follows the desktop: applies the resolved theme to `ctx` now, and
    /// again whenever it changes (see [`poll`](Self::poll)).
    pub fn follow(
        ctx: &egui::Context,
        env_override: Option<EnvTheme>,
        preference: ThemePreference,
        omarchy: Option<PathBuf>,
    ) -> (Self, Vec<String>) {
        let mut warnings = Vec::new();
        let env_theme = match env_override.as_ref().map(resolve_env) {
            Some(Ok(theme)) => Some(theme),
            Some(Err((stderr_line, warning))) => {
                eprintln!("{stderr_line}");
                warnings.push(warning);
                None
            }
            None => None,
        };
        let (watcher, changes) = match (&env_theme, &omarchy) {
            (None, Some(colors)) => watch(colors, ctx).unzip(),
            _ => (None, None),
        };
        let mut os = Self {
            env_theme,
            preference,
            omarchy,
            _watcher: watcher,
            changes,
            changed_at: None,
            follow_omarchy: false,
            system: None,
            following: true,
        };
        warnings.extend(os.apply(ctx));
        (os, warnings)
    }

    pub fn unwatched() -> Self {
        Self {
            env_theme: None,
            preference: ThemePreference::Auto,
            omarchy: None,
            _watcher: None,
            changes: None,
            changed_at: None,
            follow_omarchy: false,
            system: None,
            following: false,
        }
    }

    pub fn set_preference(
        &mut self,
        ctx: &egui::Context,
        preference: ThemePreference,
    ) -> Vec<String> {
        if self.env_theme.is_some() {
            return Vec::new();
        }
        if !self.following
            && preference == ThemePreference::Auto
            && self.preference == ThemePreference::Auto
        {
            return Vec::new();
        }
        if self.following
            && preference == self.preference
            && !matches!(preference, ThemePreference::File(_))
        {
            return Vec::new();
        }
        let was_following_omarchy = self.follow_omarchy;
        self.preference = preference;
        let warnings = self.apply(ctx);
        if !was_following_omarchy && self.follow_omarchy && self.changes.is_some() {
            self.changed_at = Some(Instant::now());
            ctx.request_repaint_after(SETTLE);
        }
        warnings
    }

    /// Call every frame: picks up a theme switch or a light/dark change.
    pub fn poll(&mut self, ctx: &egui::Context) {
        if !self.following {
            return;
        }
        if let Some(rx) = &self.changes {
            while rx.try_recv().is_ok() {
                if self.follow_omarchy {
                    self.changed_at = Some(Instant::now());
                }
            }
        }
        if let Some(at) = self.changed_at {
            // One sample. Sampling twice can cross the deadline between the
            // check and the subtraction, and `Duration` panics on that.
            if let Some(left) = time_left(at, SETTLE) {
                ctx.request_repaint_after(left);
                return;
            }
            self.changed_at = None;
            let _ = self.apply(ctx);
            return;
        }
        // Using the built-in themes: follow the desktop's light/dark switch.
        if let Some(seen) = self.system
            && ctx.system_theme() != seen
        {
            let _ = self.apply(ctx);
        }
    }

    fn apply(&mut self, ctx: &egui::Context) -> Vec<String> {
        if let Some(theme) = &self.env_theme {
            let dark = theme.dark;
            theme::set(ctx, theme.clone());
            self.follow_omarchy = false;
            self.system = None;
            self.changed_at = None;
            if self.following {
                crate::session::line(&format!("theme dark={dark}"));
            }
            return Vec::new();
        }
        let resolved = resolve_theme(
            None,
            &self.preference,
            self.omarchy.as_deref(),
            ctx.system_theme(),
        );
        for line in resolved.stderr {
            eprintln!("{line}");
        }
        let dark = resolved.theme.dark;
        theme::set(ctx, resolved.theme);
        if resolved.fell_back_to_auto {
            self.preference = ThemePreference::Auto;
        }
        self.follow_omarchy = resolved.follow_omarchy;
        self.system = resolved.system;
        if !self.follow_omarchy {
            self.changed_at = None;
        }
        if self.following {
            crate::session::line(&format!("theme dark={dark}"));
        }
        resolved.warnings
    }
}

/// Time left before `window` elapses, or nothing once it has.
/// A single clock read, so the caller never subtracts past zero.
pub fn time_left(started: Instant, window: Duration) -> Option<Duration> {
    window
        .checked_sub(started.elapsed())
        .filter(|left| !left.is_zero())
}

/// Where Omarchy keeps the current theme's palette.
pub fn omarchy_colors() -> Option<PathBuf> {
    let state = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))?;
    Some(state.join("omarchy/current/theme/colors.toml"))
}

/// Watches `current/` (the theme folder is replaced as a whole on a switch,
/// so watching it directly would lose the watch). Wakes the UI on a change.
fn watch(colors: &Path, ctx: &egui::Context) -> Option<(RecommendedWatcher, Receiver<()>)> {
    let current = colors.parent()?.parent()?;
    let (tx, rx) = mpsc::channel();
    let ctx = ctx.clone();
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        // `notify` reports the open that happens when the palette is read.
        // Treating that as a change reads the file again and never settles.
        let Ok(event) = event else {
            return;
        };
        if !palette_changed(event.kind) {
            return;
        }
        let _ = tx.send(());
        ctx.request_repaint();
    })
    .ok()?;
    watcher.watch(current, RecursiveMode::Recursive).ok()?;
    Some((watcher, rx))
}

/// A real palette change. Opens and reads are not: those fire while loading.
fn palette_changed(kind: notify::EventKind) -> bool {
    matches!(
        kind,
        notify::EventKind::Modify(_)
            | notify::EventKind::Create(_)
            | notify::EventKind::Remove(_)
            | notify::EventKind::Access(notify::event::AccessKind::Close(
                notify::event::AccessMode::Write,
            ))
    )
}

/// Reads an Omarchy `colors.toml`: `mode = "dark" | "light"` and colors as
/// `"#rrggbb"`. Unknown keys are ignored; missing colors are left to the
/// mapping's fallbacks.
pub fn load_palette(path: &Path) -> Result<Palette, String> {
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    parse_palette(&text)
}

pub fn parse_palette(text: &str) -> Result<Palette, String> {
    let table: toml::Table = text.parse().map_err(|e: toml::de::Error| e.to_string())?;
    let color = |key: &str| -> Result<Option<Color32>, String> {
        match table.get(key) {
            None => Ok(None),
            Some(toml::Value::String(s)) => Color32::from_hex(s.trim())
                .map(Some)
                .map_err(|_| format!("{key} = {s:?} isn't a #rrggbb color")),
            Some(_) => Err(format!("{key} isn't a \"#rrggbb\" string")),
        }
    };
    let dark = match table.get("mode") {
        Some(toml::Value::String(s)) if s == "light" => false,
        Some(toml::Value::String(s)) if s == "dark" => true,
        Some(toml::Value::String(other)) => {
            return Err(format!("mode = {other:?} isn't dark or light"));
        }
        Some(_) => return Err("mode isn't a \"dark\" or \"light\" string".to_owned()),
        None => {
            // No mode: judge by the background.
            color("background")?.is_none_or(|bg| theme::contrast(bg, Color32::BLACK) < 7.0)
        }
    };
    Ok(Palette {
        dark,
        background: color("background")?,
        foreground: color("foreground")?,
        bright_foreground: color("bright_foreground")?,
        accent: color("accent")?,
        selection: color("selection")?,
        muted: color("muted")?,
        red: color("red")?,
        green: color("green")?,
        yellow: color("yellow")?,
        orange: color("orange")?,
        blue: color("blue")?,
        cyan: color("cyan")?,
        magenta: color("magenta")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palettes_parse() {
        let p = parse_palette(
            "mode = \"light\"\naccent = \"#205EA6\"\nbackground = \"#FFFCF0\"\nforeground = \"#100F0F\"\nunknown = 3\n",
        )
        .unwrap();
        assert!(!p.dark);
        assert_eq!(p.accent, Color32::from_hex("#205ea6").ok());
        assert_eq!(p.green, None);
        let p = parse_palette("background = \"#060B1E\"\n").unwrap();
        assert!(p.dark, "a dark background without a mode is dark");
        assert!(
            parse_palette("accent = \"blue\"")
                .unwrap_err()
                .contains("accent")
        );
        assert!(parse_palette("mode = \"sepia\"").is_err());
        assert!(parse_palette("not toml").is_err());
    }

    #[test]
    fn explicit_dark_mode_is_not_overridden_and_non_string_mode_is_rejected() {
        let p = parse_palette("mode = \"dark\"\nbackground = \"#fafafa\"\n").unwrap();
        assert!(p.dark, "explicit mode = \"dark\" must stay dark");

        let p = parse_palette("mode = \"light\"\nbackground = \"#060B1E\"\n").unwrap();
        assert!(!p.dark, "explicit mode = \"light\" must stay light");

        let p = parse_palette("background = \"#fafafa\"\n").unwrap();
        assert!(
            !p.dark,
            "missing mode still falls back to background luminance"
        );

        let err = parse_palette("mode = 123\n").unwrap_err();
        assert!(err.contains("mode"), "{err}");
        let err = parse_palette("mode = true\n").unwrap_err();
        assert!(err.contains("mode"), "{err}");
    }

    #[test]
    fn every_installed_omarchy_theme_is_readable() {
        // Runs where Omarchy is installed (skipped in CI): each bundled
        // palette must map to a theme that passes the contrast checks.
        let Ok(dirs) = std::fs::read_dir("/usr/share/omarchy/themes") else {
            return;
        };
        let mut checked = 0;
        for dir in dirs.flatten() {
            let path = dir.path().join("colors.toml");
            let Ok(palette) = load_palette(&path) else {
                continue;
            };
            let t = Theme::from_palette(&palette);
            for (name, c, min) in [
                ("text", t.text, 4.5),
                ("heading", t.heading, 4.5),
                ("code", t.code, 4.5),
                ("link", t.link, 4.5),
                ("markup", t.markup, 3.0),
            ] {
                let ratio = theme::contrast(c, t.background);
                assert!(ratio >= min, "{}: {name} {ratio:.2}", path.display());
            }
            checked += 1;
        }
        eprintln!("checked {checked} Omarchy palettes");
    }

    #[test]
    fn an_open_or_a_read_is_not_a_palette_change() {
        use notify::EventKind;
        use notify::event::{AccessKind, AccessMode, CreateKind, ModifyKind, RemoveKind};

        assert!(!palette_changed(EventKind::Access(AccessKind::Open(
            AccessMode::Read
        ))));
        assert!(!palette_changed(EventKind::Access(AccessKind::Read)));
        assert!(!palette_changed(EventKind::Access(AccessKind::Close(
            AccessMode::Read
        ))));
        assert!(palette_changed(EventKind::Modify(ModifyKind::Any)));
        assert!(palette_changed(EventKind::Create(CreateKind::File)));
        assert!(palette_changed(EventKind::Remove(RemoveKind::File)));
        assert!(palette_changed(EventKind::Access(AccessKind::Close(
            AccessMode::Write
        ))));
    }

    #[test]
    fn a_deadline_that_has_passed_has_no_time_left() {
        let started = Instant::now().checked_sub(Duration::from_secs(5)).unwrap();
        assert_eq!(time_left(started, Duration::from_secs(1)), None);
        assert_eq!(time_left(Instant::now(), Duration::ZERO), None);
        assert!(time_left(Instant::now(), Duration::from_secs(30)).is_some());
    }

    #[test]
    fn a_switch_is_picked_up_after_it_settles() {
        let dir = tempfile::tempdir().unwrap();
        let colors = dir.path().join("omarchy/current/theme/colors.toml");
        std::fs::create_dir_all(colors.parent().unwrap()).unwrap();
        std::fs::write(
            &colors,
            "mode = \"dark\"\nbackground = \"#101010\"\nforeground = \"#e0e0e0\"\n",
        )
        .unwrap();
        let ctx = egui::Context::default();
        let (watcher, changes) = watch(&colors, &ctx).unzip();
        let mut os = OsTheme {
            env_theme: None,
            preference: ThemePreference::Auto,
            omarchy: Some(colors.clone()),
            _watcher: watcher,
            changes,
            changed_at: None,
            follow_omarchy: true,
            system: None,
            following: true,
        };
        let _ = os.apply(&ctx);
        assert_eq!(
            theme::current(&ctx).background,
            Color32::from_hex("#101010").unwrap()
        );
        // `omarchy theme set` replaces the folder.
        let theme_dir = colors.parent().unwrap();
        std::fs::remove_dir_all(theme_dir).unwrap();
        std::fs::create_dir_all(theme_dir).unwrap();
        std::fs::write(
            &colors,
            "mode = \"light\"\nbackground = \"#fafafa\"\nforeground = \"#202020\"\n",
        )
        .unwrap();
        let start = Instant::now();
        while theme::current(&ctx).dark {
            os.poll(&ctx);
            assert!(
                start.elapsed() < Duration::from_secs(3),
                "the switch never applied"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            theme::current(&ctx).background,
            Color32::from_hex("#fafafa").unwrap()
        );
    }

    #[test]
    fn env_theme_parses_names_before_paths_and_keeps_explicit_paths() {
        assert_eq!(EnvTheme::parse(OsStr::new("")), None);
        assert_eq!(EnvTheme::parse(OsStr::new("   ")), None);
        assert_eq!(EnvTheme::parse(OsStr::new("dark")), Some(EnvTheme::Dark));
        assert_eq!(
            EnvTheme::parse(OsStr::new("  LIGHT  ")),
            Some(EnvTheme::Light)
        );
        assert_eq!(
            EnvTheme::parse(OsStr::new("nord")),
            Some(EnvTheme::Bundled(BundledTheme::Nord))
        );
        assert_eq!(
            EnvTheme::parse(OsStr::new("Tokyo Night")),
            Some(EnvTheme::Bundled(BundledTheme::TokyoNight))
        );
        assert_eq!(
            EnvTheme::parse(OsStr::new("rose_pine")),
            Some(EnvTheme::Bundled(BundledTheme::RosePine))
        );
        assert_eq!(
            EnvTheme::parse(OsStr::new("./nord")),
            Some(EnvTheme::File(PathBuf::from("./nord")))
        );
        assert_eq!(
            EnvTheme::parse(OsStr::new("./dark")),
            Some(EnvTheme::File(PathBuf::from("./dark")))
        );
        assert_eq!(
            EnvTheme::parse(OsStr::new("solarized")),
            Some(EnvTheme::File(PathBuf::from("solarized")))
        );

        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join("nord");
        std::fs::write(&existing, "background = \"#111111\"\n").unwrap();
        assert_eq!(
            EnvTheme::parse(existing.as_os_str()),
            Some(EnvTheme::File(existing.clone()))
        );

        let missing = dir.path().join("does-not-exist.toml");
        assert_eq!(
            EnvTheme::parse(missing.as_os_str()),
            Some(EnvTheme::File(missing))
        );
    }

    #[test]
    fn resolution_precedence_and_fallbacks() {
        let dir = tempfile::tempdir().unwrap();
        let env_file = dir.path().join("env.toml");
        let cfg_file = dir.path().join("cfg.toml");
        let omarchy_file = dir.path().join("omarchy.toml");
        let bad_file = dir.path().join("bad.toml");
        std::fs::write(&env_file, "mode = \"dark\"\nbackground = \"#112233\"\n").unwrap();
        std::fs::write(&cfg_file, "mode = \"dark\"\nbackground = \"#223344\"\n").unwrap();
        std::fs::write(&omarchy_file, "mode = \"dark\"\nbackground = \"#334455\"\n").unwrap();
        std::fs::write(&bad_file, "mode = \"sepia\"\n").unwrap();

        let r = resolve_theme(
            Some(&EnvTheme::File(env_file.clone())),
            &ThemePreference::Bundled(BundledTheme::Nord),
            Some(&omarchy_file),
            Some(egui::Theme::Light),
        );
        assert_eq!(r.theme.background, Color32::from_hex("#112233").unwrap());
        assert!(!r.follow_omarchy);
        assert!(r.system.is_none());
        assert!(r.warnings.is_empty());

        let r = resolve_theme(
            Some(&EnvTheme::Bundled(BundledTheme::RosePine)),
            &ThemePreference::Light,
            Some(&omarchy_file),
            Some(egui::Theme::Light),
        );
        assert_eq!(r.theme, BundledTheme::RosePine.theme());
        assert!(!r.follow_omarchy);

        let r = resolve_theme(
            Some(&EnvTheme::Light),
            &ThemePreference::Dark,
            Some(&omarchy_file),
            Some(egui::Theme::Dark),
        );
        assert_eq!(r.theme, Theme::light());

        let r = resolve_theme(
            Some(&EnvTheme::Dark),
            &ThemePreference::Light,
            Some(&omarchy_file),
            Some(egui::Theme::Light),
        );
        assert_eq!(r.theme, Theme::dark());

        let r = resolve_theme(
            Some(&EnvTheme::File(dir.path().join("missing.toml"))),
            &ThemePreference::Bundled(BundledTheme::GruvboxDark),
            Some(&omarchy_file),
            Some(egui::Theme::Light),
        );
        assert_eq!(r.theme, BundledTheme::GruvboxDark.theme());
        assert_eq!(r.stderr.len(), 1);
        assert_eq!(r.warnings.len(), 1);
        assert!(r.warnings[0].contains("INKMARK_THEME"), "{:?}", r.warnings);

        for (pref, expected) in [
            (ThemePreference::Dark, Theme::dark()),
            (ThemePreference::Light, Theme::light()),
            (
                ThemePreference::Bundled(BundledTheme::CatppuccinLatte),
                BundledTheme::CatppuccinLatte.theme(),
            ),
        ] {
            let r = resolve_theme(None, &pref, Some(&omarchy_file), Some(egui::Theme::Light));
            assert_eq!(r.theme, expected);
            assert!(!r.follow_omarchy);
            assert!(r.system.is_none());
            assert!(r.warnings.is_empty());
        }

        let r = resolve_theme(
            None,
            &ThemePreference::File(cfg_file),
            Some(&omarchy_file),
            Some(egui::Theme::Light),
        );
        assert_eq!(r.theme.background, Color32::from_hex("#223344").unwrap());
        assert!(!r.follow_omarchy);
        assert!(r.warnings.is_empty());

        let r = resolve_theme(
            None,
            &ThemePreference::File(bad_file.clone()),
            Some(&omarchy_file),
            Some(egui::Theme::Light),
        );
        assert_eq!(r.theme.background, Color32::from_hex("#334455").unwrap());
        assert!(r.follow_omarchy);
        assert!(r.fell_back_to_auto);
        assert!(
            r.warnings
                .iter()
                .any(|w| w.contains("falling back to auto")),
            "{:?}",
            r.warnings
        );

        let r = resolve_theme(
            None,
            &ThemePreference::File(bad_file),
            None,
            Some(egui::Theme::Light),
        );
        assert_eq!(r.theme, Theme::light());
        assert!(r.follow_omarchy);
        assert!(r.fell_back_to_auto);
        assert_eq!(r.system, Some(Some(egui::Theme::Light)));
        assert!(!r.warnings.is_empty());

        let r = resolve_theme(
            None,
            &ThemePreference::Auto,
            Some(&omarchy_file),
            Some(egui::Theme::Light),
        );
        assert_eq!(r.theme.background, Color32::from_hex("#334455").unwrap());
        assert!(r.follow_omarchy);
        assert!(r.system.is_none());

        let r = resolve_theme(None, &ThemePreference::Auto, None, Some(egui::Theme::Light));
        assert_eq!(r.theme, Theme::light());
        assert!(r.follow_omarchy);
        assert_eq!(r.system, Some(Some(egui::Theme::Light)));

        let r = resolve_theme(None, &ThemePreference::Auto, None, Some(egui::Theme::Dark));
        assert_eq!(r.theme, Theme::dark());
        assert!(r.follow_omarchy);
        assert_eq!(r.system, Some(Some(egui::Theme::Dark)));
    }

    #[test]
    fn config_theme_pauses_omarchy_and_auto_resumes_watching() {
        let dir = tempfile::tempdir().unwrap();
        let colors = dir.path().join("omarchy/current/theme/colors.toml");
        std::fs::create_dir_all(colors.parent().unwrap()).unwrap();
        std::fs::write(
            &colors,
            "mode = \"dark\"\nbackground = \"#101010\"\nforeground = \"#e0e0e0\"\n",
        )
        .unwrap();

        let ctx = egui::Context::default();
        let (tx, rx) = mpsc::channel();
        let mut os = OsTheme {
            env_theme: None,
            preference: ThemePreference::Auto,
            omarchy: Some(colors.clone()),
            _watcher: None,
            changes: Some(rx),
            changed_at: None,
            follow_omarchy: true,
            system: None,
            following: true,
        };
        let _ = os.apply(&ctx);
        assert_eq!(
            theme::current(&ctx).background,
            Color32::from_hex("#101010").unwrap()
        );

        assert!(
            os.set_preference(&ctx, ThemePreference::Bundled(BundledTheme::Nord))
                .is_empty()
        );
        assert_eq!(*theme::current(&ctx), BundledTheme::Nord.theme());
        assert!(!os.follow_omarchy);

        std::fs::write(
            &colors,
            "mode = \"light\"\nbackground = \"#eeeeee\"\nforeground = \"#111111\"\n",
        )
        .unwrap();
        tx.send(()).unwrap();
        os.poll(&ctx);
        assert!(os.changed_at.is_none());
        assert_eq!(*theme::current(&ctx), BundledTheme::Nord.theme());

        assert!(os.set_preference(&ctx, ThemePreference::Auto).is_empty());
        assert!(os.follow_omarchy);
        assert_eq!(
            theme::current(&ctx).background,
            Color32::from_hex("#eeeeee").unwrap()
        );

        std::fs::write(
            &colors,
            "mode = \"dark\"\nbackground = \"#202020\"\nforeground = \"#f0f0f0\"\n",
        )
        .unwrap();
        tx.send(()).unwrap();
        os.poll(&ctx);
        assert!(os.changed_at.is_some());
        os.changed_at = Instant::now().checked_sub(SETTLE + Duration::from_millis(10));
        os.poll(&ctx);
        assert_eq!(
            theme::current(&ctx).background,
            Color32::from_hex("#202020").unwrap()
        );
    }

    #[test]
    fn switching_to_auto_mid_omarchy_switch_settles_and_re_reads() {
        let dir = tempfile::tempdir().unwrap();
        let colors = dir.path().join("omarchy/current/theme/colors.toml");
        std::fs::create_dir_all(colors.parent().unwrap()).unwrap();
        std::fs::write(
            &colors,
            "mode = \"dark\"\nbackground = \"#101010\"\nforeground = \"#e0e0e0\"\n",
        )
        .unwrap();

        let ctx = egui::Context::default();
        let (tx, rx) = mpsc::channel();
        let mut os = OsTheme {
            env_theme: None,
            preference: ThemePreference::Bundled(BundledTheme::Nord),
            omarchy: Some(colors.clone()),
            _watcher: None,
            changes: Some(rx),
            changed_at: None,
            follow_omarchy: false,
            system: None,
            following: true,
        };
        let _ = os.apply(&ctx);
        assert_eq!(*theme::current(&ctx), BundledTheme::Nord.theme());

        // Simulate an in-flight Omarchy switch: colors.toml is half-written
        // and a watcher event is already queued when the user switches to auto.
        std::fs::write(&colors, "mode = \"dark\"\nbackground = \"#12").unwrap();
        tx.send(()).unwrap();

        assert!(os.set_preference(&ctx, ThemePreference::Auto).is_empty());
        assert!(os.follow_omarchy);
        assert_eq!(*theme::current(&ctx), Theme::dark());
        assert!(os.changed_at.is_some());

        // Pending watcher event was not drained, so polling keeps settle armed.
        os.poll(&ctx);
        assert!(os.changed_at.is_some());

        // Omarchy finishes writing the new palette before settle elapses.
        std::fs::write(
            &colors,
            "mode = \"light\"\nbackground = \"#f2f2f2\"\nforeground = \"#181818\"\n",
        )
        .unwrap();
        os.changed_at = Instant::now().checked_sub(SETTLE + Duration::from_millis(10));
        os.poll(&ctx);
        assert_eq!(
            theme::current(&ctx).background,
            Color32::from_hex("#f2f2f2").unwrap()
        );
    }

    #[test]
    fn failed_file_preference_soft_falls_to_auto_and_skips_silent_poll_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let custom = dir.path().join("custom.toml");
        let colors = dir.path().join("omarchy/current/theme/colors.toml");
        std::fs::create_dir_all(colors.parent().unwrap()).unwrap();
        std::fs::write(
            &colors,
            "mode = \"dark\"\nbackground = \"#101010\"\nforeground = \"#e0e0e0\"\n",
        )
        .unwrap();

        let ctx = egui::Context::default();
        let (tx, rx) = mpsc::channel();
        let mut os = OsTheme {
            env_theme: None,
            preference: ThemePreference::Auto,
            omarchy: Some(colors.clone()),
            _watcher: None,
            changes: Some(rx),
            changed_at: None,
            follow_omarchy: true,
            system: None,
            following: true,
        };
        let _ = os.apply(&ctx);

        let warnings = os.set_preference(&ctx, ThemePreference::File(custom.clone()));
        assert_eq!(warnings.len(), 1);
        assert_eq!(os.preference, ThemePreference::Auto);
        assert!(os.follow_omarchy);
        assert_eq!(
            theme::current(&ctx).background,
            Color32::from_hex("#101010").unwrap()
        );

        // Creating the custom file does not silently apply during an Omarchy
        // poll (which would leave the error banner stale).
        std::fs::write(
            &custom,
            "mode = \"dark\"\nbackground = \"#224466\"\nforeground = \"#e0e0e0\"\n",
        )
        .unwrap();
        std::fs::write(
            &colors,
            "mode = \"light\"\nbackground = \"#ededed\"\nforeground = \"#111111\"\n",
        )
        .unwrap();
        tx.send(()).unwrap();
        os.poll(&ctx);
        os.changed_at = Instant::now().checked_sub(SETTLE + Duration::from_millis(10));
        os.poll(&ctx);
        assert_eq!(
            theme::current(&ctx).background,
            Color32::from_hex("#ededed").unwrap()
        );

        // Saving config.toml retries the File preference and clears warnings.
        let warnings = os.set_preference(&ctx, ThemePreference::File(custom));
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(!os.follow_omarchy);
        assert_eq!(
            theme::current(&ctx).background,
            Color32::from_hex("#224466").unwrap()
        );
    }

    #[test]
    fn follow_skips_watcher_when_env_fixes_theme_and_warns_when_env_fails() {
        let dir = tempfile::tempdir().unwrap();
        let colors = dir.path().join("omarchy/current/theme/colors.toml");
        std::fs::create_dir_all(colors.parent().unwrap()).unwrap();
        std::fs::write(
            &colors,
            "mode = \"dark\"\nbackground = \"#101010\"\nforeground = \"#e0e0e0\"\n",
        )
        .unwrap();
        let env_file = dir.path().join("env.toml");
        std::fs::write(
            &env_file,
            "mode = \"dark\"\nbackground = \"#223344\"\nforeground = \"#e0e0e0\"\n",
        )
        .unwrap();

        let ctx = egui::Context::default();
        let (os, warnings) = OsTheme::follow(
            &ctx,
            Some(EnvTheme::File(env_file)),
            ThemePreference::Auto,
            Some(colors.clone()),
        );
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(os._watcher.is_none());
        assert!(os.changes.is_none());
        assert!(!os.follow_omarchy);
        assert_eq!(
            theme::current(&ctx).background,
            Color32::from_hex("#223344").unwrap()
        );

        let (os, warnings) = OsTheme::follow(
            &ctx,
            Some(EnvTheme::File(dir.path().join("missing.toml"))),
            ThemePreference::Bundled(BundledTheme::TokyoNight),
            Some(colors),
        );
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("INKMARK_THEME"), "{warnings:?}");
        assert!(os.changes.is_some());
        assert!(!os.follow_omarchy);
        assert_eq!(*theme::current(&ctx), BundledTheme::TokyoNight.theme());
    }

    #[test]
    fn unwatched_os_theme_keeps_context_theme_until_non_auto_preference_is_set() {
        let ctx = egui::Context::default();
        theme::set(&ctx, Theme::light());
        let mut os = OsTheme::unwatched();
        assert!(os.set_preference(&ctx, ThemePreference::Auto).is_empty());
        assert_eq!(*theme::current(&ctx), Theme::light());

        assert!(
            os.set_preference(&ctx, ThemePreference::Bundled(BundledTheme::TokyoNight))
                .is_empty()
        );
        assert_eq!(*theme::current(&ctx), BundledTheme::TokyoNight.theme());

        assert!(os.set_preference(&ctx, ThemePreference::Auto).is_empty());
        assert_eq!(*theme::current(&ctx), Theme::dark());
    }
}
