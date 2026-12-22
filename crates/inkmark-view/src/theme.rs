//! Colors shared by the panes, the sidebar and the app chrome.
//!
//! A [`Theme`] lives in the egui context (see [`current`] / [`set`]), so each
//! window, and each test, has its own. The panes read it at the start of
//! every frame; shaped text is cached without colors, so switching themes
//! needs no relayout.

use std::sync::Arc;

use egui::Color32;
use inkmark_parse::{Span, SpanKind, Style, Syntax};

#[derive(Clone, Debug, PartialEq)]
pub struct Theme {
    /// Dark (light text on a dark background) or light.
    pub dark: bool,

    // Panes.
    pub background: Color32,
    pub text: Color32,
    pub selection: Color32,
    pub caret: Color32,
    pub scroll_track: Color32,
    pub scroll_thumb: Color32,

    // Markdown, in both panes.
    /// Revealed or code-pane syntax: `#`, `**`, list markers, fences.
    pub markup: Color32,
    pub link_markup: Color32,
    pub heading: Color32,
    pub code: Color32,
    pub link: Color32,
    pub html: Color32,
    pub strong: Color32,
    pub emphasis: Color32,
    pub quote: Color32,
    pub struck: Color32,
    pub task_open: Color32,
    pub task_done: Color32,
    pub entity: Color32,

    // Syntax highlighting (fenced code blocks and plain-text/source tabs).
    pub syn_keyword: Color32,
    pub syn_string: Color32,
    pub syn_comment: Color32,
    pub syn_number: Color32,
    pub syn_type: Color32,
    pub syn_function: Color32,
    pub syn_property: Color32,
    pub syn_punctuation: Color32,

    // Live-pane decorations.
    pub code_background: Color32,
    pub quote_bar: Color32,
    pub rule: Color32,
    pub list_marker: Color32,
    pub checkbox_done: Color32,

    // Minimaps.
    pub mini_background: Color32,
    pub mini_text: Color32,
    pub mini_heading: Color32,
    pub mini_code: Color32,
    pub mini_code_background: Color32,
    pub mini_viewport: Color32,
    pub mini_viewport_hover: Color32,
    pub mini_viewport_edge: Color32,

    // Change marks (gutter).
    pub change_added: Color32,
    pub change_modified: Color32,
    pub change_deleted: Color32,

    // Sidebar and chrome.
    /// The open file's row in the sidebar (the selected row uses `selection`).
    pub current_row: Color32,
    /// Lines between the sidebar and the panes, and between the panes.
    pub divider: Color32,
    pub error: Color32,
    pub hint: Color32,
}

impl Theme {
    /// The original inkmark colors.
    pub fn dark() -> Self {
        Self {
            dark: true,
            background: Color32::from_rgb(22, 22, 26),
            text: Color32::from_gray(212),
            selection: Color32::from_rgba_premultiplied(38, 60, 98, 120),
            caret: Color32::from_rgb(120, 170, 255),
            scroll_track: Color32::from_gray(28),
            scroll_thumb: Color32::from_gray(80),
            markup: Color32::from_rgb(105, 115, 135),
            link_markup: Color32::from_rgb(85, 135, 145),
            heading: Color32::from_rgb(130, 180, 255),
            code: Color32::from_rgb(150, 200, 140),
            link: Color32::from_rgb(110, 170, 230),
            html: Color32::from_rgb(220, 150, 100),
            strong: Color32::from_gray(245),
            emphasis: Color32::from_rgb(220, 200, 150),
            quote: Color32::from_gray(160),
            struck: Color32::from_gray(125),
            task_open: Color32::from_rgb(215, 180, 110),
            task_done: Color32::from_rgb(130, 190, 120),
            entity: Color32::from_rgb(200, 150, 220),
            syn_keyword: Color32::from_rgb(200, 150, 225),
            syn_string: Color32::from_rgb(150, 200, 140),
            syn_comment: Color32::from_rgb(120, 130, 148),
            syn_number: Color32::from_rgb(225, 160, 110),
            syn_type: Color32::from_rgb(225, 200, 135),
            syn_function: Color32::from_rgb(120, 175, 240),
            syn_property: Color32::from_rgb(120, 195, 205),
            syn_punctuation: Color32::from_rgb(145, 155, 170),
            code_background: Color32::from_rgb(30, 31, 38),
            quote_bar: Color32::from_gray(70),
            rule: Color32::from_gray(70),
            list_marker: Color32::from_gray(140),
            checkbox_done: Color32::from_rgb(110, 165, 105),
            mini_background: Color32::from_rgb(19, 19, 23),
            mini_text: Color32::from_gray(95),
            mini_heading: Color32::from_rgb(90, 130, 190),
            mini_code: Color32::from_rgb(95, 135, 90),
            mini_code_background: Color32::from_rgb(34, 36, 46),
            mini_viewport: Color32::from_rgba_premultiplied(18, 18, 18, 18),
            mini_viewport_hover: Color32::from_rgba_premultiplied(30, 30, 30, 30),
            mini_viewport_edge: Color32::from_rgba_premultiplied(40, 40, 40, 40),
            change_added: Color32::from_rgb(115, 195, 115),
            change_modified: Color32::from_rgb(225, 190, 100),
            change_deleted: Color32::from_rgb(235, 115, 105),
            current_row: Color32::from_rgb(32, 40, 54),
            divider: Color32::from_gray(40),
            error: Color32::from_rgb(255, 140, 120),
            hint: Color32::from_rgb(230, 200, 120),
        }
    }

