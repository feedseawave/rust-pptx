#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use clap::{Args, Parser, Subcommand, ValueEnum};
use rust_pptx::assets::AssetStore;
use rust_pptx::critique::{
    critique_json_schema, critique_resolved, figure_json_schema, layout_ir_json_schema,
};
#[cfg(feature = "pdf")]
use rust_pptx::export_pdf::{PdfOptions, export_deck_pdf, export_slide_pdf};
use rust_pptx::export_pptx::{ExportOptions, export_pptx_with_assets};
use rust_pptx::export_svg::{SvgOptions, export_deck_svgs, write_slide_svg};
use rust_pptx::ir::{
    DEFAULT_MIN_CAPTION_FONT_PT, DEFAULT_MIN_FONT_PT, Deck, DeckConstraints, DensityPreset,
    ImageFit,
};
use rust_pptx::layout::{LayoutOptions, ResolvedDeck};
use rust_pptx::measure::{CosmicMeasurer, FontConfig, TextMeasurer};
use rust_pptx::ooxml_edit::{
    AutoFixScope, EditOp, EditOptions, PptxEditPlan, ShapeKindFilter, ShapeSelector, edit_pptx,
    pptx_edit_plan_json_schema,
};
use rust_pptx::ooxml_ops::{
    AddSlideSource, CleanOptions, FixOptions, ReplaceSpec, add_slide_pptx, clean_pptx_with_options,
    fix_pptx, pack_pptx, rearrange_pptx, replace_pptx, unpack_pptx, validate_pptx,
};
use rust_pptx::ooxml_read::{format_inventory_markdown, read_pptx};
use rust_pptx::patch::{PatchSet, apply_patches};
use rust_pptx::pipeline::{LoopOptions, format_font_report, run_pipeline_with_assets};
use rust_pptx::render_png::{
    RenderOptions, ThumbnailOptions, render_deck_pngs, render_slide_pixmap, render_thumbnail_grid,
};
use rust_pptx::security::{MAX_XML_PART_BYTES, read_file_bounded, write_file_atomic};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

#[derive(Debug, Parser)]
#[command(
    name = "rust-pptx",
    version,
    about = "Native editable PPTX layout, anti-overlap audit, preview, and OOXML editing engine"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Clone, Args, Default)]
struct FontArgs {
    /// Explicitly mount a font directory or font file (repeatable).
    #[arg(long = "font-dir")]
    font_dirs: Vec<PathBuf>,
    /// Also scan OS-installed system fonts (disabled by default for deterministic builds).
    #[arg(long)]
    system_fonts: bool,
    /// Extra Latin fallback family (repeatable).
    #[arg(long = "latin-fallback")]
    latin_fallbacks: Vec<String>,
    /// Extra CJK fallback family (repeatable).
    #[arg(long = "cjk-fallback")]
    cjk_fallbacks: Vec<String>,
    /// Print loaded and effectively used font faces to stderr.
    #[arg(long)]
    print_fonts: bool,
}

