use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use cosmic_text::{
    Attrs, AttrsOwned, CacheKeyFlags, Fallback, FontSystem, PlatformFallback, ShapeGlyph,
    ShapeRunKey, Style, Weight, fontdb, skrifa,
};
use skrifa::MetadataProvider as _;
use unicode_script::{Script, UnicodeScript as _};

/// Sentinel family names assigned to known-missing graphemes so adjacent
/// missing clusters split into single-cluster runs and hit the pre-seeded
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

const EXTRA_CJK_FAMILIES: &[&str] = &[
    "Noto Sans CJK SC",
    "Noto Sans CJK JP",
    "Noto Sans CJK KR",
    "Noto Sans CJK TC",
    "Noto Sans CJK HK",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FallbackMatch {
    /// Covered by the requested primary family (no family override needed).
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
    /// `emoji_families`, `common_families`) has been populated from `db`.
    faces_indexed: bool,
    /// Whether primary family IDs (`mono_primary`, `sans_primary`) are current.
    primaries_valid: bool,
    mono_primary: Option<fontdb::ID>,
    sans_primary: Option<fontdb::ID>,
    unique_families: Vec<(Arc<str>, fontdb::ID)>,
    family_ids: HashMap<Arc<str>, fontdb::ID>,
    emoji_families: Vec<(Arc<str>, fontdb::ID)>,
    common_families: Vec<(Arc<str>, fontdb::ID)>,
    script_families: HashMap<Script, Vec<(Arc<str>, fontdb::ID)>>,
    /// Maps `codepoint >> 8` to indices into `unique_families` whose cmap has
    /// at least one non-zero glyph on that 256-codepoint page. Built lazily
    /// only when a codepoint misses primary, emoji, script, and common fonts.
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

    pub(crate) fn resolve_grapheme(
        &mut self,
        font_system: &mut FontSystem,
        mono: bool,
        egc: &str,
    ) -> FallbackMatch {
        if egc.is_ascii() {
            return FallbackMatch::Primary;
        }
        let mut chars = egc.chars();
        let Some(base) = chars.next() else {
            return FallbackMatch::Primary;
        };
        let has_vs16 = egc.contains('\u{FE0F}');
        let has_vs15 = egc.contains('\u{FE0E}');
        let prefer_emoji = has_vs16 || (!has_vs15 && is_emoji_base(base));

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
            if c.is_ascii() || is_cluster_ignorable(c) {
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
        if ch.is_ascii() {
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

    /// Pre-seeds `font_system.shape_run_cache` with a `.notdef` (`glyph_id = 0`)
    /// `ShapeGlyph` from the primary font so cosmic-text never runs its
    /// O(all-faces) fallback scan on a known-missing grapheme.
    pub(crate) fn seed_missing_run(
        &mut self,
        font_system: &mut FontSystem,
        mono: bool,
        egc: &str,
        defaults: &Attrs<'_>,
        span_attrs: &Attrs<'_>,
    ) {
        self.ensure_ready(font_system);
        let default_owned = AttrsOwned::new(defaults);
        let span_owned = AttrsOwned::new(span_attrs);
        let attrs_spans = if span_owned == default_owned {
            Vec::new()
        } else {
            vec![(0..egc.len(), span_owned)]
        };
        let key = ShapeRunKey {
            text: egc.to_owned(),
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
            .or_else(|| font_system.db().faces().next().map(|f| f.id));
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
        let glyph = ShapeGlyph {
            start: 0,
            end: egc.len(),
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
        font_system.shape_run_cache.insert(key, vec![glyph]);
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
        let mut seen_emoji = HashSet::new();
        for &preferred in PREFERRED_EMOJI_FAMILIES {
            if let Some((name, &id)) = self.family_ids.get_key_value(preferred)
                && seen_emoji.insert(id)
            {
                self.emoji_families.push((Arc::clone(name), id));
            }
        }
        for (name, id) in &families {
            if (name.contains("Emoji")
                || db
                    .face(*id)
                    .is_some_and(|f| f.post_script_name.contains("Emoji")))
                && seen_emoji.insert(*id)
            {
                self.emoji_families.push((Arc::clone(name), *id));
            }
        }

        self.common_families.clear();
        let mut seen_common = HashSet::new();
        for &common in PlatformFallback.common_fallback() {
            if let Some((name, &id)) = self.family_ids.get_key_value(common)
                && seen_common.insert(id)
            {
                self.common_families.push((Arc::clone(name), id));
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
            for i in 0..self.emoji_families.len() {
                let (name, id) = (
                    Arc::clone(&self.emoji_families[i].0),
                    self.emoji_families[i].1,
                );
                if font_covers(font_system, id, ch) {
                    return FallbackMatch::Family(name);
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

        let script = effective_script(ch);
        if !matches!(
            script,
            Script::Common | Script::Inherited | Script::Latin | Script::Unknown
        ) {
            self.ensure_script_families(font_system, script);
            if let Some(list) = self.script_families.get(&script) {
                let candidates: Vec<(Arc<str>, fontdb::ID)> = list.clone();
                for (name, id) in candidates {
                    if font_covers(font_system, id, ch) {
                        return FallbackMatch::Family(name);
                    }
                }
            }
        }

        for i in 0..self.common_families.len() {
            let (name, id) = (
                Arc::clone(&self.common_families[i].0),
                self.common_families[i].1,
            );
            if font_covers(font_system, id, ch) {
                return FallbackMatch::Family(name);
            }
        }

        if !prefer_emoji {
            for i in 0..self.emoji_families.len() {
                let (name, id) = (
                    Arc::clone(&self.emoji_families[i].0),
                    self.emoji_families[i].1,
                );
                if font_covers(font_system, id, ch) {
                    return FallbackMatch::Family(name);
                }
            }
        }

        // Last resort: check only installed faces that have glyphs on this
        // 256-codepoint page (lazily indexed once per FontSystem).
        self.ensure_page_index(font_system);
        let page = (ch as u32) >> 8;
        if let Some(indices) = self.page_index.as_ref().and_then(|m| m.get(&page)) {
            let candidates: Vec<(Arc<str>, fontdb::ID)> = indices
                .iter()
                .map(|&idx| {
                    let (name, id) = &self.unique_families[idx];
                    (Arc::clone(name), *id)
                })
                .collect();
            for (name, id) in candidates {
                if font_covers(font_system, id, ch) {
                    return FallbackMatch::Family(name);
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

    fn ensure_page_index(&mut self, font_system: &FontSystem) {
        if self.page_index.is_some() {
            return;
        }
        let mut index: HashMap<u32, Vec<usize>> = HashMap::new();
        let mut seen_pages: HashSet<u32> = HashSet::new();
        let db = font_system.db();
        for (idx, (_, id)) in self.unique_families.iter().enumerate() {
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
        self.page_index = Some(index);
    }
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

fn is_emoji_base(ch: char) -> bool {
    matches!(
        ch as u32,
        0x1F1E6..=0x1F1FF | 0x1F300..=0x1FAFF
    )
}

fn is_cluster_ignorable(ch: char) -> bool {
    matches!(ch, '\u{200C}' | '\u{200D}' | '\u{FE0E}' | '\u{FE0F}')
}