    /// Dark text on paper white, for light desktops.
    pub fn light() -> Self {
        Self {
            dark: false,
            background: Color32::from_rgb(250, 250, 248),
            text: Color32::from_rgb(36, 41, 47),
            selection: Color32::from_rgba_unmultiplied(80, 140, 240, 70),
            caret: Color32::from_rgb(30, 100, 220),
            scroll_track: Color32::from_gray(238),
            scroll_thumb: Color32::from_gray(190),
            markup: Color32::from_rgb(110, 118, 130),
            link_markup: Color32::from_rgb(60, 115, 125),
            heading: Color32::from_rgb(25, 90, 180),
            code: Color32::from_rgb(35, 115, 45),
            link: Color32::from_rgb(20, 100, 200),
            html: Color32::from_rgb(170, 80, 20),
            strong: Color32::from_gray(15),
            emphasis: Color32::from_rgb(125, 85, 15),
            quote: Color32::from_gray(85),
            struck: Color32::from_gray(120),
            task_open: Color32::from_rgb(160, 105, 10),
            task_done: Color32::from_rgb(35, 130, 55),
            entity: Color32::from_rgb(135, 65, 165),
            syn_keyword: Color32::from_rgb(135, 55, 165),
            syn_string: Color32::from_rgb(30, 115, 45),
            syn_comment: Color32::from_rgb(110, 118, 130),
            syn_number: Color32::from_rgb(175, 80, 20),
            syn_type: Color32::from_rgb(135, 90, 15),
            syn_function: Color32::from_rgb(20, 95, 195),
            syn_property: Color32::from_rgb(20, 115, 125),
            syn_punctuation: Color32::from_rgb(95, 105, 118),
            code_background: Color32::from_rgb(238, 238, 233),
            quote_bar: Color32::from_gray(200),
            rule: Color32::from_gray(205),
            list_marker: Color32::from_gray(115),
            checkbox_done: Color32::from_rgb(55, 145, 75),
            mini_background: Color32::from_rgb(243, 243, 240),
            mini_text: Color32::from_gray(170),
            mini_heading: Color32::from_rgb(120, 160, 215),
            mini_code: Color32::from_rgb(130, 175, 130),
            mini_code_background: Color32::from_rgb(230, 230, 225),
            mini_viewport: Color32::from_rgba_unmultiplied(0, 0, 0, 14),
            mini_viewport_hover: Color32::from_rgba_unmultiplied(0, 0, 0, 24),
            mini_viewport_edge: Color32::from_rgba_unmultiplied(0, 0, 0, 40),
            change_added: Color32::from_rgb(40, 135, 55),
            change_modified: Color32::from_rgb(175, 115, 10),
            change_deleted: Color32::from_rgb(195, 50, 40),
            current_row: Color32::from_rgb(226, 233, 245),
            divider: Color32::from_gray(218),
            error: Color32::from_rgb(185, 45, 35),
            hint: Color32::from_rgb(140, 95, 0),
        }
    }