impl FontArgs {
    fn to_config(&self, locale: String, extra_dirs: Vec<PathBuf>) -> FontConfig {
        let mut dirs = self.font_dirs.clone();
        dirs.extend(extra_dirs);
        FontConfig {
            font_dirs: dirs,
            allow_system_fonts: self.system_fonts,
            locale,
            latin_fallbacks: self.latin_fallbacks.clone(),
            cjk_fallbacks: self.cjk_fallbacks.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum InspectFormat {
    Json,
    Markdown,
    Text,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum DensityPresetArg {
    Presentation,
    ExecutiveDense,
    AcademicFigure,
}

impl From<DensityPresetArg> for DensityPreset {
    fn from(v: DensityPresetArg) -> Self {
        match v {
            DensityPresetArg::Presentation => DensityPreset::Presentation,
            DensityPresetArg::ExecutiveDense => DensityPreset::ExecutiveDense,
            DensityPresetArg::AcademicFigure => DensityPreset::AcademicFigure,
        }
    }
}

#[derive(Debug, Args)]
struct TemplateBuildArgs {
    /// Template ID (`economist_spread`, `linear_kpi_card`, `nature_multipanel`, `bauhaus_poster`, `cad_redline_spec`).
    template: String,
    /// Optional JSON file containing parameter overrides (omitted keys keep curated defaults).
    #[arg(long)]
    params: Option<PathBuf>,
    #[command(flatten)]
    fonts: FontArgs,
    /// Export standalone native vector SVG to this path.
    #[arg(long)]
    svg: Option<PathBuf>,
    /// Convert SVG text glyphs to exact vector `<path>` outlines.
    #[arg(long)]
    svg_text_to_path: bool,
    /// Render crisp raster PNG preview to this path.
    #[arg(long)]
    png: Option<PathBuf>,
    /// PNG scale relative to pt (default 2.0 = retina 2x).
    #[arg(long, default_value_t = 2.0)]
    png_scale: f32,
    /// Use lossless balanced PNG compression.
    #[arg(long)]
    balanced_png: bool,
    /// Quantize opaque PNG to 8-bit indexed (`<=256` colors).
    #[arg(long)]
    quantize_png: bool,
    /// Draw safe-margin guides and critique overlays onto rendered PNG.
    #[arg(long)]
    debug_overlay: bool,
    /// Export 1-page pure-Rust font-subsetted vector PDF.
    #[arg(long)]
    pdf: Option<PathBuf>,
    /// Outline PDF text glyphs as vector paths instead of embedding subsetted fonts.
    #[arg(long)]
    pdf_outlined: bool,
    /// Export native editable 1-slide PPTX.
    #[arg(long)]
    pptx: Option<PathBuf>,
    /// Optional target DPI cap (e.g. `220`) to anti-aliased downsample oversized raster images.
    #[arg(long)]
    max_image_dpi: Option<f32>,
    /// JPEG quality (`1..=100`, default `85`) used when re-encoding opaque downsampled images.
    #[arg(long, default_value_t = 85)]
    image_quality: u8,
    /// Emit structured critique JSON to stdout or a file.
    #[arg(long, num_args = 0..=1, default_missing_value = "-")]
    critique: Option<String>,
    /// Iteratively apply safe heuristic patches (recommended when supplying custom text).
    #[arg(long)]
    auto_patch: bool,
    #[arg(long, default_value_t = 6)]
    max_iters: usize,
    /// Write the populated (and patched) Figure IR JSON to this path.
    #[arg(long)]
    emit_ir: Option<PathBuf>,
    /// Exit with code 2 when any critique error (or warning, with `--strict`) remains.
    #[arg(long)]
    fail_on_critique: bool,
    #[arg(long)]
    strict: bool,
}

#[derive(Debug, Subcommand)]
enum TemplateAction {
    /// List all 5 built-in parameterized Studio Templates and their parameters.
    List {
        /// Output machine-readable JSON metadata including parameter docs and example payloads.
        #[arg(long)]
        json: bool,
    },
    /// Populate a built-in Studio Template with concise JSON params and export SVG, PNG, PDF, and/or PPTX.
    Build(Box<TemplateBuildArgs>),
}

#[derive(Debug, Args)]
struct BuildArgs {
    input: PathBuf,
    #[command(flatten)]
    fonts: FontArgs,
    /// Optional root directory confining all referenced image/SVG asset paths.
    #[arg(long)]
    asset_root: Option<PathBuf>,
    /// Emit structured critique JSON to stdout (or to a file when a path is supplied).
    #[arg(long, num_args = 0..=1, default_missing_value = "-")]
    critique: Option<String>,
    /// Render PNG previews for every slide into this directory.
    #[arg(long)]
    png_dir: Option<PathBuf>,
    /// Preview scale relative to pt (1.0 = 960x540, 1.5 = 1440x810, 2.0 = 1920x1080).
    #[arg(long, default_value_t = 1.5)]
    png_scale: f32,
    /// Use balanced (smaller, slightly slower) PNG compression instead of fast fdeflate.
    #[arg(long)]
    balanced_png: bool,
    /// Quantize opaque PNG previews to 8-bit indexed (`<=256` colors) for smallest files.
    #[arg(long)]
    quantize_png: bool,
    /// Also emit a labeled thumbnail contact-sheet PNG to this path.
    #[arg(long)]
    thumbnail: Option<PathBuf>,
    /// Draw safe-margin guides and critique overlays onto rendered PNG previews.
    #[arg(long)]
    debug_overlay: bool,
    /// Export native vector SVG files for every slide into this directory.
    #[arg(long)]
    svg_dir: Option<PathBuf>,
    /// Convert SVG text glyphs to exact vector `<path>` outlines (zero font-dependency mode).
    #[arg(long)]
    svg_text_to_path: bool,
    /// Export multi-page pure-Rust font-subsetted vector PDF (Ctrl+F searchable CJK+Latin).
    #[arg(long)]
    pdf: Option<PathBuf>,
    /// Outline PDF text glyphs as vector paths instead of embedding subsetted fonts.
    #[arg(long)]
    pdf_outlined: bool,
    /// Export native editable PPTX to this path.
    #[arg(long)]
    pptx: Option<PathBuf>,
    /// Existing PPTX template to clone/reuse masters, layouts, themes, fonts, and media from.
    #[arg(long)]
    template: Option<PathBuf>,
    /// Keep existing slides inside `--template` and append generated slides after them.
    #[arg(long)]
    preserve_slides: bool,
    /// Default slide layout part inside `--template`.
    #[arg(long, default_value = "ppt/slideLayouts/slideLayout1.xml")]
    layout_part: String,
    /// Run OPC/OOXML structural validation after exporting `--pptx`.
    #[arg(long)]
    validate_pptx: bool,
    /// Keep chart data inline (`<c:strLit>`/`<c:numLit>`) without embedding `.xlsx` workbooks.
    #[arg(long)]
    inline_chart_data: bool,
    /// Optional target DPI cap (e.g. `220`) to anti-aliased downsample oversized raster images in PPTX/PDF/SVG.
    #[arg(long)]
    max_image_dpi: Option<f32>,
    /// JPEG quality (`1..=100`, default `85`) used when re-encoding opaque downsampled images.
    #[arg(long, default_value_t = 85)]
    image_quality: u8,
    /// Override layout constraints with a named preset (`presentation`, `executive-dense`, `academic-figure`).
    #[arg(long, value_enum)]
    density_preset: Option<DensityPresetArg>,
    /// Apply a JSON `PatchSet` before running layout/critique.
    #[arg(long)]
    patch: Option<PathBuf>,
    /// Iteratively apply safe heuristic patches monotonically until convergence or `--max-iters`.
    #[arg(long)]
    auto_patch: bool,
    #[arg(long, default_value_t = 6)]
    max_iters: usize,
    /// Write the final (patched) Layout IR JSON to this path.
    #[arg(long)]
    emit_patched: Option<PathBuf>,
    /// Override `constraints.parity_buffer_pct` (e.g. `0.03` = 3% cross-viewer wrap margin).
    #[arg(long)]
    parity_buffer: Option<f32>,
    /// Exit with code 2 when any critique error (or warning, with `--strict`) remains.
    #[arg(long)]
    fail_on_critique: bool,
    #[arg(long)]
    strict: bool,
}

#[derive(Debug, Args)]
struct FigureArgs {
    input: PathBuf,
    #[command(flatten)]
    fonts: FontArgs,
    /// Optional root directory confining all referenced image/SVG asset paths.
    #[arg(long)]
    asset_root: Option<PathBuf>,
    /// Export standalone native vector SVG to this path.
    #[arg(long)]
    svg: Option<PathBuf>,
    /// Convert SVG text glyphs to exact vector `<path>` outlines (zero font-dependency mode).
    #[arg(long)]
    svg_text_to_path: bool,
    /// Render crisp raster PNG preview to this path.
    #[arg(long)]
    png: Option<PathBuf>,
    /// PNG scale relative to pt (default 2.0 = retina 2x).
    #[arg(long, default_value_t = 2.0)]
    png_scale: f32,
    /// Use lossless balanced PNG compression.
    #[arg(long)]
    balanced_png: bool,
    /// Quantize opaque PNG to 8-bit indexed (`<=256` colors).
    #[arg(long)]
    quantize_png: bool,
    /// Draw safe-margin guides and critique overlays onto rendered PNG.
    #[arg(long)]
    debug_overlay: bool,
    /// Export 1-page pure-Rust font-subsetted vector PDF (Ctrl+F searchable CJK+Latin).
    #[arg(long)]
    pdf: Option<PathBuf>,
    /// Outline PDF text glyphs as vector paths instead of embedding subsetted fonts.
    #[arg(long)]
    pdf_outlined: bool,
    /// Also export native editable 1-slide PPTX matching exact artboard dimensions.
    #[arg(long)]
    pptx: Option<PathBuf>,
    /// Optional target DPI cap (e.g. `220`) to anti-aliased downsample oversized raster images in PPTX/PDF/SVG.
    #[arg(long)]
    max_image_dpi: Option<f32>,
    /// JPEG quality (`1..=100`, default `85`) used when re-encoding opaque downsampled images.
    #[arg(long, default_value_t = 85)]
    image_quality: u8,
    /// Emit structured critique JSON (incl. LABEL_OVERLAP, ARROW_CROSSING, VIEWBOX_CROP).
    #[arg(long, num_args = 0..=1, default_missing_value = "-")]
    critique: Option<String>,
    /// Apply a JSON `PatchSet` before running layout/critique.
    #[arg(long)]
    patch: Option<PathBuf>,
    /// Iteratively apply safe heuristic patches (label placement, arrow rerouting, viewBox expansion, text fit).
    #[arg(long)]
    auto_patch: bool,
    #[arg(long, default_value_t = 6)]
    max_iters: usize,
    /// Write the final (patched) IR JSON to this path.
    #[arg(long)]
    emit_patched: Option<PathBuf>,
    /// Exit with code 2 when any critique error (or warning, with `--strict`) remains.
    #[arg(long)]
    fail_on_critique: bool,
    #[arg(long)]
    strict: bool,
}

#[derive(Debug, Args)]
struct CritiqueArgs {
    input: PathBuf,
    #[command(flatten)]
    fonts: FontArgs,
    #[arg(long)]
    asset_root: Option<PathBuf>,
    #[arg(short, long)]
    output: Option<PathBuf>,
    /// Override minimum body/bullet font size in pt (default: 12.0, matching `fix` and `render`).
    #[arg(long)]
    min_font_pt: Option<f32>,
    /// Override minimum caption/footnote/badge font size in pt (default: 10.0).
    #[arg(long)]
    min_caption_font_pt: Option<f32>,
    /// Override layout constraints with a named preset (`presentation`, `executive-dense`, `academic-figure`).
    #[arg(long, value_enum)]
    density_preset: Option<DensityPresetArg>,
    #[arg(long)]
    fail_on_critique: bool,
    #[arg(long)]
    strict: bool,
}

#[derive(Debug, Args)]
struct FixArgs {
    input: PathBuf,
    #[arg(short, long)]
    output: PathBuf,
    #[command(flatten)]
    fonts: FontArgs,
    /// Minimum body/bullet font size in pt (matches `DeckConstraints` / `critique` / `render`).
    #[arg(long, default_value_t = DEFAULT_MIN_FONT_PT)]
    min_font_pt: f32,
    /// Minimum caption/footnote/badge font size in pt.
    #[arg(long, default_value_t = DEFAULT_MIN_CAPTION_FONT_PT)]
    min_caption_font_pt: f32,
    #[arg(long, default_value_t = 8.0)]
    gap_pt: f32,
    #[arg(long, default_value_t = 12.0)]
    margin_pt: f32,
    #[arg(long, default_value_t = 6)]
    max_iters: usize,
    /// Keep proportional `<a:spcPct>` instead of normalizing to exact `<a:spcPts>`.
    #[arg(long)]
    keep_spc_pct: bool,
    #[arg(long)]
    report: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct RenderArgs {
    input: PathBuf,
    #[arg(long)]
    png_dir: Option<PathBuf>,
    #[arg(long)]
    svg_dir: Option<PathBuf>,
    #[arg(long)]
    svg_text_to_path: bool,
    #[arg(long)]
    pdf: Option<PathBuf>,
    /// Outline PDF text glyphs as vector paths instead of embedding subsetted fonts.
    #[arg(long)]
    pdf_outlined: bool,
    /// Optional target DPI cap (e.g. `220`) for embedded raster images in SVG/PDF output.
    #[arg(long)]
    max_image_dpi: Option<f32>,
    /// JPEG quality (`1..=100`, default `85`) used when re-encoding opaque downsampled images.
    #[arg(long, default_value_t = 85)]
    image_quality: u8,
    #[command(flatten)]
    fonts: FontArgs,
    #[arg(long)]
    asset_root: Option<PathBuf>,
    #[arg(long, default_value_t = 1.5)]
    scale: f32,
    #[arg(long)]
    balanced_png: bool,
    /// Quantize opaque PNG previews to 8-bit indexed (`<=256` colors) for smallest files.
    #[arg(long)]
    quantize_png: bool,
    #[arg(long)]
    debug_overlay: bool,
    /// Override minimum body/bullet font size in pt for `--debug-overlay` (default: 12.0).
    #[arg(long)]
    min_font_pt: Option<f32>,
    /// Override minimum caption/footnote/badge font size in pt for `--debug-overlay` (default: 10.0).
    #[arg(long)]
    min_caption_font_pt: Option<f32>,
}

#[derive(Debug, Args)]
struct ThumbnailArgs {
    input: PathBuf,
    #[arg(short, long)]
    output: PathBuf,
    #[command(flatten)]
    fonts: FontArgs,
    #[arg(long)]
    asset_root: Option<PathBuf>,
    #[arg(long, default_value_t = 4)]
    cols: usize,
    #[arg(long, default_value_t = 360)]
    thumb_width: u32,
    #[arg(long)]
    balanced_png: bool,
    /// Quantize opaque thumbnail PNG to 8-bit indexed (`<=256` colors) for smallest files.
    #[arg(long)]
    quantize_png: bool,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum AutoFixScopeArg {
    None,
    Modified,
    Slide,
}

impl From<AutoFixScopeArg> for AutoFixScope {
    fn from(v: AutoFixScopeArg) -> Self {
        match v {
            AutoFixScopeArg::None => AutoFixScope::None,
            AutoFixScopeArg::Modified => AutoFixScope::Modified,
            AutoFixScopeArg::Slide => AutoFixScope::Slide,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ImageFitArg {
    Cover,
    Contain,
    Stretch,
}

impl From<ImageFitArg> for ImageFit {
    fn from(v: ImageFitArg) -> Self {
        match v {
            ImageFitArg::Cover => ImageFit::Cover,
            ImageFitArg::Contain => ImageFit::Contain,
            ImageFitArg::Stretch => ImageFit::Stretch,
        }
    }
}

#[derive(Debug, Args)]
struct EditArgs {
    /// Source `.pptx` presentation to edit surgically.
    input: PathBuf,
    /// Path to a `PptxEditPlan` JSON file (`schemas/pptx-edit-plan.schema.json`).
    #[arg(long)]
    ops: PathBuf,
    /// Destination `.pptx` path (atomic write; untouched slides preserved byte-for-byte).
    #[arg(short, long)]
    output: PathBuf,
    /// Override post-edit reflow scope (`none`, `modified`, or `slide`).
    #[arg(long, value_enum)]
    auto_fix_scope: Option<AutoFixScopeArg>,
    /// Optional target DPI cap (e.g. `220`) for replaced/inserted raster images.
    #[arg(long)]
    max_image_dpi: Option<f32>,
    /// JPEG quality (`1..=100`, default `85`) when downsampling opaque images.
    #[arg(long)]
    image_quality: Option<u8>,
    /// Render before/after & side-by-side diff PNGs for modified slides into this directory.
    #[arg(long)]
    diff_dir: Option<PathBuf>,
    /// PNG scale for `--diff-dir` previews (default `1.5`).
    #[arg(long, default_value_t = 1.5)]
    diff_scale: f32,
    /// Write structured `EditReport` JSON to this path (defaults to stdout).
    #[arg(long)]
    report: Option<PathBuf>,
    /// Confine image/SVG asset paths referenced by `replace_image` / `insert_node` inside this root.
    #[arg(long)]
    asset_root: Option<PathBuf>,
    #[arg(long, default_value_t = DEFAULT_MIN_FONT_PT)]
    min_font_pt: f32,
    #[arg(long, default_value_t = DEFAULT_MIN_CAPTION_FONT_PT)]
    min_caption_font_pt: f32,
    #[arg(long, default_value_t = 6)]
    max_iters: usize,
    /// Exit with code 2 if any post-edit critique error (or warning with `--strict`) remains.
    #[arg(long)]
    fail_on_critique: bool,
    #[arg(long)]
    strict: bool,
    #[command(flatten)]
    fonts: FontArgs,
}

#[derive(Debug, Args)]
struct ReplaceImageArgs {
    /// Source `.pptx` presentation.
    input: PathBuf,
    /// 0-based slide index containing the picture to replace.
    #[arg(long)]
    slide: usize,
    /// Target picture by OOXML `p:cNvPr/@id`.
    #[arg(long)]
    shape_id: Option<u32>,
    /// Target picture by OOXML `p:cNvPr/@name`.
    #[arg(long)]
    shape_name: Option<String>,
    /// Target picture by placeholder type (e.g. `pic`).
    #[arg(long)]
    placeholder: Option<String>,
    /// 0-based match index when multiple pictures match (default `0`).
    #[arg(long, default_value_t = 0)]
    occurrence: usize,
    /// Replacement image file path (PNG, JPEG, SVG, WebP, GIF).
    #[arg(long)]
    image: PathBuf,
    /// Aspect-ratio fitting mode (`cover`, `contain`, or `stretch`; default `cover`).
    #[arg(long, value_enum, default_value_t = ImageFitArg::Cover)]
    fit: ImageFitArg,
    /// Optional updated alt text (`descr`) on the picture.
    #[arg(long)]
    alt: Option<String>,
    /// Optional target DPI cap (e.g. `220`) to downsample oversized replacement images.
    #[arg(long)]
    max_image_dpi: Option<f32>,
    /// JPEG quality (`1..=100`, default `85`) when downsampling opaque images.
    #[arg(long, default_value_t = 85)]
    image_quality: u8,
    #[arg(long)]
    asset_root: Option<PathBuf>,
    /// Destination `.pptx` path.
    #[arg(short, long)]
    output: PathBuf,
}

#[derive(Debug, Args)]
struct ReplaceArgs {
    input: PathBuf,
    #[arg(long)]
    replacements: PathBuf,
    #[arg(short, long)]
    output: PathBuf,
    /// Run anti-overlap/overflow auto-fix after replacing text (requires `--font-dir` or `--system-fonts`).
    #[arg(long)]
    auto_fix: bool,
    #[command(flatten)]
    fonts: FontArgs,
}

#[derive(Debug, Args)]
struct ValidateArgs {
    input: PathBuf,
    #[arg(long)]
    critique: bool,
    #[arg(long)]
    strict: bool,
    #[command(flatten)]
    fonts: FontArgs,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Layout a deck JSON IR, run --critique, and optionally emit PNG previews, thumbnail, and PPTX.
    Build(Box<BuildArgs>),
    /// Layout, audit, auto-patch, and export a 2D vector Figure / Card / Poster / Wireframe to SVG, PNG, PDF, and/or PPTX.
    Figure(Box<FigureArgs>),
    /// Audit either a Layout IR JSON or an existing `.pptx` for overflow, overlap, clipping, contrast, and density.
    Critique(Box<CritiqueArgs>),
    /// Auto-repair text overflow, overlap, clipping, and CJK line-spacing bloat in an existing `.pptx`.
    Fix(Box<FixArgs>),
    /// Render per-slide PNG, SVG, and/or vector PDF previews from a Layout IR JSON, Figure JSON, or existing `.pptx`.
    Render(Box<RenderArgs>),
    /// Render a labeled contact-sheet thumbnail grid PNG from a Layout IR JSON or `.pptx` (replaces `thumbnail.py`).
    Thumbnail(Box<ThumbnailArgs>),
    /// Inspect an existing `.pptx` and dump slides, shapes, tables, charts, media, and notes (replaces `inventory.py`).
    Inspect {
        input: PathBuf,
        #[arg(long, value_enum, default_value_t = InspectFormat::Json)]
        format: InspectFormat,
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Surgically edit an existing `.pptx` using a transactional `PptxEditPlan` JSON (charts+xlsx, tables, images, text, bounds, style, insert/delete nodes & slides, notes, scoped reflow).
    Edit(Box<EditArgs>),
    /// Replace a `<p:pic>` image in an existing `.pptx` with aspect-ratio-safe `<a:srcRect>` recalculation (supports PNG/JPEG/SVG/WebP/GIF).
    ReplaceImage(Box<ReplaceImageArgs>),
    /// Replace `{{variables}}` (including split runs) and/or per-shape paragraphs in a `.pptx` (replaces `replace.py`).
    Replace(Box<ReplaceArgs>),
    /// Reorder, duplicate, or omit slides by comma-separated index list (e.g. `0,2,2,1`, replaces `rearrange.py`).
    Rearrange {
        input: PathBuf,
        #[arg(long, value_delimiter = ',')]
        slides: Vec<usize>,
        #[arg(long)]
        one_based: bool,
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Add a blank slide from a template layout or duplicate an existing slide (replaces `add_slide.py`).
    AddSlide {
        input: PathBuf,
        /// Layout name, 0-based index, or part path (mutually exclusive with `--duplicate`).
        #[arg(short, long, conflicts_with = "duplicate")]
        layout: Option<String>,
        /// 0-based slide index to duplicate.
        #[arg(long)]
        duplicate: Option<usize>,
        /// 0-based insertion position (defaults to end of deck).
        #[arg(long)]
        at: Option<usize>,
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Remove orphaned parts, SHA-256 deduplicate `ppt/media/*`, and optionally downsample oversized images (replaces `clean.py`).
    Clean {
        input: PathBuf,
        #[arg(short, long)]
        output: PathBuf,
        /// Optional target DPI cap (e.g. `220`) to downsample oversized embedded images inside `ppt/media/*`.
        #[arg(long)]
        max_image_dpi: Option<f32>,
        /// JPEG quality (`1..=100`, default `85`) used when re-encoding opaque photos.
        #[arg(long, default_value_t = 85)]
        image_quality: u8,
    },
    /// Safely unpack a `.pptx`/`.potx` archive with pretty-printed XML (replaces `unpack.py`).
    Unpack { input: PathBuf, out_dir: PathBuf },
    /// Safely repack an unpacked PPTX directory into a valid `.pptx` (replaces `pack.py`).
    Pack {
        in_dir: PathBuf,
        output: PathBuf,
        #[arg(long)]
        no_validate: bool,
    },
    /// Validate OPC/OOXML structural integrity (and optionally run layout `--critique`).
    Validate(Box<ValidateArgs>),
    /// List or render built-in parameterized Studio Templates (`economist_spread`, `linear_kpi_card`, `nature_multipanel`, `bauhaus_poster`, `cad_redline_spec`).
    Template {
        #[command(subcommand)]
        action: TemplateAction,
    },
    /// Generate JSON Schema (Draft 2020-12) files for `Layout IR` and `CritiqueReport`.
    Schema {
        #[arg(long, default_value = "schemas")]
        out_dir: PathBuf,
    },
    /// Run a stdio JSON-RPC 2.0 MCP (Model Context Protocol) server exposing `rust-pptx` tools to AI agents.
    Mcp {
        /// Optional workspace root confining all per-request MCP file/directory paths.
        #[arg(long)]
        root: Option<PathBuf>,
        #[command(flatten)]
        fonts: FontArgs,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::from(1)
        }
    }
}

fn is_pptx_path(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .map(|e| matches!(e.to_ascii_lowercase().as_str(), "pptx" | "potx"))
        .unwrap_or(false)
}

fn load_any_input(
    input: &Path,
    font_args: &FontArgs,
    asset_root: Option<PathBuf>,
) -> Result<(ResolvedDeck, AssetStore, DeckConstraints, CosmicMeasurer), Box<dyn std::error::Error>>
{
    if is_pptx_path(input) {
        let mut measurer = CosmicMeasurer::new(font_args.to_config("zh-CN".into(), Vec::new()))?;
        let loaded = read_pptx(input, Some(&mut measurer))?;
        let c = DeckConstraints {
            check_safe_margin: false,
            ..Default::default()
        };
        Ok((loaded.resolved, loaded.assets, c, measurer))
    } else {
        let raw = String::from_utf8(read_file_bounded(input, MAX_XML_PART_BYTES)?)?;
        let deck = Deck::from_json_deck_or_figure(&raw)?;
        deck.validate()?;
        let base_dir = input
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let extra = resolve_deck_font_dirs(&deck, &base_dir);
        let mut measurer =
            CosmicMeasurer::new(font_args.to_config(deck.meta.locale.clone(), extra))?;
        let mut assets = AssetStore::new();
        let lopts = LayoutOptions {
            base_dir,
            asset_root,
        };
        let res =
            rust_pptx::layout::layout_deck_with_assets(&deck, &mut measurer, &mut assets, &lopts)?;
        Ok((res, assets, deck.constraints, measurer))
    }
}

fn resolve_deck_font_dirs(deck: &Deck, base_dir: &Path) -> Vec<PathBuf> {
    deck.theme
        .fonts
        .dirs
        .iter()
        .map(|d| {
            if d.is_absolute() {
                d.clone()
            } else {
                base_dir.join(d)
            }
        })
        .filter(|d| d.exists())
        .collect()
}

fn write_text_out(path: Option<&PathBuf>, content: &str) -> Result<(), Box<dyn std::error::Error>> {
    match path {
        Some(p) if p.as_os_str() != "-" => {
            write_file_atomic(p, content.as_bytes())?;
            eprintln!("wrote {}", p.display());
        }
        _ => println!("{content}"),
    }
    Ok(())
}

fn run(cli: Cli) -> Result<ExitCode, Box<dyn std::error::Error>> {
    match cli.command {
        Command::Schema { out_dir } => cmd_schema(out_dir),
        Command::Build(args) => cmd_build(*args),
        Command::Figure(args) => cmd_figure(*args),
        Command::Template { action } => cmd_template(action),
        Command::Critique(args) => cmd_critique(*args),
        Command::Fix(args) => cmd_fix(*args),
        Command::Render(args) => cmd_render(*args),
        Command::Thumbnail(args) => cmd_thumbnail(*args),
        Command::Inspect {
            input,
            format,
            output,
        } => cmd_inspect(input, format, output),
        Command::Edit(args) => cmd_edit(*args),
        Command::ReplaceImage(args) => cmd_replace_image(*args),
        Command::Replace(args) => cmd_replace(*args),
        Command::Rearrange {
            input,
            slides,
            one_based,
            output,
        } => {
            let rep = rearrange_pptx(&input, &output, &slides, one_based)?;
            eprintln!(
                "rearranged {} slide(s) ({} -> {} bytes, removed {} orphan part(s)) -> {}",
                slides.len(),
                rep.bytes_before,
                rep.bytes_after,
                rep.removed_parts.len(),
                output.display()
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::AddSlide {
            input,
            layout,
            duplicate,
            at,
            output,
        } => {
            let source = match (layout, duplicate) {
                (Some(l), None) => AddSlideSource::Layout(l),
                (None, Some(d)) => AddSlideSource::Duplicate(d),
                _ => {
                    return Err(
                        "specify either --layout <name|index|path> or --duplicate <idx>".into(),
                    );
                }
            };
            add_slide_pptx(&input, &output, source, at)?;
            eprintln!("wrote {}", output.display());
            Ok(ExitCode::SUCCESS)
        }
        Command::Clean {
            input,
            output,
            max_image_dpi,
            image_quality,
        } => {
            let rep = clean_pptx_with_options(
                &input,
                &output,
                &CleanOptions {
                    max_image_dpi,
                    image_quality,
                },
            )?;
            eprintln!(
                "cleaned {} -> {} (removed {}, deduped {} media, downsampled {} images, {} -> {} bytes)",
                input.display(),
                output.display(),
                rep.removed_parts.len(),
                rep.deduplicated_media,
                rep.images_downsampled,
                rep.bytes_before,
                rep.bytes_after
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::Unpack { input, out_dir } => {
            let rep = unpack_pptx(&input, &out_dir)?;
            eprintln!(
                "unpacked {} file(s) ({} bytes) -> {}",
                rep.files_written,
                rep.total_bytes,
                out_dir.display()
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::Pack {
            in_dir,
            output,
            no_validate,
        } => {
            let rep = pack_pptx(&in_dir, &output, !no_validate)?;
            eprintln!(
                "packed {} file(s) ({} bytes, validated={}) -> {}",
                rep.files_packed,
                rep.bytes_written,
                rep.validated,
                output.display()
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::Mcp { root, fonts } => {
            let mut cfg =
                rust_pptx::mcp::McpConfig::new(fonts.to_config("zh-CN".to_string(), Vec::new()));
            cfg.workspace_root = root;
            rust_pptx::mcp::serve_stdio(cfg)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Validate(args) => cmd_validate(*args),
    }
}

#[inline(never)]
fn cmd_schema(out_dir: PathBuf) -> Result<ExitCode, Box<dyn std::error::Error>> {
    fs::create_dir_all(&out_dir)?;
    let ir_path = out_dir.join("layout-ir.schema.json");
    let cr_path = out_dir.join("critique-report.schema.json");
    let fg_path = out_dir.join("figure.schema.json");
    let ed_path = out_dir.join("pptx-edit-plan.schema.json");
    write_file_atomic(
        &ir_path,
        serde_json::to_string_pretty(&layout_ir_json_schema())?.as_bytes(),
    )?;
    write_file_atomic(
        &cr_path,
        serde_json::to_string_pretty(&critique_json_schema())?.as_bytes(),
    )?;
    write_file_atomic(
        &fg_path,
        serde_json::to_string_pretty(&figure_json_schema())?.as_bytes(),
    )?;
    write_file_atomic(
        &ed_path,
        serde_json::to_string_pretty(&pptx_edit_plan_json_schema())?.as_bytes(),
    )?;
    eprintln!("wrote {}", ir_path.display());
    eprintln!("wrote {}", cr_path.display());
    eprintln!("wrote {}", fg_path.display());
    eprintln!("wrote {}", ed_path.display());
    Ok(ExitCode::SUCCESS)
}

#[inline(never)]
fn cmd_build(args: BuildArgs) -> Result<ExitCode, Box<dyn std::error::Error>> {
    let BuildArgs {
        input,
        fonts,
        asset_root,
        critique,
        png_dir,
        png_scale,
        balanced_png,
        quantize_png,
        thumbnail,
        debug_overlay,
        svg_dir,
        svg_text_to_path,
        pdf,
        pdf_outlined,
        pptx,
        template,
        preserve_slides,
        layout_part,
        validate_pptx: do_validate,
        inline_chart_data,
        max_image_dpi,
        image_quality,
        density_preset,
        patch,
        auto_patch,
        max_iters,
        emit_patched,
        parity_buffer,
        fail_on_critique,
        strict,
    } = args;

    let t0 = Instant::now();
    let raw = String::from_utf8(read_file_bounded(&input, MAX_XML_PART_BYTES)?)?;
    let mut deck = Deck::from_json_deck_or_figure(&raw)?;
    if let Some(p) = density_preset {
        let keep_pb = deck.constraints.parity_buffer_pct;
        deck.constraints = DeckConstraints::from_preset(p.into());
        deck.constraints.parity_buffer_pct = keep_pb;
    }
    if let Some(pb) = parity_buffer {
        deck.constraints.parity_buffer_pct = pb;
    }
    deck.validate()?;

    if let Some(patch_path) = patch {
        let ps_raw = String::from_utf8(read_file_bounded(&patch_path, MAX_XML_PART_BYTES)?)?;
        let ps: PatchSet = serde_json::from_str(&ps_raw)?;
        deck = apply_patches(&deck, &ps.ops)?;
    }

    let base_dir = input
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let extra = resolve_deck_font_dirs(&deck, &base_dir);
    let mut measurer = CosmicMeasurer::new(fonts.to_config(deck.meta.locale.clone(), extra))?;
    let mut assets = AssetStore::new();
    let layout_opts = LayoutOptions {
        base_dir,
        asset_root,
    };

    let loop_res = run_pipeline_with_assets(
        deck,
        &mut measurer,
        &mut assets,
        &layout_opts,
        &LoopOptions {
            auto_patch,
            max_iters,
            stop_on_zero_errors: false,
        },
    )?;

    if let Some(out_json) = emit_patched {
        write_file_atomic(
            &out_json,
            serde_json::to_string_pretty(&loop_res.deck)?.as_bytes(),
        )?;
        eprintln!(
            "wrote patched deck ({} ops) -> {}",
            loop_res.applied_patches.len(),
            out_json.display()
        );
    }

    if let Some(dir) = png_dir {
        let tp = Instant::now();
        let paths = render_deck_pngs(
            &loop_res.resolved,
            &mut measurer,
            &assets,
            Some(&loop_res.report),
            &dir,
            &RenderOptions {
                scale: png_scale,
                draw_safe_margin: debug_overlay,
                draw_critique_overlay: debug_overlay,
                fast_png: !balanced_png,
                quantize_png,
            },
        )?;
        eprintln!(
            "rendered {} PNG(s) in {:.1} ms -> {}",
            paths.len(),
            tp.elapsed().as_secs_f64() * 1000.0,
            dir.display()
        );
    }

    if let Some(thumb_path) = thumbnail {
        let tt = Instant::now();
        let bytes = render_thumbnail_grid(
            &loop_res.resolved,
            &mut measurer,
            &assets,
            &ThumbnailOptions {
                fast_png: !balanced_png,
                quantize_png,
                ..Default::default()
            },
        )?;
        write_file_atomic(&thumb_path, &bytes)?;
        eprintln!(
            "rendered thumbnail grid ({} bytes) in {:.1} ms -> {}",
            bytes.len(),
            tt.elapsed().as_secs_f64() * 1000.0,
            thumb_path.display()
        );
    }

    if let Some(sdir) = svg_dir {
        let ts = Instant::now();
        let paths = export_deck_svgs(
            &loop_res.resolved,
            &mut measurer,
            &assets,
            &sdir,
            &SvgOptions {
                text_to_path: svg_text_to_path,
                embed_images: true,
                max_image_dpi,
                image_quality,
            },
        )?;
        eprintln!(
            "exported {} SVG(s) in {:.1} ms -> {}",
            paths.len(),
            ts.elapsed().as_secs_f64() * 1000.0,
            sdir.display()
        );
    }

    if let Some(pdf_path) = pdf {
        export_pdf_deck_cli(
            &loop_res.resolved,
            &mut measurer,
            &assets,
            &pdf_path,
            pdf_outlined,
            max_image_dpi,
            image_quality,
        )?;
    }

    if let Some(pptx_path) = pptx {
        let tx = Instant::now();
        let rep = export_pptx_with_assets(
            &loop_res.resolved,
            &assets,
            &pptx_path,
            &ExportOptions {
                template_pptx: template,
                default_layout_part: layout_part,
                preserve_existing_slides: preserve_slides,
                include_notes: true,
                embed_chart_workbooks: !inline_chart_data,
                max_image_dpi,
                image_quality,
                ..Default::default()
            },
        )?;
        eprintln!(
            "exported {} slide(s) ({} bytes, notes={}, charts={}, media={}, template={}, preserved={}) in {:.1} ms -> {}",
            rep.slide_count,
            rep.bytes_written,
            rep.notes_written,
            rep.charts_written,
            rep.media_written,
            rep.used_template,
            rep.preserved_parts,
            tx.elapsed().as_secs_f64() * 1000.0,
            rep.output_path.display()
        );
        if do_validate {
            let vrep = validate_pptx(&pptx_path)?;
            if !vrep.valid {
                eprintln!("PPTX validation failed: {:?}", vrep.errors);
                return Ok(ExitCode::from(3));
            }
            eprintln!("validated PPTX: OK ({} parts)", vrep.part_count);
        }
    }

    if fonts.print_fonts {
        eprint!(
            "{}",
            format_font_report(
                measurer.loaded_summary(),
                &loop_res.report.effective_fonts,
                &loop_res.report.missing_glyphs,
            )
        );
    }

    if let Some(target) = critique {
        let json = serde_json::to_string_pretty(&loop_res.report)?;
        write_text_out(Some(&PathBuf::from(target)), &json)?;
    }

    eprintln!(
        "done in {:.1} ms (iters={}, errors={}, warnings={}, passed={})",
        t0.elapsed().as_secs_f64() * 1000.0,
        loop_res.iterations,
        loop_res.report.summary.error_count,
        loop_res.report.summary.warning_count,
        loop_res.report.summary.passed
    );

    if fail_on_critique {
        let failed = loop_res.report.summary.error_count > 0
            || (strict && loop_res.report.summary.warning_count > 0);
        if failed {
            return Ok(ExitCode::from(2));
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[inline(never)]
fn cmd_figure(args: FigureArgs) -> Result<ExitCode, Box<dyn std::error::Error>> {
    let FigureArgs {
        input,
        fonts,
        asset_root,
        svg,
        svg_text_to_path,
        png,
        png_scale,
        balanced_png,
        quantize_png,
        debug_overlay,
        pdf,
        pdf_outlined,
        pptx,
        max_image_dpi,
        image_quality,
        critique,
        patch,
        auto_patch,
        max_iters,
        emit_patched,
        fail_on_critique,
        strict,
    } = args;

    let raw = String::from_utf8(read_file_bounded(&input, MAX_XML_PART_BYTES)?)?;
    let mut deck = Deck::from_json_deck_or_figure(&raw)?;
    deck.validate()?;

    if let Some(patch_path) = patch {
        let ps_raw = String::from_utf8(read_file_bounded(&patch_path, MAX_XML_PART_BYTES)?)?;
        let ps: PatchSet = serde_json::from_str(&ps_raw)?;
        deck = apply_patches(&deck, &ps.ops)?;
    }

    let base_dir = input
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    run_figure_deck(
        deck,
        base_dir,
        asset_root,
        fonts,
        FigureRunOpts {
            svg,
            svg_text_to_path,
            png,
            png_scale,
            balanced_png,
            quantize_png,
            debug_overlay,
            pdf,
            pdf_outlined,
            pptx,
            max_image_dpi,
            image_quality,
            critique,
            auto_patch,
            max_iters,
            emit_patched,
            fail_on_critique,
            strict,
        },
    )
}

#[inline(never)]
fn cmd_template(action: TemplateAction) -> Result<ExitCode, Box<dyn std::error::Error>> {
    match action {
        TemplateAction::List { json: as_json } => {
            let list = rust_pptx::templates::list_templates();
            if as_json {
                println!("{}", serde_json::to_string_pretty(&list)?);
            } else {
                for t in list {
                    println!(
                        "{:<20} ({}x{} pt)  {}",
                        t.id, t.canvas_pt[0], t.canvas_pt[1], t.name
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        TemplateAction::Build(args) => {
            let TemplateBuildArgs {
                template,
                params,
                fonts,
                svg,
                svg_text_to_path,
                png,
                png_scale,
                balanced_png,
                quantize_png,
                debug_overlay,
                pdf,
                pdf_outlined,
                pptx,
                max_image_dpi,
                image_quality,
                critique,
                auto_patch,
                max_iters,
                emit_ir,
                fail_on_critique,
                strict,
            } = *args;
            let params_val: serde_json::Value = match params {
                Some(p) => {
                    let raw = String::from_utf8(read_file_bounded(&p, MAX_XML_PART_BYTES)?)?;
                    serde_json::from_str(&raw)?
                }
                None => serde_json::Value::Null,
            };
            let deck = rust_pptx::templates::build_template(&template, &params_val)?;
            deck.validate()?;
            run_figure_deck(
                deck,
                PathBuf::from("."),
                None,
                fonts,
                FigureRunOpts {
                    svg,
                    svg_text_to_path,
                    png,
                    png_scale,
                    balanced_png,
                    quantize_png,
                    debug_overlay,
                    pdf,
                    pdf_outlined,
                    pptx,
                    max_image_dpi,
                    image_quality,
                    critique,
                    auto_patch,
                    max_iters,
                    emit_patched: emit_ir,
                    fail_on_critique,
                    strict,
                },
            )
        }
    }
}

#[inline(never)]
fn cmd_critique(args: CritiqueArgs) -> Result<ExitCode, Box<dyn std::error::Error>> {
    let CritiqueArgs {
        input,
        fonts,
        asset_root,
        output,
        min_font_pt,
        min_caption_font_pt,
        density_preset,
        fail_on_critique,
        strict,
    } = args;
    let (resolved, _, mut constraints, measurer) = load_any_input(&input, &fonts, asset_root)?;
    if let Some(p) = density_preset {
        let keep_safe = constraints.check_safe_margin;
        constraints = DeckConstraints::from_preset(p.into());
        constraints.check_safe_margin = keep_safe;
    }
    if let Some(v) = min_font_pt {
        constraints.min_font_pt = v;
    }
    if let Some(v) = min_caption_font_pt {
        constraints.min_caption_font_pt = v;
    }
    let report = critique_resolved(&constraints, &resolved);
    if fonts.print_fonts {
        eprint!(
            "{}",
            format_font_report(
                measurer.loaded_summary(),
                &report.effective_fonts,
                &report.missing_glyphs,
            )
        );
    }
    write_text_out(output.as_ref(), &serde_json::to_string_pretty(&report)?)?;
    if fail_on_critique {
        let failed = report.summary.error_count > 0 || (strict && report.summary.warning_count > 0);
        if failed {
            return Ok(ExitCode::from(2));
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[inline(never)]
fn cmd_fix(args: FixArgs) -> Result<ExitCode, Box<dyn std::error::Error>> {
    let FixArgs {
        input,
        output,
        fonts,
        min_font_pt,
        min_caption_font_pt,
        gap_pt,
        margin_pt,
        max_iters,
        keep_spc_pct,
        report,
    } = args;
    let t0 = Instant::now();
    let mut measurer = CosmicMeasurer::new(fonts.to_config("zh-CN".into(), Vec::new()))?;
    let rep = fix_pptx(
        &input,
        &output,
        &mut measurer,
        &FixOptions {
            min_font_pt,
            min_caption_font_pt,
            gap_pt,
            margin_pt,
            max_iters,
            normalize_line_spacing: !keep_spc_pct,
        },
    )?;
    if fonts.print_fonts {
        eprint!(
            "{}",
            format_font_report(
                measurer.loaded_summary(),
                &rep.after.effective_fonts,
                &rep.after.missing_glyphs,
            )
        );
    }
    eprintln!(
        "fixed {} -> {} in {:.1} ms (iters={}, shapes_modified={}, errors {} -> {}, warnings {} -> {})",
        input.display(),
        output.display(),
        t0.elapsed().as_secs_f64() * 1000.0,
        rep.iterations,
        rep.shapes_modified,
        rep.before.summary.error_count,
        rep.after.summary.error_count,
        rep.before.summary.warning_count,
        rep.after.summary.warning_count
    );
    if let Some(rp) = report {
        write_file_atomic(&rp, serde_json::to_string_pretty(&rep)?.as_bytes())?;
    }
    Ok(ExitCode::SUCCESS)
}

#[inline(never)]
fn cmd_render(args: RenderArgs) -> Result<ExitCode, Box<dyn std::error::Error>> {
    let RenderArgs {
        input,
        png_dir,
        svg_dir,
        svg_text_to_path,
        pdf,
        pdf_outlined,
        max_image_dpi,
        image_quality,
        fonts,
        asset_root,
        scale,
        balanced_png,
        quantize_png,
        debug_overlay,
        min_font_pt,
        min_caption_font_pt,
    } = args;
    if png_dir.is_none() && svg_dir.is_none() && pdf.is_none() {
        return Err("specify at least one of --png-dir, --svg-dir, or --pdf".into());
    }
    let t0 = Instant::now();
    let (resolved, assets, mut constraints, mut measurer) =
        load_any_input(&input, &fonts, asset_root)?;
    if let Some(v) = min_font_pt {
        constraints.min_font_pt = v;
    }
    if let Some(v) = min_caption_font_pt {
        constraints.min_caption_font_pt = v;
    }
    let report = if debug_overlay {
        Some(critique_resolved(&constraints, &resolved))
    } else {
        None
    };
    if let Some(dir) = png_dir {
        let paths = render_deck_pngs(
            &resolved,
            &mut measurer,
            &assets,
            report.as_ref(),
            &dir,
            &RenderOptions {
                scale,
                draw_safe_margin: debug_overlay,
                draw_critique_overlay: debug_overlay,
                fast_png: !balanced_png,
                quantize_png,
            },
        )?;
        eprintln!(
            "rendered {} PNG(s) in {:.1} ms -> {}",
            paths.len(),
            t0.elapsed().as_secs_f64() * 1000.0,
            dir.display()
        );
    }
    if let Some(sdir) = svg_dir {
        let ts = Instant::now();
        let paths = export_deck_svgs(
            &resolved,
            &mut measurer,
            &assets,
            &sdir,
            &SvgOptions {
                text_to_path: svg_text_to_path,
                embed_images: true,
                max_image_dpi,
                image_quality,
            },
        )?;
        eprintln!(
            "exported {} SVG(s) in {:.1} ms -> {}",
            paths.len(),
            ts.elapsed().as_secs_f64() * 1000.0,
            sdir.display()
        );
    }
    if let Some(pdf_path) = pdf {
        export_pdf_deck_cli(
            &resolved,
            &mut measurer,
            &assets,
            &pdf_path,
            pdf_outlined,
            max_image_dpi,
            image_quality,
        )?;
    }
    Ok(ExitCode::SUCCESS)
}

#[inline(never)]
fn cmd_thumbnail(args: ThumbnailArgs) -> Result<ExitCode, Box<dyn std::error::Error>> {
    let ThumbnailArgs {
        input,
        output,
        fonts,
        asset_root,
        cols,
        thumb_width,
        balanced_png,
        quantize_png,
    } = args;
    let t0 = Instant::now();
    let (resolved, assets, _, mut measurer) = load_any_input(&input, &fonts, asset_root)?;
    let bytes = render_thumbnail_grid(
        &resolved,
        &mut measurer,
        &assets,
        &ThumbnailOptions {
            cols,
            thumb_width_px: thumb_width,
            fast_png: !balanced_png,
            quantize_png,
            ..Default::default()
        },
    )?;
    write_file_atomic(&output, &bytes)?;
    eprintln!(
        "rendered thumbnail grid ({} slides, {} bytes) in {:.1} ms -> {}",
        resolved.slides.len(),
        bytes.len(),
        t0.elapsed().as_secs_f64() * 1000.0,
        output.display()
    );
    Ok(ExitCode::SUCCESS)
}

#[inline(never)]
fn cmd_inspect(
    input: PathBuf,
    format: InspectFormat,
    output: Option<PathBuf>,
) -> Result<ExitCode, Box<dyn std::error::Error>> {
    let loaded = read_pptx(&input, None)?;
    let text = match format {
        InspectFormat::Json => serde_json::to_string_pretty(&loaded.inventory)?,
        InspectFormat::Markdown | InspectFormat::Text => {
            format_inventory_markdown(&loaded.inventory)
        }
    };
    write_text_out(output.as_ref(), &text)?;
    Ok(ExitCode::SUCCESS)
}

#[inline(never)]
fn cmd_edit(args: EditArgs) -> Result<ExitCode, Box<dyn std::error::Error>> {
    let t0 = Instant::now();
    let raw = String::from_utf8(read_file_bounded(&args.ops, MAX_XML_PART_BYTES)?)?;
    let plan: PptxEditPlan = serde_json::from_str(&raw)?;
    let base_dir = args
        .ops
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();

    let need_measurer = args.fonts.system_fonts
        || !args.fonts.font_dirs.is_empty()
        || args
            .auto_fix_scope
            .is_some_and(|s| !matches!(s, AutoFixScopeArg::None))
        || plan.auto_fix_scope != AutoFixScope::None
        || args.diff_dir.is_some()
        || args.fail_on_critique;
    let mut measurer_opt = if need_measurer {
        Some(CosmicMeasurer::new(
            args.fonts.to_config("zh-CN".to_string(), Vec::new()),
        )?)
    } else {
        None
    };

    let eopts = EditOptions {
        base_dir,
        asset_root: args.asset_root,
        auto_fix_scope_override: args.auto_fix_scope.map(Into::into),
        max_image_dpi_override: args.max_image_dpi,
        image_quality_override: args.image_quality,
        diff_dir: args.diff_dir,
        diff_scale: args.diff_scale,
        min_font_pt: args.min_font_pt,
        min_caption_font_pt: args.min_caption_font_pt,
        max_fix_iters: args.max_iters,
    };

    let rep = edit_pptx(
        &args.input,
        &args.output,
        &plan,
        measurer_opt.as_mut(),
        &eopts,
    )?;
    let json = serde_json::to_string_pretty(&rep)?;
    write_text_out(args.report.as_ref(), &json)?;
    eprintln!(
        "edited {} -> {} (ops={}, charts={}, tables={}, images={}, +shapes={}, -shapes={}, +slides={}, -slides={}, reflow_shapes={}, {} -> {} bytes) in {:.1} ms",
        args.input.display(),
        args.output.display(),
        rep.operations_applied,
        rep.charts_synced,
        rep.tables_updated,
        rep.images_replaced,
        rep.shapes_inserted,
        rep.shapes_deleted,
        rep.slides_inserted,
        rep.slides_deleted,
        rep.auto_fix_shapes_adjusted,
        rep.bytes_before,
        rep.bytes_after,
        t0.elapsed().as_secs_f64() * 1000.0
    );

    if args.fail_on_critique
        && let Some(ref after) = rep.critique_after
    {
        let failed =
            after.summary.error_count > 0 || (args.strict && after.summary.warning_count > 0);
        if failed {
            return Ok(ExitCode::from(2));
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[inline(never)]
fn cmd_replace_image(args: ReplaceImageArgs) -> Result<ExitCode, Box<dyn std::error::Error>> {
    let target = ShapeSelector {
        slide_index: args.slide,
        shape_id: args.shape_id,
        shape_name: args.shape_name,
        placeholder_type: args.placeholder,
        kind: Some(ShapeKindFilter::Image),
        occurrence: args.occurrence,
        ..Default::default()
    };
    let plan = PptxEditPlan {
        operations: vec![EditOp::ReplaceImage {
            target,
            src: args.image.to_string_lossy().into_owned(),
            fit: Some(args.fit.into()),
            alt: args.alt,
            max_image_dpi: args.max_image_dpi,
            image_quality: Some(args.image_quality),
        }],
        ..Default::default()
    };
    let eopts = EditOptions {
        base_dir: PathBuf::from("."),
        asset_root: args.asset_root,
        ..Default::default()
    };
    let rep = edit_pptx(&args.input, &args.output, &plan, None, &eopts)?;
    eprintln!(
        "replaced image in {} -> {} (orphans_removed={}, {} -> {} bytes)",
        args.input.display(),
        args.output.display(),
        rep.orphans_removed,
        rep.bytes_before,
        rep.bytes_after
    );
    Ok(ExitCode::SUCCESS)
}

#[inline(never)]
fn cmd_replace(args: ReplaceArgs) -> Result<ExitCode, Box<dyn std::error::Error>> {
    let ReplaceArgs {
        input,
        replacements,
        output,
        auto_fix,
        fonts,
    } = args;
    let spec_raw = String::from_utf8(read_file_bounded(&replacements, MAX_XML_PART_BYTES)?)?;
    let spec: ReplaceSpec = serde_json::from_str(&spec_raw)?;
    let rep = replace_pptx(&input, &output, &spec)?;
    eprintln!(
        "replaced vars={}, shapes={}, slides_modified={} -> {}",
        rep.variable_replacements,
        rep.shape_replacements,
        rep.slides_modified,
        output.display()
    );
    if auto_fix {
        let mut measurer = CosmicMeasurer::new(fonts.to_config("zh-CN".into(), Vec::new()))?;
        let frep = fix_pptx(&output, &output, &mut measurer, &FixOptions::default())?;
        eprintln!(
            "post-replace auto-fix: errors {} -> {}",
            frep.before.summary.error_count, frep.after.summary.error_count
        );
    }
    Ok(ExitCode::SUCCESS)
}

#[inline(never)]
fn cmd_validate(args: ValidateArgs) -> Result<ExitCode, Box<dyn std::error::Error>> {
    let ValidateArgs {
        input,
        critique,
        strict,
        fonts,
    } = args;
    let rep = validate_pptx(&input)?;
    println!("{}", serde_json::to_string_pretty(&rep)?);
    let mut failed = !rep.valid || (strict && !rep.warnings.is_empty());
    if critique {
        let (resolved, _, constraints, _) = load_any_input(&input, &fonts, None)?;
        let crep = critique_resolved(&constraints, &resolved);
        eprintln!(
            "critique: errors={}, warnings={}",
            crep.summary.error_count, crep.summary.warning_count
        );
        if crep.summary.error_count > 0 || (strict && crep.summary.warning_count > 0) {
            failed = true;
        }
    }
    Ok(if failed {
        ExitCode::from(2)
    } else {
        ExitCode::SUCCESS
    })
}

#[cfg(feature = "pdf")]
#[allow(clippy::too_many_arguments)]
fn export_pdf_deck_cli(
    resolved: &ResolvedDeck,
    measurer: &mut CosmicMeasurer,
    assets: &AssetStore,
    pdf_path: &Path,
    outlined_text: bool,
    max_image_dpi: Option<f32>,
    image_quality: u8,
) -> Result<(), Box<dyn std::error::Error>> {
    let tp = Instant::now();
    let rep = export_deck_pdf(
        resolved,
        measurer,
        assets,
        pdf_path,
        &PdfOptions {
            outlined_text,
            max_image_dpi,
            image_quality,
        },
    )?;
    eprintln!(
        "exported PDF ({} page(s), {} bytes, {} subset font(s)) in {:.1} ms -> {}",
        rep.pages,
        rep.bytes,
        rep.fonts_embedded,
        tp.elapsed().as_secs_f64() * 1000.0,
        pdf_path.display()
    );
    Ok(())
}

#[cfg(not(feature = "pdf"))]
#[allow(clippy::too_many_arguments)]
fn export_pdf_deck_cli(
    _resolved: &ResolvedDeck,
    _measurer: &mut CosmicMeasurer,
    _assets: &AssetStore,
    _pdf_path: &Path,
    _outlined_text: bool,
    _max_image_dpi: Option<f32>,
    _image_quality: u8,
) -> Result<(), Box<dyn std::error::Error>> {
    Err("PDF export requires the `pdf` feature (enabled by default)".into())
}

#[cfg(feature = "pdf")]
#[allow(clippy::too_many_arguments)]
fn export_pdf_slide_cli(
    slide: &rust_pptx::layout::ResolvedSlide,
    canvas: &rust_pptx::ir::Canvas,
    theme: &rust_pptx::ir::Theme,
    title: &str,
    measurer: &mut CosmicMeasurer,
    assets: &AssetStore,
    pdf_path: &Path,
    outlined_text: bool,
    max_image_dpi: Option<f32>,
    image_quality: u8,
) -> Result<(), Box<dyn std::error::Error>> {
    let tp = Instant::now();
    let rep = export_slide_pdf(
        slide,
        canvas,
        theme,
        title,
        measurer,
        assets,
        pdf_path,
        &PdfOptions {
            outlined_text,
            max_image_dpi,
            image_quality,
        },
    )?;
    eprintln!(
        "exported PDF (1 page, {} bytes, {} subset font(s)) in {:.1} ms -> {}",
        rep.bytes,
        rep.fonts_embedded,
        tp.elapsed().as_secs_f64() * 1000.0,
        pdf_path.display()
    );
    Ok(())
}

#[cfg(not(feature = "pdf"))]
#[allow(clippy::too_many_arguments)]
fn export_pdf_slide_cli(
    _slide: &rust_pptx::layout::ResolvedSlide,
    _canvas: &rust_pptx::ir::Canvas,
    _theme: &rust_pptx::ir::Theme,
    _title: &str,
    _measurer: &mut CosmicMeasurer,
    _assets: &AssetStore,
    _pdf_path: &Path,
    _outlined_text: bool,
    _max_image_dpi: Option<f32>,
    _image_quality: u8,
) -> Result<(), Box<dyn std::error::Error>> {
    Err("PDF export requires the `pdf` feature (enabled by default)".into())
}

struct FigureRunOpts {
    svg: Option<PathBuf>,
    svg_text_to_path: bool,
    png: Option<PathBuf>,
    png_scale: f32,
    balanced_png: bool,
    quantize_png: bool,
    debug_overlay: bool,
    pdf: Option<PathBuf>,
    pdf_outlined: bool,
    pptx: Option<PathBuf>,
    max_image_dpi: Option<f32>,
    image_quality: u8,
    critique: Option<String>,
    auto_patch: bool,
    max_iters: usize,
    emit_patched: Option<PathBuf>,
    fail_on_critique: bool,
    strict: bool,
}

fn run_figure_deck(
    deck: Deck,
    base_dir: PathBuf,
    asset_root: Option<PathBuf>,
    fonts: FontArgs,
    opts: FigureRunOpts,
) -> Result<ExitCode, Box<dyn std::error::Error>> {
    let t0 = Instant::now();
    let extra = resolve_deck_font_dirs(&deck, &base_dir);
    let mut measurer = CosmicMeasurer::new(fonts.to_config(deck.meta.locale.clone(), extra))?;
    let mut assets = AssetStore::new();
    let layout_opts = LayoutOptions {
        base_dir,
        asset_root,
    };

    let loop_res = run_pipeline_with_assets(
        deck,
        &mut measurer,
        &mut assets,
        &layout_opts,
        &LoopOptions {
            auto_patch: opts.auto_patch,
            max_iters: opts.max_iters,
            stop_on_zero_errors: false,
        },
    )?;

    if let Some(out_json) = opts.emit_patched {
        write_file_atomic(
            &out_json,
            serde_json::to_string_pretty(&loop_res.deck)?.as_bytes(),
        )?;
        eprintln!(
            "wrote patched figure IR ({} ops) -> {}",
            loop_res.applied_patches.len(),
            out_json.display()
        );
    }

    let first_slide = loop_res
        .resolved
        .slides
        .first()
        .ok_or("figure produced 0 artboards")?;

    if let Some(svg_path) = opts.svg {
        let ts = Instant::now();
        write_slide_svg(
            first_slide,
            &loop_res.resolved.canvas,
            &loop_res.resolved.theme,
            &mut measurer,
            &assets,
            &svg_path,
            &SvgOptions {
                text_to_path: opts.svg_text_to_path,
                embed_images: true,
                max_image_dpi: opts.max_image_dpi,
                image_quality: opts.image_quality,
            },
        )?;
        eprintln!(
            "exported SVG ({}x{} pt) in {:.1} ms -> {}",
            loop_res.resolved.canvas.width_pt,
            loop_res.resolved.canvas.height_pt,
            ts.elapsed().as_secs_f64() * 1000.0,
            svg_path.display()
        );
    }

    if let Some(png_path) = opts.png {
        let tp = Instant::now();
        let mut decoded = std::collections::HashMap::new();
        let filtered: Vec<&rust_pptx::critique::CritiqueIssue> = loop_res
            .report
            .issues
            .iter()
            .filter(|i| i.slide_id == first_slide.id)
            .collect();
        let pm = render_slide_pixmap(
            first_slide,
            &loop_res.resolved.canvas,
            &loop_res.resolved.theme,
            &mut measurer,
            &assets,
            &mut decoded,
            Some(&filtered),
            &RenderOptions {
                scale: opts.png_scale,
                draw_safe_margin: opts.debug_overlay,
                draw_critique_overlay: opts.debug_overlay,
                fast_png: !opts.balanced_png,
                quantize_png: opts.quantize_png,
            },
        )?;
        let bytes = if opts.quantize_png {
            rust_pptx::assets::encode_pixmap_png_quantized(&pm, 256)?
        } else {
            rust_pptx::assets::encode_pixmap_png(&pm, !opts.balanced_png)?
        };
        write_file_atomic(&png_path, &bytes)?;
        eprintln!(
            "rendered PNG ({}x{} px, {} bytes) in {:.1} ms -> {}",
            pm.width(),
            pm.height(),
            bytes.len(),
            tp.elapsed().as_secs_f64() * 1000.0,
            png_path.display()
        );
    }

    if let Some(pdf_path) = opts.pdf {
        export_pdf_slide_cli(
            first_slide,
            &loop_res.resolved.canvas,
            &loop_res.resolved.theme,
            &loop_res.resolved.title,
            &mut measurer,
            &assets,
            &pdf_path,
            opts.pdf_outlined,
            opts.max_image_dpi,
            opts.image_quality,
        )?;
    }

    if let Some(pptx_path) = opts.pptx {
        let tx = Instant::now();
        let rep = export_pptx_with_assets(
            &loop_res.resolved,
            &assets,
            &pptx_path,
            &ExportOptions {
                max_image_dpi: opts.max_image_dpi,
                image_quality: opts.image_quality,
                ..Default::default()
            },
        )?;
        eprintln!(
            "exported PPTX ({} bytes) in {:.1} ms -> {}",
            rep.bytes_written,
            tx.elapsed().as_secs_f64() * 1000.0,
            rep.output_path.display()
        );
    }

    if fonts.print_fonts {
        eprint!(
            "{}",
            format_font_report(
                measurer.loaded_summary(),
                &loop_res.report.effective_fonts,
                &loop_res.report.missing_glyphs,
            )
        );
    }

    if let Some(target) = opts.critique {
        let json = serde_json::to_string_pretty(&loop_res.report)?;
        write_text_out(Some(&PathBuf::from(target)), &json)?;
    }

    eprintln!(
        "figure done in {:.1} ms (canvas={}x{} pt, iters={}, errors={}, warnings={}, passed={})",
        t0.elapsed().as_secs_f64() * 1000.0,
        loop_res.resolved.canvas.width_pt,
        loop_res.resolved.canvas.height_pt,
        loop_res.iterations,
        loop_res.report.summary.error_count,
        loop_res.report.summary.warning_count,
        loop_res.report.summary.passed
    );

    if opts.fail_on_critique {
        let failed = loop_res.report.summary.error_count > 0
            || (opts.strict && loop_res.report.summary.warning_count > 0);
        if failed {
            return Ok(ExitCode::from(2));
        }
    }
    Ok(ExitCode::SUCCESS)
}
