//! inkmark's settings file, `$XDG_CONFIG_HOME/inkmark/config.toml`, and the
//! system fonts it falls back to. It sets theme, fonts, editor options, and
//! key bindings:
//!
//! ```toml
//! [theme]
//! name = "auto"             # "auto", "dark", "light", or a bundled palette:
//!                           # "tokyo-night", "catppuccin-mocha", "catppuccin-latte",
//!                           # "gruvbox-dark", "nord", "rose-pine"
//! # path = "/path/to/colors.toml"
//!
//! [font]
//! code = "JetBrains Mono"   # code pane and code spans; default: fontconfig's monospace
//! text = "Inter"            # live pane; default: fontconfig's sans-serif
//! code_size = 14            # points
//! text_size = 16
//!
//! [editor]
//! autosave = false               # save dirty files 1.5 s after typing stops (off by default)
//! format_tables_on_leave = false # re-pad an edited table when leaving it in the live pane
//! reload = "auto"                # "auto" reloads clean tabs on disk change; "ask" shows a banner
//!
//! [keys]
//! bold = "Ctrl+B"           # one chord, or a list; [] unbinds
//! ```
//!
//! On Omarchy, `omarchy font set` changes fontconfig's monospace font, so
//! the code pane follows it unless `code` is set here. A problem in `[keys]`
//! or an unknown `[theme]` name is reported and keeps its default; it does
//! not reject the rest of the file.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use inkmark_view::keys::KeyMap;
use inkmark_view::theme::BundledTheme;

/// Commented starter `config.toml` written by `Ctrl+,` when no config file exists yet.
pub const DEFAULT_CONFIG_TEMPLATE: &str = r#"# inkmark configuration
# Save this file (Ctrl+S) to apply changes immediately.

# [theme]
# name = "auto"                  # "auto" (Omarchy or desktop light/dark), "dark", "light",
#                                # or a bundled palette: "tokyo-night", "catppuccin-mocha",
#                                # "catppuccin-latte", "gruvbox-dark", "nord", "rose-pine"
# path = "/path/to/colors.toml"  # custom Omarchy-format palette file (overrides name)

# [font]
# code = "JetBrains Mono"   # code pane and code spans; default: fontconfig's monospace
# text = "Inter"            # live pane; default: fontconfig's sans-serif
# code_size = 14            # points (6..=72)
# text_size = 16            # points (6..=72)

# [editor]
# autosave = false               # save dirty files 1.5 s after typing stops (off by default)
# format_tables_on_leave = false # re-pad an edited table when leaving it in the live pane
# reload = "auto"                # "auto" reloads clean tabs on disk change; "ask" shows a banner

# [keys]
# bold = "Ctrl+B"                # one chord, or a list; [] unbinds
# open_config = "Ctrl+,"
"#;

/// Ensures `path` exists, creating parent directories and writing
/// [`DEFAULT_CONFIG_TEMPLATE`] if nothing is there yet.
///
/// An existing file or symlink is left untouched.
pub fn ensure_config_file(path: &Path) -> std::io::Result<()> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            match std::fs::metadata(path) {
                Ok(_) => return Ok(()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "config.toml is a broken symlink",
                    ));
                }
                Err(err) => return Err(err),
            }
        }
        return Ok(());
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(mut file) => {
            if let Err(err) = file.write_all(DEFAULT_CONFIG_TEMPLATE.as_bytes()) {
                drop(file);
                let _ = std::fs::remove_file(path);
                return Err(err);
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(err) => Err(err),
    }
}