    /// Code-pane color for a span, or `None` for the default text color.
    pub fn code_color(&self, span: &Span) -> Option<Color32> {
        match &span.kind {
            SpanKind::Syntax(Syntax::TaskMarker(true)) => Some(self.task_done),
            SpanKind::Syntax(Syntax::TaskMarker(false)) => Some(self.task_open),
            SpanKind::Syntax(Syntax::LinkMarkup) => Some(self.link_markup),
            SpanKind::Syntax(_) => Some(self.markup),
            SpanKind::Replaced(_) if span.style.contains(Style::FOOTNOTE) => Some(self.link),
            SpanKind::Replaced(_) if !span.style.contains(Style::CODE_BLOCK) => Some(self.entity),
            SpanKind::Text | SpanKind::Replaced(_) => self.text_color(span.style),
            SpanKind::SoftBreak | SpanKind::Whitespace => None,
        }
    }

    fn text_color(&self, style: Style) -> Option<Color32> {
        // Most specific first.
        [
            (Style::STRIKE, self.struck),
            (Style::CODE, self.code),
            (Style::CODE_BLOCK, self.code),
            (Style::FRONTMATTER, self.code),
            (Style::HTML, self.html),
            (Style::HEADING, self.heading),
            (Style::LINK, self.link),
            (Style::FOOTNOTE, self.link),
            (Style::IMAGE, self.link),
            (Style::STRONG, self.strong),
            (Style::TABLE_HEAD, self.strong),
            (Style::EMPHASIS, self.emphasis),
            (Style::QUOTE, self.quote),
        ]
        .into_iter()
        .find(|(s, _)| style.contains(*s))
        .map(|(_, c)| c)
    }

    /// Color of revealed syntax in the live view.
    pub fn syntax_color(&self, span: &Span) -> Color32 {
        match span.kind {
            SpanKind::Syntax(Syntax::LinkMarkup) => self.link_markup,
            _ => self.markup,
        }
    }

    /// Live-view color for rendered text, or `None` for the default.
    pub fn live_color(&self, span: &Span) -> Option<Color32> {
        self.text_color(span.style)
    }

    /// egui's own widgets (buttons, dialogs, the sidebar's header) to match.
    pub fn visuals(&self) -> egui::Visuals {
        let mut v = if self.dark {
            egui::Visuals::dark()
        } else {
            egui::Visuals::light()
        };
        v.panel_fill = self.background;
        v.window_fill = self.code_background;
        v.extreme_bg_color = self.code_background;
        v.faint_bg_color = self.mini_background;
        v.hyperlink_color = self.link;
        v.selection.bg_fill = self.selection;
        v.selection.stroke.color = self.text;
        v.widgets.noninteractive.fg_stroke.color = self.text;
        v.widgets.noninteractive.bg_stroke.color = self.divider;
        v.window_stroke.color = self.divider;
        v.text_cursor.stroke.color = self.caret;
        v
    }
}

/// A desktop color scheme in Omarchy's `colors.toml` terms: the colors
/// inkmark maps onto its roles. Missing ones fall back to the built-in theme
/// of the same `dark`ness.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Palette {
    pub dark: bool,
    pub background: Option<Color32>,
    pub foreground: Option<Color32>,
    pub bright_foreground: Option<Color32>,
    pub accent: Option<Color32>,
    pub selection: Option<Color32>,
    pub muted: Option<Color32>,
    pub red: Option<Color32>,
    pub green: Option<Color32>,
    pub yellow: Option<Color32>,
    pub orange: Option<Color32>,
    pub blue: Option<Color32>,
    pub cyan: Option<Color32>,
    pub magenta: Option<Color32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BundledTheme {
    TokyoNight,
    CatppuccinMocha,
    CatppuccinLatte,
    GruvboxDark,
    Nord,
    RosePine,
}

