use crate::ir::{
    BulletItem, BulletMarker, FontWeight, Rgba, TextAlign, TextRun, TextStyle, TextWrap, Theme,
};
use cosmic_text::{
    Align, Attrs, Buffer, Color as CosmicColor, Fallback, Family, FontSystem, Metrics,
    PlatformFallback, Shaping, Style, SwashCache, Weight, Wrap,
};
use fontdb::{Database, Source};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use thiserror::Error;
use unicode_script::Script;

const STATIC_LATIN_FALLBACKS: &[&str] = &[
    "Inter",
    "IBM Plex Sans",
    "Calibri",
    "Aptos",
    "Liberation Sans",
    "DejaVu Sans",
    "Noto Sans",
    "Segoe UI",
    "Arial",
    "Helvetica Neue",
    "Helvetica",
];

const STATIC_CJK_FALLBACKS: &[&str] = &[
    "Noto Sans SC",
    "Noto Sans CJK SC",
    "Source Han Sans SC",
    "Microsoft YaHei",
    "PingFang SC",
    "Hiragino Sans GB",
    "WenQuanYi Micro Hei",
    "SimHei",
    "DengXian",
    "Noto Serif SC",
    "Noto Sans TC",
    "Noto Sans JP",
    "Noto Sans KR",
];

const STATIC_COMMON_FALLBACKS: &[&str] = &[
    "Inter",
    "Noto Sans",
    "Noto Sans SC",
    "Noto Sans CJK SC",
    "Segoe UI",
    "Microsoft YaHei",
    "Calibri",
    "Arial",
    "DejaVu Sans",
    "Liberation Sans",
    "Segoe UI Symbol",
    "Noto Color Emoji",
    "Segoe UI Emoji",
];

/// Metric-compatible cross-platform typeface aliases used only when an exact
/// requested font family is not installed (e.g. running Windows-authored JSONs
/// on Linux/Docker or macOS while preserving sans/serif/mono/CJK-serif classes).
fn cross_platform_font_aliases(lower_name: &str) -> &'static [&'static str] {
    match lower_name {
        "segoe ui" | "arial" | "calibri" | "aptos" | "helvetica" | "helvetica neue" | "inter"
        | "ibm plex sans" => &[
            "Liberation Sans",
            "Noto Sans",
            "Helvetica Neue",
            "Helvetica",
            "DejaVu Sans",
            "Arial",
            "Segoe UI",
        ],
        "arial black" | "segoe ui black" | "impact" => &[
            "Liberation Sans",
            "Noto Sans",
            "Helvetica Neue",
            "DejaVu Sans",
            "Arial",
        ],
        "georgia" | "times new roman" | "cambria" | "times" | "noto serif" => &[
            "Liberation Serif",
            "Noto Serif",
            "Georgia",
            "DejaVu Serif",
            "Times",
            "Times New Roman",
        ],
        "consolas" | "cascadia code" | "cascadia mono" | "menlo" | "sf mono" | "courier new"
        | "monaco" => &[
            "Liberation Mono",
            "DejaVu Sans Mono",
            "Noto Sans Mono",
            "Menlo",
            "Monaco",
            "Courier New",
            "Consolas",
        ],
        "dengxian" | "microsoft yahei" | "simhei" | "pingfang sc" | "hiragino sans gb" => &[
            "Noto Sans CJK SC",
            "Noto Sans SC",
            "Source Han Sans SC",
            "PingFang SC",
            "Hiragino Sans GB",
            "Heiti SC",
            "WenQuanYi Micro Hei",
            "Microsoft YaHei",
            "DengXian",
        ],
        "stzhongsong" | "stsong" | "simsun" | "songti sc" | "noto serif sc" => &[
            "Noto Serif CJK SC",
            "Noto Serif SC",
            "Source Han Serif SC",
            "Songti SC",
            "STSong",
            "STZhongsong",
            "Noto Sans CJK SC",
            "Noto Sans SC",
            "PingFang SC",
            "Hiragino Sans GB",
        ],
        _ => &[],
    }
}

