use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use cosmic_text::{
    Attrs, AttrsOwned, CacheKeyFlags, Fallback, FontSystem, PlatformFallback, ShapeGlyph,
    ShapeRunKey, Style, Weight, fontdb, skrifa,
};
use skrifa::MetadataProvider as _;
use unicode_script::{Script, UnicodeScript as _};
use unicode_segmentation::UnicodeSegmentation as _;

/// Sentinel family names assigned to known-missing graphemes so adjacent
/// missing LTR clusters split into single-cluster runs and hit the pre-seeded
/// `.notdef` entry in `FontSystem::shape_run_cache` instead of scanning
/// every installed font.
pub(crate) const MISSING_FAMILY_A: &str = "\0inkmark-missing-0";
pub(crate) const MISSING_FAMILY_B: &str = "\0inkmark-missing-1";

const FALLBACK_CACHE_LIMIT: usize = 16_384;

const PREFERRED_EMOJI_FAMILIES: &[&str] = &[
    "Noto Color Emoji",
    "Apple Color Emoji",
    "Segoe UI Emoji",
    "Twemoji Mozilla",
    "JoyPixels",
    "EmojiOne Color",
];

const PREFERRED_MONO_FAMILIES: &[&str] = &[
    "Noto Sans Mono",
    "DejaVu Sans Mono",
    "Liberation Mono",
    "FreeMono",
];

