use crate::assets::{
    AssetError, AssetStore, ImageOptimizeOptions, compute_fit_rects, prepare_asset_for_rect,
    sha256_hex,
};
use crate::charts::{
    ChartOverlayShape, build_chart_xlsx, chart_theme_for_node, compute_chart_annotation_overlays,
    render_chart_xml_with_layout,
};
use crate::connectors::{ConnectorSegment, ResolvedConnector};
use crate::ir::{
    ArrowHead, AspectRatio, BulletMarker, DecorShape, Edges, Fill, HexColor, ImageFit,
    LineSpacingMode, Rect, Rgba, Shadow, SlideTransition, Stroke, SurfacePattern, TableGridMode,
    TextAlign, TextRun, TextStyle, TextWrap, TransitionKind, VerticalAlign, pt_to_emu,
    pt_to_hundredths,
};
use crate::layout::{
    ResolvedContent, ResolvedDeck, ResolvedNode, ResolvedSlide, ResolvedTableCell,
};
use crate::security::{
    MAX_ZIP_TOTAL_BYTES, SecurityError, ZipBudget, read_file_bounded, read_zip_xml,
    sanitize_xml_text, scan_archive_names, validate_hyperlink_url, write_file_atomic,
};
use quick_xml::events::{BytesDecl, BytesEnd, BytesStart, BytesText, Event};
use quick_xml::{Reader, Writer, XmlVersion};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use thiserror::Error;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

const NS_P: &str = "http://schemas.openxmlformats.org/presentationml/2006/main";
const NS_A: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";
const NS_C: &str = "http://schemas.openxmlformats.org/drawingml/2006/chart";
const NS_R: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const NS_REL: &str = "http://schemas.openxmlformats.org/package/2006/relationships";

const REL_SLIDE: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide";
const REL_LAYOUT: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideLayout";
const REL_NOTES: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/notesSlide";
const REL_NOTES_MASTER: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/notesMaster";
const REL_IMAGE: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships/image";
const REL_CHART: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships/chart";
const REL_PACKAGE: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/package";
const REL_HYPERLINK: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink";

const CT_SLIDE: &str = "application/vnd.openxmlformats-officedocument.presentationml.slide+xml";
const CT_NOTES: &str =
    "application/vnd.openxmlformats-officedocument.presentationml.notesSlide+xml";
const CT_NOTES_MASTER: &str =
    "application/vnd.openxmlformats-officedocument.presentationml.notesMaster+xml";
const CT_CHART: &str = "application/vnd.openxmlformats-officedocument.drawingml.chart+xml";
const CT_THEME: &str = "application/vnd.openxmlformats-officedocument.theme+xml";
const CT_XLSX: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";