impl BundledTheme {
    pub const ALL: &'static [Self] = &[
        Self::TokyoNight,
        Self::CatppuccinMocha,
        Self::CatppuccinLatte,
        Self::GruvboxDark,
        Self::Nord,
        Self::RosePine,
    ];

    pub const fn slug(self) -> &'static str {
        match self {
            Self::TokyoNight => "tokyo-night",
            Self::CatppuccinMocha => "catppuccin-mocha",
            Self::CatppuccinLatte => "catppuccin-latte",
            Self::GruvboxDark => "gruvbox-dark",
            Self::Nord => "nord",
            Self::RosePine => "rose-pine",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        let mut normalized = String::with_capacity(name.len());
        let mut prev_sep = false;
        for ch in name.trim().chars() {
            if ch.is_ascii_whitespace() || ch == '_' || ch == '-' {
                if !prev_sep {
                    normalized.push('-');
                    prev_sep = true;
                }
            } else {
                normalized.push(ch.to_ascii_lowercase());
                prev_sep = false;
            }
        }
        Self::ALL
            .iter()
            .copied()
            .find(|theme| theme.slug() == normalized)
    }

    pub fn palette(self) -> Palette {
        let rgb = |r, g, b| Some(Color32::from_rgb(r, g, b));
        match self {
            Self::TokyoNight => Palette {
                dark: true,
                background: rgb(0x1a, 0x1b, 0x26),
                foreground: rgb(0xa9, 0xb1, 0xd6),
                bright_foreground: rgb(0xc0, 0xca, 0xf5),
                accent: rgb(0x7a, 0xa2, 0xf7),
                selection: rgb(0x29, 0x2e, 0x42),
                muted: rgb(0x56, 0x5f, 0x89),
                red: rgb(0xf7, 0x76, 0x8e),
                green: rgb(0x9e, 0xce, 0x6a),
                yellow: rgb(0xe0, 0xaf, 0x68),
                orange: rgb(0xff, 0x9e, 0x64),
                blue: rgb(0x7a, 0xa2, 0xf7),
                cyan: rgb(0x7d, 0xcf, 0xff),
                magenta: rgb(0xbb, 0x9a, 0xf7),
            },
            Self::CatppuccinMocha => Palette {
                dark: true,
                background: rgb(0x1e, 0x1e, 0x2e),
                foreground: rgb(0xcd, 0xd6, 0xf4),
                bright_foreground: rgb(0xcd, 0xd6, 0xf4),
                accent: rgb(0x89, 0xb4, 0xfa),
                selection: rgb(0x45, 0x47, 0x5a),
                muted: rgb(0x6c, 0x70, 0x86),
                red: rgb(0xf3, 0x8b, 0xa8),
                green: rgb(0xa6, 0xe3, 0xa1),
                yellow: rgb(0xf9, 0xe2, 0xaf),
                orange: rgb(0xfa, 0xb3, 0x87),
                blue: rgb(0x89, 0xb4, 0xfa),
                cyan: rgb(0x94, 0xe2, 0xd5),
                magenta: rgb(0xcb, 0xa6, 0xf7),
            },
            Self::CatppuccinLatte => Palette {
                dark: false,
                background: rgb(0xef, 0xf1, 0xf5),
                foreground: rgb(0x4c, 0x4f, 0x69),
                bright_foreground: rgb(0x4c, 0x4f, 0x69),
                accent: rgb(0x1e, 0x66, 0xf5),
                selection: rgb(0xcc, 0xd0, 0xda),
                muted: rgb(0x9c, 0xa0, 0xb0),
                red: rgb(0xd2, 0x0f, 0x39),
                green: rgb(0x40, 0xa0, 0x2b),
                yellow: rgb(0xdf, 0x8e, 0x1d),
                orange: rgb(0xfe, 0x64, 0x0b),
                blue: rgb(0x1e, 0x66, 0xf5),
                cyan: rgb(0x17, 0x92, 0x99),
                magenta: rgb(0x88, 0x39, 0xef),
            },
            Self::GruvboxDark => Palette {
                dark: true,
                background: rgb(0x28, 0x28, 0x28),
                foreground: rgb(0xeb, 0xdb, 0xb2),
                bright_foreground: rgb(0xfb, 0xf1, 0xc7),
                accent: rgb(0x83, 0xa5, 0x98),
                selection: rgb(0x50, 0x49, 0x45),
                muted: rgb(0x92, 0x83, 0x74),
                red: rgb(0xfb, 0x49, 0x34),
                green: rgb(0xb8, 0xbb, 0x26),
                yellow: rgb(0xfa, 0xbd, 0x2f),
                orange: rgb(0xfe, 0x80, 0x19),
                blue: rgb(0x83, 0xa5, 0x98),
                cyan: rgb(0x8e, 0xc0, 0x7c),
                magenta: rgb(0xd3, 0x86, 0x9b),
            },
            Self::Nord => Palette {
                dark: true,
                background: rgb(0x2e, 0x34, 0x40),
                foreground: rgb(0xd8, 0xde, 0xe9),
                bright_foreground: rgb(0xec, 0xef, 0xf4),
                accent: rgb(0x88, 0xc0, 0xd0),
                selection: rgb(0x43, 0x4c, 0x5e),
                muted: rgb(0x61, 0x6e, 0x88),
                red: rgb(0xbf, 0x61, 0x6a),
                green: rgb(0xa3, 0xbe, 0x8c),
                yellow: rgb(0xeb, 0xcb, 0x8b),
                orange: rgb(0xd0, 0x87, 0x70),
                blue: rgb(0x81, 0xa1, 0xc1),
                cyan: rgb(0x88, 0xc0, 0xd0),
                magenta: rgb(0xb4, 0x8e, 0xad),
            },
            Self::RosePine => Palette {
                dark: true,
                background: rgb(0x19, 0x17, 0x24),
                foreground: rgb(0xe0, 0xde, 0xf4),
                bright_foreground: rgb(0xe0, 0xde, 0xf4),
                accent: rgb(0xc4, 0xa7, 0xe7),
                selection: rgb(0x40, 0x3d, 0x52),
                muted: rgb(0x6e, 0x6a, 0x86),
                red: rgb(0xeb, 0x6f, 0x92),
                green: rgb(0x31, 0x74, 0x8f),
                yellow: rgb(0xf6, 0xc1, 0x77),
                orange: rgb(0xeb, 0xbc, 0xba),
                blue: rgb(0x9c, 0xcf, 0xd8),
                cyan: rgb(0x9c, 0xcf, 0xd8),
                magenta: rgb(0xc4, 0xa7, 0xe7),
            },
        }
    }

    pub fn theme(self) -> Theme {
        Theme::from_palette(&self.palette())
    }
}

