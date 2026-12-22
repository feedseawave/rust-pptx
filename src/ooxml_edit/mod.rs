//! Surgical, transactional `.pptx` editing engine (`rust-pptx v1.0.0`).
//!
//! Design invariant: **Surgical XML Patching**.
//! Any untouched slide, shape, `<p:timing>` animation, `<p:transition>`, `slideMaster`,
//! `slideLayout`, comment, SmartArt diagram, or `<p:extLst>` vendor extension is preserved
//! byte-for-byte via raw ZIP entry copying (`raw_copy_file`). All operations execute
//! atomically against an in-memory [`OpcDraft`]; if any selector fails, an asset violates
//! security checks, or final OPC/OOXML validation fails, no output file is written.

mod data_ops;
mod insert_ops;
mod xml_ops;

use crate::assets::{AssetError, encode_pixmap_png};
use crate::critique::{CritiqueReport, Severity, critique_resolved};
use crate::export_pptx::ExportError;
use crate::ir::{
    ChartSeries, DeckConstraints, Fill, HexColor, ImageFit, Node, Rect, Shadow, Slide, Stroke,
    TextAlign,
};
use crate::layout::LayoutError;
use crate::measure::{CosmicMeasurer, TextMeasurer};
use crate::ooxml_ops::{
    FixOptions, OpsError, ValidationReport, clean_pptx_bytes, fix_pptx_bytes_scoped,
    validate_pptx_bytes,
};
use crate::ooxml_read::{ReadPptxError, parse_doc, parse_rels, read_pptx_bytes};
use crate::render_png::{RenderError, RenderOptions, render_slide_pixmap};
use crate::security::{
    MAX_ZIP_ENTRY_BYTES, MAX_ZIP_TOTAL_BYTES, SecurityError, ZipBudget, read_file_bounded,
    read_zip_entry_bounded, reject_xml_dtd_and_check_depth, resolve_opc_target, scan_archive_names,
    write_file_atomic,
};
use schemars::{JsonSchema, schema_for};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{Cursor, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use thiserror::Error;
use tiny_skia::{Pixmap, PixmapPaint, Transform};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

/// Frozen `v1.0.0` schema version for [`PptxEditPlan`] and [`EditReport`].
pub const EDIT_PLAN_SCHEMA_VERSION: &str = "1.0.0";

pub(crate) const REL_SLIDE: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide";
pub(crate) const REL_NOTES: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/notesSlide";
pub(crate) const REL_NOTES_MASTER: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/notesMaster";
pub(crate) const REL_THEME: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme";
pub(crate) const REL_IMAGE: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/image";
pub(crate) const REL_HYPERLINK: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink";

pub(crate) const CT_SLIDE: &str =
    "application/vnd.openxmlformats-officedocument.presentationml.slide+xml";
pub(crate) const CT_NOTES: &str =
    "application/vnd.openxmlformats-officedocument.presentationml.notesSlide+xml";
pub(crate) const CT_NOTES_MASTER: &str =
    "application/vnd.openxmlformats-officedocument.presentationml.notesMaster+xml";
pub(crate) const CT_CHART: &str =
    "application/vnd.openxmlformats-officedocument.drawingml.chart+xml";
pub(crate) const CT_THEME: &str = "application/vnd.openxmlformats-officedocument.theme+xml";

/// Generate the frozen Draft 2020-12 JSON Schema for [`PptxEditPlan`].
pub fn pptx_edit_plan_json_schema() -> serde_json::Value {
    serde_json::to_value(schema_for!(PptxEditPlan)).unwrap_or(serde_json::Value::Null)
}

#[derive(Debug, Error)]
pub enum EditError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("ZIP error: {0}")]
    Zip(#[from] zip::result::ZipError),
    #[error("XML error: {0}")]
    Xml(#[from] quick_xml::Error),
    #[error("XML parse error in {part}: {message}")]
    XmlParse { part: String, message: String },
    #[error("UTF-8 decode error in {0}")]
    Utf8(String),
    #[error(transparent)]
    Security(#[from] SecurityError),
    #[error(transparent)]
    Asset(#[from] AssetError),
    #[error(transparent)]
    Read(#[from] ReadPptxError),
    #[error(transparent)]
    Ops(#[from] OpsError),
    #[error(transparent)]
    Export(#[from] ExportError),
    #[error(transparent)]
    Layout(#[from] LayoutError),
    #[error(transparent)]
    Render(#[from] RenderError),
    #[error(
        "operation #{op_index}: slide index {slide_index} out of bounds (deck has {slide_count} slide(s))"
    )]
    SlideOutOfBounds {
        op_index: usize,
        slide_index: usize,
        slide_count: usize,
    },
    #[error("operation #{op_index}: target shape not found on slide {slide_index} ({reason})")]
    TargetNotFound {
        op_index: usize,
        slide_index: usize,
        reason: String,
    },
    #[error("operation #{1}: invalid operation: {0}")]
    InvalidOperation(String, usize),
    #[error("missing required part: {0}")]
    MissingPart(String),
    #[error("edited package failed OPC/OOXML validation: {0}")]
    ValidationFailed(String),
}

impl EditError {
    pub(crate) fn invalid(op_index: usize, msg: impl Into<String>) -> Self {
        Self::InvalidOperation(msg.into(), op_index)
    }
}

fn default_edit_schema_version() -> String {
    EDIT_PLAN_SCHEMA_VERSION.to_string()
}

fn default_true() -> bool {
    true
}

fn default_image_quality() -> u8 {
    85
}

/// Scope of optional post-edit layout reflow (`--auto-fix-scope`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AutoFixScope {
    /// Do not reflow after applying edits.
    #[default]
    None,
    /// Only adjust shapes created/modified by this edit plan (and immediate colliding neighbors),
    /// preserving untouched areas of every slide verbatim.
    Modified,
    /// Allow reflow anywhere on slides touched by this edit plan; untouched slides stay byte-exact.
    Slide,
}

/// Optional shape-kind filter in [`ShapeSelector`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ShapeKindFilter {
    Shape,
    Text,
    Image,
    Table,
    Chart,
    Group,
    Connector,
}

/// Precision selector locating a target element on a slide, including shapes nested inside `<p:grpSp>`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct ShapeSelector {
    /// 0-based slide index (evaluated sequentially after any prior slide insert/delete ops).
    pub slide_index: usize,
    /// Match exact OOXML `p:cNvPr/@id`.
    #[serde(default)]
    pub shape_id: Option<u32>,
    /// Match exact OOXML `p:cNvPr/@name` (with case-insensitive trimmed fallback).
    #[serde(default)]
    pub shape_name: Option<String>,
    /// Match placeholder `<p:ph type="..."/>` (e.g. `"title"`, `"ctrTitle"`, `"subTitle"`, `"body"`, `"pic"`, `"tbl"`, `"chart"`).
    #[serde(default)]
    pub placeholder_type: Option<String>,
    /// Match shape whose concatenated `<a:t>` text contains this substring.
    #[serde(default)]
    pub text_contains: Option<String>,
    /// Optional element kind filter (`"shape"`, `"text"`, `"image"`, `"table"`, `"chart"`, `"group"`, `"connector"`).
    #[serde(default)]
    pub kind: Option<ShapeKindFilter>,
    /// Optional nested `<p:grpSp>` ancestor names or numeric IDs (e.g. `["OuterGroup", "InnerGroup"]`).
    #[serde(default)]
    pub group_path: Vec<String>,
    /// Disambiguate when multiple shapes match (0-based occurrence index; default `0`).
    #[serde(default)]
    pub occurrence: usize,
}

/// Stacking-order adjustment inside `<p:spTree>` (or enclosing `<p:grpSp>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ZOrderAction {
    BringToFront,
    SendToBack,
    BringForward,
    SendBackward,
}

/// Stacking-order placement when inserting a new node via [`EditOp::InsertNode`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum InsertZOrder {
    #[default]
    Top,
    Bottom,
}

/// Mode for updating slide speaker notes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum NotesUpdateMode {
    #[default]
    Replace,
    Append,
}