#[derive(Debug, Error)]
pub enum MeasureError {
    #[error("font directory or file does not exist: {0}")]
    MissingFontDir(PathBuf),
    #[error("no font faces loaded (pass --font-dir <dir> or --system-fonts)")]
    NoFontsLoaded,
}

/// Configuration for deterministic font loading and CJK/Latin fallback.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct FontConfig {
    #[serde(default)]
    pub font_dirs: Vec<PathBuf>,
    #[serde(default)]
    pub allow_system_fonts: bool,
    #[serde(default = "default_locale")]
    pub locale: String,
    #[serde(default)]
    pub latin_fallbacks: Vec<String>,
    #[serde(default)]
    pub cjk_fallbacks: Vec<String>,
}

fn default_locale() -> String {
    "zh-CN".to_string()
}

impl Default for FontConfig {
    fn default() -> Self {
        Self {
            font_dirs: Vec::new(),
            allow_system_fonts: false,
            locale: default_locale(),
            latin_fallbacks: Vec::new(),
            cjk_fallbacks: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct LoadedFontSummary {
    pub total_faces: usize,
    pub unique_families: usize,
    pub dirs_loaded: Vec<PathBuf>,
    pub system_fonts_enabled: bool,
    pub default_sans_serif: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct EffectiveFontUsage {
    pub family: String,
    pub post_script_name: String,
    pub weight: u16,
    pub style: String,
    pub source: String,
    pub glyph_count: u64,
    pub is_fallback: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
pub struct MissingGlyphRecord {
    pub slide_id: Option<String>,
    pub node_id: Option<String>,
    pub character: String,
    pub codepoint: String,
    pub requested_family: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct TextMetrics {
    pub width_pt: f32,
    pub height_pt: f32,
    pub line_count: usize,
    pub max_line_width_pt: f32,
    pub resolved_latin: String,
    pub resolved_ea: String,
}

/// Measurement abstraction isolating the layout core from the concrete shaping engine
/// (`CosmicMeasurer` in v0.2; swappable for `parley` + `fontique` or `ApproximateMeasurer`).
pub trait TextMeasurer {
    fn measure_text(
        &mut self,
        text: &str,
        style: &TextStyle,
        theme: &Theme,
        max_width_pt: Option<f32>,
        record_usage: bool,
        context: Option<(&str, &str)>,
    ) -> TextMetrics;

    fn measure_runs(
        &mut self,
        runs: &[TextRun],
        base_style: &TextStyle,
        theme: &Theme,
        max_width_pt: Option<f32>,
        record_usage: bool,
        context: Option<(&str, &str)>,
    ) -> TextMetrics {
        let joined: String = runs.iter().map(|r| r.text.as_str()).collect();
        self.measure_text(
            &joined,
            base_style,
            theme,
            max_width_pt,
            record_usage,
            context,
        )
    }

    fn resolve_typefaces(&self, style: &TextStyle, theme: &Theme) -> (String, String);
    fn reset_usage(&mut self);
    fn effective_fonts(&self) -> Vec<EffectiveFontUsage>;
    fn missing_glyphs(&self) -> Vec<MissingGlyphRecord>;
    fn loaded_summary(&self) -> &LoadedFontSummary;
    fn is_real_font_engine(&self) -> bool {
        true
    }
}

struct EngineFallback {
    allow_platform_fallback: bool,
    platform: PlatformFallback,
}

impl Fallback for EngineFallback {
    fn common_fallback(&self) -> &[&'static str] {
        STATIC_COMMON_FALLBACKS
    }

    fn forbidden_fallback(&self) -> &[&'static str] {
        &[]
    }

    fn script_fallback(&self, script: Script, locale: &str) -> &[&'static str] {
        match script {
            Script::Han
            | Script::Hiragana
            | Script::Katakana
            | Script::Hangul
            | Script::Bopomofo => STATIC_CJK_FALLBACKS,
            Script::Latin => STATIC_LATIN_FALLBACKS,
            _ if self.allow_platform_fallback => self.platform.script_fallback(script, locale),
            _ => STATIC_COMMON_FALLBACKS,
        }
    }
}

/// `cosmic-text` 0.19 backed measurer sharing one `FontSystem` and `SwashCache` with `render_png`.
pub struct CosmicMeasurer {
    font_system: FontSystem,
    swash_cache: SwashCache,
    config: FontConfig,
    summary: LoadedFontSummary,
    family_index: BTreeMap<String, String>,
    first_loaded_family: Option<String>,
    usage: BTreeMap<fontdb::ID, EffectiveFontUsage>,
    missing: BTreeSet<MissingGlyphRecord>,
}

impl CosmicMeasurer {
    pub fn new(config: FontConfig) -> Result<Self, MeasureError> {
        let mut db = Database::new();
        let mut dirs_loaded = Vec::new();
        for dir in &config.font_dirs {
            if !dir.exists() {
                return Err(MeasureError::MissingFontDir(dir.clone()));
            }
            if dir.is_dir() {
                db.load_fonts_dir(dir);
            } else {
                let _ = db.load_font_file(dir);
            }
            dirs_loaded.push(dir.clone());
        }
        if config.allow_system_fonts {
            db.load_system_fonts();
        }
        Self::from_database(db, config, dirs_loaded)
    }

    pub fn from_database(
        mut db: Database,
        config: FontConfig,
        dirs_loaded: Vec<PathBuf>,
    ) -> Result<Self, MeasureError> {
        if db.is_empty() {
            return Err(MeasureError::NoFontsLoaded);
        }

        let mut family_index = BTreeMap::new();
        let mut canonical_families = BTreeSet::new();
        for face in db.faces() {
            if let Some((primary, _)) = face.families.first() {
                canonical_families.insert(primary.clone());
                for (alias, _) in &face.families {
                    family_index
                        .entry(alias.to_lowercase())
                        .or_insert_with(|| primary.clone());
                }
            }
        }
        let first_loaded_family = canonical_families.iter().next().cloned();

        let default_sans = config
            .latin_fallbacks
            .iter()
            .map(String::as_str)
            .chain(STATIC_LATIN_FALLBACKS.iter().copied())
            .chain(STATIC_CJK_FALLBACKS.iter().copied())
            .find_map(|name| family_index.get(&name.to_lowercase()).cloned())
            .or_else(|| first_loaded_family.clone());

        if let Some(ref sans) = default_sans {
            db.set_sans_serif_family(sans.clone());
        }

        let summary = LoadedFontSummary {
            total_faces: db.len(),
            unique_families: canonical_families.len(),
            dirs_loaded,
            system_fonts_enabled: config.allow_system_fonts,
            default_sans_serif: default_sans,
        };

        let fallback = EngineFallback {
            allow_platform_fallback: config.allow_system_fonts,
            platform: PlatformFallback,
        };
        let font_system =
            FontSystem::new_with_locale_and_db_and_fallback(config.locale.clone(), db, fallback);

        Ok(Self {
            font_system,
            swash_cache: SwashCache::new(),
            config,
            summary,
            family_index,
            first_loaded_family,
            usage: BTreeMap::new(),
            missing: BTreeSet::new(),
        })
    }

    pub fn font_system_and_cache(&mut self) -> (&mut FontSystem, &mut SwashCache) {
        (&mut self.font_system, &mut self.swash_cache)
    }

    fn lookup_family(&self, name: &str) -> Option<String> {
        let key = name.trim().to_lowercase();
        if let Some(exact) = self.family_index.get(&key) {
            return Some(exact.clone());
        }
        for &alias in cross_platform_font_aliases(&key) {
            if let Some(hit) = self.family_index.get(&alias.to_lowercase()) {
                return Some(hit.clone());
            }
        }
        None
    }

    fn resolve_pair(
        &self,
        latin_req: Option<&str>,
        ea_req: Option<&str>,
        theme: &Theme,
    ) -> (String, String) {
        let latin = latin_req
            .into_iter()
            .chain(std::iter::once(theme.latin_font.as_str()))
            .chain(theme.fonts.latin_fallbacks.iter().map(String::as_str))
            .chain(self.config.latin_fallbacks.iter().map(String::as_str))
            .chain(STATIC_LATIN_FALLBACKS.iter().copied())
            .find_map(|cand| self.lookup_family(cand))
            .or_else(|| self.first_loaded_family.clone())
            .unwrap_or_default();

        let ea = ea_req
            .into_iter()
            .chain(std::iter::once(theme.ea_font.as_str()))
            .chain(theme.fonts.cjk_fallbacks.iter().map(String::as_str))
            .chain(self.config.cjk_fallbacks.iter().map(String::as_str))
            .chain(STATIC_CJK_FALLBACKS.iter().copied())
            .find_map(|cand| self.lookup_family(cand))
            .unwrap_or_else(|| latin.clone());

        (latin, ea)
    }

    /// Build a shaped `cosmic_text::Buffer` for plain text (shared by `measure_text` and `render_png`).
    pub fn build_shaped_buffer(
        &mut self,
        text: &str,
        style: &TextStyle,
        theme: &Theme,
        max_width_pt: Option<f32>,
        scale: f32,
    ) -> (Buffer, String, String) {
        let run = TextRun {
            text: text.to_string(),
            ..Default::default()
        };
        let fg = style
            .color
            .as_ref()
            .unwrap_or(&theme.text_primary)
            .to_rgba_lossy();
        self.build_shaped_buffer_runs(&[run], style, fg, theme, max_width_pt, scale)
    }

    /// Build a shaped `cosmic_text::Buffer` for inline styled `TextRun`s.
    /// `metadata` on each span encodes the original run index (for underline/strike/highlight rendering).
    pub fn build_shaped_buffer_runs(
        &mut self,
        runs: &[TextRun],
        base_style: &TextStyle,
        base_fg: Rgba,
        theme: &Theme,
        max_width_pt: Option<f32>,
        scale: f32,
    ) -> (Buffer, String, String) {
        let (base_latin, base_ea) = self.resolve_typefaces(base_style, theme);
        let max_run_sz = runs
            .iter()
            .filter_map(|r| r.size_pt)
            .fold(base_style.size_pt, f32::max);
        let font_size = (base_style.size_pt * scale).max(0.5);
        let line_height =
            (max_run_sz * base_style.line_height.max(0.8) * scale).max(font_size * 0.8);
        let mut buffer = Buffer::new_empty(Metrics::new(font_size, line_height));

        let wrap = match base_style.wrap {
            TextWrap::Word => Wrap::WordOrGlyph,
            TextWrap::None => Wrap::None,
        };
        buffer.set_wrap(wrap);
        let scaled_width = match base_style.wrap {
            TextWrap::Word => max_width_pt.map(|w| (w * scale).max(1.0)),
            TextWrap::None => None,
        };
        buffer.set_size(scaled_width, None);

        let base_weight = to_cosmic_weight(base_style.weight);
        let base_italic = if base_style.italic {
            Style::Italic
        } else {
            Style::Normal
        };
        let base_lat_fam = if base_latin.is_empty() {
            Family::SansSerif
        } else {
            Family::Name(&base_latin)
        };
        let mut default_attrs = Attrs::new()
            .family(base_lat_fam)
            .weight(base_weight)
            .style(base_italic)
            .color(CosmicColor::rgba(
                base_fg.r, base_fg.g, base_fg.b, base_fg.a,
            ));
        if base_style.letter_spacing_pt.abs() > 0.01 {
            let em = base_style.letter_spacing_pt / base_style.size_pt.max(1.0);
            default_attrs = default_attrs.letter_spacing(em);
        }
        let alignment = Some(match base_style.align {
            TextAlign::Left => Align::Left,
            TextAlign::Center => Align::Center,
            TextAlign::Right => Align::Right,
        });

        // Pre-resolve owned per-run typeface pairs so `Family::Name(&str)` borrows stay valid.
        let resolved_families: Vec<(String, String)> = runs
            .iter()
            .map(|r| {
                if r.font_family.is_some() || r.ea_font_family.is_some() {
                    self.resolve_pair(
                        r.font_family
                            .as_deref()
                            .or(base_style.font_family.as_deref()),
                        r.ea_font_family
                            .as_deref()
                            .or(base_style.ea_font_family.as_deref()),
                        theme,
                    )
                } else {
                    (base_latin.clone(), base_ea.clone())
                }
            })
            .collect();

        let mut spans: Vec<(&str, Attrs<'_>)> = Vec::with_capacity(runs.len() * 2);
        for (ri, run) in runs.iter().enumerate() {
            if run.text.is_empty() {
                continue;
            }
            let (lat_s, ea_s) = &resolved_families[ri];
            let lat_fam = if lat_s.is_empty() {
                Family::SansSerif
            } else {
                Family::Name(lat_s.as_str())
            };
            let ea_fam = if ea_s.is_empty() {
                lat_fam
            } else {
                Family::Name(ea_s.as_str())
            };
            let mut attrs = default_attrs.clone().metadata(ri);
            if let Some(b) = run.bold {
                attrs = attrs.weight(if b { Weight::BOLD } else { Weight::NORMAL });
            }
            if let Some(it) = run.italic {
                attrs = attrs.style(if it { Style::Italic } else { Style::Normal });
            }
            if let Some(c) = &run.color {
                let rgba = c.to_rgba_lossy().with_opacity(base_fg.a as f32 / 255.0);
                attrs = attrs.color(CosmicColor::rgba(rgba.r, rgba.g, rgba.b, rgba.a));
            }
            if let Some(sz) = run.size_pt {
                let s_px = (sz * scale).max(0.5);
                let lh_px = (sz * base_style.line_height.max(0.8) * scale).max(s_px * 0.8);
                attrs = attrs.metrics(Metrics::new(s_px, lh_px));
            }
            for (slice, is_ea) in split_script_runs(&run.text) {
                spans.push((
                    slice,
                    attrs.clone().family(if is_ea { ea_fam } else { lat_fam }),
                ));
            }
        }

        if spans.is_empty() {
            buffer.set_text("", &default_attrs, Shaping::Advanced, alignment);
        } else {
            buffer.set_rich_text(spans, &default_attrs, Shaping::Advanced, alignment);
        }
        buffer.shape_until_scroll(&mut self.font_system, false);

        (buffer, base_latin, base_ea)
    }

    fn record_buffer_usage(
        &mut self,
        buffer: &Buffer,
        runs: &[TextRun],
        primary_latin: &str,
        primary_ea: &str,
        context: Option<(&str, &str)>,
    ) {
        let primary_latin_lc = primary_latin.to_lowercase();
        let primary_ea_lc = primary_ea.to_lowercase();
        let run_primaries: Vec<(Option<String>, Option<String>)> = runs
            .iter()
            .map(|r| {
                (
                    r.font_family.as_ref().map(|s| s.trim().to_lowercase()),
                    r.ea_font_family.as_ref().map(|s| s.trim().to_lowercase()),
                )
            })
            .collect();
        let db = self.font_system.db();

        for run in buffer.layout_runs() {
            for glyph in run.glyphs {
                if glyph.glyph_id == 0
                    && let Some(cluster) = run.text.get(glyph.start..glyph.end)
                {
                    for ch in cluster.chars() {
                        if !ch.is_whitespace() && !ch.is_control() {
                            self.missing.insert(MissingGlyphRecord {
                                slide_id: context.map(|(s, _)| s.to_string()),
                                node_id: context.map(|(_, n)| n.to_string()),
                                character: ch.to_string(),
                                codepoint: format!("U+{:04X}", ch as u32),
                                requested_family: if is_cjk_char(ch) {
                                    primary_ea.to_string()
                                } else {
                                    primary_latin.to_string()
                                },
                            });
                        }
                    }
                    continue;
                }

                let run_req = run_primaries.get(glyph.metadata);
                let face_is_primary = db.face(glyph.font_id).is_some_and(|face| {
                    face.families.iter().any(|(f, _)| {
                        let lc = f.to_lowercase();
                        lc == primary_latin_lc
                            || lc == primary_ea_lc
                            || run_req.is_some_and(|(rl, re)| {
                                rl.as_deref() == Some(lc.as_str())
                                    || re.as_deref() == Some(lc.as_str())
                            })
                    })
                });
                let entry = self.usage.entry(glyph.font_id).or_insert_with(|| {
                    if let Some(face) = db.face(glyph.font_id) {
                        let family = face
                            .families
                            .first()
                            .map(|(f, _)| f.clone())
                            .unwrap_or_else(|| face.post_script_name.clone());
                        let source = match &face.source {
                            Source::File(p) | Source::SharedFile(p, _) => p.display().to_string(),
                            Source::Binary(_) => "<memory>".to_string(),
                        };
                        EffectiveFontUsage {
                            family,
                            post_script_name: face.post_script_name.clone(),
                            weight: face.weight.0,
                            style: format!("{:?}", face.style).to_lowercase(),
                            source,
                            glyph_count: 0,
                            is_fallback: !face_is_primary,
                        }
                    } else {
                        EffectiveFontUsage {
                            family: "<unknown>".to_string(),
                            post_script_name: String::new(),
                            weight: 400,
                            style: "normal".to_string(),
                            source: "<unknown>".to_string(),
                            glyph_count: 0,
                            is_fallback: true,
                        }
                    }
                });
                if face_is_primary {
                    entry.is_fallback = false;
                }
                entry.glyph_count += 1;
            }
        }
    }
}

impl TextMeasurer for CosmicMeasurer {
    fn measure_text(
        &mut self,
        text: &str,
        style: &TextStyle,
        theme: &Theme,
        max_width_pt: Option<f32>,
        record_usage: bool,
        context: Option<(&str, &str)>,
    ) -> TextMetrics {
        let (resolved_latin, resolved_ea) = self.resolve_typefaces(style, theme);
        if text.is_empty() {
            return TextMetrics {
                resolved_latin,
                resolved_ea,
                ..TextMetrics::default()
            };
        }
        let run = TextRun {
            text: text.to_string(),
            ..Default::default()
        };
        self.measure_runs(&[run], style, theme, max_width_pt, record_usage, context)
    }

    fn measure_runs(
        &mut self,
        runs: &[TextRun],
        base_style: &TextStyle,
        theme: &Theme,
        max_width_pt: Option<f32>,
        record_usage: bool,
        context: Option<(&str, &str)>,
    ) -> TextMetrics {
        let (resolved_latin, resolved_ea) = self.resolve_typefaces(base_style, theme);
        if runs.iter().all(|r| r.text.is_empty()) {
            return TextMetrics {
                resolved_latin,
                resolved_ea,
                ..TextMetrics::default()
            };
        }

        let fg = base_style
            .color
            .as_ref()
            .unwrap_or(&theme.text_primary)
            .to_rgba_lossy();
        let (buffer, resolved_latin, resolved_ea) =
            self.build_shaped_buffer_runs(runs, base_style, fg, theme, max_width_pt, 1.0);

        let mut max_w: f32 = 0.0;
        let mut max_bottom: f32 = 0.0;
        let mut line_count: usize = 0;
        for run in buffer.layout_runs() {
            max_w = max_w.max(run.line_w);
            max_bottom = max_bottom.max(run.line_top + run.line_height);
            line_count += 1;
        }

        if record_usage {
            let primary_latin = base_style
                .font_family
                .as_deref()
                .unwrap_or(&theme.latin_font);
            let primary_ea = base_style
                .ea_font_family
                .as_deref()
                .unwrap_or(&theme.ea_font);
            self.record_buffer_usage(&buffer, runs, primary_latin, primary_ea, context);
        }

        TextMetrics {
            width_pt: max_w.ceil(),
            height_pt: max_bottom,
            line_count,
            max_line_width_pt: max_w,
            resolved_latin,
            resolved_ea,
        }
    }

    fn resolve_typefaces(&self, style: &TextStyle, theme: &Theme) -> (String, String) {
        self.resolve_pair(
            style.font_family.as_deref(),
            style.ea_font_family.as_deref(),
            theme,
        )
    }

    fn reset_usage(&mut self) {
        self.usage.clear();
        self.missing.clear();
    }

    fn effective_fonts(&self) -> Vec<EffectiveFontUsage> {
        let mut list: Vec<_> = self.usage.values().cloned().collect();
        list.sort_by(|a, b| {
            b.glyph_count
                .cmp(&a.glyph_count)
                .then_with(|| a.family.cmp(&b.family))
                .then_with(|| a.weight.cmp(&b.weight))
        });
        list
    }

    fn missing_glyphs(&self) -> Vec<MissingGlyphRecord> {
        self.missing.iter().cloned().collect()
    }

    fn loaded_summary(&self) -> &LoadedFontSummary {
        &self.summary
    }
}

/// Measure a `BulletList` with shared multi-level indent, rich runs, and inter-item gap math.
#[allow(clippy::too_many_arguments)]
pub fn measure_bullet_list(
    measurer: &mut dyn TextMeasurer,
    items: &[BulletItem],
    marker: BulletMarker,
    item_gap_pt: f32,
    indent_pt: f32,
    style: &TextStyle,
    theme: &Theme,
    max_width_pt: Option<f32>,
    record_usage: bool,
    context: Option<(&str, &str)>,
) -> (TextMetrics, Vec<f32>) {
    let (resolved_latin, resolved_ea) = measurer.resolve_typefaces(style, theme);
    if items.is_empty() {
        return (
            TextMetrics {
                resolved_latin,
                resolved_ea,
                ..TextMetrics::default()
            },
            Vec::new(),
        );
    }

    let base_indent = indent_pt.max(0.0);
    let mut item_heights = Vec::with_capacity(items.len());
    let mut total_h: f32 = 0.0;
    let mut max_w: f32 = 0.0;
    let mut total_lines: usize = 0;

    for (i, item) in items.iter().enumerate() {
        let lvl = item.level() as f32;
        let eff_marker = item.marker_override().unwrap_or(marker);
        let marker_pad = if eff_marker == BulletMarker::None {
            lvl * base_indent
        } else {
            (lvl + 1.0) * base_indent
        };
        if record_usage && !matches!(eff_marker, BulletMarker::None | BulletMarker::Check) {
            let prefix = if lvl > 0.0 && eff_marker == BulletMarker::Disc {
                "◦".to_string()
            } else {
                eff_marker.prefix(i)
            };
            let trimmed = prefix.trim();
            if !trimmed.is_empty() {
                let _ = measurer.measure_text(trimmed, style, theme, None, true, context);
            }
        }
        let text_max_w = max_width_pt.map(|w| (w - marker_pad).max(1.0));
        let runs = item.runs();
        let m = if runs.is_empty() {
            let plain = item.plain_text();
            measurer.measure_text(&plain, style, theme, text_max_w, record_usage, context)
        } else {
            measurer.measure_runs(runs, style, theme, text_max_w, record_usage, context)
        };
        let h = m.height_pt.max(style.size_pt * style.line_height.max(0.8));
        item_heights.push(h);
        total_h += h;
        if i + 1 < items.len() {
            total_h += item_gap_pt.max(0.0);
        }
        max_w = max_w.max(m.max_line_width_pt + marker_pad);
        total_lines += m.line_count.max(1);
    }

    (
        TextMetrics {
            width_pt: max_w.ceil(),
            height_pt: total_h,
            line_count: total_lines,
            max_line_width_pt: max_w,
            resolved_latin,
            resolved_ea,
        },
        item_heights,
    )
}

/// Split `text` into contiguous runs tagged `true` for CJK/East Asian scripts and `false` otherwise.
/// ASCII spaces keep Latin shaping (matching Microsoft PowerPoint mixed CJK/Latin spacing).
pub fn split_script_runs(text: &str) -> Vec<(&str, bool)> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut runs = Vec::new();
    let mut iter = text.char_indices();
    let Some((first_idx, first_ch)) = iter.next() else {
        return runs;
    };
    let mut start = first_idx;
    let mut current_ea = is_cjk_char(first_ch);

    for (idx, ch) in iter {
        let ea = if ch == '\u{3000}' {
            true
        } else if ch.is_ascii_whitespace() {
            false
        } else if ch.is_whitespace() {
            current_ea
        } else {
            is_cjk_char(ch)
        };
        if ea != current_ea {
            runs.push((&text[start..idx], current_ea));
            start = idx;
            current_ea = ea;
        }
    }
    runs.push((&text[start..], current_ea));
    runs
}

#[inline]
pub fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x2E80..=0x2EFF
            | 0x3000..=0x303F
            | 0x3040..=0x30FF
            | 0x3100..=0x312F
            | 0x31F0..=0x31FF
            | 0x3200..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xAC00..=0xD7AF
            | 0xF900..=0xFAFF
            | 0xFE30..=0xFE4F
            | 0xFF00..=0xFFEF
            | 0x20000..=0x2FA1F
    )
}

fn to_cosmic_weight(w: FontWeight) -> Weight {
    match w {
        FontWeight::Light => Weight::LIGHT,
        FontWeight::Regular => Weight::NORMAL,
        FontWeight::Medium => Weight::MEDIUM,
        FontWeight::SemiBold => Weight::SEMIBOLD,
        FontWeight::Bold => Weight::BOLD,
        FontWeight::Black => Weight::BLACK,
    }
}

/// Deterministic font-free measurer for unit tests when no TTF/OTF files are mounted.
#[derive(Debug, Default)]
pub struct ApproximateMeasurer {
    summary: LoadedFontSummary,
}

impl ApproximateMeasurer {
    pub fn new() -> Self {
        Self::default()
    }
}

impl TextMeasurer for ApproximateMeasurer {
    fn measure_text(
        &mut self,
        text: &str,
        style: &TextStyle,
        theme: &Theme,
        max_width_pt: Option<f32>,
        _record_usage: bool,
        _context: Option<(&str, &str)>,
    ) -> TextMetrics {
        let (resolved_latin, resolved_ea) = self.resolve_typefaces(style, theme);
        if text.is_empty() {
            return TextMetrics {
                resolved_latin,
                resolved_ea,
                ..TextMetrics::default()
            };
        }
        let line_h = style.size_pt * style.line_height.max(0.8);
        let mut lines = 0usize;
        let mut max_w: f32 = 0.0;
        let limit = match style.wrap {
            TextWrap::Word => max_width_pt,
            TextWrap::None => None,
        };

        for para in text.split('\n') {
            if para.is_empty() {
                lines += 1;
                continue;
            }
            let mut cur_w: f32 = 0.0;
            for ch in para.chars() {
                let cw = if is_cjk_char(ch) {
                    style.size_pt * 1.0
                } else {
                    style.size_pt * 0.54
                };
                if let Some(lim) = limit
                    && cur_w > 0.0
                    && cur_w + cw > lim
                {
                    max_w = max_w.max(cur_w);
                    lines += 1;
                    cur_w = cw;
                } else {
                    cur_w += cw;
                }
            }
            max_w = max_w.max(cur_w);
            lines += 1;
        }

        TextMetrics {
            width_pt: max_w.ceil(),
            height_pt: lines as f32 * line_h,
            line_count: lines,
            max_line_width_pt: max_w,
            resolved_latin,
            resolved_ea,
        }
    }

    fn resolve_typefaces(&self, style: &TextStyle, theme: &Theme) -> (String, String) {
        (
            style
                .font_family
                .clone()
                .unwrap_or_else(|| theme.latin_font.clone()),
            style
                .ea_font_family
                .clone()
                .unwrap_or_else(|| theme.ea_font.clone()),
        )
    }

    fn reset_usage(&mut self) {}
    fn effective_fonts(&self) -> Vec<EffectiveFontUsage> {
        Vec::new()
    }
    fn missing_glyphs(&self) -> Vec<MissingGlyphRecord> {
        Vec::new()
    }
    fn loaded_summary(&self) -> &LoadedFontSummary {
        &self.summary
    }
    fn is_real_font_engine(&self) -> bool {
        false
    }
}