impl Theme {
    /// inkmark's roles in `palette`'s colors. Shades for structure (code
    /// blocks, quote bars, the minimap) are blended from the background and
    /// foreground; any text color too faint on the background is moved
    /// toward the foreground until it reads (4.5:1 for text, 3:1 for
    /// markup), so every palette stays legible.
    pub fn from_palette(p: &Palette) -> Self {
        let base = if p.dark { Self::dark() } else { Self::light() };
        let bg = p.background.unwrap_or(base.background);
        let fg = p.foreground.unwrap_or(base.text);
        let pick = |c: Option<Color32>, fallback: Color32| c.unwrap_or(fallback);
        let accent = pick(p.accent, pick(p.blue, base.caret));
        let shade = |t: f32| mix(bg, fg, t);
        let tint = |c: Color32, t: f32| mix(bg, c, t);
        let code_background = shade(0.06);
        let readable = |c: Color32, min: f32| readable_on(c, &[bg, code_background], fg, min);
        let green = pick(p.green, base.code);
        let yellow = pick(p.yellow, base.emphasis);
        let selection = pick(p.selection, base.selection);
        Self {
            dark: p.dark,
            background: bg,
            text: readable(fg, 4.5),
            // Painted under the text: keep it see-through.
            selection: Color32::from_rgba_unmultiplied(
                selection.r(),
                selection.g(),
                selection.b(),
                170,
            ),
            caret: readable(accent, 3.0),
            scroll_track: shade(0.04),
            scroll_thumb: shade(0.3),
            markup: readable(pick(p.muted, base.markup), 3.0),
            link_markup: readable(pick(p.cyan, base.link_markup), 3.0),
            heading: readable(accent, 4.5),
            code: readable(green, 4.5),
            link: readable(pick(p.blue, accent), 4.5),
            html: readable(pick(p.orange, pick(p.red, base.html)), 4.5),
            strong: readable(pick(p.bright_foreground, fg), 4.5),
            emphasis: readable(yellow, 4.5),
            quote: readable(shade(0.75), 3.0),
            struck: readable(pick(p.muted, shade(0.5)), 3.0),
            task_open: readable(yellow, 3.0),
            task_done: readable(green, 3.0),
            entity: readable(pick(p.magenta, base.entity), 4.5),
            syn_keyword: readable(pick(p.magenta, base.syn_keyword), 4.5),
            syn_string: readable(green, 4.5),
            syn_comment: readable(pick(p.muted, base.syn_comment), 3.0),
            syn_number: readable(pick(p.orange, pick(p.red, base.syn_number)), 4.5),
            syn_type: readable(yellow, 4.5),
            syn_function: readable(pick(p.blue, accent), 4.5),
            syn_property: readable(pick(p.cyan, base.syn_property), 4.5),
            syn_punctuation: readable(pick(p.muted, shade(0.6)), 3.0),
            code_background,
            quote_bar: shade(0.25),
            rule: shade(0.25),
            list_marker: readable(shade(0.55), 3.0),
            checkbox_done: readable(green, 3.0),
            mini_background: shade(0.025),
            mini_text: shade(0.35),
            mini_heading: tint(accent, 0.6),
            mini_code: tint(green, 0.6),
            mini_code_background: shade(0.1),
            mini_viewport: fg.gamma_multiply(0.07),
            mini_viewport_hover: fg.gamma_multiply(0.12),
            mini_viewport_edge: fg.gamma_multiply(0.2),
            change_added: readable(green, 3.0),
            change_modified: readable(yellow, 3.0),
            change_deleted: readable(pick(p.red, base.change_deleted), 3.0),
            current_row: tint(accent, 0.15),
            divider: shade(0.15),
            error: readable(pick(p.red, base.error), 4.5),
            hint: readable(yellow, 3.0),
        }
    }
}