/// Rich inline run override for [`EditOp::UpdateText`].
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct RichRunPatch {
    pub text: String,
    #[serde(default)]
    pub bold: Option<bool>,
    #[serde(default)]
    pub italic: Option<bool>,
    #[serde(default)]
    pub underline: Option<bool>,
    #[serde(default)]
    pub size_pt: Option<f32>,
    #[serde(default)]
    pub color: Option<HexColor>,
    #[serde(default)]
    pub latin_font: Option<String>,
    #[serde(default)]
    pub ea_font: Option<String>,
    #[serde(default)]
    pub link: Option<String>,
}

/// Rich paragraph definition for [`EditOp::UpdateText`].
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct RichParagraphPatch {
    /// Plain text for a single-run paragraph (ignored if `runs` is non-empty).
    #[serde(default)]
    pub text: Option<String>,
    /// Explicit inline styled runs.
    #[serde(default)]
    pub runs: Vec<RichRunPatch>,
    /// Optional paragraph alignment override.
    #[serde(default)]
    pub align: Option<TextAlign>,
}

/// Fill mutation for [`EditOp::SetStyle`].
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum StyleFillPatch {
    None,
    Fill { fill: Fill },
    Solid { color: HexColor },
}

/// Stroke mutation for [`EditOp::SetStyle`].
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum StyleStrokePatch {
    None,
    Stroke { stroke: Stroke },
}

/// Shadow mutation for [`EditOp::SetStyle`].
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum StyleShadowPatch {
    None,
    Shadow { shadow: Shadow },
}

/// Single table cell update inside [`EditOp::UpdateTable`].
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct TableCellPatch {
    pub row: usize,
    pub col: usize,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub fill: Option<HexColor>,
    #[serde(default)]
    pub text_color: Option<HexColor>,
    #[serde(default)]
    pub bold: Option<bool>,
    #[serde(default)]
    pub font_size_pt: Option<f32>,
    #[serde(default)]
    pub align: Option<TextAlign>,
}

/// Row appended to the end of a table (clones style/borders from the previous row).
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct TableRowAppend {
    pub cells: Vec<String>,
    #[serde(default)]
    pub fill: Option<HexColor>,
    #[serde(default)]
    pub height_pt: Option<f32>,
}

/// Row inserted at a specific 0-based index (adjusts active vertical `rowSpan` merges).
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct TableRowInsert {
    pub index: usize,
    pub cells: Vec<String>,
    #[serde(default)]
    pub fill: Option<HexColor>,
    #[serde(default)]
    pub height_pt: Option<f32>,
}

/// Per-series update inside [`EditOp::UpdateChart`].
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct ChartSeriesPatch {
    /// Target series by 0-based index (preferred when specified).
    #[serde(default)]
    pub index: Option<usize>,
    /// Target existing series by exact name (used when `index` is omitted), or new name when `index` is set.
    #[serde(default)]
    pub match_name: Option<String>,
    /// Optional replacement series name.
    #[serde(default)]
    pub name: Option<String>,
    /// Optional replacement numeric values.
    #[serde(default)]
    pub values: Option<Vec<f64>>,
    /// Optional replacement series fill/line color.
    #[serde(default)]
    pub color: Option<HexColor>,
}