/// Sizes are clamped to this range, in points.
const SIZES: std::ops::RangeInclusive<f32> = 6.0..=72.0;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ThemePreference {
    #[default]
    Auto,
    Dark,
    Light,
    Bundled(BundledTheme),
    File(PathBuf),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReloadMode {
    #[default]
    Auto,
    Ask,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Settings {
    pub theme: ThemePreference,
    pub theme_problems: Vec<String>,
    pub code_font: Option<String>,
    pub text_font: Option<String>,
    pub code_size: Option<f32>,
    pub text_size: Option<f32>,
    /// Whether dirty file-backed tabs save automatically after typing stops.
    pub autosave: bool,
    /// Whether leaving an edited table in the live pane re-pads its columns.
    pub format_tables_on_leave: bool,
    /// Whether clean Markdown tabs reload silently on external disk changes or prompt.
    pub reload: ReloadMode,
    /// Effective chords: defaults, with the `[keys]` entries that parsed.
    pub keys: KeyMap,
    /// Unknown actions, bad chords, conflicts, and desktop-key warnings.
    /// These do not fail the parse; the banner shows them.
    pub key_problems: Vec<String>,
}

/// Parses config.toml. Unknown keys are ignored, so older inkmarks read
/// newer files; a wrong type in `[theme]`, `[font]`, or `[editor]` is an
/// error naming the key. An unknown `[theme] name` or a problem in `[keys]`
/// is recorded on [`Settings::theme_problems`] / [`Settings::key_problems`]
/// and keeps its default.
pub fn parse(text: &str) -> Result<Settings, String> {
    let table: toml::Table = text.parse().map_err(|e: toml::de::Error| e.to_string())?;
    let mut settings = Settings::default();
    if let Some(theme) = table.get("theme") {
        apply_theme(&mut settings, theme)?;
    }
    if let Some(font) = table.get("font") {
        apply_font(&mut settings, font)?;
    }
    if let Some(editor) = table.get("editor") {
        apply_editor(&mut settings, editor)?;
    }
    if let Some(keys) = table.get("keys") {
        apply_keys(&mut settings, keys);
    }
    Ok(settings)
}

fn apply_theme(settings: &mut Settings, theme: &toml::Value) -> Result<(), String> {
    let theme = theme
        .as_table()
        .ok_or("[theme] must be a table".to_owned())?;
    let name = match theme.get("name") {
        None => None,
        Some(toml::Value::String(s)) if !s.trim().is_empty() => Some(s.trim()),
        Some(_) => return Err("theme.name must be a theme name".to_owned()),
    };
    let path = match theme.get("path") {
        None => None,
        Some(toml::Value::String(s)) if !s.trim().is_empty() => Some(s.trim()),
        Some(_) => return Err("theme.path must be a file path".to_owned()),
    };
    if let Some(path) = path {
        settings.theme = ThemePreference::File(PathBuf::from(path));
        return Ok(());
    }
    if let Some(name) = name {
        settings.theme = if name.eq_ignore_ascii_case("auto") {
            ThemePreference::Auto
        } else if name.eq_ignore_ascii_case("dark") {
            ThemePreference::Dark
        } else if name.eq_ignore_ascii_case("light") {
            ThemePreference::Light
        } else if let Some(bundled) = BundledTheme::parse(name) {
            ThemePreference::Bundled(bundled)
        } else {
            let bundled = BundledTheme::ALL
                .iter()
                .map(|t| t.slug())
                .collect::<Vec<_>>()
                .join(", ");
            settings.theme_problems.push(format!(
                "Unknown theme {name:?}; available themes: auto, dark, light, {bundled} (falling back to auto)"
            ));
            ThemePreference::Auto
        };
    }
    Ok(())
}

pub fn resolve_theme_path(path: &Path, config_file: Option<&Path>, home: Option<&Path>) -> PathBuf {
    if let Ok(rest) = path.strip_prefix("~") {
        return match home {
            Some(home) if rest.as_os_str().is_empty() => home.to_path_buf(),
            Some(home) => home.join(rest),
            None => path.to_path_buf(),
        };
    }
    if path.is_relative()
        && let Some(parent) = config_file.and_then(Path::parent)
        && !parent.as_os_str().is_empty()
    {
        return parent.join(path);
    }
    path.to_path_buf()
}

fn apply_editor(settings: &mut Settings, editor: &toml::Value) -> Result<(), String> {
    let editor = editor
        .as_table()
        .ok_or("[editor] must be a table".to_owned())?;
    if let Some(value) = editor.get("autosave") {
        settings.autosave = value
            .as_bool()
            .ok_or("editor.autosave must be a boolean".to_owned())?;
    }
    if let Some(value) = editor.get("format_tables_on_leave") {
        settings.format_tables_on_leave = value
            .as_bool()
            .ok_or("editor.format_tables_on_leave must be a boolean".to_owned())?;
    }
    if let Some(value) = editor.get("reload") {
        settings.reload = match value.as_str() {
            Some("auto") => ReloadMode::Auto,
            Some("ask") => ReloadMode::Ask,
            _ => return Err("editor.reload must be \"auto\" or \"ask\"".to_owned()),
        };
    }
    Ok(())
}

fn apply_font(settings: &mut Settings, font: &toml::Value) -> Result<(), String> {
    let font = font.as_table().ok_or("[font] must be a table".to_owned())?;
    let name = |key: &str| -> Result<Option<String>, String> {
        match font.get(key) {
            None => Ok(None),
            Some(toml::Value::String(s)) if !s.trim().is_empty() => Ok(Some(s.trim().to_owned())),
            Some(_) => Err(format!("font.{key} must be a font name")),
        }
    };
    let size = |key: &str| -> Result<Option<f32>, String> {
        let value = match font.get(key) {
            None => return Ok(None),
            Some(toml::Value::Integer(n)) => *n as f64,
            Some(toml::Value::Float(f)) => *f,
            Some(_) => return Err(format!("font.{key} must be a number")),
        };
        if !value.is_finite() {
            return Err(format!("font.{key} must be a finite number"));
        }
        Ok(Some(
            value.clamp(f64::from(*SIZES.start()), f64::from(*SIZES.end())) as f32,
        ))
    };
    settings.code_font = name("code")?;
    settings.text_font = name("text")?;
    settings.code_size = size("code_size")?;
    settings.text_size = size("text_size")?;
    Ok(())
}

/// A chord string, or a list of them. A wrong type names the key and leaves
/// that action out, so it keeps its default.
fn chord_list(name: &str, value: &toml::Value) -> Result<Vec<String>, String> {
    let bad = || format!("keys.{name} must be a chord or a list of chords");
    match value {
        toml::Value::String(text) => Ok(vec![text.clone()]),
        toml::Value::Array(items) => items
            .iter()
            .map(|item| item.as_str().map(str::to_owned).ok_or_else(bad))
            .collect(),
        _ => Err(bad()),
    }
}

fn apply_keys(settings: &mut Settings, keys: &toml::Value) {
    let Some(table) = keys.as_table() else {
        settings
            .key_problems
            .push("[keys] must be a table".to_owned());
        return;
    };
    let mut entries = Vec::new();
    for (name, value) in table {
        match chord_list(name, value) {
            Ok(chords) => entries.push((name.clone(), chords)),
            Err(problem) => settings.key_problems.push(problem),
        }
    }
    let applied = KeyMap::apply(&entries);
    settings.keys = applied.map;
    settings.key_problems.extend(applied.errors);
    settings.key_problems.extend(applied.warnings);
}

/// The bindings `--list-keys` prints, and the problems that go to stderr.
/// `Ok(None)` is a missing file: the defaults, and nothing to report.
pub fn list_keys_from(read: Result<Option<String>, String>) -> (String, Vec<String>) {
    match read {
        Ok(None) => (KeyMap::builtin().to_toml(), Vec::new()),
        Err(error) => (
            KeyMap::builtin().to_toml(),
            vec![format!(
                "Couldn't read config.toml: {error} (keeping the defaults)"
            )],
        ),
        Ok(Some(text)) => match parse(&text) {
            Ok(settings) => (settings.keys.to_toml(), settings.key_problems),
            Err(error) => (
                KeyMap::builtin().to_toml(),
                vec![format!(
                    "Couldn't read config.toml: {error} (keeping the defaults)"
                )],
            ),
        },
    }
}

/// Reads the settings file and lists the bindings that would apply.
pub fn list_keys() -> (String, Vec<String>) {
    let Some(path) = config_path() else {
        return list_keys_from(Ok(None));
    };
    let read = match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    };
    list_keys_from(read)
}

pub fn config_path() -> Option<PathBuf> {
    config_home().map(|c| c.join("inkmark/config.toml"))
}

/// The file `omarchy font set` (and other font tools) write; a change means
/// the system fonts may have changed.
pub fn fontconfig_path() -> Option<PathBuf> {
    config_home().map(|c| c.join("fontconfig/fonts.conf"))
}

fn config_home() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
}