const EXTRA_CJK_FAMILIES: &[&str] = &[
    "Noto Sans CJK SC",
    "Noto Sans CJK JP",
    "Noto Sans CJK KR",
    "Noto Sans CJK TC",
    "Noto Sans CJK HK",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FallbackMatch {
    /// Covered by the requested primary family (or default-ignorable / control
    /// so HarfBuzz should handle it without fallback substitution).
    Primary,
    /// Covered by this installed fallback family.
    Family(Arc<str>),
    /// No installed font in `fontdb` covers this grapheme's base codepoint.
    Missing,
}

/// Cached font fallback resolver for a [`FontSystem`].
///
/// Avoids cosmic-text's per-run fallback scans (checking every monospace face
/// on CJK/emoji in the code pane, and every installed face on missing glyphs).
#[derive(Default)]
pub(crate) struct FallbackResolver {
    /// Whether the static face index (`unique_families`, `family_ids`,
    /// `emoji_families`, `mono_families`, `common_text_families`) has been
    /// populated from `db`.
    faces_indexed: bool,
    /// Whether primary family IDs (`mono_primary`, `sans_primary`) are current.
    primaries_valid: bool,
    mono_primary: Option<fontdb::ID>,
    sans_primary: Option<fontdb::ID>,
    unique_families: Vec<(Arc<str>, fontdb::ID)>,
    family_ids: HashMap<Arc<str>, fontdb::ID>,
    emoji_ids: HashSet<fontdb::ID>,
    emoji_families: Vec<(Arc<str>, fontdb::ID)>,
    mono_families: Vec<(Arc<str>, fontdb::ID)>,
    common_text_families: Vec<(Arc<str>, fontdb::ID)>,
    script_families: HashMap<Script, Vec<(Arc<str>, fontdb::ID)>>,
    /// Maps `codepoint >> 8` to indices into `mono_families` whose cmap has
    /// at least one non-zero glyph on that 256-codepoint page. Built lazily
    /// on the first monospace non-primary lookup.
    mono_page_index: Option<HashMap<u32, Vec<usize>>>,
    /// Maps `codepoint >> 8` to indices into `unique_families` whose cmap has
    /// at least one non-zero glyph on that 256-codepoint page. Built lazily
    /// only when a codepoint misses primary, mono, emoji, script, and common.
    page_index: Option<HashMap<u32, Vec<usize>>>,
    cache: HashMap<(bool, bool, char), FallbackMatch>,
}

impl FallbackResolver {
    /// Drops primary-dependent state after `Fonts::set_families` changes the
    /// configured monospace or sans-serif family.
    pub(crate) fn invalidate_primaries(&mut self) {
        self.primaries_valid = false;
        self.mono_primary = None;
        self.sans_primary = None;
        self.cache.clear();
    }

    #[cfg(test)]
    pub(crate) fn resolve_grapheme(
        &mut self,
        font_system: &mut FontSystem,
        mono: bool,
        egc: &str,
    ) -> FallbackMatch {
        self.resolve_grapheme_with_prev(font_system, mono, egc, None)
    }

    pub(crate) fn resolve_grapheme_with_prev(
        &mut self,
        font_system: &mut FontSystem,
        mono: bool,
        egc: &str,
        prev_family: Option<&Arc<str>>,
    ) -> FallbackMatch {
        if egc.is_ascii() {
            return FallbackMatch::Primary;
        }
        let mut chars = egc.chars();
        let Some(base) = chars.next() else {
            return FallbackMatch::Primary;
        };
        if is_default_ignorable(base) {
            return FallbackMatch::Primary;
        }
        let has_vs16 = egc.contains('\u{FE0F}');
        let has_vs15 = egc.contains('\u{FE0E}');
        let prefer_emoji = has_vs16 || (!has_vs15 && is_emoji_base(base));

        // Let Common/Inherited punctuation (e.g. `、` / `。` after kana)
        // inherit the preceding grapheme's fallback family when it covers the
        // character, matching cosmic-text's run-based fallback behavior.
        if !prefer_emoji
            && matches!(base.script(), Script::Common | Script::Inherited)
            && let Some(prev) = prev_family
        {
            self.ensure_ready(font_system);
            let primary_id = if mono {
                self.mono_primary
            } else {
                self.sans_primary
            };
            if primary_id.is_some_and(|id| font_covers(font_system, id, base)) {
                return FallbackMatch::Primary;
            }
            if let Some(&prev_id) = self.family_ids.get(prev)
                && font_covers(font_system, prev_id, base)
            {
                return FallbackMatch::Family(Arc::clone(prev));
            }
        }

        let base_match = self.resolve_char(font_system, mono, prefer_emoji, base);
        if !matches!(base_match, FallbackMatch::Primary) {
            return base_match;
        }

        // Base char is covered by the primary font; verify any trailing
        // non-ignorable combining marks are also covered so a cluster like
        // `e + U+0301` doesn't split across fonts if a fallback covers both.
        let primary_id = if mono {
            self.mono_primary
        } else {
            self.sans_primary
        };
        for c in chars {
            if c.is_ascii() || is_default_ignorable(c) {
                continue;
            }
            if primary_id.is_some_and(|id| font_covers(font_system, id, c)) {
                continue;
            }
            if let FallbackMatch::Family(fam) = self.resolve_char(font_system, mono, false, c)
                && let Some(&id) = self.family_ids.get(&fam)
                && font_covers(font_system, id, base)
            {
                return FallbackMatch::Family(fam);
            }
        }
        FallbackMatch::Primary
    }

    pub(crate) fn resolve_char(
        &mut self,
        font_system: &mut FontSystem,
        mono: bool,
        prefer_emoji: bool,
        ch: char,
    ) -> FallbackMatch {
        if ch.is_ascii() || is_default_ignorable(ch) {
            return FallbackMatch::Primary;
        }
        self.ensure_ready(font_system);
        let key = (mono, prefer_emoji, ch);
        if let Some(hit) = self.cache.get(&key) {
            return hit.clone();
        }
        let found = self.resolve_char_uncached(font_system, mono, prefer_emoji, ch);
        if self.cache.len() >= FALLBACK_CACHE_LIMIT {
            self.cache.clear();
        }
        self.cache.insert(key, found.clone());
        found
    }

    /// Pre-seeds `font_system.shape_run_cache` with `.notdef` (`glyph_id = 0`)
    /// `ShapeGlyph`s from the primary font so cosmic-text never runs its
    /// O(all-faces) fallback scan on known-missing graphemes.
    ///
    /// When `rtl` is `true`, emits glyphs in visual (reversed) order to match
    /// HarfBuzz's RTL output so cosmic-text's span/layout reordering places
    /// logical characters right-to-left.
    pub(crate) fn seed_missing_run(
        &mut self,
        font_system: &mut FontSystem,
        mono: bool,
        text: &str,
        rtl: bool,
        defaults: &Attrs<'_>,
        span_attrs: &Attrs<'_>,
    ) {
        self.ensure_ready(font_system);
        let default_owned = AttrsOwned::new(defaults);
        let span_owned = AttrsOwned::new(span_attrs);
        let attrs_spans = if span_owned == default_owned {
            Vec::new()
        } else {
            vec![(0..text.len(), span_owned)]
        };
        let key = ShapeRunKey {
            text: text.to_owned(),
            default_attrs: default_owned,
            attrs_spans,
        };
        if font_system.shape_run_cache.get(&key).is_some() {
            return;
        }

        let family = if mono {
            fontdb::Family::Monospace
        } else {
            fontdb::Family::SansSerif
        };
        let query = fontdb::Query {
            families: &[family],
            weight: span_attrs.weight,
            stretch: span_attrs.stretch,
            style: span_attrs.style,
        };
        let face_id = font_system
            .db()
            .query(&query)
            .or(if mono {
                self.mono_primary
            } else {
                self.sans_primary
            })
            .or_else(|| {
                if mono {
                    self.mono_families.first().map(|(_, id)| *id)
                } else {
                    self.common_text_families.first().map(|(_, id)| *id)
                }
            })
            .or_else(|| self.unique_families.first().map(|(_, id)| *id));
        let Some(face_id) = face_id else {
            return;
        };
        let face_is_italic = font_system
            .db()
            .face(face_id)
            .is_some_and(|f| matches!(f.style, fontdb::Style::Italic | fontdb::Style::Oblique));
        let Some(font) = font_system.get_font(face_id, span_attrs.weight) else {
            return;
        };

        let metrics = font.metrics();
        let font_scale = f32::from(metrics.units_per_em).max(1.0);
        let ascent = metrics.ascent / font_scale;
        let descent = -metrics.descent / font_scale;
        let swash_font = font.as_swash();
        let x_advance = swash_font.glyph_metrics(&[]).scale(1.0).advance_width(0)
            + span_attrs
                .letter_spacing_opt
                .map_or(0.0, |spacing| spacing.0);
        let mut cache_key_flags = span_attrs.cache_key_flags;
        if !face_is_italic && matches!(span_attrs.style, Style::Italic | Style::Oblique) {
            cache_key_flags |= CacheKeyFlags::FAKE_ITALIC;
        }
        let mk_glyph = |start: usize, end: usize| ShapeGlyph {
            start,
            end,
            x_advance,
            y_advance: 0.0,
            x_offset: 0.0,
            y_offset: 0.0,
            ascent,
            descent,
            font_monospace_em_width: font.monospace_em_width(),
            font_id: font.id(),
            font_weight: span_attrs.weight,
            glyph_id: 0,
            color_opt: span_attrs.color_opt,
            metadata: span_attrs.metadata,
            cache_key_flags,
            metrics_opt: span_attrs.metrics_opt.map(Into::into),
        };
        let glyphs: Vec<ShapeGlyph> = if rtl {
            text.grapheme_indices(true)
                .rev()
                .map(|(at, egc)| mk_glyph(at, at + egc.len()))
                .collect()
        } else {
            vec![mk_glyph(0, text.len())]
        };
        font_system.shape_run_cache.insert(key, glyphs);
    }

    fn ensure_ready(&mut self, font_system: &FontSystem) {
        if !self.faces_indexed {
            self.index_faces(font_system);
            self.faces_indexed = true;
        }
        if !self.primaries_valid {
            let db = font_system.db();
            self.mono_primary = db.query(&fontdb::Query {
                families: &[fontdb::Family::Monospace],
                ..fontdb::Query::default()
            });
            self.sans_primary = db.query(&fontdb::Query {
                families: &[fontdb::Family::SansSerif],
                ..fontdb::Query::default()
            });
            self.primaries_valid = true;
        }
    }

    fn index_faces(&mut self, font_system: &FontSystem) {
        let db = font_system.db();
        // Pick one representative face per installed family name, preferring
        // normal weight, normal style, and normal stretch.
        let mut best: HashMap<String, (u32, fontdb::ID)> = HashMap::new();
        for face in db.faces() {
            let score = face_regularity_score(face);
            for (family, _) in &face.families {
                match best.get_mut(family) {
                    Some((best_score, best_id)) => {
                        if score < *best_score {
                            *best_score = score;
                            *best_id = face.id;
                        }
                    }
                    None => {
                        best.insert(family.clone(), (score, face.id));
                    }
                }
            }
        }

        let mut families: Vec<(Arc<str>, fontdb::ID)> = best
            .into_iter()
            .map(|(name, (_, id))| (Arc::<str>::from(name), id))
            .collect();
        families.sort_by(|a, b| a.0.cmp(&b.0));

        self.family_ids.clear();
        for (name, id) in &families {
            self.family_ids.insert(Arc::clone(name), *id);
        }

        self.emoji_families.clear();
        self.emoji_ids.clear();
        for &preferred in PREFERRED_EMOJI_FAMILIES {
            if let Some((name, &id)) = self.family_ids.get_key_value(preferred)
                && self.emoji_ids.insert(id)
            {
                self.emoji_families.push((Arc::clone(name), id));
            }
        }
        for (name, id) in &families {
            if (name.contains("Emoji")
                || db
                    .face(*id)
                    .is_some_and(|f| f.post_script_name.contains("Emoji")))
                && self.emoji_ids.insert(*id)
            {
                self.emoji_families.push((Arc::clone(name), *id));
            }
        }

        self.mono_families.clear();
        let mut seen_mono = HashSet::new();
        for &preferred in PREFERRED_MONO_FAMILIES {
            if let Some((name, &id)) = self.family_ids.get_key_value(preferred)
                && !self.emoji_ids.contains(&id)
                && db.face(id).is_some_and(|f| f.monospaced)
                && seen_mono.insert(id)
            {
                self.mono_families.push((Arc::clone(name), id));
            }
        }
        for (name, id) in &families {
            if !self.emoji_ids.contains(id)
                && db.face(*id).is_some_and(|f| f.monospaced)
                && seen_mono.insert(*id)
            {
                self.mono_families.push((Arc::clone(name), *id));
            }
        }

        self.common_text_families.clear();
        let mut seen_common = HashSet::new();
        for &common in PlatformFallback.common_fallback() {
            if let Some((name, &id)) = self.family_ids.get_key_value(common)
                && !self.emoji_ids.contains(&id)
                && seen_common.insert(id)
            {
                self.common_text_families.push((Arc::clone(name), id));
            }
        }

        self.unique_families = families;
    }

    fn resolve_char_uncached(
        &mut self,
        font_system: &mut FontSystem,
        mono: bool,
        prefer_emoji: bool,
        ch: char,
    ) -> FallbackMatch {
        if prefer_emoji {
            for (name, id) in &self.emoji_families {
                if font_covers(font_system, *id, ch) {
                    return FallbackMatch::Family(Arc::clone(name));
                }
            }
        }

        let primary_id = if mono {
            self.mono_primary
        } else {
            self.sans_primary
        };
        if let Some(id) = primary_id
            && font_covers(font_system, id, ch)
        {
            return FallbackMatch::Primary;
        }

        // In monospace mode, prefer covering monospace faces before
        // proportional fallbacks (matching cosmic-text's monospace fallback).
        if mono && !prefer_emoji && !self.mono_families.is_empty() {
            self.ensure_mono_page_index(font_system);
            let page = (ch as u32) >> 8;
            if let Some(indices) = self.mono_page_index.as_ref().and_then(|m| m.get(&page)) {
                for &idx in indices {
                    let (name, id) = &self.mono_families[idx];
                    if Some(*id) != primary_id && font_covers(font_system, *id, ch) {
                        return FallbackMatch::Family(Arc::clone(name));
                    }
                }
            }
        }

        let script = effective_script(ch);
        if !matches!(
            script,
            Script::Common | Script::Inherited | Script::Latin | Script::Unknown
        ) {
            self.ensure_script_families(font_system, script);
            if let Some(list) = self.script_families.get(&script) {
                for (name, id) in list {
                    if font_covers(font_system, *id, ch) {
                        return FallbackMatch::Family(Arc::clone(name));
                    }
                }
            }
        }

        for (name, id) in &self.common_text_families {
            if font_covers(font_system, *id, ch) {
                return FallbackMatch::Family(Arc::clone(name));
            }
        }

        // Last resort: check only installed faces that have glyphs on this
        // 256-codepoint page (lazily indexed once per FontSystem), trying
        // non-emoji text faces before color-emoji families when `!prefer_emoji`.
        self.ensure_page_index(font_system);
        let page = (ch as u32) >> 8;
        if let Some(indices) = self.page_index.as_ref().and_then(|m| m.get(&page)) {
            for &idx in indices {
                let (name, id) = &self.unique_families[idx];
                if !self.emoji_ids.contains(id) && font_covers(font_system, *id, ch) {
                    return FallbackMatch::Family(Arc::clone(name));
                }
            }
        }

        if !prefer_emoji {
            for (name, id) in &self.emoji_families {
                if font_covers(font_system, *id, ch) {
                    return FallbackMatch::Family(Arc::clone(name));
                }
            }
        }

        FallbackMatch::Missing
    }

    fn ensure_script_families(&mut self, font_system: &FontSystem, script: Script) {
        if self.script_families.contains_key(&script) {
            return;
        }
        let mut list = Vec::new();
        let mut seen = HashSet::new();
        for &fam in PlatformFallback.script_fallback(script, font_system.locale()) {
            if let Some((name, &id)) = self.family_ids.get_key_value(fam)
                && seen.insert(id)
            {
                list.push((Arc::clone(name), id));
            }
        }
        if matches!(
            script,
            Script::Han | Script::Hiragana | Script::Katakana | Script::Hangul | Script::Bopomofo
        ) {
            for &fam in EXTRA_CJK_FAMILIES {
                if let Some((name, &id)) = self.family_ids.get_key_value(fam)
                    && seen.insert(id)
                {
                    list.push((Arc::clone(name), id));
                }
            }
        }
        self.script_families.insert(script, list);
    }

    fn ensure_mono_page_index(&mut self, font_system: &FontSystem) {
        if self.mono_page_index.is_some() {
            return;
        }
        self.mono_page_index = Some(build_page_index(font_system, &self.mono_families));
    }

    fn ensure_page_index(&mut self, font_system: &FontSystem) {
        if self.page_index.is_some() {
            return;
        }
        self.page_index = Some(build_page_index(font_system, &self.unique_families));
    }
}

fn build_page_index(
    font_system: &FontSystem,
    families: &[(Arc<str>, fontdb::ID)],
) -> HashMap<u32, Vec<usize>> {
    let mut index: HashMap<u32, Vec<usize>> = HashMap::new();
    let mut seen_pages: HashSet<u32> = HashSet::new();
    let db = font_system.db();
    for (idx, (_, id)) in families.iter().enumerate() {
        seen_pages.clear();
        db.with_face_data(*id, |data, face_index| {
            let Ok(font_ref) = skrifa::FontRef::from_index(data, face_index) else {
                return;
            };
            let mut last_page = u32::MAX;
            for (cp, gid) in font_ref.charmap().mappings() {
                if gid.to_u32() == 0 {
                    continue;
                }
                let page = cp >> 8;
                if page != last_page {
                    last_page = page;
                    if seen_pages.insert(page) {
                        index.entry(page).or_default().push(idx);
                    }
                }
            }
        });
    }
    index
}

fn font_covers(font_system: &mut FontSystem, id: fontdb::ID, ch: char) -> bool {
    let Some(font) = font_system.get_font(id, Weight::NORMAL) else {
        return false;
    };
    font.as_swash().charmap().map(ch) != 0
}

fn face_regularity_score(face: &fontdb::FaceInfo) -> u32 {
    let weight_diff = u32::from(face.weight.0.abs_diff(Weight::NORMAL.0));
    let style_diff = match face.style {
        fontdb::Style::Normal => 0,
        fontdb::Style::Oblique => 1,
        fontdb::Style::Italic => 2,
    };
    let stretch_diff = u32::from(
        face.stretch
            .to_number()
            .abs_diff(fontdb::Stretch::Normal.to_number()),
    );
    style_diff * 100_000 + weight_diff * 100 + stretch_diff
}

fn effective_script(ch: char) -> Script {
    let script = ch.script();
    if script == Script::Common && is_cjk_punctuation(ch) {
        Script::Han
    } else {
        script
    }
}

fn is_cjk_punctuation(ch: char) -> bool {
    matches!(
        ch as u32,
        0x2E80..=0x2EFF | 0x3000..=0x303F | 0x31C0..=0x31EF | 0xFF00..=0xFFEF
    )
}

/// Characters that default to emoji presentation without an explicit U+FE0F
/// variation selector (astral emoji blocks plus key BMP Emoji_Presentation
/// codepoints; text-default symbols such as U+2600 `☀` and U+2764 `❤` are
/// excluded so they stay text-styled unless followed by U+FE0F).
fn is_emoji_base(ch: char) -> bool {
    matches!(
        ch as u32,
        0x231A..=0x231B
            | 0x23E9..=0x23EC
            | 0x23F0
            | 0x23F3
            | 0x25FD..=0x25FE
            | 0x2614..=0x2615
            | 0x2648..=0x2653
            | 0x267F
            | 0x2693
            | 0x26A1
            | 0x26AA..=0x26AB
            | 0x26BD..=0x26BE
            | 0x26C4..=0x26C5
            | 0x26CE
            | 0x26D4
            | 0x26EA
            | 0x26F2..=0x26F3
            | 0x26F5
            | 0x26FA
            | 0x26FD
            | 0x2705
            | 0x270A..=0x270B
            | 0x2728
            | 0x274C
            | 0x274E
            | 0x2753..=0x2755
            | 0x2757
            | 0x2795..=0x2797
            | 0x27B0
            | 0x27BF
            | 0x2B1B..=0x2B1C
            | 0x2B50
            | 0x2B55
            | 0x1F004
            | 0x1F0CF
            | 0x1F18E
            | 0x1F191..=0x1F19A
            | 0x1F1E6..=0x1F1FF
            | 0x1F201
            | 0x1F21A
            | 0x1F22F
            | 0x1F232..=0x1F236
            | 0x1F238..=0x1F23A
            | 0x1F250..=0x1F251
            | 0x1F300..=0x1FAFF
    )
}

/// Unicode `Default_Ignorable_Code_Point` and `Cc` control characters.
/// HarfBuzz hides these as zero-width invisibles; resolving them through
/// fallback or seeding `.notdef` boxes would make them visible.
pub(crate) fn is_default_ignorable(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch as u32,
            0x00AD
                | 0x034F
                | 0x061C
                | 0x115F..=0x1160
                | 0x17B4..=0x17B5
                | 0x180B..=0x180F
                | 0x200B..=0x200F
                | 0x202A..=0x202E
                | 0x2060..=0x206F
                | 0x3164
                | 0xFE00..=0xFE0F
                | 0xFEFF
                | 0xFFA0
                | 0xFFF0..=0xFFF8
                | 0x1BCA0..=0x1BCA3
                | 0x1D173..=0x1D17A
                | 0xE0000..=0xE0FFF
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_ignorable_ranges_cover_invisible_format_chars() {
        for ch in [
            '\0',
            '\u{0007}',
            '\u{00AD}',
            '\u{034F}',
            '\u{061C}',
            '\u{180E}',
            '\u{200B}',
            '\u{200D}',
            '\u{200F}',
            '\u{202E}',
            '\u{2060}',
            '\u{2061}',
            '\u{2066}',
            '\u{2069}',
            '\u{FE0E}',
            '\u{FE0F}',
            '\u{FEFF}',
            '\u{E0001}',
        ] {
            assert!(is_default_ignorable(ch), "{ch:?} should be ignorable");
        }
        for ch in ['a', ' ', '中', '😀', '☀', '❤', 'ש', 'م'] {
            assert!(!is_default_ignorable(ch), "{ch:?} should not be ignorable");
        }
    }

    #[test]
    fn emoji_presentation_distinguishes_text_default_symbols() {
        assert!(is_emoji_base('😀'));
        assert!(is_emoji_base('🚀'));
        assert!(is_emoji_base('✨'));
        assert!(is_emoji_base('🇯'));
        // Text-default symbols stay non-emoji unless followed by U+FE0F.
        assert!(!is_emoji_base('☀'));
        assert!(!is_emoji_base('❤'));
        assert!(!is_emoji_base('─'));
        assert!(!is_emoji_base('中'));
    }

    #[test]
    fn invalidate_primaries_updates_primary_vs_fallback_classification() {
        let mut fs = FontSystem::new();
        // Find two installed normal faces where face A covers some non-ASCII
        // character that face B lacks (works on both CI DejaVu/Noto and desktop).
        let probe_chars = ['─', 'α', 'ж', 'ש', '€', 'é', '∑', '中'];
        let mut pair: Option<(String, String, char)> = None;
        let faces: Vec<(fontdb::ID, String)> = fs
            .db()
            .faces()
            .filter(|f| f.style == fontdb::Style::Normal && f.weight == Weight::NORMAL)
            .filter_map(|f| Some((f.id, f.families.first()?.0.clone())))
            .take(64)
            .collect();
        'outer: for &ch in &probe_chars {
            let mut has = None;
            let mut lacks = None;
            for (id, fam) in &faces {
                if font_covers(&mut fs, *id, ch) {
                    if has.is_none() {
                        has = Some(fam.clone());
                    }
                } else if lacks.is_none() {
                    lacks = Some(fam.clone());
                }
                if let (Some(a), Some(b)) = (&has, &lacks)
                    && a != b
                {
                    pair = Some((a.clone(), b.clone(), ch));
                    break 'outer;
                }
            }
        }
        let Some((fam_with, fam_without, ch)) = pair else {
            return;
        };

        let mut resolver = FallbackResolver::default();
        fs.db_mut().set_sans_serif_family(fam_with.clone());
        resolver.invalidate_primaries();
        let mut buf = [0u8; 4];
        let s = ch.encode_utf8(&mut buf);
        assert_eq!(
            resolver.resolve_grapheme(&mut fs, false, s),
            FallbackMatch::Primary
        );

        fs.db_mut().set_sans_serif_family(fam_without);
        resolver.invalidate_primaries();
        assert!(
            matches!(
                resolver.resolve_grapheme(&mut fs, false, s),
                FallbackMatch::Family(_)
            ),
            "after switching primary away from {fam_with:?}, {ch:?} must resolve to a fallback family"
        );
    }

    #[test]
    fn monospace_prefers_covering_monospace_face_and_keeps_sun_non_emoji() {
        let mut fs = FontSystem::new();
        let mut resolver = FallbackResolver::default();
        // Text-default U+2600 `☀` in monospace must not jump to an emoji family
        // when any text/mono face covers it.
        if let FallbackMatch::Family(fam) = resolver.resolve_grapheme(&mut fs, true, "☀") {
            assert!(
                !fam.contains("Emoji"),
                "text-default ☀ should not resolve to emoji family {fam:?}"
            );
        }
        // If an emoji font is installed, U+2600 + U+FE0F prefers it while
        // U+2764 + U+FE0E stays non-emoji.
        if !resolver.emoji_families.is_empty() {
            if let FallbackMatch::Family(fam) =
                resolver.resolve_grapheme(&mut fs, false, "\u{2764}\u{FE0F}")
            {
                assert!(
                    fam.contains("Emoji"),
                    "❤️ (VS16) should prefer emoji family, got {fam:?}"
                );
            }
            if let FallbackMatch::Family(fam) =
                resolver.resolve_grapheme(&mut fs, false, "\u{2764}\u{FE0E}")
            {
                assert!(
                    !fam.contains("Emoji"),
                    "❤︎ (VS15) should avoid emoji family, got {fam:?}"
                );
            }
        }
        // If a monospace face covers Hebrew, monospace fallback should select
        // a monospaced face rather than a proportional one.
        let mono_covers_hebrew = resolver
            .mono_families
            .iter()
            .any(|&(_, id)| font_covers(&mut fs, id, 'ש'));
        if mono_covers_hebrew {
            match resolver.resolve_grapheme(&mut fs, true, "ש") {
                FallbackMatch::Primary => {}
                FallbackMatch::Family(fam) => {
                    let id = resolver.family_ids[&fam];
                    assert!(
                        fs.db().face(id).is_some_and(|f| f.monospaced),
                        "expected monospace fallback for Hebrew in mono mode, got {fam:?}"
                    );
                }
                FallbackMatch::Missing => panic!("Hebrew covered by mono face was marked Missing"),
            }
        }
    }

    #[test]
    fn common_punctuation_inherits_previous_family_when_covered() {
        let mut fs = FontSystem::new();
        let mut resolver = FallbackResolver::default();
        let FallbackMatch::Family(kana_fam) = resolver.resolve_grapheme(&mut fs, false, "か")
        else {
            return;
        };
        let kana_id = resolver.family_ids[&kana_fam];
        if font_covers(&mut fs, kana_id, '。') {
            assert_eq!(
                resolver.resolve_grapheme_with_prev(&mut fs, false, "。", Some(&kana_fam)),
                FallbackMatch::Family(Arc::clone(&kana_fam)),
                "CJK punctuation after kana should inherit kana's family"
            );
        }
    }

    #[test]
    fn page_index_finds_face_outside_script_and_common_lists() {
        let mut host = FontSystem::new();
        // Find an installed normal single-face font whose family names are all
        // outside PlatformFallback's common list (and not an emoji font) and
        // that covers at least one non-ASCII Latin character (Latin has no
        // script fallback, so lookup must reach the lazy page index).
        // Sort candidates by family name so host `read_dir` order cannot make
        // the test flaky across runs.
        let mut candidates: Vec<(fontdb::ID, Vec<String>)> = host
            .db()
            .faces()
            .filter(|face| {
                face.index == 0
                    && face.style == fontdb::Style::Normal
                    && face.weight == Weight::NORMAL
                    && !face.families.is_empty()
                    && face.families.iter().all(|(name, _)| {
                        !PlatformFallback.common_fallback().contains(&name.as_str())
                            && !name.contains("Emoji")
                    })
            })
            .map(|face| {
                (
                    face.id,
                    face.families.iter().map(|(n, _)| n.clone()).collect(),
                )
            })
            .collect();
        candidates.sort_by(|a, b| a.1.cmp(&b.1));
        let (face_id, expected_families, covered_ch) = candidates
            .into_iter()
            .find_map(|(id, families)| {
                let ch = ('\u{00C0}'..='\u{024F}').find(|&c| font_covers(&mut host, id, c))?;
                Some((id, families, ch))
            })
            .expect("host has at least one non-common font covering Latin-1/Extended");

        let mut db = fontdb::Database::new();
        let bytes = host
            .db()
            .with_face_data(face_id, |data, _| data.to_vec())
            .expect("font bytes");
        db.load_font_data(bytes);
        db.set_sans_serif_family("__nonexistent_primary__");
        db.set_monospace_family("__nonexistent_primary__");

        let mut fs = FontSystem::new_with_locale_and_db("en-US".into(), db);
        let mut resolver = FallbackResolver::default();
        assert!(resolver.page_index.is_none());
        let got = resolver.resolve_char(&mut fs, false, false, covered_ch);
        assert!(resolver.page_index.is_some(), "page_index should be built");
        match got {
            FallbackMatch::Family(fam) => assert!(
                expected_families.iter().any(|f| f.as_str() == fam.as_ref()),
                "unexpected family {fam:?}, expected one of {expected_families:?}"
            ),
            other => panic!("expected Family match via page_index, got {other:?}"),
        }
    }

    #[test]
    fn fallback_cache_clears_cleanly_at_limit() {
        let mut fs = FontSystem::new();
        let mut resolver = FallbackResolver::default();
        for i in 0..=FALLBACK_CACHE_LIMIT {
            let ch = char::from_u32(0xE000 + (i as u32 % 0x1800)).unwrap();
            resolver
                .cache
                .insert((false, false, ch), FallbackMatch::Missing);
        }
        // Triggering a fresh uncached lookup clears the full cache and still
        // returns a valid result.
        let res = resolver.resolve_char(&mut fs, true, false, 'é');
        assert!(matches!(
            res,
            FallbackMatch::Primary | FallbackMatch::Family(_)
        ));
        assert!(resolver.cache.len() <= FALLBACK_CACHE_LIMIT);
    }
}