/// Single atomic operation in a [`PptxEditPlan`].
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum EditOp {
    /// Update text, rich paragraphs/runs, or `{{variables}}` in-place while preserving existing run/paragraph styles.
    UpdateText {
        target: ShapeSelector,
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        paragraphs: Option<Vec<RichParagraphPatch>>,
        #[serde(default)]
        variables: Option<BTreeMap<String, String>>,
        #[serde(default = "default_true")]
        preserve_style: bool,
    },
    /// Modify position, dimensions, rotation, and/or stacking order (`z_order`) of a shape or group.
    SetBounds {
        target: ShapeSelector,
        #[serde(default)]
        x_pt: Option<f32>,
        #[serde(default)]
        y_pt: Option<f32>,
        #[serde(default)]
        width_pt: Option<f32>,
        #[serde(default)]
        height_pt: Option<f32>,
        #[serde(default)]
        rotation_deg: Option<f32>,
        #[serde(default)]
        z_order: Option<ZOrderAction>,
    },
    /// Surgically patch fill, stroke, corner radius, shadow, opacity, or run-level text style.
    SetStyle {
        target: ShapeSelector,
        #[serde(default)]
        fill: Option<StyleFillPatch>,
        #[serde(default)]
        stroke: Option<StyleStrokePatch>,
        #[serde(default)]
        radius_pt: Option<f32>,
        #[serde(default)]
        shadow: Option<StyleShadowPatch>,
        #[serde(default)]
        text_color: Option<HexColor>,
        #[serde(default)]
        font_size_pt: Option<f32>,
        #[serde(default)]
        bold: Option<bool>,
        #[serde(default)]
        italic: Option<bool>,
        #[serde(default)]
        opacity: Option<f32>,
    },
    /// Mutate table cells, append/insert style-cloned rows, delete rows with merge repair, and resize columns.
    UpdateTable {
        target: ShapeSelector,
        #[serde(default)]
        cells: Vec<TableCellPatch>,
        #[serde(default)]
        append_rows: Vec<TableRowAppend>,
        #[serde(default)]
        insert_rows: Vec<TableRowInsert>,
        #[serde(default)]
        delete_rows: Vec<usize>,
        #[serde(default)]
        col_widths_pt: Option<Vec<f32>>,
    },
    /// Update native chart XML caches/formulas AND dual-sync the embedded `.xlsx` workbook while keeping styling intact.
    UpdateChart {
        target: ShapeSelector,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        categories: Option<Vec<String>>,
        #[serde(default)]
        series: Vec<ChartSeriesPatch>,
        #[serde(default)]
        replace_all_series: Option<Vec<ChartSeries>>,
    },
    /// Replace a `<p:pic>` image (PNG/JPEG/SVG/WebP/GIF) with aspect-ratio-safe `<a:srcRect>` / frame adjustment.
    ReplaceImage {
        target: ShapeSelector,
        src: String,
        #[serde(default)]
        fit: Option<ImageFit>,
        #[serde(default)]
        alt: Option<String>,
        #[serde(default)]
        max_image_dpi: Option<f32>,
        #[serde(default)]
        image_quality: Option<u8>,
    },
    /// Insert any Layout IR `Node` (card, text, bullet list, table, chart+xlsx, image, decor) onto an existing slide.
    InsertNode {
        slide_index: usize,
        node: Node,
        /// Explicit frame rectangle in pt; when omitted on flow-placed nodes, automatically places in the largest free region.
        #[serde(default)]
        bounds_pt: Option<Rect>,
        /// Inherit the target presentation's theme palette and fonts from `theme1.xml` (default `true`).
        #[serde(default = "default_true")]
        inherit_theme: bool,
        #[serde(default)]
        z_order: InsertZOrder,
    },
    /// Insert a new slide authored in Layout IR, inheriting the target deck's master/layout/theme.
    InsertSlideFromIr {
        /// 0-based insertion index (`None` appends to the end).
        #[serde(default)]
        at_index: Option<usize>,
        slide: Slide,
        /// Optional `slideLayout` selector (name, 0-based index, or part path).
        #[serde(default)]
        layout: Option<String>,
        #[serde(default = "default_true")]
        inherit_theme: bool,
    },
    /// Remove a target shape (or group) cleanly, pruning dangling `<p:timing>` animation references and exclusive rels.
    DeleteShape { target: ShapeSelector },
    /// Delete a slide cleanly, reclaiming single-owner notes/charts/xlsx/comments while preserving shared masters/media.
    DeleteSlide { slide_index: usize },
    /// Replace or append speaker notes on a slide (synthesizes `notesMaster` + dedicated `theme2.xml` if needed).
    UpdateNotes {
        slide_index: usize,
        text: String,
        #[serde(default)]
        mode: NotesUpdateMode,
    },
}

/// Declarative, transactional surgical `.pptx` edit plan (`schemas/pptx-edit-plan.schema.json`).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PptxEditPlan {
    #[serde(default = "default_edit_schema_version")]
    pub schema_version: String,
    #[serde(default)]
    pub auto_fix_scope: AutoFixScope,
    #[serde(default)]
    pub max_image_dpi: Option<f32>,
    #[serde(default = "default_image_quality")]
    pub image_quality: u8,
    /// Reclaim unreferenced media/charts/xlsx/notes after deletions or replacements (default `true`).
    #[serde(default = "default_true")]
    pub cleanup_orphans: bool,
    pub operations: Vec<EditOp>,
}

impl Default for PptxEditPlan {
    fn default() -> Self {
        Self {
            schema_version: default_edit_schema_version(),
            auto_fix_scope: AutoFixScope::None,
            max_image_dpi: None,
            image_quality: default_image_quality(),
            cleanup_orphans: true,
            operations: Vec::new(),
        }
    }
}

/// Runtime options passed to [`edit_pptx`] / [`edit_pptx_bytes`].
#[derive(Debug, Clone)]
pub struct EditOptions {
    pub base_dir: PathBuf,
    pub asset_root: Option<PathBuf>,
    pub auto_fix_scope_override: Option<AutoFixScope>,
    pub max_image_dpi_override: Option<f32>,
    pub image_quality_override: Option<u8>,
    pub diff_dir: Option<PathBuf>,
    pub diff_scale: f32,
    pub min_font_pt: f32,
    pub min_caption_font_pt: f32,
    pub max_fix_iters: usize,
}