/// `t` of the way from `a` to `b`.
fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let l = |x: u8, y: u8| (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round() as u8;
    Color32::from_rgb(l(a.r(), b.r()), l(a.g(), b.g()), l(a.b(), b.b()))
}

/// `color`, moved toward `toward` (then toward black or white) just far
/// enough to reach `min` contrast on every one of `backgrounds`.
fn readable_on(color: Color32, backgrounds: &[Color32], toward: Color32, min: f32) -> Color32 {
    let ok = |c: Color32| backgrounds.iter().all(|&bg| contrast(c, bg) >= min);
    if ok(color) {
        return color;
    }
    let extreme =
        if contrast(Color32::WHITE, backgrounds[0]) > contrast(Color32::BLACK, backgrounds[0]) {
            Color32::WHITE
        } else {
            Color32::BLACK
        };
    for target in [toward, extreme] {
        for step in 1..=20 {
            let c = mix(color, target, step as f32 / 20.0);
            if ok(c) {
                return c;
            }
        }
    }
    extreme
}

impl Default for Theme {
    fn default() -> Self {
        Self::dark()
    }
}

/// The theme for `ctx` (dark until one is set).
pub fn current(ctx: &egui::Context) -> Arc<Theme> {
    ctx.data(|d| d.get_temp::<Arc<Theme>>(egui::Id::NULL))
        .unwrap_or_else(|| Arc::new(Theme::dark()))
}

/// Uses `theme` for `ctx` from the next frame, egui's widgets included.
pub fn set(ctx: &egui::Context, theme: Theme) {
    // Pin egui's own light/dark choice to ours, so it doesn't switch its
    // widgets back with the system setting.
    ctx.set_theme(if theme.dark {
        egui::Theme::Dark
    } else {
        egui::Theme::Light
    });
    ctx.set_visuals(theme.visuals());
    ctx.data_mut(|d| d.insert_temp(egui::Id::NULL, Arc::new(theme)));
}