#[derive(Debug, Error)]
pub enum ExportError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("ZIP error: {0}")]
    Zip(#[from] zip::result::ZipError),
    #[error("XML error: {0}")]
    Xml(#[from] quick_xml::Error),
    #[error(transparent)]
    Security(#[from] SecurityError),
    #[error(transparent)]
    Asset(#[from] AssetError),
    #[error("template PPTX is missing required part '{0}'")]
    MissingTemplatePart(String),
    #[error("invalid UTF-8 in template part '{0}': {1}")]
    Utf8(String, #[source] std::string::FromUtf8Error),
}

#[derive(Debug, Clone)]
pub struct ExportOptions {
    pub template_pptx: Option<PathBuf>,
    pub default_layout_part: String,
    pub preserve_existing_slides: bool,
    pub include_notes: bool,
    /// Embed a minimal `.xlsx` workbook behind each native chart so "Edit Data in Excel" works directly.
    pub embed_chart_workbooks: bool,
    /// ZIP DEFLATE compression level (`1..=9`, default `6`).
    pub compression_level: i64,
    /// Optional target DPI cap (e.g. `220.0`) for downsampling oversized raster images.
    /// `None` (default) embeds PNG/JPEG assets losslessly untouched.
    pub max_image_dpi: Option<f32>,
    /// JPEG quality (`1..=100`, default `85`) used when re-encoding opaque photos.
    pub image_quality: u8,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            template_pptx: None,
            default_layout_part: "ppt/slideLayouts/slideLayout1.xml".to_string(),
            preserve_existing_slides: false,
            include_notes: true,
            embed_chart_workbooks: true,
            compression_level: 6,
            max_image_dpi: None,
            image_quality: 85,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ExportReport {
    pub output_path: PathBuf,
    pub slide_count: usize,
    pub notes_written: usize,
    pub charts_written: usize,
    pub media_written: usize,
    pub bytes_written: u64,
    pub used_template: bool,
    pub preserved_parts: usize,
    pub slide_parts: Vec<String>,
}

/// Export `resolved` to a native editable `.pptx` file on disk (no external assets).
pub fn export_pptx(
    resolved: &ResolvedDeck,
    output_path: &Path,
    opts: &ExportOptions,
) -> Result<ExportReport, ExportError> {
    export_pptx_with_assets(resolved, &AssetStore::new(), output_path, opts)
}

/// Export `resolved` with embedded `assets` atomically to `output_path`.
pub fn export_pptx_with_assets(
    resolved: &ResolvedDeck,
    assets: &AssetStore,
    output_path: &Path,
    opts: &ExportOptions,
) -> Result<ExportReport, ExportError> {
    let (bytes, mut report) = export_pptx_to_bytes_with_assets(resolved, assets, opts)?;
    write_file_atomic(output_path, &bytes)?;
    report.output_path = output_path.to_path_buf();
    Ok(report)
}

/// Export `resolved` to in-memory `.pptx` bytes (no external assets).
pub fn export_pptx_to_bytes(
    resolved: &ResolvedDeck,
    opts: &ExportOptions,
) -> Result<(Vec<u8>, ExportReport), ExportError> {
    export_pptx_to_bytes_with_assets(resolved, &AssetStore::new(), opts)
}

#[derive(Debug, Clone)]
pub(crate) struct RelEntry {
    pub(crate) id: String,
    pub(crate) rel_type: String,
    pub(crate) target: String,
    pub(crate) external: bool,
}

/// Shared deck-level media & chart registry during PPTX export (SHA-256 deduplicated).
pub(crate) struct PackageEmitter {
    pub(crate) next_media_num: u32,
    pub(crate) next_chart_num: u32,
    pub(crate) next_embed_num: u32,
    pub(crate) embed_chart_workbooks: bool,
    pub(crate) image_opt: ImageOptimizeOptions,
    pub(crate) media_by_hash: HashMap<String, String>, // sha256 -> ppt/media/imageN.ext
    pub(crate) media_parts: BTreeMap<String, Vec<u8>>, // ppt/media/imageN.ext -> bytes
    pub(crate) media_exts: BTreeMap<String, String>,   // ext -> content_type
    pub(crate) chart_parts: BTreeMap<String, Vec<u8>>, // ppt/charts/chartN.xml -> bytes
    pub(crate) chart_rels_parts: BTreeMap<String, Vec<u8>>, // ppt/charts/_rels/chartN.xml.rels -> bytes
    pub(crate) embed_parts: BTreeMap<String, Vec<u8>>, // ppt/embeddings/Microsoft_Excel_WorksheetN.xlsx -> bytes
    pub(crate) slide_id_to_target: HashMap<String, String>, // IR slide.id -> slideN.xml
}

impl PackageEmitter {
    pub(crate) fn new_for_edit(
        existing_parts: &[String],
        embed_chart_workbooks: bool,
        image_opt: ImageOptimizeOptions,
    ) -> Self {
        Self {
            next_media_num: max_media_number(existing_parts) + 1,
            next_chart_num: max_numbered_part(existing_parts, "ppt/charts/chart", ".xml") + 1,
            next_embed_num: max_numbered_part(
                existing_parts,
                "ppt/embeddings/Microsoft_Excel_Worksheet",
                ".xlsx",
            ) + 1,
            embed_chart_workbooks,
            image_opt,
            media_by_hash: HashMap::new(),
            media_parts: BTreeMap::new(),
            media_exts: BTreeMap::new(),
            chart_parts: BTreeMap::new(),
            chart_rels_parts: BTreeMap::new(),
            embed_parts: BTreeMap::new(),
            slide_id_to_target: HashMap::new(),
        }
    }

    pub(crate) fn register_media(
        &mut self,
        bytes: Vec<u8>,
        ext: &str,
        content_type: &str,
    ) -> String {
        let hash = sha256_hex(&bytes);
        if let Some(existing) = self.media_by_hash.get(&hash) {
            return existing.clone();
        }
        let num = self.next_media_num;
        self.next_media_num += 1;
        let part = format!("ppt/media/image{num}.{ext}");
        self.media_exts
            .entry(ext.to_lowercase())
            .or_insert_with(|| content_type.to_string());
        self.media_parts.insert(part.clone(), bytes);
        self.media_by_hash.insert(hash, part.clone());
        part
    }

    fn register_asset(
        &mut self,
        assets: &AssetStore,
        key: &str,
        rect: Rect,
        crop_uv: Option<Rect>,
    ) -> Result<Option<String>, ExportError> {
        let Some(asset) = assets.get(key) else {
            return Ok(None);
        };
        let prepared = prepare_asset_for_rect(asset, rect, crop_uv, self.image_opt)?;
        Ok(Some(self.register_media(
            prepared.bytes,
            prepared.ext,
            prepared.content_type,
        )))
    }

    fn emit_chart(
        &mut self,
        title: &str,
        kind: crate::ir::ChartKind,
        data: &crate::ir::ChartData,
        theme: &crate::ir::Theme,
        locale: &str,
        frame_rect: Rect,
    ) -> Result<String, ExportError> {
        let num = self.next_chart_num;
        self.next_chart_num += 1;
        let part = format!("ppt/charts/chart{num}.xml");
        let ext_rid = if self.embed_chart_workbooks {
            let enum_id = self.next_embed_num;
            self.next_embed_num += 1;
            let xlsx_file = format!("Microsoft_Excel_Worksheet{enum_id}.xlsx");
            let xlsx_part = format!("ppt/embeddings/{xlsx_file}");
            let xlsx_bytes = build_chart_xlsx(kind, data)?;
            self.embed_parts.insert(xlsx_part, xlsx_bytes);
            self.media_exts
                .entry("xlsx".to_string())
                .or_insert_with(|| CT_XLSX.to_string());
            let crels = render_rels_xml(&[RelEntry {
                id: "rId1".to_string(),
                rel_type: REL_PACKAGE.to_string(),
                target: format!("../embeddings/{xlsx_file}"),
                external: false,
            }])?;
            self.chart_rels_parts
                .insert(format!("ppt/charts/_rels/chart{num}.xml.rels"), crels);
            Some("rId1")
        } else {
            None
        };
        let xml = render_chart_xml_with_layout(
            title,
            kind,
            data,
            theme,
            locale,
            ext_rid,
            Some(frame_rect),
        )?;
        self.chart_parts.insert(part.clone(), xml);
        Ok(part)
    }
}

pub(crate) struct SlideRelBuilder {
    next_id: u32,
    rels: Vec<RelEntry>,
}

impl SlideRelBuilder {
    pub(crate) fn new(layout_target: &str) -> Self {
        Self {
            next_id: 2,
            rels: vec![RelEntry {
                id: "rId1".to_string(),
                rel_type: REL_LAYOUT.to_string(),
                target: layout_target.to_string(),
                external: false,
            }],
        }
    }

    pub(crate) fn from_existing_xml(rels_xml: &str) -> Result<Self, ExportError> {
        let mut reader = Reader::from_str(rels_xml);
        let mut rels = Vec::new();
        let mut max_id = 0u32;
        loop {
            match reader.read_event()? {
                Event::Empty(e) | Event::Start(e)
                    if e.name().as_ref().ends_with("Relationship") =>
                {
                    let mut id = String::new();
                    let mut rel_type = String::new();
                    let mut target = String::new();
                    let mut external = false;
                    for a in e.attributes().flatten() {
                        let Ok(val) = a.normalized_value(XmlVersion::Implicit1_0) else {
                            continue;
                        };
                        match a.key.as_ref() {
                            "Id" => {
                                id = val.into_owned();
                                if let Some(n) =
                                    id.strip_prefix("rId").and_then(|s| s.parse::<u32>().ok())
                                {
                                    max_id = max_id.max(n);
                                }
                            }
                            "Type" => rel_type = val.into_owned(),
                            "Target" => target = val.into_owned(),
                            "TargetMode" => external = val.eq_ignore_ascii_case("External"),
                            _ => {}
                        }
                    }
                    if !id.is_empty() && !rel_type.is_empty() {
                        rels.push(RelEntry {
                            id,
                            rel_type,
                            target,
                            external,
                        });
                    }
                }
                Event::Eof => break,
                _ => {}
            }
        }
        Ok(Self {
            next_id: max_id + 1,
            rels,
        })
    }

    pub(crate) fn to_xml(&self) -> Result<Vec<u8>, ExportError> {
        render_rels_xml(&self.rels)
    }

    pub(crate) fn add(&mut self, rel_type: &str, target: String, external: bool) -> String {
        if let Some(existing) = self
            .rels
            .iter()
            .find(|r| r.rel_type == rel_type && r.target == target && r.external == external)
        {
            return existing.id.clone();
        }
        let id = format!("rId{}", self.next_id);
        self.next_id += 1;
        self.rels.push(RelEntry {
            id: id.clone(),
            rel_type: rel_type.to_string(),
            target,
            external,
        });
        id
    }
}

/// Export `resolved` with `assets` to in-memory `.pptx` ZIP bytes.
pub fn export_pptx_to_bytes_with_assets(
    resolved: &ResolvedDeck,
    assets: &AssetStore,
    opts: &ExportOptions,
) -> Result<(Vec<u8>, ExportReport), ExportError> {
    let (base_bytes, used_template) = match &opts.template_pptx {
        Some(path) => (read_file_bounded(path, MAX_ZIP_TOTAL_BYTES)?, true),
        None => (build_minimal_base_pptx(resolved)?, false),
    };

    let mut archive = ZipArchive::new(Cursor::new(base_bytes))?;
    let mut budget = ZipBudget::standard();
    let part_names = scan_archive_names(&mut archive)?;
    let part_set: HashSet<&str> = part_names.iter().map(String::as_str).collect();
    let layout_by_name = index_slide_layouts(&mut archive, &part_names, &mut budget)?;

    let existing_notes_master = part_names
        .iter()
        .find(|p| p.starts_with("ppt/notesMasters/notesMaster") && p.ends_with(".xml"))
        .cloned();
    let any_notes = opts.include_notes
        && resolved
            .slides
            .iter()
            .any(|s| s.notes.as_deref().is_some_and(|n| !n.trim().is_empty()));
    let need_synth_notes_master = any_notes && existing_notes_master.is_none();
    let notes_master_part =
        existing_notes_master.unwrap_or_else(|| "ppt/notesMasters/notesMaster1.xml".to_string());
    // PowerPoint 16.0 rejects a notesMaster sharing ppt/theme/theme1.xml with slideMaster1.xml
    // (0x80070570), so allocate a dedicated theme part whenever we synthesize notesMaster1.xml.
    let synth_notes_theme: Option<(String, String, Vec<u8>)> = if need_synth_notes_master {
        let mut idx = 2usize;
        let part = loop {
            let cand = format!("ppt/theme/theme{idx}.xml");
            if !part_set.contains(cand.as_str()) {
                break cand;
            }
            idx += 1;
        };
        let rel_target = format!("../theme/theme{idx}.xml");
        let src_theme = part_names
            .iter()
            .find(|p| p.starts_with("ppt/theme/theme") && p.ends_with(".xml"))
            .cloned();
        let bytes = match src_theme {
            Some(ref p) => read_required_xml(&mut archive, p, &mut budget)?.into_bytes(),
            None => minimal_theme_xml(resolved).into_bytes(),
        };
        Some((part, rel_target, bytes))
    } else {
        None
    };

    let default_layout = if part_set.contains(opts.default_layout_part.as_str()) {
        opts.default_layout_part.clone()
    } else {
        part_names
            .iter()
            .find(|p| p.starts_with("ppt/slideLayouts/slideLayout") && p.ends_with(".xml"))
            .cloned()
            .unwrap_or_else(|| "ppt/slideLayouts/slideLayout1.xml".to_string())
    };

    let content_types_xml = read_required_xml(&mut archive, "[Content_Types].xml", &mut budget)?;
    let pres_xml = read_required_xml(&mut archive, "ppt/presentation.xml", &mut budget)?;
    let pres_rels_xml =
        read_required_xml(&mut archive, "ppt/_rels/presentation.xml.rels", &mut budget)?;

    let (max_rid, existing_slide_rids) = inspect_presentation_rels(&pres_rels_xml)?;
    let max_sld_id = inspect_max_slide_id(&pres_xml)?;

    let mut next_rid = max_rid + 1;
    let mut next_sld_id = max_sld_id.max(255) + 1;
    let mut next_slide_num = if opts.preserve_existing_slides {
        max_numbered_part(&part_names, "ppt/slides/slide", ".xml") + 1
    } else {
        1
    };
    let mut next_notes_num = if opts.preserve_existing_slides {
        max_numbered_part(&part_names, "ppt/notesSlides/notesSlide", ".xml") + 1
    } else {
        1
    };

    let mut dropped_parts: HashSet<String> = HashSet::new();
    let mut dropped_rids: HashSet<String> = HashSet::new();
    if !opts.preserve_existing_slides {
        for (rid, target) in &existing_slide_rids {
            dropped_rids.insert(rid.clone());
            let full = normalize_ppt_target(target);
            if let Some(stem) = full.strip_prefix("ppt/slides/") {
                dropped_parts.insert(format!("ppt/slides/_rels/{stem}.rels"));
            }
            dropped_parts.insert(full);
        }
        for name in &part_names {
            if name.starts_with("ppt/slides/slide")
                || name.starts_with("ppt/slides/_rels/slide")
                || name.starts_with("ppt/notesSlides/notesSlide")
                || name.starts_with("ppt/notesSlides/_rels/notesSlide")
            {
                dropped_parts.insert(name.clone());
            }
        }
    }

    let synth_notes_master_rid = if need_synth_notes_master {
        let rid = format!("rId{next_rid}");
        next_rid += 1;
        Some(rid)
    } else {
        None
    };

    struct NewSlideEntry {
        rid: String,
        sld_id: u32,
        part_name: String,
        slide_file_name: String,
        rel_target: String,
        rels_part_name: String,
        layout_rel_target: String,
        notes: Option<(String, String, String, String)>, // (part, rels_part, rel_from_slide, text)
    }

    let mut new_entries = Vec::with_capacity(resolved.slides.len());
    let mut slide_id_to_target = HashMap::new();
    for slide in &resolved.slides {
        let rid = format!("rId{next_rid}");
        next_rid += 1;
        let sld_id = next_sld_id;
        next_sld_id += 1;
        let num = next_slide_num;
        next_slide_num += 1;

        let slide_file_name = format!("slide{num}.xml");
        let rel_target = format!("slides/{slide_file_name}");
        let part_name = format!("ppt/{rel_target}");
        let rels_part_name = format!("ppt/slides/_rels/{slide_file_name}.rels");
        slide_id_to_target.insert(slide.id.clone(), slide_file_name.clone());

        let layout_part = slide
            .layout_name
            .as_deref()
            .and_then(|req| {
                if req.starts_with("ppt/") && part_set.contains(req) {
                    Some(req.to_string())
                } else {
                    layout_by_name.get(&req.to_lowercase()).cloned()
                }
            })
            .unwrap_or_else(|| default_layout.clone());
        let layout_rel_target = format!(
            "../{}",
            layout_part.strip_prefix("ppt/").unwrap_or(&layout_part)
        );

        let notes = if opts.include_notes
            && let Some(text) = &slide.notes
            && !text.trim().is_empty()
        {
            let nn = next_notes_num;
            next_notes_num += 1;
            Some((
                format!("ppt/notesSlides/notesSlide{nn}.xml"),
                format!("ppt/notesSlides/_rels/notesSlide{nn}.xml.rels"),
                format!("../notesSlides/notesSlide{nn}.xml"),
                text.clone(),
            ))
        } else {
            None
        };

        new_entries.push(NewSlideEntry {
            rid,
            sld_id,
            part_name,
            slide_file_name,
            rel_target,
            rels_part_name,
            layout_rel_target,
            notes,
        });
    }

    let mut emitter = PackageEmitter {
        next_media_num: max_media_number(&part_names) + 1,
        next_chart_num: max_numbered_part(&part_names, "ppt/charts/chart", ".xml") + 1,
        next_embed_num: max_numbered_part(
            &part_names,
            "ppt/embeddings/Microsoft_Excel_Worksheet",
            ".xlsx",
        ) + 1,
        embed_chart_workbooks: opts.embed_chart_workbooks,
        image_opt: ImageOptimizeOptions {
            max_dpi: opts.max_image_dpi,
            jpeg_quality: opts.image_quality,
        },
        media_by_hash: HashMap::new(),
        media_parts: BTreeMap::new(),
        media_exts: BTreeMap::new(),
        chart_parts: BTreeMap::new(),
        chart_rels_parts: BTreeMap::new(),
        embed_parts: BTreeMap::new(),
        slide_id_to_target,
    };

    // Pre-render all slides so media & chart parts are registered before patching [Content_Types].xml.
    let mut rendered_slides: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(new_entries.len());
    for (slide, entry) in resolved.slides.iter().zip(new_entries.iter()) {
        let mut rels = SlideRelBuilder::new(&entry.layout_rel_target);
        if let Some((_, _, ref notes_rel, _)) = entry.notes {
            rels.add(REL_NOTES, notes_rel.clone(), false);
        }
        let slide_xml = render_slide_xml(slide, resolved, assets, &mut emitter, &mut rels)?;
        let rels_xml = render_rels_xml(&rels.rels)?;
        rendered_slides.push((slide_xml, rels_xml));
    }

    let mut add_pres_rels: Vec<(&str, &str, &str)> = Vec::new();
    if let Some(ref nm_rid) = synth_notes_master_rid {
        add_pres_rels.push((
            nm_rid.as_str(),
            REL_NOTES_MASTER,
            "notesMasters/notesMaster1.xml",
        ));
    }
    for e in &new_entries {
        add_pres_rels.push((e.rid.as_str(), REL_SLIDE, e.rel_target.as_str()));
    }
    let add_sld_ids: Vec<(u32, &str)> = new_entries
        .iter()
        .map(|e| (e.sld_id, e.rid.as_str()))
        .collect();

    let mut add_overrides: Vec<(String, &str)> = Vec::new();
    if need_synth_notes_master {
        add_overrides.push((
            "/ppt/notesMasters/notesMaster1.xml".to_string(),
            CT_NOTES_MASTER,
        ));
    }
    if let Some((ref theme_part, _, _)) = synth_notes_theme {
        add_overrides.push((format!("/{theme_part}"), CT_THEME));
    }
    let mut notes_written = 0usize;
    for e in &new_entries {
        add_overrides.push((format!("/{}", e.part_name), CT_SLIDE));
        if let Some((np, _, _, _)) = &e.notes {
            add_overrides.push((format!("/{np}"), CT_NOTES));
            notes_written += 1;
        }
    }
    for chart_part in emitter.chart_parts.keys() {
        add_overrides.push((format!("/{chart_part}"), CT_CHART));
    }
    let drop_override_names: HashSet<String> =
        dropped_parts.iter().map(|p| format!("/{p}")).collect();

    let patched_pres_rels = patch_presentation_rels(&pres_rels_xml, &dropped_rids, &add_pres_rels)?;
    let patched_pres = patch_presentation_xml(
        &pres_xml,
        &dropped_rids,
        &add_sld_ids,
        synth_notes_master_rid.as_deref(),
        resolved.canvas.width_pt,
        resolved.canvas.height_pt,
        resolved.canvas.aspect_ratio,
    )?;
    let patched_ct = patch_content_types(
        &content_types_xml,
        &drop_override_names,
        &add_overrides,
        &emitter.media_exts,
    )?;

    let mut out_buf = Cursor::new(Vec::new());
    let file_opts = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .compression_level(Some(opts.compression_level.clamp(1, 9)));
    let stored_opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    let mut writer = ZipWriter::new(&mut out_buf);
    let mut preserved_parts = 0usize;

    let rewritten: HashSet<&str> = HashSet::from([
        "[Content_Types].xml",
        "ppt/presentation.xml",
        "ppt/_rels/presentation.xml.rels",
    ]);

    for i in 0..archive.len() {
        let entry = archive.by_index_raw(i)?;
        let name = entry.name()?.into_owned();
        if name.ends_with('/') || rewritten.contains(name.as_str()) || dropped_parts.contains(&name)
        {
            continue;
        }
        drop(entry);
        let file = archive.by_index(i)?;
        writer.raw_copy_file(file)?;
        preserved_parts += 1;
    }

    writer.start_file("[Content_Types].xml", file_opts)?;
    writer.write_all(patched_ct.as_bytes())?;
    writer.start_file("ppt/presentation.xml", file_opts)?;
    writer.write_all(patched_pres.as_bytes())?;
    writer.start_file("ppt/_rels/presentation.xml.rels", file_opts)?;
    writer.write_all(patched_pres_rels.as_bytes())?;

    if let Some((ref theme_part, ref theme_rel, ref theme_bytes)) = synth_notes_theme {
        writer.start_file(theme_part, file_opts)?;
        writer.write_all(theme_bytes)?;
        writer.start_file("ppt/notesMasters/notesMaster1.xml", file_opts)?;
        writer.write_all(minimal_notes_master_xml().as_bytes())?;
        let nm_rels = render_rels_xml(&[RelEntry {
            id: "rId1".to_string(),
            rel_type: "http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme"
                .to_string(),
            target: theme_rel.clone(),
            external: false,
        }])?;
        writer.start_file("ppt/notesMasters/_rels/notesMaster1.xml.rels", file_opts)?;
        writer.write_all(&nm_rels)?;
    }

    // PNG/JPEG are already compressed; `Stored` avoids wasting CPU re-deflating binary images.
    for (part, bytes) in &emitter.media_parts {
        let m_opts = if part.ends_with(".png") || part.ends_with(".jpg") || part.ends_with(".jpeg")
        {
            stored_opts
        } else {
            file_opts
        };
        writer.start_file(part, m_opts)?;
        writer.write_all(bytes)?;
    }

    for (part, bytes) in &emitter.chart_parts {
        writer.start_file(part, file_opts)?;
        writer.write_all(bytes)?;
    }
    for (part, bytes) in &emitter.chart_rels_parts {
        writer.start_file(part, file_opts)?;
        writer.write_all(bytes)?;
    }
    // `.xlsx` files are already deflated ZIP archives; store without re-deflating.
    for (part, bytes) in &emitter.embed_parts {
        writer.start_file(part, stored_opts)?;
        writer.write_all(bytes)?;
    }

    let nm_rel_from_notes = format!(
        "../{}",
        notes_master_part
            .strip_prefix("ppt/")
            .unwrap_or(&notes_master_part)
    );
    let mut slide_parts = Vec::with_capacity(new_entries.len());
    for (entry, (slide_xml, rels_xml)) in new_entries.iter().zip(rendered_slides.iter()) {
        writer.start_file(&entry.part_name, file_opts)?;
        writer.write_all(slide_xml)?;
        writer.start_file(&entry.rels_part_name, file_opts)?;
        writer.write_all(rels_xml)?;

        if let Some((notes_part, notes_rels_part, _, notes_text)) = &entry.notes {
            let notes_xml = render_notes_xml(notes_text, &resolved.locale)?;
            writer.start_file(notes_part, file_opts)?;
            writer.write_all(&notes_xml)?;
            let nrels = render_rels_xml(&[
                RelEntry {
                    id: "rId1".to_string(),
                    rel_type: REL_NOTES_MASTER.to_string(),
                    target: nm_rel_from_notes.clone(),
                    external: false,
                },
                RelEntry {
                    id: "rId2".to_string(),
                    rel_type: REL_SLIDE.to_string(),
                    target: format!("../slides/{}", entry.slide_file_name),
                    external: false,
                },
            ])?;
            writer.start_file(notes_rels_part, file_opts)?;
            writer.write_all(&nrels)?;
        }

        slide_parts.push(entry.part_name.clone());
    }

    writer.finish()?;
    let bytes = out_buf.into_inner();
    let report = ExportReport {
        output_path: PathBuf::new(),
        slide_count: resolved.slides.len(),
        notes_written,
        charts_written: emitter.chart_parts.len(),
        media_written: emitter.media_parts.len(),
        bytes_written: bytes.len() as u64,
        used_template,
        preserved_parts,
        slide_parts,
    };
    Ok((bytes, report))
}

fn read_required_xml<R: std::io::Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    name: &str,
    budget: &mut ZipBudget,
) -> Result<String, ExportError> {
    match read_zip_xml(archive, name, budget) {
        Ok(s) => Ok(s),
        Err(SecurityError::Zip(zip::result::ZipError::FileNotFound)) => {
            Err(ExportError::MissingTemplatePart(name.to_string()))
        }
        Err(e) => Err(ExportError::Security(e)),
    }
}

fn index_slide_layouts<R: std::io::Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    part_names: &[String],
    budget: &mut ZipBudget,
) -> Result<HashMap<String, String>, ExportError> {
    let mut map = HashMap::new();
    for name in part_names {
        if name.starts_with("ppt/slideLayouts/slideLayout") && name.ends_with(".xml") {
            let xml = read_required_xml(archive, name, budget)?;
            let mut reader = Reader::from_str(&xml);
            loop {
                match reader.read_event()? {
                    Event::Start(e) | Event::Empty(e) if e.name().as_ref().ends_with("cSld") => {
                        for attr in e.attributes().flatten() {
                            if attr.key.as_ref() == "name"
                                && let Ok(v) = attr.normalized_value(XmlVersion::Implicit1_0)
                            {
                                map.insert(v.to_lowercase(), name.clone());
                            }
                        }
                        break;
                    }
                    Event::Eof => break,
                    _ => {}
                }
            }
        }
    }
    Ok(map)
}

pub(crate) fn inspect_presentation_rels(
    xml: &str,
) -> Result<(u32, Vec<(String, String)>), quick_xml::Error> {
    let mut reader = Reader::from_str(xml);
    let mut max_rid = 0u32;
    let mut slides = Vec::new();
    loop {
        match reader.read_event()? {
            Event::Start(e) | Event::Empty(e) if e.name().as_ref().ends_with("Relationship") => {
                let mut id = String::new();
                let mut ty = String::new();
                let mut target = String::new();
                for attr in e.attributes().flatten() {
                    let val = attr
                        .normalized_value(XmlVersion::Implicit1_0)
                        .unwrap_or_default()
                        .into_owned();
                    match attr.key.as_ref() {
                        "Id" => id = val,
                        "Type" => ty = val,
                        "Target" => target = val,
                        _ => {}
                    }
                }
                if let Some(num) = id.strip_prefix("rId").and_then(|s| s.parse::<u32>().ok()) {
                    max_rid = max_rid.max(num);
                }
                if ty == REL_SLIDE {
                    slides.push((id, target));
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok((max_rid, slides))
}

pub(crate) fn inspect_max_slide_id(xml: &str) -> Result<u32, quick_xml::Error> {
    let mut reader = Reader::from_str(xml);
    let mut max_id = 255u32;
    loop {
        match reader.read_event()? {
            Event::Start(e) | Event::Empty(e) if e.name().as_ref().ends_with("sldId") => {
                for attr in e.attributes().flatten() {
                    if attr.key.as_ref() == "id"
                        && let Ok(v) = attr.normalized_value(XmlVersion::Implicit1_0)
                        && let Ok(n) = v.parse::<u32>()
                    {
                        max_id = max_id.max(n);
                    }
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(max_id)
}

pub(crate) fn max_numbered_part(parts: &[String], prefix: &str, suffix: &str) -> u32 {
    parts
        .iter()
        .filter_map(|p| {
            p.strip_prefix(prefix)?
                .strip_suffix(suffix)?
                .parse::<u32>()
                .ok()
        })
        .max()
        .unwrap_or(0)
}

fn max_media_number(parts: &[String]) -> u32 {
    parts
        .iter()
        .filter_map(|p| {
            let stem = p.strip_prefix("ppt/media/image")?;
            let digits = stem.split('.').next()?;
            digits.parse::<u32>().ok()
        })
        .max()
        .unwrap_or(0)
}

fn normalize_ppt_target(target: &str) -> String {
    let trimmed = target.trim_start_matches('/');
    if trimmed.starts_with("ppt/") {
        trimmed.to_string()
    } else {
        format!("ppt/{}", trimmed.trim_start_matches("./"))
    }
}

fn patch_presentation_rels(
    xml: &str,
    dropped_rids: &HashSet<String>,
    add_rels: &[(&str, &str, &str)],
) -> Result<String, ExportError> {
    let mut reader = Reader::from_str(xml);
    let mut writer = Writer::new(Cursor::new(Vec::new()));
    let mut skip_rel_end = false;

    loop {
        match reader.read_event()? {
            Event::Empty(e) if e.name().as_ref().ends_with("Relationship") => {
                if !rel_has_dropped_id(&e, dropped_rids) {
                    writer.write_event(Event::Empty(e))?;
                }
            }
            Event::Start(e) if e.name().as_ref().ends_with("Relationship") => {
                if rel_has_dropped_id(&e, dropped_rids) {
                    skip_rel_end = true;
                } else {
                    writer.write_event(Event::Start(e))?;
                }
            }
            Event::End(e) if skip_rel_end && e.name().as_ref().ends_with("Relationship") => {
                skip_rel_end = false;
            }
            Event::End(e) if e.name().as_ref().ends_with("Relationships") => {
                for &(rid, rel_type, target) in add_rels {
                    let mut tag = BytesStart::new("Relationship");
                    tag.push_attribute(("Id", rid));
                    tag.push_attribute(("Type", rel_type));
                    tag.push_attribute(("Target", target));
                    writer.write_event(Event::Empty(tag))?;
                }
                writer.write_event(Event::End(e))?;
            }
            Event::Eof => break,
            ev if !skip_rel_end => writer.write_event(ev)?,
            _ => {}
        }
    }
    String::from_utf8(writer.into_inner().into_inner())
        .map_err(|e| ExportError::Utf8("ppt/_rels/presentation.xml.rels".to_string(), e))
}

fn rel_has_dropped_id(e: &BytesStart<'_>, dropped: &HashSet<String>) -> bool {
    e.attributes().flatten().any(|a| {
        a.key.as_ref() == "Id"
            && a.normalized_value(XmlVersion::Implicit1_0)
                .map(|v| dropped.contains(v.as_ref()))
                .unwrap_or(false)
    })
}

fn patch_presentation_xml(
    xml: &str,
    dropped_rids: &HashSet<String>,
    add_sld_ids: &[(u32, &str)],
    add_notes_master_rid: Option<&str>,
    width_pt: f32,
    height_pt: f32,
    aspect: AspectRatio,
) -> Result<String, ExportError> {
    let mut reader = Reader::from_str(xml);
    let mut writer = Writer::new(Cursor::new(Vec::new()));
    let mut wrote_sld_id_lst = false;
    let mut wrote_notes_master_lst = false;
    let mut skip_sld_id_end = false;

    let write_new_ids = |w: &mut Writer<Cursor<Vec<u8>>>| -> Result<(), ExportError> {
        for &(id, rid) in add_sld_ids {
            let mut tag = BytesStart::new("p:sldId");
            let id_s = id.to_string();
            tag.push_attribute(("id", id_s.as_str()));
            tag.push_attribute(("r:id", rid));
            w.write_event(Event::Empty(tag))?;
        }
        Ok(())
    };

    let write_notes_master =
        |w: &mut Writer<Cursor<Vec<u8>>>, rid: &str| -> Result<(), ExportError> {
            w.write_event(Event::Start(BytesStart::new("p:notesMasterIdLst")))?;
            let mut nm = BytesStart::new("p:notesMasterId");
            nm.push_attribute(("r:id", rid));
            w.write_event(Event::Empty(nm))?;
            w.write_event(Event::End(BytesEnd::new("p:notesMasterIdLst")))?;
            Ok(())
        };

    let build_sld_sz = || {
        let mut sz = BytesStart::new("p:sldSz");
        let cx = pt_to_emu(width_pt).to_string();
        let cy = pt_to_emu(height_pt).to_string();
        sz.push_attribute(("cx", cx.as_str()));
        sz.push_attribute(("cy", cy.as_str()));
        match aspect {
            AspectRatio::Widescreen16x9 => sz.push_attribute(("type", "screen16x9")),
            AspectRatio::Standard4x3 => sz.push_attribute(("type", "screen4x3")),
            AspectRatio::Widescreen16x10 => sz.push_attribute(("type", "screen16x10")),
            AspectRatio::Custom => {}
        }
        sz
    };

    let mut wrote_sld_sz = false;
    loop {
        match reader.read_event()? {
            Event::End(e) if e.name().as_ref().ends_with("sldMasterIdLst") => {
                writer.write_event(Event::End(e))?;
                if let Some(nm_rid) = add_notes_master_rid
                    && !wrote_notes_master_lst
                {
                    write_notes_master(&mut writer, nm_rid)?;
                    wrote_notes_master_lst = true;
                }
            }
            Event::Empty(e) if e.name().as_ref().ends_with("notesMasterIdLst") => {
                if let Some(nm_rid) = add_notes_master_rid {
                    write_notes_master(&mut writer, nm_rid)?;
                } else {
                    writer.write_event(Event::Empty(e))?;
                }
                wrote_notes_master_lst = true;
            }
            Event::Start(e) if e.name().as_ref().ends_with("notesMasterIdLst") => {
                wrote_notes_master_lst = true;
                writer.write_event(Event::Start(e))?;
            }
            Event::Empty(e) if e.name().as_ref().ends_with("sldIdLst") => {
                if let Some(nm_rid) = add_notes_master_rid
                    && !wrote_notes_master_lst
                {
                    write_notes_master(&mut writer, nm_rid)?;
                    wrote_notes_master_lst = true;
                }
                writer.write_event(Event::Start(BytesStart::new("p:sldIdLst")))?;
                write_new_ids(&mut writer)?;
                writer.write_event(Event::End(BytesEnd::new("p:sldIdLst")))?;
                wrote_sld_id_lst = true;
            }
            Event::Start(e) if e.name().as_ref().ends_with("sldIdLst") => {
                if let Some(nm_rid) = add_notes_master_rid
                    && !wrote_notes_master_lst
                {
                    write_notes_master(&mut writer, nm_rid)?;
                    wrote_notes_master_lst = true;
                }
                wrote_sld_id_lst = true;
                writer.write_event(Event::Start(e))?;
            }
            Event::Empty(e) if e.name().as_ref().ends_with("sldId") => {
                if !sld_has_dropped_rid(&e, dropped_rids) {
                    writer.write_event(Event::Empty(e))?;
                }
            }
            Event::Start(e) if e.name().as_ref().ends_with("sldId") => {
                if sld_has_dropped_rid(&e, dropped_rids) {
                    skip_sld_id_end = true;
                } else {
                    writer.write_event(Event::Start(e))?;
                }
            }
            Event::End(e) if skip_sld_id_end && e.name().as_ref().ends_with("sldId") => {
                skip_sld_id_end = false;
            }
            Event::End(e) if e.name().as_ref().ends_with("sldIdLst") => {
                write_new_ids(&mut writer)?;
                writer.write_event(Event::End(e))?;
            }
            Event::Empty(e) if e.name().as_ref().ends_with("sldSz") => {
                if !wrote_sld_id_lst {
                    writer.write_event(Event::Start(BytesStart::new("p:sldIdLst")))?;
                    write_new_ids(&mut writer)?;
                    writer.write_event(Event::End(BytesEnd::new("p:sldIdLst")))?;
                    wrote_sld_id_lst = true;
                }
                writer.write_event(Event::Empty(build_sld_sz()))?;
                wrote_sld_sz = true;
            }
            Event::End(e) if e.name().as_ref().ends_with("presentation") => {
                if !wrote_sld_id_lst {
                    writer.write_event(Event::Start(BytesStart::new("p:sldIdLst")))?;
                    write_new_ids(&mut writer)?;
                    writer.write_event(Event::End(BytesEnd::new("p:sldIdLst")))?;
                }
                if !wrote_sld_sz {
                    writer.write_event(Event::Empty(build_sld_sz()))?;
                }
                writer.write_event(Event::End(e))?;
            }
            Event::Eof => break,
            ev if !skip_sld_id_end => writer.write_event(ev)?,
            _ => {}
        }
    }
    String::from_utf8(writer.into_inner().into_inner())
        .map_err(|e| ExportError::Utf8("ppt/presentation.xml".to_string(), e))
}

fn sld_has_dropped_rid(e: &BytesStart<'_>, dropped: &HashSet<String>) -> bool {
    e.attributes().flatten().any(|a| {
        (a.key.as_ref() == "r:id" || a.key.as_ref().ends_with(":id"))
            && a.normalized_value(XmlVersion::Implicit1_0)
                .map(|v| dropped.contains(v.as_ref()))
                .unwrap_or(false)
    })
}

fn patch_content_types(
    xml: &str,
    dropped_part_names: &HashSet<String>,
    add_overrides: &[(String, &str)],
    add_defaults: &BTreeMap<String, String>,
) -> Result<String, ExportError> {
    let mut reader = Reader::from_str(xml);
    let mut writer = Writer::new(Cursor::new(Vec::new()));
    let mut existing_defaults = BTreeSet::new();
    let mut existing_overrides = BTreeSet::new();
    let mut skip_end = false;
    let mut defaults_inserted = false;

    let write_missing_defaults =
        |w: &mut Writer<Cursor<Vec<u8>>>, seen: &mut BTreeSet<String>| -> Result<(), ExportError> {
            for (ext, ct) in add_defaults {
                let lc = ext.to_lowercase();
                if seen.insert(lc.clone()) {
                    let mut d = BytesStart::new("Default");
                    d.push_attribute(("Extension", lc.as_str()));
                    d.push_attribute(("ContentType", ct.as_str()));
                    w.write_event(Event::Empty(d))?;
                }
            }
            Ok(())
        };

    loop {
        match reader.read_event()? {
            Event::Empty(e) if e.name().as_ref().ends_with("Default") => {
                for a in e.attributes().flatten() {
                    if a.key.as_ref() == "Extension"
                        && let Ok(v) = a.normalized_value(XmlVersion::Implicit1_0)
                    {
                        existing_defaults.insert(v.to_lowercase());
                    }
                }
                writer.write_event(Event::Empty(e))?;
            }
            Event::Empty(e) if e.name().as_ref().ends_with("Override") => {
                if !defaults_inserted {
                    write_missing_defaults(&mut writer, &mut existing_defaults)?;
                    defaults_inserted = true;
                }
                let pname = override_part_name(&e);
                if pname
                    .as_deref()
                    .map(|p| dropped_part_names.contains(p))
                    .unwrap_or(false)
                {
                    continue;
                }
                if let Some(p) = pname {
                    existing_overrides.insert(p);
                }
                writer.write_event(Event::Empty(e))?;
            }
            Event::Start(e) if e.name().as_ref().ends_with("Override") => {
                if !defaults_inserted {
                    write_missing_defaults(&mut writer, &mut existing_defaults)?;
                    defaults_inserted = true;
                }
                let pname = override_part_name(&e);
                if pname
                    .as_deref()
                    .map(|p| dropped_part_names.contains(p))
                    .unwrap_or(false)
                {
                    skip_end = true;
                    continue;
                }
                if let Some(p) = pname {
                    existing_overrides.insert(p);
                }
                writer.write_event(Event::Start(e))?;
            }
            Event::End(e) if skip_end && e.name().as_ref().ends_with("Override") => {
                skip_end = false;
            }
            Event::End(e) if e.name().as_ref().ends_with("Types") => {
                if !defaults_inserted {
                    write_missing_defaults(&mut writer, &mut existing_defaults)?;
                }
                for (part, ct) in add_overrides {
                    if existing_overrides.insert(part.clone()) {
                        let mut ov = BytesStart::new("Override");
                        ov.push_attribute(("PartName", part.as_str()));
                        ov.push_attribute(("ContentType", *ct));
                        writer.write_event(Event::Empty(ov))?;
                    }
                }
                writer.write_event(Event::End(e))?;
            }
            Event::Eof => break,
            ev if !skip_end => writer.write_event(ev)?,
            _ => {}
        }
    }
    String::from_utf8(writer.into_inner().into_inner())
        .map_err(|e| ExportError::Utf8("[Content_Types].xml".to_string(), e))
}

fn override_part_name(e: &BytesStart<'_>) -> Option<String> {
    e.attributes().flatten().find_map(|a| {
        if a.key.as_ref() == "PartName" {
            a.normalized_value(XmlVersion::Implicit1_0)
                .ok()
                .map(|v| v.into_owned())
        } else {
            None
        }
    })
}

fn render_rels_xml(rels: &[RelEntry]) -> Result<Vec<u8>, ExportError> {
    let mut w = Writer::new(Cursor::new(Vec::new()));
    w.write_event(Event::Decl(BytesDecl::new(
        "1.0",
        Some("UTF-8"),
        Some("yes"),
    )))?;
    let mut root = BytesStart::new("Relationships");
    root.push_attribute(("xmlns", NS_REL));
    w.write_event(Event::Start(root))?;

    for r in rels {
        let mut rel = BytesStart::new("Relationship");
        rel.push_attribute(("Id", r.id.as_str()));
        rel.push_attribute(("Type", r.rel_type.as_str()));
        rel.push_attribute(("Target", r.target.as_str()));
        if r.external {
            rel.push_attribute(("TargetMode", "External"));
        }
        w.write_event(Event::Empty(rel))?;
    }

    w.write_event(Event::End(BytesEnd::new("Relationships")))?;
    Ok(w.into_inner().into_inner())
}

pub(crate) fn render_nodes_fragment_ooxml(
    nodes: &[ResolvedNode],
    connectors: &[ResolvedConnector],
    deck: &ResolvedDeck,
    assets: &AssetStore,
    emitter: &mut PackageEmitter,
    rels: &mut SlideRelBuilder,
    next_id: &mut u32,
) -> Result<(String, Vec<u32>), ExportError> {
    let mut w = Writer::new(Cursor::new(Vec::new()));
    let mut created_ids = Vec::new();
    let mut items: Vec<(i32, u8, usize)> = Vec::with_capacity(nodes.len() + connectors.len());
    for (i, n) in nodes.iter().enumerate() {
        items.push((n.z_index, 0, i));
    }
    for (i, c) in connectors.iter().enumerate() {
        items.push((c.z_index, 1, i));
    }
    items.sort_by_key(|&(z, kind, idx)| (z, kind, idx));
    for (_, kind, idx) in items {
        let before_id = *next_id;
        if kind == 0 {
            let chart_th;
            let eff_chart_th = if matches!(nodes[idx].content, ResolvedContent::ChartSlot { .. }) {
                chart_th = chart_theme_for_node(&deck.theme, None, nodes, idx);
                &chart_th
            } else {
                &deck.theme
            };
            write_node_ooxml(
                &mut w,
                &nodes[idx],
                deck,
                eff_chart_th,
                assets,
                emitter,
                rels,
                next_id,
            )?;
        } else {
            write_connector_ooxml(&mut w, &connectors[idx], deck, emitter, rels, next_id)?;
        }
        for id in before_id..*next_id {
            created_ids.push(id);
        }
    }
    let frag = String::from_utf8(w.into_inner().into_inner())
        .map_err(|e| ExportError::Utf8("render_nodes_fragment_ooxml".to_string(), e))?;
    Ok((frag, created_ids))
}

pub(crate) fn render_slide_xml_for_edit(
    slide: &ResolvedSlide,
    deck: &ResolvedDeck,
    assets: &AssetStore,
    emitter: &mut PackageEmitter,
    rels: &mut SlideRelBuilder,
) -> Result<Vec<u8>, ExportError> {
    render_slide_xml(slide, deck, assets, emitter, rels)
}

pub(crate) fn render_notes_xml_for_edit(text: &str, locale: &str) -> Result<Vec<u8>, ExportError> {
    render_notes_xml(text, locale)
}

pub(crate) fn minimal_notes_master_xml_for_edit() -> String {
    minimal_notes_master_xml()
}

pub(crate) fn minimal_theme_xml_for_edit(deck: &ResolvedDeck) -> String {
    minimal_theme_xml(deck)
}

pub(crate) fn write_fill_fragment(fill: &Fill, opacity: f32) -> Result<String, ExportError> {
    let mut w = Writer::new(Cursor::new(Vec::new()));
    write_fill(&mut w, fill, opacity)?;
    String::from_utf8(w.into_inner().into_inner())
        .map_err(|e| ExportError::Utf8("write_fill_fragment".to_string(), e))
}

pub(crate) fn write_line_fragment(
    color: Rgba,
    width_pt: f32,
    dashed: bool,
) -> Result<String, ExportError> {
    let mut w = Writer::new(Cursor::new(Vec::new()));
    write_line(&mut w, "a:ln", color, width_pt, dashed)?;
    String::from_utf8(w.into_inner().into_inner())
        .map_err(|e| ExportError::Utf8("write_line_fragment".to_string(), e))
}

pub(crate) fn write_shadow_effect_fragment(
    shadow: &Shadow,
    opacity: f32,
) -> Result<String, ExportError> {
    let mut w = Writer::new(Cursor::new(Vec::new()));
    write_outer_shadow(&mut w, shadow, opacity)?;
    String::from_utf8(w.into_inner().into_inner())
        .map_err(|e| ExportError::Utf8("write_shadow_effect_fragment".to_string(), e))
}

fn render_slide_xml(
    slide: &ResolvedSlide,
    deck: &ResolvedDeck,
    assets: &AssetStore,
    emitter: &mut PackageEmitter,
    rels: &mut SlideRelBuilder,
) -> Result<Vec<u8>, ExportError> {
    let mut w = Writer::new(Cursor::new(Vec::new()));
    w.write_event(Event::Decl(BytesDecl::new(
        "1.0",
        Some("UTF-8"),
        Some("yes"),
    )))?;

    let mut sld = BytesStart::new("p:sld");
    sld.push_attribute(("xmlns:a", NS_A));
    sld.push_attribute(("xmlns:r", NS_R));
    sld.push_attribute(("xmlns:p", NS_P));
    if slide.hidden {
        sld.push_attribute(("show", "0"));
    }
    w.write_event(Event::Start(sld))?;

    let mut csld = BytesStart::new("p:cSld");
    let sname = slide.title.as_deref().unwrap_or(&slide.id);
    let clean_name = sanitize_xml_text(sname);
    csld.push_attribute(("name", clean_name.as_ref()));
    w.write_event(Event::Start(csld))?;

    // Slide background (solid or linear gradient).
    w.write_event(Event::Start(BytesStart::new("p:bg")))?;
    w.write_event(Event::Start(BytesStart::new("p:bgPr")))?;
    write_fill(&mut w, &slide.background, 1.0)?;
    w.write_event(Event::Empty(BytesStart::new("a:effectLst")))?;
    w.write_event(Event::End(BytesEnd::new("p:bgPr")))?;
    w.write_event(Event::End(BytesEnd::new("p:bg")))?;

    // Root shape tree (id=1). Child elements are emitted in ascending `(z_index, tree_order)`.
    w.write_event(Event::Start(BytesStart::new("p:spTree")))?;
    write_grp_sp_header(&mut w)?;

    let mut next_shape_id = 2u32;
    if let Some(pat) = &slide.pattern {
        let pid = next_shape_id;
        next_shape_id += 1;
        let canvas_rect = Rect::new(0.0, 0.0, deck.canvas.width_pt, deck.canvas.height_pt);
        write_pattern_overlay_shape_ooxml(
            &mut w,
            pid,
            "slide-pattern",
            canvas_rect,
            0.0,
            pat,
            1.0,
        )?;
    }
    let mut items: Vec<(i32, u8, usize)> =
        Vec::with_capacity(slide.nodes.len() + slide.connectors.len());
    for (i, n) in slide.nodes.iter().enumerate() {
        items.push((n.z_index, 0, i));
    }
    for (i, c) in slide.connectors.iter().enumerate() {
        items.push((c.z_index, 1, i));
    }
    items.sort_by_key(|&(z, kind, idx)| (z, kind, idx));
    for (_, kind, idx) in items {
        if kind == 0 {
            let chart_th;
            let eff_chart_th =
                if matches!(slide.nodes[idx].content, ResolvedContent::ChartSlot { .. }) {
                    chart_th = chart_theme_for_node(
                        &deck.theme,
                        Some(&slide.background),
                        &slide.nodes,
                        idx,
                    );
                    &chart_th
                } else {
                    &deck.theme
                };
            write_node_ooxml(
                &mut w,
                &slide.nodes[idx],
                deck,
                eff_chart_th,
                assets,
                emitter,
                rels,
                &mut next_shape_id,
            )?;
        } else {
            write_connector_ooxml(
                &mut w,
                &slide.connectors[idx],
                deck,
                emitter,
                rels,
                &mut next_shape_id,
            )?;
        }
    }

    w.write_event(Event::End(BytesEnd::new("p:spTree")))?;
    w.write_event(Event::End(BytesEnd::new("p:cSld")))?;

    let clr = BytesStart::new("p:clrMapOvr");
    w.write_event(Event::Start(clr.borrow()))?;
    if slide_needs_light_hlink(slide) {
        // PowerPoint ignores per-run <a:solidFill> on <a:hlinkClick> runs and uses theme hlink;
        // remap hlink/folHlink to light scheme slots when hyperlinks sit strictly on dark surfaces.
        let mut ovr = BytesStart::new("a:overrideClrMapping");
        for (k, v) in [
            ("bg1", "lt1"),
            ("tx1", "dk1"),
            ("bg2", "lt2"),
            ("tx2", "dk2"),
            ("accent1", "accent1"),
            ("accent2", "accent2"),
            ("accent3", "accent3"),
            ("accent4", "accent4"),
            ("accent5", "accent5"),
            ("accent6", "accent6"),
            ("hlink", "lt2"),
            ("folHlink", "lt1"),
        ] {
            ovr.push_attribute((k, v));
        }
        w.write_event(Event::Empty(ovr))?;
    } else {
        w.write_event(Event::Empty(BytesStart::new("a:masterClrMapping")))?;
    }
    w.write_event(Event::End(BytesEnd::new("p:clrMapOvr")))?;

    if let Some(tr) = slide.transition
        && tr.kind != TransitionKind::None
    {
        write_transition(&mut w, tr)?;
    }

    w.write_event(Event::End(BytesEnd::new("p:sld")))?;
    Ok(w.into_inner().into_inner())
}

fn fill_is_dark(fill: &Fill) -> bool {
    let stops = match fill {
        Fill::Solid(c) => return c.to_rgba_lossy().relative_luminance() < 0.25,
        Fill::Gradient(g) => &g.gradient.stops,
        Fill::Radial(r) => &r.radial.stops,
    };
    if stops.is_empty() {
        return false;
    }
    let sum: f32 = stops
        .iter()
        .map(|s| s.color.to_rgba_lossy().relative_luminance())
        .sum();
    let avg = sum / stops.len() as f32;
    let max_l = stops
        .iter()
        .map(|s| s.color.to_rgba_lossy().relative_luminance())
        .fold(0.0f32, f32::max);
    avg < 0.22 && max_l < 0.35
}

fn slide_needs_light_hlink(slide: &ResolvedSlide) -> bool {
    let has_link_run = |runs: &[TextRun]| {
        runs.iter()
            .any(|r| r.link.as_deref().is_some_and(|l| !l.trim().is_empty()))
    };
    let mut any_dark = false;
    let mut any_light = false;
    for (idx, node) in slide.nodes.iter().enumerate() {
        let has_link = match &node.content {
            ResolvedContent::Text { runs, .. } => has_link_run(runs),
            ResolvedContent::BulletList { items, .. } => {
                items.iter().any(|it| has_link_run(it.runs()))
            }
            _ => false,
        };
        if !has_link {
            continue;
        }
        let (cx, cy) = node.content_rect.center();
        let surface = node
            .style
            .fill
            .as_ref()
            .or_else(|| {
                slide.nodes[..idx].iter().rev().find_map(|below| {
                    if cx >= below.rect.x
                        && cx <= below.rect.right()
                        && cy >= below.rect.y
                        && cy <= below.rect.bottom()
                    {
                        below.style.fill.as_ref()
                    } else {
                        None
                    }
                })
            })
            .unwrap_or(&slide.background);
        if fill_is_dark(surface) {
            any_dark = true;
        } else {
            any_light = true;
        }
    }
    any_dark && !any_light
}

fn write_grp_sp_header<W: Write>(w: &mut Writer<W>) -> Result<(), ExportError> {
    w.write_event(Event::Start(BytesStart::new("p:nvGrpSpPr")))?;
    let mut cnv = BytesStart::new("p:cNvPr");
    cnv.push_attribute(("id", "1"));
    cnv.push_attribute(("name", ""));
    w.write_event(Event::Empty(cnv))?;
    w.write_event(Event::Empty(BytesStart::new("p:cNvGrpSpPr")))?;
    w.write_event(Event::Empty(BytesStart::new("p:nvPr")))?;
    w.write_event(Event::End(BytesEnd::new("p:nvGrpSpPr")))?;

    w.write_event(Event::Start(BytesStart::new("p:grpSpPr")))?;
    w.write_event(Event::Start(BytesStart::new("a:xfrm")))?;
    write_xy(w, "a:off", 0, 0)?;
    write_cxcy(w, "a:ext", 0, 0)?;
    write_xy(w, "a:chOff", 0, 0)?;
    write_cxcy(w, "a:chExt", 0, 0)?;
    w.write_event(Event::End(BytesEnd::new("a:xfrm")))?;
    w.write_event(Event::End(BytesEnd::new("p:grpSpPr")))?;
    Ok(())
}

fn write_transition<W: Write>(w: &mut Writer<W>, tr: SlideTransition) -> Result<(), ExportError> {
    let mut el = BytesStart::new("p:transition");
    let spd = if tr.duration_ms <= 300 {
        "fast"
    } else if tr.duration_ms >= 800 {
        "slow"
    } else {
        "med"
    };
    el.push_attribute(("spd", spd));
    w.write_event(Event::Start(el))?;
    let inner = match tr.kind {
        TransitionKind::Fade => "p:fade",
        TransitionKind::Push => "p:push",
        TransitionKind::Wipe => "p:wipe",
        TransitionKind::Cut | TransitionKind::None => "p:cut",
    };
    w.write_event(Event::Empty(BytesStart::new(inner)))?;
    w.write_event(Event::End(BytesEnd::new("p:transition")))?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_node_ooxml<W: Write>(
    w: &mut Writer<W>,
    node: &ResolvedNode,
    deck: &ResolvedDeck,
    chart_theme: &crate::ir::Theme,
    assets: &AssetStore,
    emitter: &mut PackageEmitter,
    rels: &mut SlideRelBuilder,
    next_id: &mut u32,
) -> Result<(), ExportError> {
    if node.is_transparent_container() {
        return Ok(());
    }
    let opacity = node.style.opacity.clamp(0.0, 1.0);
    if opacity <= 0.0 {
        return Ok(());
    }

    let id = *next_id;
    *next_id += 1;

    match &node.content {
        ResolvedContent::Container => {
            write_shape_open(
                w,
                id,
                &node.id,
                None,
                false,
                node.rect,
                DecorShape::Rect,
                node.style.radius_pt,
                node.style.rotation_deg,
                node.style.fill.as_ref(),
                node.style.stroke.as_ref(),
                node.style.shadow.as_ref(),
                opacity,
            )?;
            w.write_event(Event::End(BytesEnd::new("p:sp")))?;
        }
        ResolvedContent::Text {
            text,
            runs,
            style,
            resolved_latin,
            resolved_ea,
            ..
        } => {
            let is_txbox = node.style.fill.is_none() && node.style.stroke.is_none();
            write_shape_open(
                w,
                id,
                &node.id,
                None,
                is_txbox,
                node.rect,
                DecorShape::Rect,
                node.style.radius_pt,
                node.style.rotation_deg,
                node.style.fill.as_ref(),
                node.style.stroke.as_ref(),
                node.style.shadow.as_ref(),
                opacity,
            )?;
            let fg = style
                .color
                .as_ref()
                .unwrap_or(&deck.theme.text_primary)
                .to_rgba_lossy()
                .with_opacity(opacity);
            write_tx_body_start(w, node.style.padding, style.wrap, style.valign)?;
            if runs.is_empty() {
                for line in text.split('\n') {
                    write_paragraph(
                        w,
                        line,
                        &[],
                        style,
                        fg,
                        deck,
                        resolved_latin,
                        resolved_ea,
                        None,
                        0,
                        0.0,
                        0.0,
                        emitter,
                        rels,
                    )?;
                }
            } else {
                for para_runs in split_runs_by_newline(runs) {
                    write_paragraph(
                        w,
                        "",
                        &para_runs,
                        style,
                        fg,
                        deck,
                        resolved_latin,
                        resolved_ea,
                        None,
                        0,
                        0.0,
                        0.0,
                        emitter,
                        rels,
                    )?;
                }
            }
            w.write_event(Event::End(BytesEnd::new("p:txBody")))?;
            w.write_event(Event::End(BytesEnd::new("p:sp")))?;
        }
        ResolvedContent::BulletList {
            items,
            marker,
            item_gap_pt,
            indent_pt,
            style,
            resolved_latin,
            resolved_ea,
            ..
        } => {
            let is_txbox = node.style.fill.is_none() && node.style.stroke.is_none();
            write_shape_open(
                w,
                id,
                &node.id,
                None,
                is_txbox,
                node.rect,
                DecorShape::Rect,
                node.style.radius_pt,
                node.style.rotation_deg,
                node.style.fill.as_ref(),
                node.style.stroke.as_ref(),
                node.style.shadow.as_ref(),
                opacity,
            )?;
            let fg = style
                .color
                .as_ref()
                .unwrap_or(&deck.theme.text_primary)
                .to_rgba_lossy()
                .with_opacity(opacity);
            write_tx_body_start(w, node.style.padding, style.wrap, style.valign)?;
            for (i, item) in items.iter().enumerate() {
                let spc_aft = if i + 1 < items.len() {
                    *item_gap_pt
                } else {
                    0.0
                };
                let eff_marker = item.marker_override().unwrap_or(*marker);
                let lvl = item.level();
                let runs = item.runs();
                if runs.is_empty() {
                    let plain = item.plain_text();
                    write_paragraph(
                        w,
                        &plain,
                        &[],
                        style,
                        fg,
                        deck,
                        resolved_latin,
                        resolved_ea,
                        Some(eff_marker),
                        lvl,
                        *indent_pt,
                        spc_aft,
                        emitter,
                        rels,
                    )?;
                } else {
                    write_paragraph(
                        w,
                        "",
                        runs,
                        style,
                        fg,
                        deck,
                        resolved_latin,
                        resolved_ea,
                        Some(eff_marker),
                        lvl,
                        *indent_pt,
                        spc_aft,
                        emitter,
                        rels,
                    )?;
                }
            }
            w.write_event(Event::End(BytesEnd::new("p:txBody")))?;
            w.write_event(Event::End(BytesEnd::new("p:sp")))?;
        }
        ResolvedContent::Table {
            col_widths_pt,
            row_heights_pt,
            col_aligns,
            headers,
            rows,
            header_fill,
            zebra_fill,
            border_color,
            grid_lines,
            header_style,
            cell_style,
            cell_padding,
            resolved_latin,
            resolved_ea,
        } => {
            write_table_ooxml(
                w,
                id,
                &node.id,
                node.rect,
                col_widths_pt,
                row_heights_pt,
                col_aligns,
                headers,
                rows,
                header_fill,
                zebra_fill.as_ref(),
                border_color,
                *grid_lines,
                header_style,
                cell_style,
                *cell_padding,
                deck,
                resolved_latin,
                resolved_ea,
                opacity,
                emitter,
                rels,
            )?;
        }
        ResolvedContent::Image {
            asset_key,
            fit,
            alt,
            intrinsic_w,
            intrinsic_h,
            crop,
            clip_shape,
        } => {
            let (uv, draw_rect) = if let Some([l, t, r, b]) = crop {
                (
                    Rect::new(*l, *t, 1.0 - *l - *r, 1.0 - *t - *b),
                    node.content_rect,
                )
            } else {
                compute_fit_rects(*intrinsic_w, *intrinsic_h, node.content_rect, *fit)
            };
            if let Some(media_part) =
                emitter.register_asset(assets, asset_key, draw_rect, Some(uv))?
            {
                let target = format!(
                    "../{}",
                    media_part.strip_prefix("ppt/").unwrap_or(&media_part)
                );
                let rid = rels.add(REL_IMAGE, target, false);
                write_picture_ooxml(
                    w,
                    id,
                    &node.id,
                    alt.as_deref(),
                    &rid,
                    draw_rect,
                    uv,
                    *clip_shape,
                    node.style.radius_pt,
                    node.style.rotation_deg,
                    node.style.flip_h,
                    node.style.flip_v,
                )?;
            }
        }
        ResolvedContent::ChartSlot {
            title,
            chart_kind,
            data_ref,
            data,
            ..
        } => {
            if let Some(chart_data) = data {
                // Optional card background shape behind chart if fill/stroke requested.
                let chart_shape_id = if node.style.fill.is_some() || node.style.stroke.is_some() {
                    write_shape_open(
                        w,
                        id,
                        &format!("{}-bg", node.id),
                        None,
                        false,
                        node.rect,
                        DecorShape::Rect,
                        node.style.radius_pt,
                        0.0,
                        node.style.fill.as_ref(),
                        node.style.stroke.as_ref(),
                        node.style.shadow.as_ref(),
                        opacity,
                    )?;
                    w.write_event(Event::End(BytesEnd::new("p:sp")))?;
                    let cid = *next_id;
                    *next_id += 1;
                    cid
                } else {
                    id
                };

                // Split overlays: regime bands go BEHIND the transparent chart (so curves stay crisp),
                // while horizontal threshold lines and labels go ON TOP of the chart.
                let overlays = compute_chart_annotation_overlays(
                    node.content_rect,
                    title,
                    *chart_kind,
                    chart_data,
                    chart_theme,
                );
                for (oi, ov) in overlays.iter().enumerate() {
                    if let ChartOverlayShape::Band {
                        rect: brect,
                        fill: bfill,
                        label: blabel,
                        label_color,
                    } = ov
                    {
                        let bid = *next_id;
                        *next_id += 1;
                        let bname = format!("{}-ann-band-{oi}", node.id);
                        let bhex = Fill::Solid(HexColor(bfill.with_opacity(opacity).to_hex()));
                        write_shape_open(
                            w,
                            bid,
                            &bname,
                            None,
                            false,
                            *brect,
                            DecorShape::Rect,
                            0.0,
                            0.0,
                            Some(&bhex),
                            None,
                            None,
                            1.0,
                        )?;
                        if let Some(txt) = blabel.as_deref().filter(|s| !s.trim().is_empty()) {
                            let mut ts = deck.theme.typography.caption.clone();
                            ts.size_pt = 7.5;
                            ts.align = TextAlign::Center;
                            ts.valign = VerticalAlign::Top;
                            write_tx_body_start(
                                w,
                                Edges::hv(2.0, 2.5),
                                TextWrap::None,
                                VerticalAlign::Top,
                            )?;
                            write_paragraph(
                                w,
                                txt,
                                &[],
                                &ts,
                                label_color.with_opacity(opacity),
                                deck,
                                &deck.theme.latin_font,
                                &deck.theme.ea_font,
                                None,
                                0,
                                0.0,
                                0.0,
                                emitter,
                                rels,
                            )?;
                            w.write_event(Event::End(BytesEnd::new("p:txBody")))?;
                        }
                        w.write_event(Event::End(BytesEnd::new("p:sp")))?;
                    }
                }

                let cpart = emitter.emit_chart(
                    title,
                    *chart_kind,
                    chart_data,
                    chart_theme,
                    &deck.locale,
                    node.content_rect,
                )?;
                let target = format!("../{}", cpart.strip_prefix("ppt/").unwrap_or(&cpart));
                let rid = rels.add(REL_CHART, target, false);
                write_chart_frame_ooxml(w, chart_shape_id, &node.id, node.content_rect, &rid)?;

                for (oi, ov) in overlays.into_iter().enumerate() {
                    if let ChartOverlayShape::HLine {
                        x0,
                        x1,
                        y,
                        color,
                        dashed,
                        label,
                        label_below,
                    } = ov
                    {
                        let lid = *next_id;
                        *next_id += 1;
                        let lname = format!("{}-ann-line-{oi}", node.id);
                        let lstroke = Stroke {
                            color: HexColor(color.to_hex()),
                            width_pt: 1.0,
                            dashed,
                        };
                        write_shape_open(
                            w,
                            lid,
                            &lname,
                            None,
                            false,
                            Rect::new(x0, y, (x1 - x0).max(2.0), 0.0),
                            DecorShape::LineH,
                            0.0,
                            0.0,
                            None,
                            Some(&lstroke),
                            None,
                            opacity,
                        )?;
                        w.write_event(Event::End(BytesEnd::new("p:sp")))?;
                        if let Some(txt) = label.filter(|s| !s.trim().is_empty()) {
                            let tid = *next_id;
                            *next_id += 1;
                            let tname = format!("{}-ann-lbl-{oi}", node.id);
                            let ly = if label_below {
                                y + 1.5
                            } else {
                                (y - 12.5).max(node.content_rect.y)
                            };
                            let lrect = Rect::new(x0 + 3.0, ly, (x1 - x0 - 6.0).max(40.0), 12.0);
                            write_shape_open(
                                w,
                                tid,
                                &tname,
                                None,
                                true,
                                lrect,
                                DecorShape::Rect,
                                0.0,
                                0.0,
                                None,
                                None,
                                None,
                                opacity,
                            )?;
                            let mut ts = deck.theme.typography.caption.clone();
                            ts.size_pt = 7.5;
                            ts.weight = crate::ir::FontWeight::Bold;
                            ts.align = if label_below {
                                TextAlign::Right
                            } else {
                                TextAlign::Left
                            };
                            ts.valign = if label_below {
                                VerticalAlign::Top
                            } else {
                                VerticalAlign::Bottom
                            };
                            write_tx_body_start(w, Edges::uniform(0.0), TextWrap::None, ts.valign)?;
                            write_paragraph(
                                w,
                                &txt,
                                &[],
                                &ts,
                                color.with_opacity(opacity),
                                deck,
                                &deck.theme.latin_font,
                                &deck.theme.ea_font,
                                None,
                                0,
                                0.0,
                                0.0,
                                emitter,
                                rels,
                            )?;
                            w.write_event(Event::End(BytesEnd::new("p:txBody")))?;
                            w.write_event(Event::End(BytesEnd::new("p:sp")))?;
                        }
                    }
                }
            } else {
                let descr = format!("rust-pptx:chart-slot kind={chart_kind:?} data_ref={data_ref}");
                write_shape_open(
                    w,
                    id,
                    &node.id,
                    Some(&descr),
                    false,
                    node.rect,
                    DecorShape::Rect,
                    node.style.radius_pt,
                    0.0,
                    node.style.fill.as_ref(),
                    node.style.stroke.as_ref(),
                    node.style.shadow.as_ref(),
                    opacity,
                )?;
                let mut st = deck.theme.typography.card_title.clone();
                st.align = TextAlign::Center;
                st.valign = VerticalAlign::Middle;
                let fg = deck.theme.text_muted.to_rgba_lossy().with_opacity(opacity);
                write_tx_body_start(w, node.style.padding, st.wrap, st.valign)?;
                let label = format!("{title}\n[{chart_kind:?} · {data_ref}]");
                for line in label.split('\n') {
                    write_paragraph(
                        w,
                        line,
                        &[],
                        &st,
                        fg,
                        deck,
                        &deck.theme.latin_font,
                        &deck.theme.ea_font,
                        None,
                        0,
                        0.0,
                        2.0,
                        emitter,
                        rels,
                    )?;
                }
                w.write_event(Event::End(BytesEnd::new("p:txBody")))?;
                w.write_event(Event::End(BytesEnd::new("p:sp")))?;
            }
        }
        ResolvedContent::Decor {
            shape,
            label,
            style,
            resolved_latin,
            resolved_ea,
            svg_key,
            ..
        } => {
            if let Some(key) = svg_key
                && let Some(media_part) =
                    emitter.register_asset(assets, key, node.content_rect, None)?
            {
                let target = format!(
                    "../{}",
                    media_part.strip_prefix("ppt/").unwrap_or(&media_part)
                );
                let rid = rels.add(REL_IMAGE, target, false);
                let (iw, ih) = assets
                    .get(key)
                    .map(|a| (a.width_px, a.height_px))
                    .unwrap_or((1, 1));
                let (uv, draw_rect) =
                    compute_fit_rects(iw, ih, node.content_rect, ImageFit::Contain);
                write_picture_ooxml(
                    w,
                    id,
                    &node.id,
                    Some(&format!("rust-pptx:decor-svg path={key}")),
                    &rid,
                    draw_rect,
                    uv,
                    DecorShape::Rect,
                    node.style.radius_pt,
                    node.style.rotation_deg,
                    node.style.flip_h,
                    node.style.flip_v,
                )?;
                return Ok(());
            }

            let radius = match shape {
                DecorShape::Pill => node.rect.height * 0.5,
                DecorShape::RoundRect if node.style.radius_pt <= 0.0 => 8.0,
                DecorShape::BrowserFrame if node.style.radius_pt <= 0.0 => 8.0,
                DecorShape::PhoneFrame if node.style.radius_pt <= 0.0 => 22.0,
                _ => node.style.radius_pt,
            };
            let is_line = matches!(shape, DecorShape::LineH | DecorShape::LineV);
            let is_brace = matches!(
                shape,
                DecorShape::BraceLeft
                    | DecorShape::BraceRight
                    | DecorShape::BraceTop
                    | DecorShape::BraceBottom
            );
            let effective_rect = if *shape == DecorShape::LineH {
                Rect::new(
                    node.rect.x,
                    node.rect.y + node.rect.height * 0.5,
                    node.rect.width,
                    0.0,
                )
            } else if *shape == DecorShape::LineV {
                Rect::new(
                    node.rect.x + node.rect.width * 0.5,
                    node.rect.y,
                    0.0,
                    node.rect.height,
                )
            } else {
                node.rect
            };
            let fallback_line_stroke = if (is_line || is_brace) && node.style.stroke.is_none() {
                let col = node
                    .style
                    .fill
                    .as_ref()
                    .map(|f| crate::ir::HexColor(f.representative_rgba().to_hex()))
                    .unwrap_or_else(|| deck.theme.text_muted.clone());
                Some(Stroke {
                    color: col,
                    width_pt: if *shape == DecorShape::LineH {
                        node.rect.height.max(0.75)
                    } else if *shape == DecorShape::LineV {
                        node.rect.width.max(0.75)
                    } else {
                        1.5
                    },
                    dashed: false,
                })
            } else {
                None
            };
            let effective_stroke = node.style.stroke.as_ref().or(fallback_line_stroke.as_ref());
            let effective_fill = if is_brace {
                None
            } else {
                node.style.fill.as_ref()
            };
            write_shape_open(
                w,
                id,
                &node.id,
                None,
                false,
                effective_rect,
                *shape,
                radius,
                node.style.rotation_deg,
                effective_fill,
                effective_stroke,
                node.style.shadow.as_ref(),
                opacity,
            )?;
            if let (Some(text), Some(ts)) = (label, style) {
                let fg = ts
                    .color
                    .as_ref()
                    .unwrap_or(&deck.theme.text_primary)
                    .to_rgba_lossy()
                    .with_opacity(opacity);
                let rl = resolved_latin.as_deref().unwrap_or(&deck.theme.latin_font);
                let re = resolved_ea.as_deref().unwrap_or(&deck.theme.ea_font);
                write_tx_body_start(w, node.style.padding, ts.wrap, ts.valign)?;
                for line in text.split('\n') {
                    write_paragraph(
                        w,
                        line,
                        &[],
                        ts,
                        fg,
                        deck,
                        rl,
                        re,
                        None,
                        0,
                        0.0,
                        0.0,
                        emitter,
                        rels,
                    )?;
                }
                w.write_event(Event::End(BytesEnd::new("p:txBody")))?;
            }
            w.write_event(Event::End(BytesEnd::new("p:sp")))?;
        }
    }

    if let Some(pat) = &node.style.pattern {
        let pid = *next_id;
        *next_id += 1;
        let pname = format!("{}-pattern", node.id);
        write_pattern_overlay_shape_ooxml(
            w,
            pid,
            &pname,
            node.rect,
            node.style.radius_pt,
            pat,
            opacity,
        )?;
    }

    if let Some(borders) = &node.style.borders {
        for seg in crate::draw_common::resolve_border_segments(node.rect, borders, opacity) {
            let bid = *next_id;
            *next_id += 1;
            let bname = format!("{}-border-{}", node.id, seg.side);
            let is_h = seg.side == "top" || seg.side == "bottom";
            let edge_rect = if is_h {
                Rect::new(seg.x0, seg.y0, (seg.x1 - seg.x0).abs(), 0.0)
            } else {
                Rect::new(seg.x0, seg.y0, 0.0, (seg.y1 - seg.y0).abs())
            };
            let st = Stroke {
                color: HexColor(seg.color.to_hex()),
                width_pt: seg.width_pt,
                dashed: seg.dashed,
            };
            write_shape_open(
                w,
                bid,
                &bname,
                None,
                false,
                edge_rect,
                if is_h {
                    DecorShape::LineH
                } else {
                    DecorShape::LineV
                },
                0.0,
                0.0,
                None,
                Some(&st),
                None,
                1.0,
            )?;
            w.write_event(Event::End(BytesEnd::new("p:sp")))?;
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_picture_ooxml<W: Write>(
    w: &mut Writer<W>,
    id: u32,
    name: &str,
    alt: Option<&str>,
    rid: &str,
    rect: Rect,
    uv: Rect,
    clip_shape: DecorShape,
    radius_pt: f32,
    rotation_deg: f32,
    flip_h: bool,
    flip_v: bool,
) -> Result<(), ExportError> {
    w.write_event(Event::Start(BytesStart::new("p:pic")))?;
    w.write_event(Event::Start(BytesStart::new("p:nvPicPr")))?;
    let mut cnv = BytesStart::new("p:cNvPr");
    let id_s = id.to_string();
    let cname = sanitize_xml_text(name);
    cnv.push_attribute(("id", id_s.as_str()));
    cnv.push_attribute(("name", cname.as_ref()));
    if let Some(a) = alt {
        let ca = sanitize_xml_text(a);
        cnv.push_attribute(("descr", ca.as_ref()));
    }
    w.write_event(Event::Empty(cnv))?;
    w.write_event(Event::Start(BytesStart::new("p:cNvPicPr")))?;
    let mut locks = BytesStart::new("a:picLocks");
    locks.push_attribute(("noChangeAspect", "1"));
    w.write_event(Event::Empty(locks))?;
    w.write_event(Event::End(BytesEnd::new("p:cNvPicPr")))?;
    w.write_event(Event::Empty(BytesStart::new("p:nvPr")))?;
    w.write_event(Event::End(BytesEnd::new("p:nvPicPr")))?;

    w.write_event(Event::Start(BytesStart::new("p:blipFill")))?;
    let mut blip = BytesStart::new("a:blip");
    blip.push_attribute(("r:embed", rid));
    w.write_event(Event::Empty(blip))?;
    let l = (uv.x.clamp(-1.0, 1.0) * 100_000.0).round() as i32;
    let t = (uv.y.clamp(-1.0, 1.0) * 100_000.0).round() as i32;
    let r = ((1.0 - uv.right()).clamp(-1.0, 1.0) * 100_000.0).round() as i32;
    let b = ((1.0 - uv.bottom()).clamp(-1.0, 1.0) * 100_000.0).round() as i32;
    if l != 0 || t != 0 || r != 0 || b != 0 {
        let mut sr = BytesStart::new("a:srcRect");
        let (ls, ts, rs, bs) = (l.to_string(), t.to_string(), r.to_string(), b.to_string());
        if l != 0 {
            sr.push_attribute(("l", ls.as_str()));
        }
        if t != 0 {
            sr.push_attribute(("t", ts.as_str()));
        }
        if r != 0 {
            sr.push_attribute(("r", rs.as_str()));
        }
        if b != 0 {
            sr.push_attribute(("b", bs.as_str()));
        }
        w.write_event(Event::Empty(sr))?;
    }
    w.write_event(Event::Start(BytesStart::new("a:stretch")))?;
    w.write_event(Event::Empty(BytesStart::new("a:fillRect")))?;
    w.write_event(Event::End(BytesEnd::new("a:stretch")))?;
    w.write_event(Event::End(BytesEnd::new("p:blipFill")))?;

    w.write_event(Event::Start(BytesStart::new("p:spPr")))?;
    write_xfrm_flipped(w, "a:xfrm", rect, rotation_deg, flip_h, flip_v)?;
    write_prst_geom(w, clip_shape, rect, radius_pt)?;
    w.write_event(Event::End(BytesEnd::new("p:spPr")))?;
    w.write_event(Event::End(BytesEnd::new("p:pic")))?;
    Ok(())
}

fn write_chart_frame_ooxml<W: Write>(
    w: &mut Writer<W>,
    id: u32,
    name: &str,
    rect: Rect,
    rid: &str,
) -> Result<(), ExportError> {
    w.write_event(Event::Start(BytesStart::new("p:graphicFrame")))?;
    w.write_event(Event::Start(BytesStart::new("p:nvGraphicFramePr")))?;
    let mut cnv = BytesStart::new("p:cNvPr");
    let id_s = id.to_string();
    let cname = sanitize_xml_text(name);
    cnv.push_attribute(("id", id_s.as_str()));
    cnv.push_attribute(("name", cname.as_ref()));
    w.write_event(Event::Empty(cnv))?;
    w.write_event(Event::Empty(BytesStart::new("p:cNvGraphicFramePr")))?;
    w.write_event(Event::Empty(BytesStart::new("p:nvPr")))?;
    w.write_event(Event::End(BytesEnd::new("p:nvGraphicFramePr")))?;

    write_xfrm(w, "p:xfrm", rect, 0.0)?;
    w.write_event(Event::Start(BytesStart::new("a:graphic")))?;
    let mut gd = BytesStart::new("a:graphicData");
    gd.push_attribute(("uri", NS_C));
    w.write_event(Event::Start(gd))?;
    let mut chart = BytesStart::new("c:chart");
    chart.push_attribute(("xmlns:c", NS_C));
    chart.push_attribute(("xmlns:r", NS_R));
    chart.push_attribute(("r:id", rid));
    w.write_event(Event::Empty(chart))?;
    w.write_event(Event::End(BytesEnd::new("a:graphicData")))?;
    w.write_event(Event::End(BytesEnd::new("a:graphic")))?;
    w.write_event(Event::End(BytesEnd::new("p:graphicFrame")))?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_shape_open<W: Write>(
    w: &mut Writer<W>,
    id: u32,
    name: &str,
    descr: Option<&str>,
    is_txbox: bool,
    rect: Rect,
    shape: DecorShape,
    radius_pt: f32,
    rotation_deg: f32,
    fill: Option<&Fill>,
    stroke: Option<&Stroke>,
    shadow: Option<&Shadow>,
    opacity: f32,
) -> Result<(), ExportError> {
    let is_line = matches!(shape, DecorShape::LineH | DecorShape::LineV);
    w.write_event(Event::Start(BytesStart::new("p:sp")))?;
    w.write_event(Event::Start(BytesStart::new("p:nvSpPr")))?;
    let mut cnv = BytesStart::new("p:cNvPr");
    let id_s = id.to_string();
    let cname = sanitize_xml_text(name);
    cnv.push_attribute(("id", id_s.as_str()));
    cnv.push_attribute(("name", cname.as_ref()));
    if let Some(d) = descr {
        let cd = sanitize_xml_text(d);
        cnv.push_attribute(("descr", cd.as_ref()));
    }
    w.write_event(Event::Empty(cnv))?;
    let mut cnv_sp = BytesStart::new("p:cNvSpPr");
    if is_txbox {
        cnv_sp.push_attribute(("txBox", "1"));
    }
    w.write_event(Event::Empty(cnv_sp))?;
    w.write_event(Event::Empty(BytesStart::new("p:nvPr")))?;
    w.write_event(Event::End(BytesEnd::new("p:nvSpPr")))?;

    // ECMA-376 CT_ShapeProperties order: xfrm -> prstGeom -> fill -> ln -> effectLst.
    w.write_event(Event::Start(BytesStart::new("p:spPr")))?;
    write_xfrm(w, "a:xfrm", rect, rotation_deg)?;
    write_prst_geom(w, shape, rect, if is_line { 0.0 } else { radius_pt })?;

    if !is_line && let Some(f) = fill {
        write_fill(w, f, opacity)?;
    } else {
        w.write_event(Event::Empty(BytesStart::new("a:noFill")))?;
    }

    if let Some(st) = stroke {
        write_line(
            w,
            "a:ln",
            st.color.to_rgba_lossy().with_opacity(opacity),
            st.width_pt,
            st.dashed,
        )?;
    } else if is_line && let Some(f) = fill {
        write_line(
            w,
            "a:ln",
            f.representative_rgba().with_opacity(opacity),
            1.0,
            false,
        )?;
    } else {
        w.write_event(Event::Start(BytesStart::new("a:ln")))?;
        w.write_event(Event::Empty(BytesStart::new("a:noFill")))?;
        w.write_event(Event::End(BytesEnd::new("a:ln")))?;
    }

    if let Some(sh) = shadow {
        write_outer_shadow(w, sh, opacity)?;
    }

    w.write_event(Event::End(BytesEnd::new("p:spPr")))?;
    Ok(())
}

fn write_pattern_overlay_shape_ooxml<W: Write>(
    w: &mut Writer<W>,
    id: u32,
    name: &str,
    rect: Rect,
    radius_pt: f32,
    pattern: &SurfacePattern,
    opacity: f32,
) -> Result<(), ExportError> {
    let (prst, fg_hex, alpha_scale) = match pattern {
        SurfacePattern::DotGrid { color, .. } => ("pct5", color, 0.75f32),
        SurfacePattern::LineGrid {
            spacing_pt, color, ..
        } => (
            if *spacing_pt >= 24.0 {
                "lgGrid"
            } else {
                "smGrid"
            },
            color,
            0.70f32,
        ),
        SurfacePattern::CrossGrid {
            spacing_pt, color, ..
        } => (
            if *spacing_pt >= 24.0 {
                "lgGrid"
            } else {
                "smGrid"
            },
            color,
            0.40f32,
        ),
        SurfacePattern::DiagonalHatch { color, .. } => ("ltUpDiag", color, 1.0f32),
    };
    let fg = fg_hex
        .to_rgba_lossy()
        .with_opacity((opacity * alpha_scale).clamp(0.06, 1.0));
    let (rgb, alpha) = fg.to_ooxml_srgb();

    w.write_event(Event::Start(BytesStart::new("p:sp")))?;
    w.write_event(Event::Start(BytesStart::new("p:nvSpPr")))?;
    let mut cnv = BytesStart::new("p:cNvPr");
    let id_s = id.to_string();
    let cname = sanitize_xml_text(name);
    cnv.push_attribute(("id", id_s.as_str()));
    cnv.push_attribute(("name", cname.as_ref()));
    w.write_event(Event::Empty(cnv))?;
    w.write_event(Event::Empty(BytesStart::new("p:cNvSpPr")))?;
    w.write_event(Event::Empty(BytesStart::new("p:nvPr")))?;
    w.write_event(Event::End(BytesEnd::new("p:nvSpPr")))?;

    w.write_event(Event::Start(BytesStart::new("p:spPr")))?;
    write_xfrm(w, "a:xfrm", rect, 0.0)?;
    write_prst_geom(w, DecorShape::Rect, rect, radius_pt)?;

    let mut pf = BytesStart::new("a:pattFill");
    pf.push_attribute(("prst", prst));
    w.write_event(Event::Start(pf))?;
    w.write_event(Event::Start(BytesStart::new("a:fgClr")))?;
    let mut fg_el = BytesStart::new("a:srgbClr");
    fg_el.push_attribute(("val", rgb.as_str()));
    if let Some(a) = alpha {
        w.write_event(Event::Start(fg_el))?;
        let mut a_el = BytesStart::new("a:alpha");
        let a_s = a.to_string();
        a_el.push_attribute(("val", a_s.as_str()));
        w.write_event(Event::Empty(a_el))?;
        w.write_event(Event::End(BytesEnd::new("a:srgbClr")))?;
    } else {
        w.write_event(Event::Empty(fg_el))?;
    }
    w.write_event(Event::End(BytesEnd::new("a:fgClr")))?;

    w.write_event(Event::Start(BytesStart::new("a:bgClr")))?;
    let mut bg_el = BytesStart::new("a:srgbClr");
    bg_el.push_attribute(("val", "FFFFFF"));
    w.write_event(Event::Start(bg_el))?;
    let mut a0 = BytesStart::new("a:alpha");
    a0.push_attribute(("val", "0"));
    w.write_event(Event::Empty(a0))?;
    w.write_event(Event::End(BytesEnd::new("a:srgbClr")))?;
    w.write_event(Event::End(BytesEnd::new("a:bgClr")))?;
    w.write_event(Event::End(BytesEnd::new("a:pattFill")))?;

    w.write_event(Event::Start(BytesStart::new("a:ln")))?;
    w.write_event(Event::Empty(BytesStart::new("a:noFill")))?;
    w.write_event(Event::End(BytesEnd::new("a:ln")))?;
    w.write_event(Event::End(BytesEnd::new("p:spPr")))?;
    w.write_event(Event::End(BytesEnd::new("p:sp")))?;
    Ok(())
}

fn write_xfrm<W: Write>(
    w: &mut Writer<W>,
    tag: &str,
    rect: Rect,
    rotation_deg: f32,
) -> Result<(), ExportError> {
    write_xfrm_flipped(w, tag, rect, rotation_deg, false, false)
}

fn write_xfrm_flipped<W: Write>(
    w: &mut Writer<W>,
    tag: &str,
    rect: Rect,
    rotation_deg: f32,
    flip_h: bool,
    flip_v: bool,
) -> Result<(), ExportError> {
    let mut xfrm = BytesStart::new(tag);
    let rot_s;
    if rotation_deg.abs() > 0.01 {
        let rot = ((rotation_deg.rem_euclid(360.0)) * 60_000.0).round() as i64;
        rot_s = rot.to_string();
        xfrm.push_attribute(("rot", rot_s.as_str()));
    }
    if flip_h {
        xfrm.push_attribute(("flipH", "1"));
    }
    if flip_v {
        xfrm.push_attribute(("flipV", "1"));
    }
    w.write_event(Event::Start(xfrm))?;
    write_xy(w, "a:off", pt_to_emu(rect.x), pt_to_emu(rect.y))?;
    write_cxcy(
        w,
        "a:ext",
        pt_to_emu(rect.width.max(0.0)),
        pt_to_emu(rect.height.max(0.0)),
    )?;
    w.write_event(Event::End(BytesEnd::new(tag)))?;
    Ok(())
}

fn write_prst_geom<W: Write>(
    w: &mut Writer<W>,
    shape: DecorShape,
    rect: Rect,
    radius_pt: f32,
) -> Result<(), ExportError> {
    if matches!(shape, DecorShape::BraceTop | DecorShape::BraceBottom) {
        let (y_end, y_tip) = if shape == DecorShape::BraceTop {
            (100_000i64, 0i64)
        } else {
            (0i64, 100_000i64)
        };
        let ym = 50_000i64;
        w.write_event(Event::Start(BytesStart::new("a:custGeom")))?;
        w.write_event(Event::Empty(BytesStart::new("a:avLst")))?;
        w.write_event(Event::Empty(BytesStart::new("a:gdLst")))?;
        w.write_event(Event::Empty(BytesStart::new("a:ahLst")))?;
        w.write_event(Event::Empty(BytesStart::new("a:cxnLst")))?;
        let mut rect_el = BytesStart::new("a:rect");
        rect_el.push_attribute(("l", "l"));
        rect_el.push_attribute(("t", "t"));
        rect_el.push_attribute(("r", "r"));
        rect_el.push_attribute(("b", "b"));
        w.write_event(Event::Empty(rect_el))?;
        w.write_event(Event::Start(BytesStart::new("a:pathLst")))?;
        let mut path_el = BytesStart::new("a:path");
        path_el.push_attribute(("w", "100000"));
        path_el.push_attribute(("h", "100000"));
        path_el.push_attribute(("fill", "none"));
        w.write_event(Event::Start(path_el))?;
        w.write_event(Event::Start(BytesStart::new("a:moveTo")))?;
        write_xy(w, "a:pt", 0, y_end)?;
        w.write_event(Event::End(BytesEnd::new("a:moveTo")))?;
        for pts in [
            [(0, ym), (15_000, ym), (35_000, ym)],
            [(45_000, ym), (50_000, ym), (50_000, y_tip)],
            [(50_000, ym), (55_000, ym), (65_000, ym)],
            [(85_000, ym), (100_000, ym), (100_000, y_end)],
        ] {
            w.write_event(Event::Start(BytesStart::new("a:cubicBezTo")))?;
            for (px, py) in pts {
                write_xy(w, "a:pt", px, py)?;
            }
            w.write_event(Event::End(BytesEnd::new("a:cubicBezTo")))?;
        }
        w.write_event(Event::End(BytesEnd::new("a:path")))?;
        w.write_event(Event::End(BytesEnd::new("a:pathLst")))?;
        w.write_event(Event::End(BytesEnd::new("a:custGeom")))?;
        return Ok(());
    }
    let prst = match shape {
        DecorShape::Ellipse | DecorShape::BadgeCircle => "ellipse",
        DecorShape::Triangle => "triangle",
        DecorShape::Diamond => "diamond",
        DecorShape::RightArrow => "rightArrow",
        DecorShape::LeftArrow => "leftArrow",
        DecorShape::UpArrow => "upArrow",
        DecorShape::DownArrow => "downArrow",
        DecorShape::Chevron => "chevron",
        DecorShape::Parallelogram => "parallelogram",
        DecorShape::Trapezoid => "trapezoid",
        DecorShape::Pentagon => "homePlate",
        DecorShape::Hexagon => "hexagon",
        DecorShape::Octagon => "octagon",
        DecorShape::Plus => "plus",
        DecorShape::Star5 => "star5",
        DecorShape::Callout => "wedgeRoundRectCallout",
        DecorShape::BraceLeft => "leftBrace",
        DecorShape::BraceRight => "rightBrace",
        DecorShape::BraceTop | DecorShape::BraceBottom => "bracketPair",
        DecorShape::BrowserFrame | DecorShape::PhoneFrame => "roundRect",
        DecorShape::LineH | DecorShape::LineV => "line",
        DecorShape::Pill | DecorShape::RoundRect => "roundRect",
        _ if radius_pt > 0.25 && rect.width > 0.0 && rect.height > 0.0 => "roundRect",
        _ => "rect",
    };
    let mut geom = BytesStart::new("a:prstGeom");
    geom.push_attribute(("prst", prst));
    w.write_event(Event::Start(geom))?;
    if prst == "roundRect" && rect.width > 0.0 && rect.height > 0.0 {
        let eff_r = if shape == DecorShape::Pill {
            rect.height * 0.5
        } else {
            radius_pt
        };
        let min_dim = rect.width.min(rect.height).max(0.1);
        let adj = ((eff_r / min_dim) * 100_000.0).round().clamp(0.0, 50_000.0) as u32;
        w.write_event(Event::Start(BytesStart::new("a:avLst")))?;
        let mut gd = BytesStart::new("a:gd");
        gd.push_attribute(("name", "adj"));
        let fmla = format!("val {adj}");
        gd.push_attribute(("fmla", fmla.as_str()));
        w.write_event(Event::Empty(gd))?;
        w.write_event(Event::End(BytesEnd::new("a:avLst")))?;
    } else {
        w.write_event(Event::Empty(BytesStart::new("a:avLst")))?;
    }
    w.write_event(Event::End(BytesEnd::new("a:prstGeom")))?;
    Ok(())
}

fn write_connector_ooxml<W: Write>(
    w: &mut Writer<W>,
    conn: &ResolvedConnector,
    deck: &ResolvedDeck,
    emitter: &PackageEmitter,
    rels: &mut SlideRelBuilder,
    next_shape_id: &mut u32,
) -> Result<(), ExportError> {
    if !conn.segments.is_empty() {
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for seg in &conn.segments {
            match *seg {
                ConnectorSegment::Line { x0, y0, x1, y1 } => {
                    for (px, py) in [(x0, y0), (x1, y1)] {
                        min_x = min_x.min(px);
                        min_y = min_y.min(py);
                        max_x = max_x.max(px);
                        max_y = max_y.max(py);
                    }
                }
                ConnectorSegment::Cubic {
                    x0,
                    y0,
                    c1x,
                    c1y,
                    c2x,
                    c2y,
                    x1,
                    y1,
                } => {
                    for (px, py) in [(x0, y0), (c1x, c1y), (c2x, c2y), (x1, y1)] {
                        min_x = min_x.min(px);
                        min_y = min_y.min(py);
                        max_x = max_x.max(px);
                        max_y = max_y.max(py);
                    }
                }
            }
        }
        if min_x.is_finite() && min_y.is_finite() {
            let bw = (max_x - min_x).max(1.0);
            let bh = (max_y - min_y).max(1.0);
            let norm_x = |x: f32| -> i64 { (((x - min_x) / bw) * 100_000.0).round() as i64 };
            let norm_y = |y: f32| -> i64 { (((y - min_y) / bh) * 100_000.0).round() as i64 };

            let id = *next_shape_id;
            *next_shape_id += 1;
            w.write_event(Event::Start(BytesStart::new("p:sp")))?;
            w.write_event(Event::Start(BytesStart::new("p:nvSpPr")))?;
            let mut cnv = BytesStart::new("p:cNvPr");
            let id_s = id.to_string();
            cnv.push_attribute(("id", id_s.as_str()));
            cnv.push_attribute(("name", conn.id.as_str()));
            w.write_event(Event::Empty(cnv))?;
            w.write_event(Event::Empty(BytesStart::new("p:cNvSpPr")))?;
            w.write_event(Event::Empty(BytesStart::new("p:nvPr")))?;
            w.write_event(Event::End(BytesEnd::new("p:nvSpPr")))?;

            w.write_event(Event::Start(BytesStart::new("p:spPr")))?;
            w.write_event(Event::Start(BytesStart::new("a:xfrm")))?;
            write_xy(w, "a:off", pt_to_emu(min_x), pt_to_emu(min_y))?;
            write_cxcy(w, "a:ext", pt_to_emu(bw), pt_to_emu(bh))?;
            w.write_event(Event::End(BytesEnd::new("a:xfrm")))?;

            // Native OOXML `<a:custGeom>` polyline/Bezier connector geometry.
            w.write_event(Event::Start(BytesStart::new("a:custGeom")))?;
            w.write_event(Event::Empty(BytesStart::new("a:avLst")))?;
            w.write_event(Event::Empty(BytesStart::new("a:gdLst")))?;
            w.write_event(Event::Empty(BytesStart::new("a:ahLst")))?;
            w.write_event(Event::Empty(BytesStart::new("a:cxnLst")))?;
            let mut rect_el = BytesStart::new("a:rect");
            rect_el.push_attribute(("l", "l"));
            rect_el.push_attribute(("t", "t"));
            rect_el.push_attribute(("r", "r"));
            rect_el.push_attribute(("b", "b"));
            w.write_event(Event::Empty(rect_el))?;
            w.write_event(Event::Start(BytesStart::new("a:pathLst")))?;
            let mut path_el = BytesStart::new("a:path");
            path_el.push_attribute(("w", "100000"));
            path_el.push_attribute(("h", "100000"));
            path_el.push_attribute(("fill", "none"));
            w.write_event(Event::Start(path_el))?;
            for (i, seg) in conn.segments.iter().enumerate() {
                match *seg {
                    ConnectorSegment::Line { x0, y0, x1, y1 } => {
                        if i == 0 {
                            w.write_event(Event::Start(BytesStart::new("a:moveTo")))?;
                            write_xy(w, "a:pt", norm_x(x0), norm_y(y0))?;
                            w.write_event(Event::End(BytesEnd::new("a:moveTo")))?;
                        }
                        w.write_event(Event::Start(BytesStart::new("a:lnTo")))?;
                        write_xy(w, "a:pt", norm_x(x1), norm_y(y1))?;
                        w.write_event(Event::End(BytesEnd::new("a:lnTo")))?;
                    }
                    ConnectorSegment::Cubic {
                        x0,
                        y0,
                        c1x,
                        c1y,
                        c2x,
                        c2y,
                        x1,
                        y1,
                    } => {
                        if i == 0 {
                            w.write_event(Event::Start(BytesStart::new("a:moveTo")))?;
                            write_xy(w, "a:pt", norm_x(x0), norm_y(y0))?;
                            w.write_event(Event::End(BytesEnd::new("a:moveTo")))?;
                        }
                        w.write_event(Event::Start(BytesStart::new("a:cubicBezTo")))?;
                        write_xy(w, "a:pt", norm_x(c1x), norm_y(c1y))?;
                        write_xy(w, "a:pt", norm_x(c2x), norm_y(c2y))?;
                        write_xy(w, "a:pt", norm_x(x1), norm_y(y1))?;
                        w.write_event(Event::End(BytesEnd::new("a:cubicBezTo")))?;
                    }
                }
            }
            w.write_event(Event::End(BytesEnd::new("a:path")))?;
            w.write_event(Event::End(BytesEnd::new("a:pathLst")))?;
            w.write_event(Event::End(BytesEnd::new("a:custGeom")))?;

            w.write_event(Event::Empty(BytesStart::new("a:noFill")))?;

            let mut ln = BytesStart::new("a:ln");
            let w_emu = pt_to_emu(conn.width_pt.max(0.5)).to_string();
            ln.push_attribute(("w", w_emu.as_str()));
            ln.push_attribute(("cap", "rnd"));
            w.write_event(Event::Start(ln))?;
            write_solid_fill(w, conn.color.to_rgba_lossy())?;
            if conn.dashed {
                let mut dash = BytesStart::new("a:prstDash");
                dash.push_attribute(("val", "dash"));
                w.write_event(Event::Empty(dash))?;
            }
            w.write_event(Event::Empty(BytesStart::new("a:round")))?;
            let arrow_type = |ah: ArrowHead| -> Option<&'static str> {
                match ah {
                    ArrowHead::None => None,
                    ArrowHead::Arrow => Some("triangle"),
                    ArrowHead::Stealth => Some("stealth"),
                    ArrowHead::Dot => Some("oval"),
                    ArrowHead::Diamond => Some("diamond"),
                    ArrowHead::Bar => Some("arrow"),
                }
            };
            if let Some(ht) = arrow_type(conn.start_arrow) {
                let mut he = BytesStart::new("a:headEnd");
                he.push_attribute(("type", ht));
                he.push_attribute(("w", "med"));
                he.push_attribute(("len", "med"));
                w.write_event(Event::Empty(he))?;
            }
            if let Some(tt) = arrow_type(conn.end_arrow) {
                let mut te = BytesStart::new("a:tailEnd");
                te.push_attribute(("type", tt));
                te.push_attribute(("w", "med"));
                te.push_attribute(("len", "med"));
                w.write_event(Event::Empty(te))?;
            }
            w.write_event(Event::End(BytesEnd::new("a:ln")))?;
            w.write_event(Event::End(BytesEnd::new("p:spPr")))?;
            w.write_event(Event::End(BytesEnd::new("p:sp")))?;
        }
    }

    if let Some(label) = &conn.label {
        let lid = *next_shape_id;
        *next_shape_id += 1;
        let bg_fill = label.bg.as_ref().map(|c| Fill::Solid(c.clone()));
        write_shape_open(
            w,
            lid,
            &format!("{}_label", conn.id),
            None,
            false,
            label.rect,
            if bg_fill.is_some() {
                DecorShape::RoundRect
            } else {
                DecorShape::Rect
            },
            if bg_fill.is_some() { 4.0 } else { 0.0 },
            0.0,
            bg_fill.as_ref(),
            None,
            None,
            1.0,
        )?;
        write_tx_body_start(
            w,
            Edges::uniform(1.0),
            label.style.wrap,
            VerticalAlign::Middle,
        )?;
        write_paragraph(
            w,
            &label.text,
            &[],
            &label.style,
            label.fg.to_rgba_lossy(),
            deck,
            &label.resolved_latin,
            &label.resolved_ea,
            None,
            0,
            0.0,
            0.0,
            emitter,
            rels,
        )?;
        w.write_event(Event::End(BytesEnd::new("p:txBody")))?;
        w.write_event(Event::End(BytesEnd::new("p:sp")))?;
    }
    Ok(())
}

fn write_fill<W: Write>(w: &mut Writer<W>, fill: &Fill, opacity: f32) -> Result<(), ExportError> {
    match fill {
        Fill::Solid(c) => write_solid_fill(w, c.to_rgba_lossy().with_opacity(opacity)),
        Fill::Gradient(g) => {
            w.write_event(Event::Start(BytesStart::new("a:gradFill")))?;
            w.write_event(Event::Start(BytesStart::new("a:gsLst")))?;
            let mut stops = g.gradient.stops.clone();
            stops.sort_by(|a, b| a.pos.total_cmp(&b.pos));
            for s in stops {
                let mut gs = BytesStart::new("a:gs");
                let pos_s = ((s.pos.clamp(0.0, 1.0)) * 100_000.0).round() as u32;
                let ps = pos_s.to_string();
                gs.push_attribute(("pos", ps.as_str()));
                w.write_event(Event::Start(gs))?;
                write_srgb_clr(w, s.color.to_rgba_lossy().with_opacity(opacity))?;
                w.write_event(Event::End(BytesEnd::new("a:gs")))?;
            }
            w.write_event(Event::End(BytesEnd::new("a:gsLst")))?;
            let mut lin = BytesStart::new("a:lin");
            let ang = ((g.gradient.angle_deg.rem_euclid(360.0)) * 60_000.0).round() as i64;
            let ang_s = ang.to_string();
            lin.push_attribute(("ang", ang_s.as_str()));
            lin.push_attribute(("scaled", "1"));
            w.write_event(Event::Empty(lin))?;
            w.write_event(Event::End(BytesEnd::new("a:gradFill")))?;
            Ok(())
        }
        Fill::Radial(r) => {
            w.write_event(Event::Start(BytesStart::new("a:gradFill")))?;
            w.write_event(Event::Start(BytesStart::new("a:gsLst")))?;
            let mut stops = r.radial.stops.clone();
            stops.sort_by(|a, b| a.pos.total_cmp(&b.pos));
            for s in stops {
                let mut gs = BytesStart::new("a:gs");
                let pos_s = ((s.pos.clamp(0.0, 1.0)) * 100_000.0).round() as u32;
                let ps = pos_s.to_string();
                gs.push_attribute(("pos", ps.as_str()));
                w.write_event(Event::Start(gs))?;
                write_srgb_clr(w, s.color.to_rgba_lossy().with_opacity(opacity))?;
                w.write_event(Event::End(BytesEnd::new("a:gs")))?;
            }
            w.write_event(Event::End(BytesEnd::new("a:gsLst")))?;
            let mut path = BytesStart::new("a:path");
            path.push_attribute(("path", "circle"));
            w.write_event(Event::Start(path))?;
            let mut ftr = BytesStart::new("a:fillToRect");
            let l = (r.radial.cx.clamp(0.0, 1.0) * 100_000.0).round() as u32;
            let t = (r.radial.cy.clamp(0.0, 1.0) * 100_000.0).round() as u32;
            let right = 100_000u32.saturating_sub(l);
            let bottom = 100_000u32.saturating_sub(t);
            let ls = l.to_string();
            let ts = t.to_string();
            let rs = right.to_string();
            let bs = bottom.to_string();
            ftr.push_attribute(("l", ls.as_str()));
            ftr.push_attribute(("t", ts.as_str()));
            ftr.push_attribute(("r", rs.as_str()));
            ftr.push_attribute(("b", bs.as_str()));
            w.write_event(Event::Empty(ftr))?;
            w.write_event(Event::End(BytesEnd::new("a:path")))?;
            w.write_event(Event::End(BytesEnd::new("a:gradFill")))?;
            Ok(())
        }
    }
}

fn write_outer_shadow<W: Write>(
    w: &mut Writer<W>,
    sh: &Shadow,
    opacity: f32,
) -> Result<(), ExportError> {
    w.write_event(Event::Start(BytesStart::new("a:effectLst")))?;
    let mut os = BytesStart::new("a:outerShdw");
    let blur = pt_to_emu(sh.blur_pt.max(0.0)).to_string();
    let dist_pt = (sh.offset_x_pt * sh.offset_x_pt + sh.offset_y_pt * sh.offset_y_pt).sqrt();
    let dist = pt_to_emu(dist_pt).to_string();
    let dir_deg = sh
        .offset_y_pt
        .atan2(sh.offset_x_pt)
        .to_degrees()
        .rem_euclid(360.0);
    let dir = (dir_deg * 60_000.0).round() as i64;
    let dir_s = dir.to_string();
    os.push_attribute(("blurRad", blur.as_str()));
    os.push_attribute(("dist", dist.as_str()));
    os.push_attribute(("dir", dir_s.as_str()));
    os.push_attribute(("algn", "tl"));
    os.push_attribute(("rotWithShape", "0"));
    w.write_event(Event::Start(os))?;
    write_srgb_clr(w, sh.color.to_rgba_lossy().with_opacity(opacity))?;
    w.write_event(Event::End(BytesEnd::new("a:outerShdw")))?;
    w.write_event(Event::End(BytesEnd::new("a:effectLst")))?;
    Ok(())
}

fn write_tx_body_start<W: Write>(
    w: &mut Writer<W>,
    padding: Edges,
    wrap: TextWrap,
    valign: VerticalAlign,
) -> Result<(), ExportError> {
    w.write_event(Event::Start(BytesStart::new("p:txBody")))?;
    write_body_pr_and_lst(w, padding, wrap, valign)
}

fn write_body_pr_and_lst<W: Write>(
    w: &mut Writer<W>,
    padding: Edges,
    wrap: TextWrap,
    valign: VerticalAlign,
) -> Result<(), ExportError> {
    let mut bp = BytesStart::new("a:bodyPr");
    bp.push_attribute((
        "wrap",
        match wrap {
            TextWrap::Word => "square",
            TextWrap::None => "none",
        },
    ));
    let l = pt_to_emu(padding.left).to_string();
    let t = pt_to_emu(padding.top).to_string();
    let r = pt_to_emu(padding.right).to_string();
    let b = pt_to_emu(padding.bottom).to_string();
    bp.push_attribute(("lIns", l.as_str()));
    bp.push_attribute(("tIns", t.as_str()));
    bp.push_attribute(("rIns", r.as_str()));
    bp.push_attribute(("bIns", b.as_str()));
    bp.push_attribute((
        "anchor",
        match valign {
            VerticalAlign::Top => "t",
            VerticalAlign::Middle => "ctr",
            VerticalAlign::Bottom => "b",
        },
    ));
    w.write_event(Event::Start(bp))?;
    w.write_event(Event::Empty(BytesStart::new("a:noAutofit")))?;
    w.write_event(Event::End(BytesEnd::new("a:bodyPr")))?;
    w.write_event(Event::Empty(BytesStart::new("a:lstStyle")))?;
    Ok(())
}

fn split_runs_by_newline(runs: &[TextRun]) -> Vec<Vec<TextRun>> {
    let mut paras: Vec<Vec<TextRun>> = vec![Vec::new()];
    for run in runs {
        let mut parts = run.text.split('\n');
        if let Some(first) = parts.next() {
            if !first.is_empty()
                && let Some(cur) = paras.last_mut()
            {
                let mut r = run.clone();
                r.text = first.to_string();
                cur.push(r);
            }
            for rest in parts {
                let mut next_para = Vec::new();
                if !rest.is_empty() {
                    let mut r = run.clone();
                    r.text = rest.to_string();
                    next_para.push(r);
                }
                paras.push(next_para);
            }
        }
    }
    paras
}

#[allow(clippy::too_many_arguments)]
fn write_paragraph<W: Write>(
    w: &mut Writer<W>,
    text: &str,
    runs: &[TextRun],
    style: &TextStyle,
    fg: Rgba,
    deck: &ResolvedDeck,
    latin_font: &str,
    ea_font: &str,
    bullet: Option<BulletMarker>,
    level: u8,
    indent_pt: f32,
    spc_aft_pt: f32,
    emitter: &PackageEmitter,
    rels: &mut SlideRelBuilder,
) -> Result<(), ExportError> {
    let is_cjk_locale = {
        let lc = deck.locale.to_ascii_lowercase();
        lc.starts_with("zh") || lc.starts_with("ja") || lc.starts_with("ko")
    };
    w.write_event(Event::Start(BytesStart::new("a:p")))?;

    let mut ppr = BytesStart::new("a:pPr");
    ppr.push_attribute((
        "algn",
        match style.align {
            TextAlign::Left => "l",
            TextAlign::Center => "ctr",
            TextAlign::Right => "r",
        },
    ));
    let lvl_s = level.min(8).to_string();
    let mar_l_s;
    let ind_s;
    if let Some(marker) = bullet {
        if level > 0 {
            ppr.push_attribute(("lvl", lvl_s.as_str()));
        }
        let step = indent_pt.max(8.0);
        if marker != BulletMarker::None {
            mar_l_s = pt_to_emu((level as f32 + 1.0) * step).to_string();
            ind_s = (-pt_to_emu(step)).to_string();
            ppr.push_attribute(("marL", mar_l_s.as_str()));
            ppr.push_attribute(("indent", ind_s.as_str()));
        } else if level > 0 {
            mar_l_s = pt_to_emu(level as f32 * step).to_string();
            ppr.push_attribute(("marL", mar_l_s.as_str()));
        }
    }
    if is_cjk_locale {
        ppr.push_attribute(("eaLnBrk", "1"));
        ppr.push_attribute(("hangingPunct", "1"));
    }
    w.write_event(Event::Start(ppr))?;

    // ECMA-376 CT_TextParagraphProperties child order: lnSpc -> spcBef -> spcAft -> bu*.
    let max_sz = runs
        .iter()
        .filter(|r| !r.text.is_empty())
        .map(|r| r.size_pt.unwrap_or(style.size_pt))
        .fold(None::<f32>, |acc, sz| Some(acc.map_or(sz, |a| a.max(sz))))
        .unwrap_or(style.size_pt);
    w.write_event(Event::Start(BytesStart::new("a:lnSpc")))?;
    match deck.line_spacing_mode {
        LineSpacingMode::ExactPt => {
            let mut spc_pts = BytesStart::new("a:spcPts");
            let val = pt_to_hundredths(max_sz * style.line_height.max(0.8)).max(100);
            let vs = val.to_string();
            spc_pts.push_attribute(("val", vs.as_str()));
            w.write_event(Event::Empty(spc_pts))?;
        }
        LineSpacingMode::Proportional => {
            let mut spc_pct = BytesStart::new("a:spcPct");
            let pct = (style.line_height.max(0.8) * 100_000.0).round() as u32;
            let pct_s = pct.to_string();
            spc_pct.push_attribute(("val", pct_s.as_str()));
            w.write_event(Event::Empty(spc_pct))?;
        }
    }
    w.write_event(Event::End(BytesEnd::new("a:lnSpc")))?;

    if spc_aft_pt > 0.0 {
        w.write_event(Event::Start(BytesStart::new("a:spcAft")))?;
        let mut pts = BytesStart::new("a:spcPts");
        let val_s = pt_to_hundredths(spc_aft_pt).to_string();
        pts.push_attribute(("val", val_s.as_str()));
        w.write_event(Event::Empty(pts))?;
        w.write_event(Event::End(BytesEnd::new("a:spcAft")))?;
    }

    match bullet {
        Some(BulletMarker::Disc) => {
            let mut bc = BytesStart::new("a:buChar");
            bc.push_attribute(("char", if level > 0 { "◦" } else { "•" }));
            w.write_event(Event::Empty(bc))?;
        }
        Some(BulletMarker::Dash) => {
            let mut bc = BytesStart::new("a:buChar");
            bc.push_attribute(("char", "–"));
            w.write_event(Event::Empty(bc))?;
        }
        Some(BulletMarker::Check) => {
            let mut bc = BytesStart::new("a:buChar");
            bc.push_attribute(("char", "✓"));
            w.write_event(Event::Empty(bc))?;
        }
        Some(BulletMarker::Numbered) => {
            let mut bn = BytesStart::new("a:buAutoNum");
            bn.push_attribute(("type", "arabicPeriod"));
            w.write_event(Event::Empty(bn))?;
        }
        Some(BulletMarker::None) | None => {
            w.write_event(Event::Empty(BytesStart::new("a:buNone")))?;
        }
    }
    w.write_event(Event::End(BytesEnd::new("a:pPr")))?;

    if !runs.is_empty() {
        for run in runs {
            if run.text.is_empty() {
                continue;
            }
            let r_fg = run
                .color
                .as_ref()
                .map(|c| c.to_rgba_lossy().with_opacity(fg.a as f32 / 255.0))
                .unwrap_or(fg);
            let r_sz = run.size_pt.unwrap_or(style.size_pt);
            let r_bold = run.bold.unwrap_or(style.weight.is_bold());
            let r_italic = run.italic.unwrap_or(style.italic);
            let r_under = run.underline.unwrap_or(style.underline) || run.link.is_some();
            let r_strike = run.strikethrough.unwrap_or(style.strikethrough);
            let r_lat = run.font_family.as_deref().unwrap_or(latin_font);
            let r_ea = run.ea_font_family.as_deref().unwrap_or(ea_font);
            let hlink = if let Some(url) = &run.link {
                validate_hyperlink_url(url)?;
                if let Some(target_id) = url.strip_prefix('#') {
                    emitter
                        .slide_id_to_target
                        .get(target_id)
                        .map(|sf| (rels.add(REL_SLIDE, sf.clone(), false), true))
                } else {
                    Some((rels.add(REL_HYPERLINK, url.trim().to_string(), true), false))
                }
            } else {
                None
            };
            w.write_event(Event::Start(BytesStart::new("a:r")))?;
            write_rpr_full(
                w,
                "a:rPr",
                &deck.locale,
                r_sz,
                r_bold,
                r_italic,
                r_under,
                r_strike,
                style.letter_spacing_pt,
                r_fg,
                run.highlight.as_ref(),
                r_lat,
                r_ea,
                hlink.as_ref().map(|(id, is_sld)| (id.as_str(), *is_sld)),
            )?;
            write_a_t(w, &run.text)?;
            w.write_event(Event::End(BytesEnd::new("a:r")))?;
        }
    } else if !text.is_empty() {
        w.write_event(Event::Start(BytesStart::new("a:r")))?;
        write_rpr_full(
            w,
            "a:rPr",
            &deck.locale,
            style.size_pt,
            style.weight.is_bold(),
            style.italic,
            style.underline,
            style.strikethrough,
            style.letter_spacing_pt,
            fg,
            None,
            latin_font,
            ea_font,
            None,
        )?;
        write_a_t(w, text)?;
        w.write_event(Event::End(BytesEnd::new("a:r")))?;
    } else {
        write_rpr_full(
            w,
            "a:endParaRPr",
            &deck.locale,
            style.size_pt,
            style.weight.is_bold(),
            style.italic,
            false,
            false,
            style.letter_spacing_pt,
            fg,
            None,
            latin_font,
            ea_font,
            None,
        )?;
    }

    w.write_event(Event::End(BytesEnd::new("a:p")))?;
    Ok(())
}

fn write_a_t<W: Write>(w: &mut Writer<W>, text: &str) -> Result<(), ExportError> {
    let clean = sanitize_xml_text(text);
    let mut t = BytesStart::new("a:t");
    if clean.starts_with(char::is_whitespace) || clean.ends_with(char::is_whitespace) {
        t.push_attribute(("xml:space", "preserve"));
    }
    w.write_event(Event::Start(t))?;
    w.write_event(Event::Text(BytesText::new(&clean)))?;
    w.write_event(Event::End(BytesEnd::new("a:t")))?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_rpr_full<W: Write>(
    w: &mut Writer<W>,
    tag: &str,
    locale: &str,
    size_pt: f32,
    bold: bool,
    italic: bool,
    underline: bool,
    strikethrough: bool,
    letter_spacing_pt: f32,
    fg: Rgba,
    highlight: Option<&HexColor>,
    latin_font: &str,
    ea_font: &str,
    hlink: Option<(&str, bool)>, // (rId, is_internal_slide)
) -> Result<(), ExportError> {
    let mut rpr = BytesStart::new(tag);
    rpr.push_attribute(("lang", locale));
    let sz_s = pt_to_hundredths(size_pt).max(100).to_string();
    rpr.push_attribute(("sz", sz_s.as_str()));
    rpr.push_attribute(("b", if bold { "1" } else { "0" }));
    rpr.push_attribute(("i", if italic { "1" } else { "0" }));
    if underline {
        rpr.push_attribute(("u", "sng"));
    }
    if strikethrough {
        rpr.push_attribute(("strike", "sngStrike"));
    }
    let spc_s;
    if letter_spacing_pt.abs() > 0.01 {
        let spc = (letter_spacing_pt * 100.0).round() as i32;
        spc_s = spc.to_string();
        rpr.push_attribute(("spc", spc_s.as_str()));
    }
    rpr.push_attribute(("dirty", "0"));
    w.write_event(Event::Start(rpr))?;
    // ECMA-376 CT_TextCharacterProperties order: solidFill -> highlight -> latin -> ea -> hlinkClick.
    write_solid_fill(w, fg)?;
    if let Some(hl) = highlight {
        w.write_event(Event::Start(BytesStart::new("a:highlight")))?;
        write_srgb_clr(w, hl.to_rgba_lossy())?;
        w.write_event(Event::End(BytesEnd::new("a:highlight")))?;
    }
    if !latin_font.is_empty() {
        let mut lat = BytesStart::new("a:latin");
        lat.push_attribute(("typeface", latin_font));
        w.write_event(Event::Empty(lat))?;
    }
    if !ea_font.is_empty() {
        let mut ea = BytesStart::new("a:ea");
        ea.push_attribute(("typeface", ea_font));
        w.write_event(Event::Empty(ea))?;
    }
    if let Some((rid, is_sld)) = hlink {
        let mut hl = BytesStart::new("a:hlinkClick");
        hl.push_attribute(("r:id", rid));
        if is_sld {
            hl.push_attribute(("action", "ppaction://hlinksldjump"));
        }
        w.write_event(Event::Empty(hl))?;
    }
    w.write_event(Event::End(BytesEnd::new(tag)))?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_table_ooxml<W: Write>(
    w: &mut Writer<W>,
    id: u32,
    name: &str,
    rect: Rect,
    col_widths_pt: &[f32],
    row_heights_pt: &[f32],
    col_aligns: &[TextAlign],
    headers: &[String],
    rows: &[Vec<ResolvedTableCell>],
    header_fill: &HexColor,
    zebra_fill: Option<&HexColor>,
    border_color: &HexColor,
    grid_lines: TableGridMode,
    header_style: &TextStyle,
    cell_style: &TextStyle,
    cell_padding: Edges,
    deck: &ResolvedDeck,
    latin_font: &str,
    ea_font: &str,
    opacity: f32,
    emitter: &PackageEmitter,
    rels: &mut SlideRelBuilder,
) -> Result<(), ExportError> {
    w.write_event(Event::Start(BytesStart::new("p:graphicFrame")))?;
    w.write_event(Event::Start(BytesStart::new("p:nvGraphicFramePr")))?;
    let mut cnv = BytesStart::new("p:cNvPr");
    let id_s = id.to_string();
    let cname = sanitize_xml_text(name);
    cnv.push_attribute(("id", id_s.as_str()));
    cnv.push_attribute(("name", cname.as_ref()));
    w.write_event(Event::Empty(cnv))?;
    w.write_event(Event::Empty(BytesStart::new("p:cNvGraphicFramePr")))?;
    w.write_event(Event::Empty(BytesStart::new("p:nvPr")))?;
    w.write_event(Event::End(BytesEnd::new("p:nvGraphicFramePr")))?;

    write_xfrm(w, "p:xfrm", rect, 0.0)?;
    w.write_event(Event::Start(BytesStart::new("a:graphic")))?;
    let mut gd = BytesStart::new("a:graphicData");
    gd.push_attribute((
        "uri",
        "http://schemas.openxmlformats.org/drawingml/2006/table",
    ));
    w.write_event(Event::Start(gd))?;
    w.write_event(Event::Start(BytesStart::new("a:tbl")))?;

    let mut tpr = BytesStart::new("a:tblPr");
    tpr.push_attribute(("firstRow", if headers.is_empty() { "0" } else { "1" }));
    tpr.push_attribute(("bandRow", if zebra_fill.is_some() { "1" } else { "0" }));
    w.write_event(Event::Empty(tpr))?;

    w.write_event(Event::Start(BytesStart::new("a:tblGrid")))?;
    for &cw in col_widths_pt {
        let mut gc = BytesStart::new("a:gridCol");
        let w_s = pt_to_emu(cw.max(1.0)).to_string();
        gc.push_attribute(("w", w_s.as_str()));
        w.write_event(Event::Empty(gc))?;
    }
    w.write_event(Event::End(BytesEnd::new("a:tblGrid")))?;

    let border_rgba = border_color.to_rgba_lossy().with_opacity(opacity);
    let mut r_idx = 0usize;

    if !headers.is_empty() {
        let rh = row_heights_pt.first().copied().unwrap_or(24.0);
        let fill = header_fill.to_rgba_lossy().with_opacity(opacity);
        let fg = header_style
            .color
            .as_ref()
            .unwrap_or(&deck.theme.text_primary)
            .to_rgba_lossy()
            .with_opacity(opacity);
        let mut tr = BytesStart::new("a:tr");
        let h_s = pt_to_emu(rh.max(8.0)).to_string();
        tr.push_attribute(("h", h_s.as_str()));
        w.write_event(Event::Start(tr))?;
        for ci in 0..col_widths_pt.len() {
            let mut st = header_style.clone();
            if let Some(&al) = col_aligns.get(ci) {
                st.align = al;
            }
            let txt = headers.get(ci).map(String::as_str).unwrap_or("");
            write_tc(
                w,
                txt,
                1,
                1,
                false,
                false,
                &st,
                fg,
                if fill.a > 0 { Some(fill) } else { None },
                border_rgba,
                grid_lines,
                true,
                cell_padding,
                deck,
                latin_font,
                ea_font,
                emitter,
                rels,
            )?;
        }
        w.write_event(Event::End(BytesEnd::new("a:tr")))?;
        r_idx += 1;
    }

    let base_c_fg = cell_style
        .color
        .as_ref()
        .unwrap_or(&deck.theme.text_primary)
        .to_rgba_lossy()
        .with_opacity(opacity);
    for (ri, row) in rows.iter().enumerate() {
        let rh = row_heights_pt.get(r_idx).copied().unwrap_or(22.0);
        let mut tr = BytesStart::new("a:tr");
        let h_s = pt_to_emu(rh.max(8.0)).to_string();
        tr.push_attribute(("h", h_s.as_str()));
        w.write_event(Event::Start(tr))?;
        for ci in 0..col_widths_pt.len() {
            let cell = row.get(ci);
            let fill_opt = cell
                .and_then(|c| c.fill.as_ref())
                .or_else(|| {
                    if ri % 2 == 1 {
                        zebra_fill.or(match grid_lines {
                            TableGridMode::All => Some(&deck.theme.surface),
                            _ => None,
                        })
                    } else {
                        match grid_lines {
                            TableGridMode::All => Some(&deck.theme.surface),
                            _ => None,
                        }
                    }
                })
                .map(|h| h.to_rgba_lossy().with_opacity(opacity))
                .filter(|c| c.a > 0);
            let (txt, cs, rs, hm, vm, st, fg) = if let Some(c) = cell {
                let mut st = TextStyle::merged_over(c.text_style.as_ref(), cell_style);
                if let Some(al) = c.align.or_else(|| col_aligns.get(ci).copied()) {
                    st.align = al;
                }
                st.valign = c.valign.unwrap_or(VerticalAlign::Middle);
                let fg = c
                    .text_style
                    .as_ref()
                    .and_then(|o| o.color.as_ref())
                    .map(|col| col.to_rgba_lossy().with_opacity(opacity))
                    .unwrap_or(base_c_fg);
                (
                    c.text.as_str(),
                    c.col_span,
                    c.row_span,
                    c.h_merge,
                    c.v_merge,
                    st,
                    fg,
                )
            } else {
                let mut st = cell_style.clone();
                if let Some(&al) = col_aligns.get(ci) {
                    st.align = al;
                }
                ("", 1, 1, false, false, st, base_c_fg)
            };
            write_tc(
                w,
                txt,
                cs,
                rs,
                hm,
                vm,
                &st,
                fg,
                fill_opt,
                border_rgba,
                grid_lines,
                false,
                cell_padding,
                deck,
                latin_font,
                ea_font,
                emitter,
                rels,
            )?;
        }
        w.write_event(Event::End(BytesEnd::new("a:tr")))?;
        r_idx += 1;
    }

    w.write_event(Event::End(BytesEnd::new("a:tbl")))?;
    w.write_event(Event::End(BytesEnd::new("a:graphicData")))?;
    w.write_event(Event::End(BytesEnd::new("a:graphic")))?;
    w.write_event(Event::End(BytesEnd::new("p:graphicFrame")))?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_tc<W: Write>(
    w: &mut Writer<W>,
    txt: &str,
    col_span: u16,
    row_span: u16,
    h_merge: bool,
    v_merge: bool,
    style: &TextStyle,
    fg: Rgba,
    fill: Option<Rgba>,
    border: Rgba,
    grid_lines: TableGridMode,
    is_header: bool,
    cell_padding: Edges,
    deck: &ResolvedDeck,
    latin_font: &str,
    ea_font: &str,
    emitter: &PackageEmitter,
    rels: &mut SlideRelBuilder,
) -> Result<(), ExportError> {
    let mut tc = BytesStart::new("a:tc");
    let cs_s = col_span.to_string();
    let rs_s = row_span.to_string();
    if col_span > 1 && !h_merge && !v_merge {
        tc.push_attribute(("gridSpan", cs_s.as_str()));
    }
    if row_span > 1 && !h_merge && !v_merge {
        tc.push_attribute(("rowSpan", rs_s.as_str()));
    }
    if h_merge {
        tc.push_attribute(("hMerge", "1"));
    }
    if v_merge {
        tc.push_attribute(("vMerge", "1"));
    }
    w.write_event(Event::Start(tc))?;
    w.write_event(Event::Start(BytesStart::new("a:txBody")))?;
    // Leave <a:bodyPr/> without explicit lIns/rIns/tIns/bIns="0" inside table cells:
    // PowerPoint ignores them, whereas WPS Office overrides <a:tcPr marL..marB> when lIns="0" is present.
    let mut bp = BytesStart::new("a:bodyPr");
    if style.wrap == TextWrap::None {
        bp.push_attribute(("wrap", "none"));
    }
    w.write_event(Event::Empty(bp))?;
    w.write_event(Event::Empty(BytesStart::new("a:lstStyle")))?;
    for line in txt.split('\n') {
        write_paragraph(
            w,
            line,
            &[],
            style,
            fg,
            deck,
            latin_font,
            ea_font,
            None,
            0,
            0.0,
            0.0,
            emitter,
            rels,
        )?;
    }
    w.write_event(Event::End(BytesEnd::new("a:txBody")))?;

    let mut tcpr = BytesStart::new("a:tcPr");
    let ml = pt_to_emu(cell_padding.left).to_string();
    let mr = pt_to_emu(cell_padding.right).to_string();
    let mt = pt_to_emu(cell_padding.top).to_string();
    let mb = pt_to_emu(cell_padding.bottom).to_string();
    tcpr.push_attribute(("marL", ml.as_str()));
    tcpr.push_attribute(("marR", mr.as_str()));
    tcpr.push_attribute(("marT", mt.as_str()));
    tcpr.push_attribute(("marB", mb.as_str()));
    tcpr.push_attribute((
        "anchor",
        match style.valign {
            VerticalAlign::Top => "t",
            VerticalAlign::Middle => "ctr",
            VerticalAlign::Bottom => "b",
        },
    ));
    w.write_event(Event::Start(tcpr))?;
    match grid_lines {
        TableGridMode::All => {
            write_line(w, "a:lnL", border, 0.6, false)?;
            write_line(w, "a:lnR", border, 0.6, false)?;
            write_line(w, "a:lnT", border, 0.6, false)?;
            write_line(w, "a:lnB", border, 0.6, false)?;
        }
        TableGridMode::Horizontal => {
            for tag in ["a:lnL", "a:lnR", "a:lnT"] {
                w.write_event(Event::Start(BytesStart::new(tag)))?;
                w.write_event(Event::Empty(BytesStart::new("a:noFill")))?;
                w.write_event(Event::End(BytesEnd::new(tag)))?;
            }
            if is_header {
                write_line(w, "a:lnB", border, 1.1, false)?;
            } else {
                write_line(w, "a:lnB", border.with_opacity(0.65), 0.55, false)?;
            }
        }
        TableGridMode::None => {
            for tag in ["a:lnL", "a:lnR", "a:lnT", "a:lnB"] {
                w.write_event(Event::Start(BytesStart::new(tag)))?;
                w.write_event(Event::Empty(BytesStart::new("a:noFill")))?;
                w.write_event(Event::End(BytesEnd::new(tag)))?;
            }
        }
    }
    if let Some(f) = fill {
        write_solid_fill(w, f)?;
    } else {
        w.write_event(Event::Empty(BytesStart::new("a:noFill")))?;
    }
    w.write_event(Event::End(BytesEnd::new("a:tcPr")))?;
    w.write_event(Event::End(BytesEnd::new("a:tc")))?;
    Ok(())
}

fn write_solid_fill<W: Write>(w: &mut Writer<W>, c: Rgba) -> Result<(), ExportError> {
    w.write_event(Event::Start(BytesStart::new("a:solidFill")))?;
    write_srgb_clr(w, c)?;
    w.write_event(Event::End(BytesEnd::new("a:solidFill")))?;
    Ok(())
}

fn write_srgb_clr<W: Write>(w: &mut Writer<W>, c: Rgba) -> Result<(), ExportError> {
    let (rgb, alpha) = c.to_ooxml_srgb();
    let mut srgb = BytesStart::new("a:srgbClr");
    srgb.push_attribute(("val", rgb.as_str()));
    if let Some(a) = alpha {
        w.write_event(Event::Start(srgb))?;
        let mut at = BytesStart::new("a:alpha");
        let a_s = a.to_string();
        at.push_attribute(("val", a_s.as_str()));
        w.write_event(Event::Empty(at))?;
        w.write_event(Event::End(BytesEnd::new("a:srgbClr")))?;
    } else {
        w.write_event(Event::Empty(srgb))?;
    }
    Ok(())
}

fn write_line<W: Write>(
    w: &mut Writer<W>,
    tag: &str,
    color: Rgba,
    width_pt: f32,
    dashed: bool,
) -> Result<(), ExportError> {
    let mut ln = BytesStart::new(tag);
    let w_s = pt_to_emu(width_pt.max(0.25)).to_string();
    ln.push_attribute(("w", w_s.as_str()));
    w.write_event(Event::Start(ln))?;
    write_solid_fill(w, color)?;
    if dashed {
        let mut dash = BytesStart::new("a:prstDash");
        dash.push_attribute(("val", "dash"));
        w.write_event(Event::Empty(dash))?;
    }
    w.write_event(Event::End(BytesEnd::new(tag)))?;
    Ok(())
}

fn write_xy<W: Write>(w: &mut Writer<W>, tag: &str, x: i64, y: i64) -> Result<(), ExportError> {
    let mut el = BytesStart::new(tag);
    let xs = x.to_string();
    let ys = y.to_string();
    el.push_attribute(("x", xs.as_str()));
    el.push_attribute(("y", ys.as_str()));
    w.write_event(Event::Empty(el))?;
    Ok(())
}

fn write_cxcy<W: Write>(w: &mut Writer<W>, tag: &str, cx: i64, cy: i64) -> Result<(), ExportError> {
    let mut el = BytesStart::new(tag);
    let cxs = cx.to_string();
    let cys = cy.to_string();
    el.push_attribute(("cx", cxs.as_str()));
    el.push_attribute(("cy", cys.as_str()));
    w.write_event(Event::Empty(el))?;
    Ok(())
}

fn render_notes_xml(text: &str, locale: &str) -> Result<Vec<u8>, ExportError> {
    let mut w = Writer::new(Cursor::new(Vec::new()));
    w.write_event(Event::Decl(BytesDecl::new(
        "1.0",
        Some("UTF-8"),
        Some("yes"),
    )))?;
    let mut root = BytesStart::new("p:notes");
    root.push_attribute(("xmlns:a", NS_A));
    root.push_attribute(("xmlns:r", NS_R));
    root.push_attribute(("xmlns:p", NS_P));
    w.write_event(Event::Start(root))?;
    w.write_event(Event::Start(BytesStart::new("p:cSld")))?;
    w.write_event(Event::Start(BytesStart::new("p:spTree")))?;
    write_grp_sp_header(&mut w)?;

    // Slide image placeholder (required by PowerPoint 16.0 alongside body placeholder).
    w.write_event(Event::Start(BytesStart::new("p:sp")))?;
    w.write_event(Event::Start(BytesStart::new("p:nvSpPr")))?;
    let mut c_img = BytesStart::new("p:cNvPr");
    c_img.push_attribute(("id", "2"));
    c_img.push_attribute(("name", "Slide Image Placeholder 1"));
    w.write_event(Event::Empty(c_img))?;
    w.write_event(Event::Start(BytesStart::new("p:cNvSpPr")))?;
    let mut img_locks = BytesStart::new("a:spLocks");
    img_locks.push_attribute(("noGrp", "1"));
    img_locks.push_attribute(("noRot", "1"));
    img_locks.push_attribute(("noChangeAspect", "1"));
    w.write_event(Event::Empty(img_locks))?;
    w.write_event(Event::End(BytesEnd::new("p:cNvSpPr")))?;
    w.write_event(Event::Start(BytesStart::new("p:nvPr")))?;
    let mut img_ph = BytesStart::new("p:ph");
    img_ph.push_attribute(("type", "sldImg"));
    w.write_event(Event::Empty(img_ph))?;
    w.write_event(Event::End(BytesEnd::new("p:nvPr")))?;
    w.write_event(Event::End(BytesEnd::new("p:nvSpPr")))?;
    w.write_event(Event::Empty(BytesStart::new("p:spPr")))?;
    w.write_event(Event::End(BytesEnd::new("p:sp")))?;

    w.write_event(Event::Start(BytesStart::new("p:sp")))?;
    w.write_event(Event::Start(BytesStart::new("p:nvSpPr")))?;
    let mut c2 = BytesStart::new("p:cNvPr");
    c2.push_attribute(("id", "3"));
    c2.push_attribute(("name", "Notes Placeholder 2"));
    w.write_event(Event::Empty(c2))?;
    w.write_event(Event::Start(BytesStart::new("p:cNvSpPr")))?;
    let mut locks = BytesStart::new("a:spLocks");
    locks.push_attribute(("noGrp", "1"));
    w.write_event(Event::Empty(locks))?;
    w.write_event(Event::End(BytesEnd::new("p:cNvSpPr")))?;
    w.write_event(Event::Start(BytesStart::new("p:nvPr")))?;
    let mut ph = BytesStart::new("p:ph");
    ph.push_attribute(("type", "body"));
    ph.push_attribute(("idx", "1"));
    w.write_event(Event::Empty(ph))?;
    w.write_event(Event::End(BytesEnd::new("p:nvPr")))?;
    w.write_event(Event::End(BytesEnd::new("p:nvSpPr")))?;
    w.write_event(Event::Empty(BytesStart::new("p:spPr")))?;
    w.write_event(Event::Start(BytesStart::new("p:txBody")))?;
    w.write_event(Event::Empty(BytesStart::new("a:bodyPr")))?;
    w.write_event(Event::Empty(BytesStart::new("a:lstStyle")))?;
    for line in text.split('\n') {
        w.write_event(Event::Start(BytesStart::new("a:p")))?;
        if !line.is_empty() {
            w.write_event(Event::Start(BytesStart::new("a:r")))?;
            let mut rpr = BytesStart::new("a:rPr");
            rpr.push_attribute(("lang", locale));
            rpr.push_attribute(("dirty", "0"));
            w.write_event(Event::Empty(rpr))?;
            write_a_t(&mut w, &sanitize_xml_text(line))?;
            w.write_event(Event::End(BytesEnd::new("a:r")))?;
        }
        let mut end_rpr = BytesStart::new("a:endParaRPr");
        end_rpr.push_attribute(("lang", locale));
        end_rpr.push_attribute(("dirty", "0"));
        w.write_event(Event::Empty(end_rpr))?;
        w.write_event(Event::End(BytesEnd::new("a:p")))?;
    }
    w.write_event(Event::End(BytesEnd::new("p:txBody")))?;
    w.write_event(Event::End(BytesEnd::new("p:sp")))?;

    w.write_event(Event::End(BytesEnd::new("p:spTree")))?;
    w.write_event(Event::End(BytesEnd::new("p:cSld")))?;
    w.write_event(Event::Start(BytesStart::new("p:clrMapOvr")))?;
    w.write_event(Event::Empty(BytesStart::new("a:masterClrMapping")))?;
    w.write_event(Event::End(BytesEnd::new("p:clrMapOvr")))?;
    w.write_event(Event::End(BytesEnd::new("p:notes")))?;
    Ok(w.into_inner().into_inner())
}

fn minimal_notes_master_xml() -> String {
    let mut levels = String::new();
    for lvl in 1..=9 {
        let mar_l = (lvl - 1) * 457_200;
        levels.push_str(&format!(
            r#"<a:lvl{lvl}pPr marL="{mar_l}" algn="l" defTabSz="914400" rtl="0" eaLnBrk="1" latinLnBrk="0" hangingPunct="1"><a:defRPr sz="1200" kern="1200"><a:solidFill><a:schemeClr val="tx1"/></a:solidFill><a:latin typeface="+mn-lt"/><a:ea typeface="+mn-ea"/><a:cs typeface="+mn-cs"/></a:defRPr></a:lvl{lvl}pPr>"#
        ));
    }
    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:notesMaster xmlns:a="{NS_A}" xmlns:r="{NS_R}" xmlns:p="{NS_P}">
  <p:cSld>
    <p:bg><p:bgRef idx="1001"><a:schemeClr val="bg1"/></p:bgRef></p:bg>
    <p:spTree>
      <p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr>
      <p:grpSpPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="0" cy="0"/><a:chOff x="0" y="0"/><a:chExt cx="0" cy="0"/></a:xfrm></p:grpSpPr>
      <p:sp>
        <p:nvSpPr><p:cNvPr id="2" name="Slide Image Placeholder 1"/><p:cNvSpPr><a:spLocks noGrp="1" noRot="1" noChangeAspect="1"/></p:cNvSpPr><p:nvPr><p:ph type="sldImg"/></p:nvPr></p:nvSpPr>
        <p:spPr><a:xfrm><a:off x="685800" y="1143000"/><a:ext cx="5486400" cy="3086100"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom><a:noFill/><a:ln w="12700"><a:solidFill><a:prstClr val="black"/></a:solidFill></a:ln></p:spPr>
        <p:txBody><a:bodyPr vert="horz" lIns="91440" tIns="45720" rIns="91440" bIns="45720" rtlCol="0" anchor="ctr"/><a:lstStyle/><a:p><a:endParaRPr lang="en-US"/></a:p></p:txBody>
      </p:sp>
      <p:sp>
        <p:nvSpPr><p:cNvPr id="3" name="Notes Placeholder 2"/><p:cNvSpPr><a:spLocks noGrp="1"/></p:cNvSpPr><p:nvPr><p:ph type="body" sz="quarter" idx="1"/></p:nvPr></p:nvSpPr>
        <p:spPr><a:xfrm><a:off x="685800" y="4400550"/><a:ext cx="5486400" cy="3600450"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom></p:spPr>
        <p:txBody><a:bodyPr vert="horz" lIns="91440" tIns="45720" rIns="91440" bIns="45720" rtlCol="0"/><a:lstStyle/><a:p><a:pPr lvl="0"/><a:endParaRPr lang="en-US"/></a:p></p:txBody>
      </p:sp>
    </p:spTree>
  </p:cSld>
  <p:clrMap bg1="lt1" tx1="dk1" bg2="lt2" tx2="dk2" accent1="accent1" accent2="accent2" accent3="accent3" accent4="accent4" accent5="accent5" accent6="accent6" hlink="hlink" folHlink="folHlink"/>
  <p:notesStyle>{levels}</p:notesStyle>
</p:notesMaster>"#
    )
}

fn build_minimal_base_pptx(resolved: &ResolvedDeck) -> Result<Vec<u8>, ExportError> {
    let mut cur = Cursor::new(Vec::new());
    let mut z = ZipWriter::new(&mut cur);
    let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    let cx = pt_to_emu(resolved.canvas.width_pt);
    let cy = pt_to_emu(resolved.canvas.height_pt);

    let content_types = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/ppt/presentation.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml"/>
  <Override PartName="/ppt/slideMasters/slideMaster1.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slideMaster+xml"/>
  <Override PartName="/ppt/slideLayouts/slideLayout1.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slideLayout+xml"/>
  <Override PartName="/ppt/theme/theme1.xml" ContentType="application/vnd.openxmlformats-officedocument.theme+xml"/>
</Types>"#;

    let root_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="ppt/presentation.xml"/>
</Relationships>"#;

    let pres = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:presentation xmlns:a="{NS_A}" xmlns:r="{NS_R}" xmlns:p="{NS_P}">
  <p:sldMasterIdLst><p:sldMasterId id="2147483648" r:id="rId1"/></p:sldMasterIdLst>
  <p:sldIdLst/>
  <p:sldSz cx="{cx}" cy="{cy}" type="screen16x9"/>
  <p:notesSz cx="6858000" cy="9144000"/>
</p:presentation>"#
    );

    let pres_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideMaster" Target="slideMasters/slideMaster1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme" Target="theme/theme1.xml"/>
</Relationships>"#;

    let master = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sldMaster xmlns:a="{NS_A}" xmlns:r="{NS_R}" xmlns:p="{NS_P}">
  <p:cSld>
    <p:bg><p:bgPr><a:solidFill><a:srgbClr val="FFFFFF"/></a:solidFill><a:effectLst/></p:bgPr></p:bg>
    <p:spTree>
      <p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr>
      <p:grpSpPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="0" cy="0"/><a:chOff x="0" y="0"/><a:chExt cx="0" cy="0"/></a:xfrm></p:grpSpPr>
    </p:spTree>
  </p:cSld>
  <p:clrMap bg1="lt1" tx1="dk1" bg2="lt2" tx2="dk2" accent1="accent1" accent2="accent2" accent3="accent3" accent4="accent4" accent5="accent5" accent6="accent6" hlink="hlink" folHlink="folHlink"/>
  <p:sldLayoutIdLst><p:sldLayoutId id="2147483649" r:id="rId1"/></p:sldLayoutIdLst>
</p:sldMaster>"#
    );

    let master_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideLayout" Target="../slideLayouts/slideLayout1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme" Target="../theme/theme1.xml"/>
</Relationships>"#;

    let layout = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sldLayout xmlns:a="{NS_A}" xmlns:r="{NS_R}" xmlns:p="{NS_P}" type="blank" preserve="1">
  <p:cSld name="Blank">
    <p:spTree>
      <p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr>
      <p:grpSpPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="0" cy="0"/><a:chOff x="0" y="0"/><a:chExt cx="0" cy="0"/></a:xfrm></p:grpSpPr>
    </p:spTree>
  </p:cSld>
  <p:clrMapOvr><a:masterClrMapping/></p:clrMapOvr>
</p:sldLayout>"#
    );

    let layout_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideMaster" Target="../slideMasters/slideMaster1.xml"/>
</Relationships>"#;

    let theme = minimal_theme_xml(resolved);

    for (name, body) in [
        ("[Content_Types].xml", content_types),
        ("_rels/.rels", root_rels),
        ("ppt/presentation.xml", pres.as_str()),
        ("ppt/_rels/presentation.xml.rels", pres_rels),
        ("ppt/slideMasters/slideMaster1.xml", master.as_str()),
        ("ppt/slideMasters/_rels/slideMaster1.xml.rels", master_rels),
        ("ppt/slideLayouts/slideLayout1.xml", layout.as_str()),
        ("ppt/slideLayouts/_rels/slideLayout1.xml.rels", layout_rels),
        ("ppt/theme/theme1.xml", theme.as_str()),
    ] {
        z.start_file(name, opts)?;
        z.write_all(body.as_bytes())?;
    }
    z.finish()?;
    Ok(cur.into_inner())
}

fn minimal_theme_xml(resolved: &ResolvedDeck) -> String {
    let esc_attr = |s: &str| -> String {
        sanitize_xml_text(s)
            .replace('&', "&amp;")
            .replace('"', "&quot;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    let theme_latin = esc_attr(&resolved.theme.latin_font);
    let theme_ea = esc_attr(&resolved.theme.ea_font);
    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<a:theme xmlns:a="{NS_A}" name="rust-pptx-minimal">
  <a:themeElements>
    <a:clrScheme name="Default">
      <a:dk1><a:srgbClr val="0F172A"/></a:dk1><a:lt1><a:srgbClr val="FFFFFF"/></a:lt1>
      <a:dk2><a:srgbClr val="334155"/></a:dk2><a:lt2><a:srgbClr val="F8FAFC"/></a:lt2>
      <a:accent1><a:srgbClr val="2563EB"/></a:accent1><a:accent2><a:srgbClr val="0EA5E9"/></a:accent2>
      <a:accent3><a:srgbClr val="10B981"/></a:accent3><a:accent4><a:srgbClr val="F59E0B"/></a:accent4>
      <a:accent5><a:srgbClr val="8B5CF6"/></a:accent5><a:accent6><a:srgbClr val="EC4899"/></a:accent6>
      <a:hlink><a:srgbClr val="2563EB"/></a:hlink><a:folHlink><a:srgbClr val="7C3AED"/></a:folHlink>
    </a:clrScheme>
    <a:fontScheme name="Default">
      <a:majorFont><a:latin typeface="{theme_latin}"/><a:ea typeface="{theme_ea}"/><a:cs typeface=""/></a:majorFont>
      <a:minorFont><a:latin typeface="{theme_latin}"/><a:ea typeface="{theme_ea}"/><a:cs typeface=""/></a:minorFont>
    </a:fontScheme>
    <a:fmtScheme name="Default">
      <a:fillStyleLst><a:solidFill><a:schemeClr val="phClr"/></a:solidFill><a:solidFill><a:schemeClr val="phClr"/></a:solidFill><a:solidFill><a:schemeClr val="phClr"/></a:solidFill></a:fillStyleLst>
      <a:lnStyleLst><a:ln w="9525"><a:solidFill><a:schemeClr val="phClr"/></a:solidFill></a:ln><a:ln w="25400"><a:solidFill><a:schemeClr val="phClr"/></a:solidFill></a:ln><a:ln w="38100"><a:solidFill><a:schemeClr val="phClr"/></a:solidFill></a:ln></a:lnStyleLst>
      <a:effectStyleLst><a:effectStyle><a:effectLst/></a:effectStyle><a:effectStyle><a:effectLst/></a:effectStyle><a:effectStyle><a:effectLst/></a:effectStyle></a:effectStyleLst>
      <a:bgFillStyleLst><a:solidFill><a:schemeClr val="phClr"/></a:solidFill><a:solidFill><a:schemeClr val="phClr"/></a:solidFill><a:solidFill><a:schemeClr val="phClr"/></a:solidFill></a:bgFillStyleLst>
    </a:fmtScheme>
  </a:themeElements>
</a:theme>"#
    )
}