impl Default for EditOptions {
    fn default() -> Self {
        Self {
            base_dir: PathBuf::from("."),
            asset_root: None,
            auto_fix_scope_override: None,
            max_image_dpi_override: None,
            image_quality_override: None,
            diff_dir: None,
            diff_scale: 1.5,
            min_font_pt: 12.0,
            min_caption_font_pt: 10.0,
            max_fix_iters: 6,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct OperationOutcome {
    pub op_index: usize,
    pub op: String,
    pub slide_index: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slide_part: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shape_ids: Vec<u32>,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct EditCritiqueDiff {
    pub errors_before: usize,
    pub errors_after: usize,
    pub warnings_before: usize,
    pub warnings_after: usize,
    pub issues_resolved: usize,
    pub issues_introduced: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SlideDiffPreview {
    pub slide_index: usize,
    pub before_png: Option<String>,
    pub after_png: Option<String>,
    pub side_by_side_png: Option<String>,
}

/// Structured audit report returned by [`edit_pptx`] / [`edit_pptx_bytes`].
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct EditReport {
    pub schema_version: String,
    pub operations_applied: usize,
    pub operation_results: Vec<OperationOutcome>,
    pub slides_modified: Vec<usize>,
    pub shapes_modified: usize,
    pub shapes_inserted: usize,
    pub shapes_deleted: usize,
    pub slides_inserted: usize,
    pub slides_deleted: usize,
    pub charts_synced: usize,
    pub tables_updated: usize,
    pub images_replaced: usize,
    pub notes_updated: usize,
    pub orphans_removed: usize,
    pub auto_fix_scope: AutoFixScope,
    pub auto_fix_iterations: usize,
    pub auto_fix_shapes_adjusted: usize,
    pub bytes_before: usize,
    pub bytes_after: usize,
    pub validation: ValidationReport,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub critique_before: Option<CritiqueReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub critique_after: Option<CritiqueReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_summary: Option<EditCritiqueDiff>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diff_previews: Vec<SlideDiffPreview>,
}

/// In-memory transactional OPC container preserving untouched ZIP parts byte-for-byte.
pub(crate) struct OpcDraft {
    orig_bytes: Vec<u8>,
    orig_names: Vec<String>,
    orig_set: HashSet<String>,
    modified: BTreeMap<String, Vec<u8>>,
    added: BTreeMap<String, Vec<u8>>,
    deleted: BTreeSet<String>,
}

impl OpcDraft {
    pub(crate) fn from_bytes(bytes: &[u8]) -> Result<Self, EditError> {
        let mut archive = ZipArchive::new(Cursor::new(bytes))?;
        let orig_names = scan_archive_names(&mut archive)?;
        let orig_set: HashSet<String> = orig_names.iter().cloned().collect();
        Ok(Self {
            orig_bytes: bytes.to_vec(),
            orig_names,
            orig_set,
            modified: BTreeMap::new(),
            added: BTreeMap::new(),
            deleted: BTreeSet::new(),
        })
    }

    pub(crate) fn has_part(&self, part: &str) -> bool {
        if self.deleted.contains(part) {
            return false;
        }
        self.modified.contains_key(part)
            || self.added.contains_key(part)
            || self.orig_set.contains(part)
    }

    pub(crate) fn all_parts(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.orig_names.len() + self.added.len());
        for n in &self.orig_names {
            if !self.deleted.contains(n) && !n.ends_with('/') {
                out.push(n.clone());
            }
        }
        for n in self.added.keys() {
            if !self.deleted.contains(n) {
                out.push(n.clone());
            }
        }
        out
    }

    pub(crate) fn read_bytes(&self, part: &str) -> Result<Vec<u8>, EditError> {
        if self.deleted.contains(part) {
            return Err(EditError::MissingPart(part.to_string()));
        }
        if let Some(b) = self.modified.get(part) {
            return Ok(b.clone());
        }
        if let Some(b) = self.added.get(part) {
            return Ok(b.clone());
        }
        let mut archive = ZipArchive::new(Cursor::new(self.orig_bytes.as_slice()))?;
        let mut budget = ZipBudget::standard();
        read_zip_entry_bounded(&mut archive, part, MAX_ZIP_ENTRY_BYTES, &mut budget).map_err(|e| {
            match e {
                SecurityError::Zip(zip::result::ZipError::FileNotFound) => {
                    EditError::MissingPart(part.to_string())
                }
                other => EditError::Security(other),
            }
        })
    }

    pub(crate) fn read_xml(&self, part: &str) -> Result<String, EditError> {
        let raw = self.read_bytes(part)?;
        let s = String::from_utf8(raw).map_err(|_| EditError::Utf8(part.to_string()))?;
        reject_xml_dtd_and_check_depth(&s, part)?;
        Ok(s)
    }

    pub(crate) fn put(&mut self, part: impl Into<String>, bytes: Vec<u8>) {
        let p = part.into();
        self.deleted.remove(&p);
        if self.orig_set.contains(&p) {
            self.modified.insert(p, bytes);
        } else {
            self.added.insert(p, bytes);
        }
    }

    pub(crate) fn remove(&mut self, part: &str) {
        self.modified.remove(part);
        self.added.remove(part);
        if self.orig_set.contains(part) {
            self.deleted.insert(part.to_string());
        }
    }

    pub(crate) fn serialize(&self) -> Result<Vec<u8>, EditError> {
        let mut archive = ZipArchive::new(Cursor::new(self.orig_bytes.as_slice()))?;
        let mut cur = Cursor::new(Vec::new());
        let mut zw = ZipWriter::new(&mut cur);
        let deflated = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);

        for i in 0..archive.len() {
            let entry = archive.by_index_raw(i)?;
            let name = entry.name()?.into_owned();
            drop(entry);
            if name.ends_with('/') || self.deleted.contains(&name) {
                continue;
            }
            if let Some(mod_bytes) = self.modified.get(&name) {
                let opts = if is_precompressed_ext(&name) {
                    stored
                } else {
                    deflated
                };
                zw.start_file(&name, opts)?;
                zw.write_all(mod_bytes)?;
            } else {
                zw.raw_copy_file(archive.by_index(i)?)?;
            }
        }
        for (name, bytes) in &self.added {
            if self.deleted.contains(name) {
                continue;
            }
            let opts = if is_precompressed_ext(name) {
                stored
            } else {
                deflated
            };
            zw.start_file(name, opts)?;
            zw.write_all(bytes)?;
        }
        zw.finish()?;
        Ok(cur.into_inner())
    }
}

fn is_precompressed_ext(name: &str) -> bool {
    let lc = name.to_ascii_lowercase();
    lc.ends_with(".png")
        || lc.ends_with(".jpg")
        || lc.ends_with(".jpeg")
        || lc.ends_with(".xlsx")
        || lc.ends_with(".zip")
}

#[derive(Debug, Clone)]
pub(crate) struct SlideRef {
    pub(crate) sld_id: u32,
    pub(crate) rid: String,
    pub(crate) part: String,
}

/// Resolve the active slide order from `ppt/presentation.xml` + `ppt/_rels/presentation.xml.rels`.
pub(crate) fn resolve_slide_order(draft: &OpcDraft) -> Result<Vec<SlideRef>, EditError> {
    let pres_xml = draft.read_xml("ppt/presentation.xml")?;
    let pres_rels_xml = draft.read_xml("ppt/_rels/presentation.xml.rels")?;
    let pdoc = parse_doc(&pres_xml, "ppt/presentation.xml")?;
    let rels = parse_rels(&pres_rels_xml, "ppt/_rels/presentation.xml.rels")?;
    let rel_map: HashMap<&str, &str> = rels
        .iter()
        .filter(|r| !r.external)
        .map(|r| (r.id.as_str(), r.target.as_str()))
        .collect();

    let mut out = Vec::new();
    for node in pdoc.descendants() {
        if node.tag_name().name() == "sldId"
            && let Some(id) = node.attribute("id").and_then(|v| v.parse::<u32>().ok())
            && let Some(rid) = node
                .attributes()
                .find(|a| a.name() == "id" && a.namespace().is_some())
                .map(|a| a.value())
            && let Some(&target) = rel_map.get(rid)
        {
            let part = resolve_opc_target("ppt/presentation.xml", target)?;
            out.push(SlideRef {
                sld_id: id,
                rid: rid.to_string(),
                part,
            });
        }
    }
    Ok(out)
}

/// Namespace wrapper for parsing isolated OOXML sub-fragments (`<p:sp>`, `<p:pic>`, `<a:tbl>`, `<c:ser>`, etc.)
/// that inherit `xmlns:*` declarations from their enclosing `<p:sld>` or `<c:chartSpace>`.
pub(crate) const FRAG_WRAP_OPEN: &str = concat!(
    r#"<w xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main""#,
    r#" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main""#,
    r#" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships""#,
    r#" xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart""#,
    r#" xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006""#,
    r#" xmlns:p14="http://schemas.microsoft.com/office/powerpoint/2010/main""#,
    r#" xmlns:p15="http://schemas.microsoft.com/office/powerpoint/2012/main""#,
    r#" xmlns:p16="http://schemas.microsoft.com/office/powerpoint/2015/main""#,
    r#" xmlns:a14="http://schemas.microsoft.com/office/drawing/2010/main""#,
    r#" xmlns:a16="http://schemas.microsoft.com/office/drawing/2014/main""#,
    r#" xmlns:asvg="http://schemas.microsoft.com/office/drawing/2016/SVG/main""#,
    r#" xmlns:c14="http://schemas.microsoft.com/office/drawing/2007/8/2/chart""#,
    r#" xmlns:c15="http://schemas.microsoft.com/office/drawing/2012/chart""#,
    r#" xmlns:c16="http://schemas.microsoft.com/office/drawing/2014/chart""#,
    r#" xmlns:cx="http://schemas.microsoft.com/office/drawing/2014/chartex""#,
    r#" xmlns:dgm="http://schemas.openxmlformats.org/drawingml/2006/diagram""#,
    r#" xmlns:dsp="http://schemas.microsoft.com/office/drawing/2008/diagram""#,
    r#" xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing""#,
    r#" xmlns:v="urn:schemas-microsoft-com:vml""#,
    r#" xmlns:o="urn:schemas-microsoft-com:office:office">"#,
);

pub(crate) fn wrap_xml_frag(frag: &str) -> String {
    let mut out = String::with_capacity(FRAG_WRAP_OPEN.len() + frag.len() + 4);
    out.push_str(FRAG_WRAP_OPEN);
    out.push_str(frag);
    out.push_str("</w>");
    out
}

pub(crate) fn unwrap_frag_range(r: Range<usize>) -> Range<usize> {
    let off = FRAG_WRAP_OPEN.len();
    r.start.saturating_sub(off)..r.end.saturating_sub(off)
}

pub(crate) fn frag_root<'a, 'input>(
    doc: &'a roxmltree::Document<'input>,
    part: &str,
) -> Result<roxmltree::Node<'a, 'input>, EditError> {
    doc.root_element()
        .first_element_child()
        .ok_or_else(|| EditError::XmlParse {
            part: part.to_string(),
            message: "empty XML fragment".to_string(),
        })
}

/// Apply non-overlapping byte-range splices to an XML string safely.
pub(crate) fn apply_splices(
    xml: &str,
    mut splices: Vec<(Range<usize>, String)>,
    part: &str,
) -> Result<String, EditError> {
    splices.sort_by(|a, b| b.0.start.cmp(&a.0.start).then(b.0.end.cmp(&a.0.end)));
    let mut out = xml.to_string();
    let mut prev_start = usize::MAX;
    for (range, replacement) in splices {
        if range.start > range.end
            || range.end > out.len()
            || range.end > prev_start
            || !out.is_char_boundary(range.start)
            || !out.is_char_boundary(range.end)
        {
            return Err(EditError::XmlParse {
                part: part.to_string(),
                message: format!(
                    "overlapping or invalid XML splice range {}..{}",
                    range.start, range.end
                ),
            });
        }
        out.replace_range(range.clone(), &replacement);
        prev_start = range.start;
    }
    Ok(out)
}

/// Escape text for XML element body.
pub(crate) fn escape_xml_text(raw: &str) -> String {
    let clean = crate::security::sanitize_xml_text(raw);
    clean
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Escape text for double-quoted XML attribute value.
pub(crate) fn escape_xml_attr(raw: &str) -> String {
    escape_xml_text(raw).replace('"', "&quot;")
}

pub(crate) struct EditCounters {
    pub(crate) shapes_modified: usize,
    pub(crate) shapes_inserted: usize,
    pub(crate) shapes_deleted: usize,
    pub(crate) slides_inserted: usize,
    pub(crate) slides_deleted: usize,
    pub(crate) charts_synced: usize,
    pub(crate) tables_updated: usize,
    pub(crate) images_replaced: usize,
    pub(crate) notes_updated: usize,
    pub(crate) touched_slides: HashSet<String>,
    pub(crate) touched_shapes: HashMap<String, HashSet<u32>>,
}

impl EditCounters {
    fn new() -> Self {
        Self {
            shapes_modified: 0,
            shapes_inserted: 0,
            shapes_deleted: 0,
            slides_inserted: 0,
            slides_deleted: 0,
            charts_synced: 0,
            tables_updated: 0,
            images_replaced: 0,
            notes_updated: 0,
            touched_slides: HashSet::new(),
            touched_shapes: HashMap::new(),
        }
    }

    pub(crate) fn mark_shape(&mut self, slide_part: &str, shape_id: u32) {
        self.touched_slides.insert(slide_part.to_string());
        self.touched_shapes
            .entry(slide_part.to_string())
            .or_default()
            .insert(shape_id);
    }

    pub(crate) fn mark_slide(&mut self, slide_part: &str) {
        self.touched_slides.insert(slide_part.to_string());
    }
}

/// Apply a transactional [`PptxEditPlan`] to an existing `.pptx` file and write the result atomically.
pub fn edit_pptx(
    input: &Path,
    output: &Path,
    plan: &PptxEditPlan,
    measurer: Option<&mut CosmicMeasurer>,
    opts: &EditOptions,
) -> Result<EditReport, EditError> {
    let bytes = read_file_bounded(input, MAX_ZIP_TOTAL_BYTES)?;
    let (out, report) = edit_pptx_bytes(&bytes, plan, measurer, opts)?;
    write_file_atomic(output, &out)?;
    Ok(report)
}

/// Apply a transactional [`PptxEditPlan`] to in-memory `.pptx` bytes.
pub fn edit_pptx_bytes(
    bytes: &[u8],
    plan: &PptxEditPlan,
    mut measurer: Option<&mut CosmicMeasurer>,
    opts: &EditOptions,
) -> Result<(Vec<u8>, EditReport), EditError> {
    let bytes_before = bytes.len();
    let effective_scope = opts.auto_fix_scope_override.unwrap_or(plan.auto_fix_scope);
    let effective_dpi = opts.max_image_dpi_override.or(plan.max_image_dpi);
    let effective_quality = opts
        .image_quality_override
        .unwrap_or(plan.image_quality)
        .clamp(1, 100);

    let constraints = DeckConstraints {
        min_font_pt: opts.min_font_pt,
        min_caption_font_pt: opts.min_caption_font_pt,
        check_safe_margin: false,
        ..DeckConstraints::default()
    };

    // Snapshot initial state for critique delta & optional before/after slide diff PNGs.
    let before_loaded = if let Some(m) = measurer.as_deref_mut() {
        Some(read_pptx_bytes(bytes, Some(m))?)
    } else {
        None
    };
    let critique_before = before_loaded
        .as_ref()
        .map(|l| critique_resolved(&constraints, &l.resolved));

    let mut draft = OpcDraft::from_bytes(bytes)?;
    let mut counters = EditCounters::new();
    let mut outcomes = Vec::with_capacity(plan.operations.len());

    for (op_index, op) in plan.operations.iter().enumerate() {
        let outcome = match op {
            EditOp::UpdateText {
                target,
                text,
                paragraphs,
                variables,
                preserve_style,
            } => xml_ops::apply_update_text(
                &mut draft,
                op_index,
                target,
                text.as_deref(),
                paragraphs.as_deref(),
                variables.as_ref(),
                *preserve_style,
                &mut counters,
            )?,
            EditOp::SetBounds {
                target,
                x_pt,
                y_pt,
                width_pt,
                height_pt,
                rotation_deg,
                z_order,
            } => xml_ops::apply_set_bounds(
                &mut draft,
                op_index,
                target,
                *x_pt,
                *y_pt,
                *width_pt,
                *height_pt,
                *rotation_deg,
                *z_order,
                &mut counters,
            )?,
            EditOp::SetStyle {
                target,
                fill,
                stroke,
                radius_pt,
                shadow,
                text_color,
                font_size_pt,
                bold,
                italic,
                opacity,
            } => xml_ops::apply_set_style(
                &mut draft,
                op_index,
                target,
                fill.as_ref(),
                stroke.as_ref(),
                *radius_pt,
                shadow.as_ref(),
                text_color.as_ref(),
                *font_size_pt,
                *bold,
                *italic,
                *opacity,
                &mut counters,
            )?,
            EditOp::UpdateTable {
                target,
                cells,
                append_rows,
                insert_rows,
                delete_rows,
                col_widths_pt,
            } => data_ops::apply_update_table(
                &mut draft,
                op_index,
                target,
                cells,
                append_rows,
                insert_rows,
                delete_rows,
                col_widths_pt.as_deref(),
                &mut counters,
            )?,
            EditOp::UpdateChart {
                target,
                title,
                categories,
                series,
                replace_all_series,
            } => data_ops::apply_update_chart(
                &mut draft,
                op_index,
                target,
                title.as_deref(),
                categories.as_deref(),
                series,
                replace_all_series.as_deref(),
                &mut counters,
            )?,
            EditOp::ReplaceImage {
                target,
                src,
                fit,
                alt,
                max_image_dpi,
                image_quality,
            } => data_ops::apply_replace_image(
                &mut draft,
                op_index,
                target,
                src,
                fit.unwrap_or(ImageFit::Cover),
                alt.as_deref(),
                max_image_dpi.or(effective_dpi),
                image_quality.unwrap_or(effective_quality).clamp(1, 100),
                opts,
                &mut counters,
            )?,
            EditOp::InsertNode {
                slide_index,
                node,
                bounds_pt,
                inherit_theme,
                z_order,
            } => insert_ops::apply_insert_node(
                &mut draft,
                op_index,
                *slide_index,
                node,
                *bounds_pt,
                *inherit_theme,
                *z_order,
                effective_dpi,
                effective_quality,
                measurer.as_deref_mut().map(|m| m as &mut dyn TextMeasurer),
                opts,
                &mut counters,
            )?,
            EditOp::InsertSlideFromIr {
                at_index,
                slide,
                layout,
                inherit_theme,
            } => insert_ops::apply_insert_slide_from_ir(
                &mut draft,
                op_index,
                *at_index,
                slide,
                layout.as_deref(),
                *inherit_theme,
                effective_dpi,
                effective_quality,
                measurer.as_deref_mut().map(|m| m as &mut dyn TextMeasurer),
                opts,
                &mut counters,
            )?,
            EditOp::DeleteShape { target } => {
                xml_ops::apply_delete_shape(&mut draft, op_index, target, &mut counters)?
            }
            EditOp::DeleteSlide { slide_index } => {
                insert_ops::apply_delete_slide(&mut draft, op_index, *slide_index, &mut counters)?
            }
            EditOp::UpdateNotes {
                slide_index,
                text,
                mode,
            } => xml_ops::apply_update_notes(
                &mut draft,
                op_index,
                *slide_index,
                text,
                *mode,
                &mut counters,
            )?,
        };
        outcomes.push(outcome);
    }

    let final_slides = resolve_slide_order(&draft)?;
    let mut slides_modified: Vec<usize> = final_slides
        .iter()
        .enumerate()
        .filter_map(|(idx, s)| {
            if counters.touched_slides.contains(&s.part) {
                Some(idx)
            } else {
                None
            }
        })
        .collect();
    slides_modified.sort_unstable();
    slides_modified.dedup();

    let mut out_bytes = draft.serialize()?;
    let mut orphans_removed = 0usize;

    if plan.cleanup_orphans
        && (counters.shapes_deleted > 0
            || counters.slides_deleted > 0
            || counters.images_replaced > 0)
    {
        let (cleaned, crep) = clean_pptx_bytes(&out_bytes)?;
        orphans_removed = crep.removed_parts.len();
        out_bytes = cleaned;
    }

    // Scoped post-edit reflow.
    let mut auto_fix_iterations = 0usize;
    let mut auto_fix_shapes_adjusted = 0usize;
    if effective_scope != AutoFixScope::None
        && let Some(m) = measurer.as_deref_mut()
    {
        let fix_opts = FixOptions {
            max_iters: opts.max_fix_iters.max(1),
            normalize_line_spacing: false,
            min_font_pt: opts.min_font_pt,
            min_caption_font_pt: opts.min_caption_font_pt,
            ..FixOptions::default()
        };
        let (fixed, frep) = match effective_scope {
            AutoFixScope::None => (out_bytes, None),
            AutoFixScope::Modified => {
                let (b, r) = fix_pptx_bytes_scoped(
                    &out_bytes,
                    m,
                    &fix_opts,
                    Some(&counters.touched_slides),
                    Some(&counters.touched_shapes),
                )?;
                (b, Some(r))
            }
            AutoFixScope::Slide => {
                let (b, r) = fix_pptx_bytes_scoped(
                    &out_bytes,
                    m,
                    &fix_opts,
                    Some(&counters.touched_slides),
                    None,
                )?;
                (b, Some(r))
            }
        };
        out_bytes = fixed;
        if let Some(r) = frep {
            auto_fix_iterations = r.iterations;
            auto_fix_shapes_adjusted = r.shapes_modified;
        }
    }

    // Strict transactional OPC/OOXML validation before returning.
    let validation = validate_pptx_bytes(&out_bytes)?;
    if !validation.valid {
        return Err(EditError::ValidationFailed(validation.errors.join("; ")));
    }

    // Critique after & optional side-by-side before/after PNG diff previews.
    let after_loaded = if let Some(m) = measurer.as_deref_mut() {
        Some(read_pptx_bytes(&out_bytes, Some(m))?)
    } else {
        None
    };
    let critique_after = after_loaded
        .as_ref()
        .map(|l| critique_resolved(&constraints, &l.resolved));

    let diff_summary = match (&critique_before, &critique_after) {
        (Some(b), Some(a)) => Some(compute_critique_diff(b, a)),
        _ => None,
    };

    let mut diff_previews = Vec::new();
    if let (Some(diff_dir), Some(after_l), Some(m)) = (&opts.diff_dir, &after_loaded, measurer) {
        std::fs::create_dir_all(diff_dir)?;
        let ropts = RenderOptions {
            scale: opts.diff_scale.clamp(0.5, 4.0),
            ..RenderOptions::default()
        };
        let target_indices: Vec<usize> = if slides_modified.is_empty() {
            (0..after_l.resolved.slides.len().min(1)).collect()
        } else {
            slides_modified.clone()
        };
        let mut decoded_after = HashMap::new();
        let mut decoded_before = HashMap::new();
        for &sidx in &target_indices {
            let Some(after_slide) = after_l.resolved.slides.get(sidx) else {
                continue;
            };
            let after_pm = render_slide_pixmap(
                after_slide,
                &after_l.resolved.canvas,
                &after_l.resolved.theme,
                m,
                &after_l.assets,
                &mut decoded_after,
                None,
                &ropts,
            )?;
            let after_path = diff_dir.join(format!("slide-{:02}-after.png", sidx + 1));
            write_file_atomic(&after_path, &encode_pixmap_png(&after_pm, false)?)?;

            let mut before_path_str = None;
            let mut sbs_path_str = None;
            if let Some(before_l) = &before_loaded
                && let Some(before_slide) = before_l.resolved.slides.get(sidx)
            {
                let before_pm = render_slide_pixmap(
                    before_slide,
                    &before_l.resolved.canvas,
                    &before_l.resolved.theme,
                    m,
                    &before_l.assets,
                    &mut decoded_before,
                    None,
                    &ropts,
                )?;
                let before_path = diff_dir.join(format!("slide-{:02}-before.png", sidx + 1));
                write_file_atomic(&before_path, &encode_pixmap_png(&before_pm, false)?)?;
                before_path_str = Some(before_path.to_string_lossy().into_owned());

                if let Some(combined) = stitch_side_by_side(&before_pm, &after_pm) {
                    let sbs_path = diff_dir.join(format!("slide-{:02}-diff.png", sidx + 1));
                    write_file_atomic(&sbs_path, &encode_pixmap_png(&combined, false)?)?;
                    sbs_path_str = Some(sbs_path.to_string_lossy().into_owned());
                }
            }
            diff_previews.push(SlideDiffPreview {
                slide_index: sidx,
                before_png: before_path_str,
                after_png: Some(after_path.to_string_lossy().into_owned()),
                side_by_side_png: sbs_path_str,
            });
        }
    }

    let report = EditReport {
        schema_version: EDIT_PLAN_SCHEMA_VERSION.to_string(),
        operations_applied: outcomes.len(),
        operation_results: outcomes,
        slides_modified,
        shapes_modified: counters.shapes_modified,
        shapes_inserted: counters.shapes_inserted,
        shapes_deleted: counters.shapes_deleted,
        slides_inserted: counters.slides_inserted,
        slides_deleted: counters.slides_deleted,
        charts_synced: counters.charts_synced,
        tables_updated: counters.tables_updated,
        images_replaced: counters.images_replaced,
        notes_updated: counters.notes_updated,
        orphans_removed,
        auto_fix_scope: effective_scope,
        auto_fix_iterations,
        auto_fix_shapes_adjusted,
        bytes_before,
        bytes_after: out_bytes.len(),
        validation,
        critique_before,
        critique_after,
        diff_summary,
        diff_previews,
    };

    Ok((out_bytes, report))
}

fn compute_critique_diff(before: &CritiqueReport, after: &CritiqueReport) -> EditCritiqueDiff {
    let key = |i: &crate::critique::CritiqueIssue| -> String {
        format!(
            "{}|{}|{}|{:?}",
            i.slide_id,
            i.node_id.as_deref().unwrap_or(""),
            i.detail.code_str(),
            i.severity
        )
    };
    let mut b_counts: HashMap<String, usize> = HashMap::new();
    for i in &before.issues {
        if matches!(i.severity, Severity::Error | Severity::Warning) {
            *b_counts.entry(key(i)).or_insert(0) += 1;
        }
    }
    let mut a_counts: HashMap<String, usize> = HashMap::new();
    for i in &after.issues {
        if matches!(i.severity, Severity::Error | Severity::Warning) {
            *a_counts.entry(key(i)).or_insert(0) += 1;
        }
    }
    let mut resolved = 0usize;
    let mut introduced = 0usize;
    let all_keys: HashSet<&String> = b_counts.keys().chain(a_counts.keys()).collect();
    for k in all_keys {
        let bc = b_counts.get(k).copied().unwrap_or(0);
        let ac = a_counts.get(k).copied().unwrap_or(0);
        if bc > ac {
            resolved += bc - ac;
        } else if ac > bc {
            introduced += ac - bc;
        }
    }
    EditCritiqueDiff {
        errors_before: before.summary.error_count,
        errors_after: after.summary.error_count,
        warnings_before: before.summary.warning_count,
        warnings_after: after.summary.warning_count,
        issues_resolved: resolved,
        issues_introduced: introduced,
    }
}

fn stitch_side_by_side(left: &Pixmap, right: &Pixmap) -> Option<Pixmap> {
    let gap = 24u32;
    let pad = 16u32;
    let w = left
        .width()
        .saturating_add(right.width())
        .saturating_add(gap + 2 * pad);
    let h = left.height().max(right.height()).saturating_add(2 * pad);
    let mut out = Pixmap::new(w, h)?;
    out.fill(tiny_skia::Color::from_rgba8(226, 232, 240, 255));
    let paint = PixmapPaint::default();
    out.draw_pixmap(
        pad as i32,
        pad as i32,
        left.as_ref(),
        &paint,
        Transform::identity(),
        None,
    );
    out.draw_pixmap(
        (pad + left.width() + gap) as i32,
        pad as i32,
        right.as_ref(),
        &paint,
        Transform::identity(),
        None,
    );
    Some(out)
}
