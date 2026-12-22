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
    pub fn parse(raw: &OsStr) -> Option<Self> {
        if raw.is_empty() || raw.to_str().is_some_and(|s| s.trim().is_empty()) {
            return None;
        }
        let path = Path::new(raw);
        if path.exists() {
            return Some(Self::File(path.to_path_buf()));
        }
        if let Some(text) = raw.to_str() {
            let trimmed = text.trim();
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
        Some(Self::File(path.to_path_buf()))
    }
}

struct ResolvedTheme {
    theme: Theme,
    follow_omarchy: bool,
    system: Option<Option<egui::Theme>>,
    warning: Option<String>,
    stderr: Vec<String>,
}

impl ResolvedTheme {
    fn fixed(theme: Theme, stderr: Vec<String>) -> Self {
        Self {
            theme,
            follow_omarchy: false,
            system: None,
            warning: None,
            stderr,
        }
    }
}

fn resolve_theme(
    env_override: Option<&EnvTheme>,
    preference: &ThemePreference,
    omarchy: Option<&Path>,
    system_theme: Option<egui::Theme>,
) -> ResolvedTheme {
    let mut stderr = Vec::new();
    if let Some(env) = env_override {
        match env {
            EnvTheme::Dark => return ResolvedTheme::fixed(Theme::dark(), stderr),
            EnvTheme::Light => return ResolvedTheme::fixed(Theme::light(), stderr),
            EnvTheme::Bundled(bundled) => return ResolvedTheme::fixed(bundled.theme(), stderr),
            EnvTheme::File(path) => match load_palette(path) {
                Ok(palette) => {
                    return ResolvedTheme::fixed(Theme::from_palette(&palette), stderr);
                }
                Err(e) => stderr.push(format!("inkmark: {}: {e}", path.display())),
            },
        }
    }

    let mut warning = None;
    match preference {
        ThemePreference::Auto => {}
        ThemePreference::Dark => return ResolvedTheme::fixed(Theme::dark(), stderr),
        ThemePreference::Light => return ResolvedTheme::fixed(Theme::light(), stderr),
        ThemePreference::Bundled(bundled) => return ResolvedTheme::fixed(bundled.theme(), stderr),
        ThemePreference::File(path) => match load_palette(path) {
            Ok(palette) => return ResolvedTheme::fixed(Theme::from_palette(&palette), stderr),
            Err(e) => {
                warning = Some(format!(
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
                    warning,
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
        warning,
        stderr,
    }
}

pub struct OsTheme {
    env_override: Option<EnvTheme>,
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
    /// Follows the desktop: applies the current theme to `ctx` now, and
    /// again whenever it changes (see [`poll`](Self::poll)).
    pub fn follow(ctx: &egui::Context) -> Self {
        let env_override = std::env::var_os("INKMARK_THEME").and_then(|v| EnvTheme::parse(&v));
        let omarchy = omarchy_colors();
        let (watcher, changes) = match (&env_override, &omarchy) {
            (None | Some(EnvTheme::File(_)), Some(colors)) => watch(colors, ctx).unzip(),
            _ => (None, None),
        };
        let mut os = Self {
            env_override,
            preference: ThemePreference::Auto,
            omarchy,
            _watcher: watcher,
            changes,
            changed_at: None,
            follow_omarchy: true,
            system: None,
            following: true,
        };
        let _ = os.apply(ctx);
        os
    }

    pub fn unwatched() -> Self {
        Self {
            env_override: None,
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
    ) -> Option<String> {
        if !self.following
            && preference == ThemePreference::Auto
            && self.preference == ThemePreference::Auto
        {
            return None;
        }
        if self.following
            && preference == self.preference
            && !matches!(preference, ThemePreference::File(_))
        {
            return None;
        }
        self.preference = preference;
        if let Some(rx) = &self.changes {
            while rx.try_recv().is_ok() {}
        }
        self.changed_at = None;
        self.apply(ctx)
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

    fn apply(&mut self, ctx: &egui::Context) -> Option<String> {
        let resolved = resolve_theme(
            self.env_override.as_ref(),
            &self.preference,
            self.omarchy.as_deref(),
            ctx.system_theme(),
        );
        for line in resolved.stderr {
            eprintln!("{line}");
        }
        let dark = resolved.theme.dark;
        theme::set(ctx, resolved.theme);
        self.follow_omarchy = resolved.follow_omarchy;
        self.system = resolved.system;
        if !self.follow_omarchy {
            self.changed_at = None;
        }
        if self.following {
            crate::session::line(&format!("theme dark={dark}"));
        }
        resolved.warning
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
            env_override: None,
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
    fn env_theme_parses_names_and_existing_or_missing_files() {
        assert_eq!(EnvTheme::parse(OsStr::new("")), None);
        assert_eq!(EnvTheme::parse(OsStr::new("   ")), None);
        assert_eq!(EnvTheme::parse(OsStr::new("dark")), Some(EnvTheme::Dark));
        assert_eq!(
            EnvTheme::parse(OsStr::new("  LIGHT  ")),
            Some(EnvTheme::Light)
        );
        assert_eq!(
            EnvTheme::parse(OsStr::new("Tokyo Night")),
            Some(EnvTheme::Bundled(BundledTheme::TokyoNight))
        );
        assert_eq!(
            EnvTheme::parse(OsStr::new("rose_pine")),
            Some(EnvTheme::Bundled(BundledTheme::RosePine))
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
        assert!(r.warning.is_none());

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
        assert!(r.warning.is_none());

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
            assert!(r.warning.is_none());
        }

        let r = resolve_theme(
            None,
            &ThemePreference::File(cfg_file),
            Some(&omarchy_file),
            Some(egui::Theme::Light),
        );
        assert_eq!(r.theme.background, Color32::from_hex("#223344").unwrap());
        assert!(!r.follow_omarchy);
        assert!(r.warning.is_none());

        let r = resolve_theme(
            None,
            &ThemePreference::File(bad_file.clone()),
            Some(&omarchy_file),
            Some(egui::Theme::Light),
        );
        assert_eq!(r.theme.background, Color32::from_hex("#334455").unwrap());
        assert!(r.follow_omarchy);
        assert!(
            r.warning
                .as_deref()
                .is_some_and(|w| w.contains("falling back to auto")),
            "{:?}",
            r.warning
        );

        let r = resolve_theme(
            None,
            &ThemePreference::File(bad_file),
            None,
            Some(egui::Theme::Light),
        );
        assert_eq!(r.theme, Theme::light());
        assert!(r.follow_omarchy);
        assert_eq!(r.system, Some(Some(egui::Theme::Light)));
        assert!(r.warning.is_some());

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
            env_override: None,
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
                .is_none()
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

        assert!(os.set_preference(&ctx, ThemePreference::Auto).is_none());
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
    fn unwatched_os_theme_keeps_context_theme_until_non_auto_preference_is_set() {
        let ctx = egui::Context::default();
        theme::set(&ctx, Theme::light());
        let mut os = OsTheme::unwatched();
        assert!(os.set_preference(&ctx, ThemePreference::Auto).is_none());
        assert_eq!(*theme::current(&ctx), Theme::light());

        assert!(
            os.set_preference(&ctx, ThemePreference::Bundled(BundledTheme::TokyoNight))
                .is_none()
        );
        assert_eq!(*theme::current(&ctx), BundledTheme::TokyoNight.theme());

        assert!(os.set_preference(&ctx, ThemePreference::Auto).is_none());
        assert_eq!(*theme::current(&ctx), Theme::dark());
    }
}