/// The family fontconfig picks for `alias` (`monospace`, `sans-serif`), as
/// `omarchy font current` asks it. `None` without fontconfig's tools.
pub fn system_font(alias: &str) -> Option<String> {
    let out = std::process::Command::new("fc-match")
        .args([alias, "-f", "%{family}"])
        .output()
        .ok()?;
    let families = String::from_utf8(out.stdout).ok()?;
    // "JetBrainsMono Nerd Font,JetBrainsMono NF": the first name.
    let first = families.split(',').next()?.trim();
    (out.status.success() && !first.is_empty()).then(|| first.to_owned())
}

/// Modification times of the files fonts depend on, to notice a change.
pub fn stamps(paths: &[Option<PathBuf>]) -> Vec<Option<SystemTime>> {
    paths
        .iter()
        .map(|p| {
            p.as_deref()
                .and_then(|p: &Path| std::fs::metadata(p).ok())
                .and_then(|m| m.modified().ok())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn font_settings_parse() {
        assert_eq!(parse("").unwrap(), Settings::default());
        let s = parse(
            "[font]\ncode = \"JetBrains Mono\"\ntext = \" Inter \"\ncode_size = 13\ntext_size = 17.5\nfuture = true\n",
        )
        .unwrap();
        assert_eq!(s.code_font.as_deref(), Some("JetBrains Mono"));
        assert_eq!(s.text_font.as_deref(), Some("Inter"));
        assert_eq!(s.code_size, Some(13.0));
        assert_eq!(s.text_size, Some(17.5));
        assert_eq!(
            parse("[font]\ncode_size = 400").unwrap().code_size,
            Some(72.0)
        );
        assert!(parse("[font]\ncode = 3").unwrap_err().contains("font.code"));
        assert!(
            parse("[font]\ntext_size = \"big\"")
                .unwrap_err()
                .contains("text_size")
        );
        assert!(parse("font = 1").is_err());
        assert!(parse("[font").is_err());
        // Other tables are for later.
        assert_eq!(parse("[editor]\ntab = 4\n").unwrap(), Settings::default());
    }

    #[test]
    fn non_finite_font_sizes_are_rejected() {
        for bad in ["nan", "+nan", "-nan", "inf", "+inf", "-inf"] {
            let err = parse(&format!("[font]\ncode_size = {bad}\n")).unwrap_err();
            assert!(err.contains("font.code_size"), "{bad}: {err}");
            let err = parse(&format!("[font]\ntext_size = {bad}\n")).unwrap_err();
            assert!(err.contains("font.text_size"), "{bad}: {err}");
        }
        let huge = parse("[font]\ncode_size = 1e39\n").unwrap();
        assert_eq!(huge.code_size, Some(*SIZES.end()));
    }

    #[test]
    fn key_bindings_apply_and_a_bad_entry_keeps_its_default() {
        use inkmark_view::keys::Action;

        let settings = parse(
            "[font]\ntext_size = 18\n[keys]\nbold = \"Ctrl+L\"\nitalic = []\ninsert_row_below = [\"Ctrl+Alt+Down\", \"F6\"]\n",
        )
        .unwrap();
        assert_eq!(settings.text_size, Some(18.0));
        assert!(
            settings.key_problems.is_empty(),
            "{:?}",
            settings.key_problems
        );
        assert_eq!(settings.keys.shortcut_text(Action::Bold), "Ctrl+L");
        assert!(settings.keys.chords(Action::Italic).is_empty());
        assert_eq!(
            settings.keys.shortcut_text(Action::InsertRowBelow),
            "Ctrl+Alt+Down, F6"
        );
        assert_eq!(settings.keys.shortcut_text(Action::Save), "Ctrl+S");

        // A bad chord, an unknown action, a shared chord, and a wrong type
        // are reported. The font still applies, and those actions stay put.
        let settings = parse(
            "[font]\ncode_size = 15\n[keys]\nbold = \"nope\"\nnope = \"Ctrl+Q\"\nitalic = \"Ctrl+K\"\nlink = 1\n",
        )
        .unwrap();
        assert_eq!(settings.code_size, Some(15.0));
        let problems = settings.key_problems.join("\n");
        assert!(problems.contains("keys.bold"), "{problems}");
        assert!(problems.contains("Unknown key action"), "{problems}");
        assert!(problems.contains("keys.link"), "{problems}");
        assert!(problems.contains("keys.italic"), "{problems}");
        assert_eq!(settings.keys.shortcut_text(Action::Bold), "Ctrl+B");
        assert_eq!(settings.keys.shortcut_text(Action::Italic), "Ctrl+I");
        assert_eq!(settings.keys.shortcut_text(Action::Link), "Ctrl+K");

        // `keys` at the root, not a key of [font].
        let settings = parse("keys = true\n[font]\ntext_size = 19\n").unwrap();
        assert_eq!(settings.text_size, Some(19.0));
        assert_eq!(
            settings.key_problems,
            vec!["[keys] must be a table".to_owned()]
        );
        assert_eq!(settings.keys, KeyMap::builtin());

        // A desktop chord is kept, and the banner can warn about it.
        let settings = parse("[keys]\nbold = \"Ctrl+Alt+Delete\"\n").unwrap();
        assert_eq!(settings.keys.shortcut_text(Action::Bold), "Ctrl+Alt+Delete");
        assert!(
            settings
                .key_problems
                .iter()
                .any(|p| p.contains("closes all windows")),
            "{:?}",
            settings.key_problems
        );
    }

    #[test]
    fn listed_keys_are_the_effective_bindings() {
        let (text, problems) = list_keys_from(Ok(None));
        assert!(problems.is_empty());
        assert_eq!(parse(&text).unwrap().keys, KeyMap::builtin());

        let (text, problems) = list_keys_from(Ok(Some("[keys]\nbold = \"Ctrl+L\"\n".into())));
        assert!(problems.is_empty(), "{problems:?}");
        assert!(text.contains("bold = \"Ctrl+L\""));
        assert!(text.contains("italic = \"Ctrl+I\""));
        assert!(!text.contains("bold = \"Ctrl+B\""));

        let (text, problems) = list_keys_from(Ok(Some("[keys]\nbold = []\n".into())));
        assert!(text.contains("bold = []"));
        assert!(problems.is_empty());

        let (_, problems) = list_keys_from(Ok(Some("[keys]\nbold = \"nope\"\n".into())));
        assert!(problems.iter().any(|p| p.contains("keys.bold")));

        let (text, problems) = list_keys_from(Ok(Some("[keys".into())));
        assert_eq!(parse(&text).unwrap().keys, KeyMap::builtin());
        assert!(problems.iter().any(|p| p.contains("keeping the defaults")));

        let (text, problems) = list_keys_from(Err("permission denied".into()));
        assert_eq!(parse(&text).unwrap().keys, KeyMap::builtin());
        assert!(problems[0].contains("permission denied"));
    }

    #[test]
    fn editor_settings_parse() {
        assert!(!Settings::default().format_tables_on_leave);
        assert!(!parse("").unwrap().format_tables_on_leave);

        let enabled = parse("[editor]\nformat_tables_on_leave = true\n").unwrap();
        assert!(enabled.format_tables_on_leave);

        let disabled = parse("[editor]\nformat_tables_on_leave = false\n").unwrap();
        assert!(!disabled.format_tables_on_leave);

        let unknown = parse("[editor]\nfuture_flag = 42\n").unwrap();
        assert!(!unknown.format_tables_on_leave);

        assert_eq!(
            parse("editor = 1\n").unwrap_err(),
            "[editor] must be a table"
        );
        assert_eq!(
            parse("[editor]\nformat_tables_on_leave = \"yes\"\n").unwrap_err(),
            "editor.format_tables_on_leave must be a boolean"
        );
    }

    #[test]
    fn editor_autosave_setting_parses() {
        assert!(!Settings::default().autosave);
        assert!(!parse("").unwrap().autosave);

        let enabled = parse("[editor]\nautosave = true\n").unwrap();
        assert!(enabled.autosave);

        let disabled = parse("[editor]\nautosave = false\n").unwrap();
        assert!(!disabled.autosave);

        for bad in [
            "[editor]\nautosave = \"yes\"\n",
            "[editor]\nautosave = 1\n",
            "[editor]\nautosave = []\n",
        ] {
            assert_eq!(
                parse(bad).unwrap_err(),
                "editor.autosave must be a boolean",
                "{bad}"
            );
        }
    }

    #[test]
    fn editor_reload_setting_parses() {
        assert_eq!(Settings::default().reload, ReloadMode::Auto);
        assert_eq!(parse("").unwrap().reload, ReloadMode::Auto);
        assert_eq!(
            parse("[editor]\nreload = \"auto\"\n").unwrap().reload,
            ReloadMode::Auto
        );
        assert_eq!(
            parse("[editor]\nreload = \"ask\"\n").unwrap().reload,
            ReloadMode::Ask
        );

        for bad in [
            "[editor]\nreload = true\n",
            "[editor]\nreload = 1\n",
            "[editor]\nreload = \"never\"\n",
        ] {
            let err = parse(bad).unwrap_err();
            assert!(err.contains("editor.reload"), "{bad}: {err}");
            assert_eq!(err, "editor.reload must be \"auto\" or \"ask\"");
        }
    }

    #[test]
    fn default_config_template_parses_to_defaults() {
        let settings = parse(DEFAULT_CONFIG_TEMPLATE).unwrap();
        assert_eq!(settings, Settings::default());
        assert!(settings.theme_problems.is_empty());
        assert!(settings.key_problems.is_empty());
    }

    #[test]
    fn theme_settings_parse_names_and_paths() {
        let unset = parse("").unwrap();
        assert_eq!(unset.theme, ThemePreference::Auto);
        assert!(unset.theme_problems.is_empty());

        for (raw, expected) in [
            ("auto", ThemePreference::Auto),
            ("  AUTO  ", ThemePreference::Auto),
            ("dark", ThemePreference::Dark),
            ("Dark", ThemePreference::Dark),
            ("light", ThemePreference::Light),
            ("LIGHT", ThemePreference::Light),
            (
                "tokyo-night",
                ThemePreference::Bundled(BundledTheme::TokyoNight),
            ),
            (
                "Tokyo Night",
                ThemePreference::Bundled(BundledTheme::TokyoNight),
            ),
            (
                "tokyo_night",
                ThemePreference::Bundled(BundledTheme::TokyoNight),
            ),
            (
                "catppuccin-mocha",
                ThemePreference::Bundled(BundledTheme::CatppuccinMocha),
            ),
            (
                "Catppuccin Latte",
                ThemePreference::Bundled(BundledTheme::CatppuccinLatte),
            ),
            (
                "gruvbox_dark",
                ThemePreference::Bundled(BundledTheme::GruvboxDark),
            ),
            ("nord", ThemePreference::Bundled(BundledTheme::Nord)),
            (
                "Rose Pine",
                ThemePreference::Bundled(BundledTheme::RosePine),
            ),
        ] {
            let s = parse(&format!("[theme]\nname = {raw:?}\n")).unwrap();
            assert_eq!(s.theme, expected, "raw={raw:?}");
            assert!(
                s.theme_problems.is_empty(),
                "raw={raw:?}: {:?}",
                s.theme_problems
            );
        }

        let by_path = parse("[theme]\npath = \"  ~/themes/my.toml  \"\n").unwrap();
        assert_eq!(
            by_path.theme,
            ThemePreference::File(PathBuf::from("~/themes/my.toml"))
        );
        assert!(by_path.theme_problems.is_empty());

        let both = parse("[theme]\nname = \"nope\"\npath = \"/tmp/colors.toml\"\n").unwrap();
        assert_eq!(
            both.theme,
            ThemePreference::File(PathBuf::from("/tmp/colors.toml"))
        );
        assert!(both.theme_problems.is_empty(), "{:?}", both.theme_problems);
    }

    #[test]
    fn unknown_theme_name_warns_and_keeps_other_settings() {
        use inkmark_view::keys::Action;

        let settings = parse(
            "[theme]\nname = \"solarized\"\n\n[font]\ncode_size = 15\n\n[editor]\nreload = \"ask\"\n\n[keys]\nbold = \"Ctrl+L\"\n",
        )
        .unwrap();
        assert_eq!(settings.theme, ThemePreference::Auto);
        assert_eq!(settings.theme_problems.len(), 1);
        let warning = &settings.theme_problems[0];
        assert!(warning.contains("solarized"), "{warning}");
        assert!(warning.contains("tokyo-night"), "{warning}");
        assert!(warning.contains("rose-pine"), "{warning}");
        assert!(warning.contains("auto"), "{warning}");
        assert_eq!(settings.code_size, Some(15.0));
        assert_eq!(settings.reload, ReloadMode::Ask);
        assert_eq!(settings.keys.shortcut_text(Action::Bold), "Ctrl+L");
        assert!(settings.key_problems.is_empty());
    }

    #[test]
    fn invalid_theme_types_fail_parse_naming_the_key() {
        assert_eq!(parse("theme = 1\n").unwrap_err(), "[theme] must be a table");
        for bad in [
            "[theme]\nname = 123\n",
            "[theme]\nname = \"\"\n",
            "[theme]\nname = \"   \"\n",
        ] {
            let err = parse(bad).unwrap_err();
            assert!(err.contains("theme.name"), "{bad}: {err}");
        }
        for bad in [
            "[theme]\npath = true\n",
            "[theme]\npath = \"\"\n",
            "[theme]\npath = \"   \"\n",
        ] {
            let err = parse(bad).unwrap_err();
            assert!(err.contains("theme.path"), "{bad}: {err}");
        }
    }

    #[test]
    fn resolve_theme_path_expands_tilde_and_relative_paths() {
        let cfg = Path::new("/home/alice/.config/inkmark/config.toml");
        let home = Path::new("/home/alice");

        assert_eq!(
            resolve_theme_path(Path::new("/etc/inkmark/colors.toml"), Some(cfg), Some(home)),
            PathBuf::from("/etc/inkmark/colors.toml")
        );
        assert_eq!(
            resolve_theme_path(Path::new("~/themes/colors.toml"), Some(cfg), Some(home)),
            PathBuf::from("/home/alice/themes/colors.toml")
        );
        assert_eq!(
            resolve_theme_path(Path::new("~"), Some(cfg), Some(home)),
            PathBuf::from("/home/alice")
        );
        assert_eq!(
            resolve_theme_path(Path::new("~/themes/colors.toml"), Some(cfg), None),
            PathBuf::from("~/themes/colors.toml")
        );
        assert_eq!(
            resolve_theme_path(Path::new("themes/colors.toml"), Some(cfg), Some(home)),
            PathBuf::from("/home/alice/.config/inkmark/themes/colors.toml")
        );
        assert_eq!(
            resolve_theme_path(Path::new("themes/colors.toml"), None, Some(home)),
            PathBuf::from("themes/colors.toml")
        );
        assert_eq!(
            resolve_theme_path(
                Path::new("themes/colors.toml"),
                Some(Path::new("config.toml")),
                Some(home),
            ),
            PathBuf::from("themes/colors.toml")
        );
    }

    #[test]
    fn ensure_config_file_creates_once_and_preserves_existing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir
            .path()
            .join("nested")
            .join("inkmark")
            .join("config.toml");

        ensure_config_file(&path).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            DEFAULT_CONFIG_TEMPLATE
        );

        let custom = "[editor]\nreload = \"ask\"\n";
        std::fs::write(&path, custom).unwrap();
        ensure_config_file(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), custom);
    }

    #[cfg(unix)]
    #[test]
    fn ensure_config_file_rejects_dangling_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("missing.toml");
        let link = dir.path().join("config.toml");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let err = ensure_config_file(&link).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(!target.exists());
        assert!(std::fs::symlink_metadata(&link).is_ok());
    }
}