/// WCAG contrast ratio between two opaque colors, 1 to 21.
pub fn contrast(a: Color32, b: Color32) -> f32 {
    fn luminance(c: Color32) -> f32 {
        let lin = |v: u8| {
            let v = f32::from(v) / 255.0;
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * lin(c.r()) + 0.7152 * lin(c.g()) + 0.0722 * lin(c.b())
    }
    let (la, lb) = (luminance(a), luminance(b));
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every color text is drawn in, with the contrast it needs on the
    /// background: body text 4.5 (WCAG AA), markup and secondary text 3.
    pub(crate) fn check_readable(t: &Theme) -> Vec<String> {
        let roles = [
            ("text", t.text, 4.5),
            ("heading", t.heading, 4.5),
            ("code", t.code, 4.5),
            ("link", t.link, 4.5),
            ("html", t.html, 4.5),
            ("strong", t.strong, 4.5),
            ("emphasis", t.emphasis, 4.5),
            ("entity", t.entity, 4.5),
            ("quote", t.quote, 3.0),
            ("markup", t.markup, 3.0),
            ("link_markup", t.link_markup, 3.0),
            ("struck", t.struck, 3.0),
            ("task_open", t.task_open, 3.0),
            ("task_done", t.task_done, 3.0),
            ("list_marker", t.list_marker, 3.0),
            ("error", t.error, 4.5),
            ("hint", t.hint, 3.0),
            ("syn_keyword", t.syn_keyword, 4.5),
            ("syn_string", t.syn_string, 4.5),
            ("syn_comment", t.syn_comment, 3.0),
            ("syn_number", t.syn_number, 4.5),
            ("syn_type", t.syn_type, 4.5),
            ("syn_function", t.syn_function, 4.5),
            ("syn_property", t.syn_property, 4.5),
            ("syn_punctuation", t.syn_punctuation, 3.0),
            ("change_added", t.change_added, 3.0),
            ("change_modified", t.change_modified, 3.0),
            ("change_deleted", t.change_deleted, 3.0),
        ];
        let mut failures = Vec::new();
        for (name, color, min) in roles {
            for (bg_name, bg) in [
                ("background", t.background),
                ("code_background", t.code_background),
            ] {
                let c = contrast(color, bg);
                if c < min {
                    failures.push(format!("{name} on {bg_name}: {c:.2} < {min}"));
                }
            }
        }
        failures
    }

    #[test]
    fn the_built_in_themes_are_readable() {
        for (name, theme) in [("dark", Theme::dark()), ("light", Theme::light())] {
            let failures = check_readable(&theme);
            assert!(failures.is_empty(), "{name}: {failures:#?}");
        }
    }

    #[test]
    fn contrast_matches_the_wcag_formula() {
        assert!((contrast(Color32::BLACK, Color32::WHITE) - 21.0).abs() < 0.01);
        assert!((contrast(Color32::WHITE, Color32::WHITE) - 1.0).abs() < 0.01);
    }

    fn hex(s: &str) -> Option<Color32> {
        Color32::from_hex(s).ok()
    }

    #[test]
    fn a_palette_maps_onto_every_role_readably() {
        // A dark palette with a too-dim muted color and a too-dark blue: the
        // mapping lifts them to readable shades rather than using them as is.
        let p = Palette {
            dark: true,
            background: hex("#101418"),
            foreground: hex("#d8dee9"),
            accent: hex("#2a3a8a"),
            muted: hex("#2c333b"),
            green: hex("#a3be8c"),
            yellow: hex("#ebcb8b"),
            red: hex("#bf616a"),
            ..Default::default()
        };
        let t = Theme::from_palette(&p);
        assert!(check_readable(&t).is_empty(), "{:#?}", check_readable(&t));
        assert_eq!(t.background, hex("#101418").unwrap());
        assert_eq!(
            t.code,
            hex("#a3be8c").unwrap(),
            "readable colors are used as given"
        );
        assert_ne!(
            t.markup,
            hex("#2c333b").unwrap(),
            "a faint muted color is lifted"
        );
        assert!(t.dark);

        // A light palette with nothing but its two main colors.
        let p = Palette {
            dark: false,
            background: hex("#fffcf0"),
            foreground: hex("#100f0f"),
            ..Default::default()
        };
        let t = Theme::from_palette(&p);
        assert!(check_readable(&t).is_empty(), "{:#?}", check_readable(&t));
        assert!(!t.dark);
        assert_eq!(t.visuals().panel_fill, hex("#fffcf0").unwrap());
    }

    #[test]
    fn each_context_has_its_own_theme() {
        let (a, b) = (egui::Context::default(), egui::Context::default());
        assert_eq!(*current(&a), Theme::dark());
        set(&a, Theme::light());
        assert_eq!(*current(&a), Theme::light());
        assert_eq!(*current(&b), Theme::dark());
    }

    #[test]
    fn bundled_themes_are_readable_and_cover_dark_and_light() {
        assert_eq!(BundledTheme::ALL.len(), 6);
        let mut saw_dark = false;
        let mut saw_light = false;
        for &bundled in BundledTheme::ALL {
            let palette = bundled.palette();
            assert!(palette.background.is_some(), "{}", bundled.slug());
            assert!(palette.foreground.is_some(), "{}", bundled.slug());
            assert!(palette.bright_foreground.is_some(), "{}", bundled.slug());
            assert!(palette.accent.is_some(), "{}", bundled.slug());
            assert!(palette.selection.is_some(), "{}", bundled.slug());
            assert!(palette.muted.is_some(), "{}", bundled.slug());
            assert!(palette.red.is_some(), "{}", bundled.slug());
            assert!(palette.green.is_some(), "{}", bundled.slug());
            assert!(palette.yellow.is_some(), "{}", bundled.slug());
            assert!(palette.orange.is_some(), "{}", bundled.slug());
            assert!(palette.blue.is_some(), "{}", bundled.slug());
            assert!(palette.cyan.is_some(), "{}", bundled.slug());
            assert!(palette.magenta.is_some(), "{}", bundled.slug());

            let theme = bundled.theme();
            let failures = check_readable(&theme);
            assert!(failures.is_empty(), "{}: {failures:#?}", bundled.slug());
            assert_eq!(theme.dark, palette.dark, "{}", bundled.slug());
            if palette.dark {
                saw_dark = true;
            } else {
                saw_light = true;
            }
        }
        assert!(saw_dark, "expected at least one dark bundled palette");
        assert!(saw_light, "expected at least one light bundled palette");
    }

    #[test]
    fn bundled_theme_parse_normalizes_case_and_separators() {
        for &bundled in BundledTheme::ALL {
            assert_eq!(BundledTheme::parse(bundled.slug()), Some(bundled));
        }
        assert_eq!(
            BundledTheme::parse("Tokyo Night"),
            Some(BundledTheme::TokyoNight)
        );
        assert_eq!(
            BundledTheme::parse("  TOKYO_NIGHT  "),
            Some(BundledTheme::TokyoNight)
        );
        assert_eq!(
            BundledTheme::parse("tokyo   night"),
            Some(BundledTheme::TokyoNight)
        );
        assert_eq!(
            BundledTheme::parse("catppuccin__mocha"),
            Some(BundledTheme::CatppuccinMocha)
        );
        assert_eq!(
            BundledTheme::parse("Catppuccin - Latte"),
            Some(BundledTheme::CatppuccinLatte)
        );
        assert_eq!(
            BundledTheme::parse("GRUVBOX DARK"),
            Some(BundledTheme::GruvboxDark)
        );
        assert_eq!(BundledTheme::parse("  Nord\t"), Some(BundledTheme::Nord));
        assert_eq!(
            BundledTheme::parse("rose_pine"),
            Some(BundledTheme::RosePine)
        );

        for invalid in [
            "",
            "   ",
            "auto",
            "dark",
            "light",
            "solarized",
            "-nord",
            "nord-",
        ] {
            assert_eq!(BundledTheme::parse(invalid), None, "input: {invalid:?}");
        }
    }
}
