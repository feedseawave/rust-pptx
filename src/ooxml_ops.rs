use crate::assets::{optimize_raw_media_bytes, sha256_hex};
use crate::critique::{CritiqueReport, IssueDetail, SlideEdge, critique_resolved, critique_score};
use crate::export_pptx::{inspect_max_slide_id, inspect_presentation_rels, max_numbered_part};
use crate::ir::{DEFAULT_MIN_CAPTION_FONT_PT, DEFAULT_MIN_FONT_PT, DeckConstraints, pt_to_emu};
use crate::measure::TextMeasurer;
use crate::ooxml_read::{
    OLE2_MAGIC, ParsedRel, ReadPptxError, parse_doc, parse_rels, read_pptx_bytes,
};
use crate::security::{
    MAX_ZIP_ENTRY_BYTES, MAX_ZIP_TOTAL_BYTES, SecurityError, ZipBudget, owner_part_for_rels,
    read_file_bounded, read_zip_entry_bounded, read_zip_xml, reject_xml_dtd_and_check_depth,
    rels_path_for_part, resolve_opc_target, sanitize_xml_text, scan_archive_names,
    validate_zip_entry_name, write_file_atomic,
};
use quick_xml::events::{BytesEnd, BytesStart, BytesText, Event};
use quick_xml::{Reader, Writer, XmlVersion};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use thiserror::Error;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

const REL_SLIDE: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide";
const REL_LAYOUT: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideLayout";
const REL_NOTES: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/notesSlide";
const REL_CHART: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships/chart";
const REL_PACKAGE: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/package";
const CT_SLIDE: &str = "application/vnd.openxmlformats-officedocument.presentationml.slide+xml";
const CT_NOTES: &str =
    "application/vnd.openxmlformats-officedocument.presentationml.notesSlide+xml";
const CT_CHART: &str = "application/vnd.openxmlformats-officedocument.drawingml.chart+xml";

const REL_COMMENTS_LEGACY: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/comments";

fn is_diagram_or_comment_rel(rel_type: &str) -> bool {
    matches!(
        rel_type,
        "http://schemas.openxmlformats.org/officeDocument/2006/relationships/diagramData"
            | "http://schemas.openxmlformats.org/officeDocument/2006/relationships/diagramLayout"
            | "http://schemas.openxmlformats.org/officeDocument/2006/relationships/diagramQuickStyle"
            | "http://schemas.openxmlformats.org/officeDocument/2006/relationships/diagramColors"
            | "http://schemas.microsoft.com/office/2007/relationships/diagramDrawing"
            | "http://schemas.openxmlformats.org/officeDocument/2006/relationships/comments"
            | "http://schemas.microsoft.com/office/2018/10/relationships/comments"
            | "http://schemas.microsoft.com/office/2014/relationships/chartEx"
            | "http://schemas.openxmlformats.org/officeDocument/2006/relationships/oleObject"
    )
}

fn is_exclusive_chart_sub_rel(rel_type: &str) -> bool {
    matches!(
        rel_type,
        "http://schemas.microsoft.com/office/2011/relationships/chartStyle"
            | "http://schemas.microsoft.com/office/2011/relationships/chartColorStyle"
            | "http://schemas.microsoft.com/office/2014/relationships/chartEx"
    )
}

fn scan_comment_author_max_idx(
    authors_xml: Option<&str>,
    comment_xmls: &[String],
) -> HashMap<u32, u32> {
    let mut map: HashMap<u32, u32> = HashMap::new();
    if let Some(ax) = authors_xml
        && let Ok(doc) = roxmltree::Document::parse(ax)
    {
        for n in doc.descendants() {
            if n.tag_name().name() == "cmAuthor"
                && let Some(id) = n.attribute("id").and_then(|v| v.parse::<u32>().ok())
            {
                let last = n
                    .attribute("lastIdx")
                    .and_then(|v| v.parse::<u32>().ok())
                    .unwrap_or(0);
                let e = map.entry(id).or_insert(0);
                *e = (*e).max(last);
            }
        }
    }
    for cx in comment_xmls {
        if let Ok(doc) = roxmltree::Document::parse(cx) {
            for n in doc.descendants() {
                if n.tag_name().name() == "cm"
                    && let (Some(aid), Some(idx)) = (
                        n.attribute("authorId").and_then(|v| v.parse::<u32>().ok()),
                        n.attribute("idx").and_then(|v| v.parse::<u32>().ok()),
                    )
                {
                    let e = map.entry(aid).or_insert(0);
                    *e = (*e).max(idx);
                }
            }
        }
    }
    map
}

fn renumber_cloned_comments_xml(
    xml: &str,
    author_last_idx: &mut HashMap<u32, u32>,
) -> Result<(String, bool), OpsError> {
    let mut reader = Reader::from_str(xml);
    let mut writer = Writer::new(Cursor::new(Vec::new()));
    let mut remap: HashMap<(u32, u32), u32> = HashMap::new();
    let mut changed = false;
    loop {
        let ev = reader.read_event()?;
        match ev {
            Event::Eof => break,
            Event::Start(ref e) | Event::Empty(ref e) if e.name().as_ref().ends_with(":cm") => {
                let is_empty = matches!(ev, Event::Empty(_));
                let mut aid: Option<u32> = None;
                let mut old_idx: Option<u32> = None;
                let mut attrs: Vec<(String, String)> = Vec::new();
                for a in e.attributes().flatten() {
                    let k = a.key.as_ref().to_string();
                    let v = a
                        .normalized_value(XmlVersion::Implicit1_0)
                        .unwrap_or_default()
                        .into_owned();
                    if k == "authorId" {
                        aid = v.parse::<u32>().ok();
                    } else if k == "idx" {
                        old_idx = v.parse::<u32>().ok();
                    }
                    attrs.push((k, v));
                }
                if let (Some(a_id), Some(oi)) = (aid, old_idx) {
                    let entry = author_last_idx.entry(a_id).or_insert(0);
                    *entry = entry.saturating_add(1);
                    let ni = *entry;
                    remap.insert((a_id, oi), ni);
                    changed = true;
                    let mut ne = BytesStart::new(e.name().as_ref()).into_owned();
                    let ni_s = ni.to_string();
                    for (k, v) in &attrs {
                        if k == "idx" {
                            ne.push_attribute((k.as_str(), ni_s.as_str()));
                        } else {
                            ne.push_attribute((k.as_str(), v.as_str()));
                        }
                    }
                    writer.write_event(if is_empty {
                        Event::Empty(ne)
                    } else {
                        Event::Start(ne)
                    })?;
                } else {
                    writer.write_event(ev)?;
                }
            }
            Event::Start(ref e) | Event::Empty(ref e)
                if e.name().as_ref().ends_with(":threadingInfo") =>
            {
                let is_empty = matches!(ev, Event::Empty(_));
                let mut paid: Option<u32> = None;
                let mut pidx: Option<u32> = None;
                let mut attrs: Vec<(String, String)> = Vec::new();
                for a in e.attributes().flatten() {
                    let k = a.key.as_ref().to_string();
                    let v = a
                        .normalized_value(XmlVersion::Implicit1_0)
                        .unwrap_or_default()
                        .into_owned();
                    if k == "parentAuthorId" {
                        paid = v.parse::<u32>().ok();
                    } else if k == "parentIdx" {
                        pidx = v.parse::<u32>().ok();
                    }
                    attrs.push((k, v));
                }
                if let (Some(pa), Some(pi)) = (paid, pidx)
                    && let Some(&new_pi) = remap.get(&(pa, pi))
                {
                    let mut ne = BytesStart::new(e.name().as_ref()).into_owned();
                    let nps = new_pi.to_string();
                    for (k, v) in &attrs {
                        if k == "parentIdx" {
                            ne.push_attribute((k.as_str(), nps.as_str()));
                        } else {
                            ne.push_attribute((k.as_str(), v.as_str()));
                        }
                    }
                    writer.write_event(if is_empty {
                        Event::Empty(ne)
                    } else {
                        Event::Start(ne)
                    })?;
                } else {
                    writer.write_event(ev)?;
                }
            }
            other => writer.write_event(other)?,
        }
    }
    let out = String::from_utf8(writer.into_inner().into_inner())
        .map_err(|_| OpsError::Utf8("renumber_cloned_comments_xml".to_string()))?;
    Ok((out, changed))
}

fn rewrite_comment_authors_last_idx(
    xml: &str,
    author_last_idx: &HashMap<u32, u32>,
) -> Result<String, OpsError> {
    let mut reader = Reader::from_str(xml);
    let mut writer = Writer::new(Cursor::new(Vec::new()));
    loop {
        let ev = reader.read_event()?;
        match ev {
            Event::Eof => break,
            Event::Start(ref e) | Event::Empty(ref e)
                if e.name().as_ref().ends_with(":cmAuthor") =>
            {
                let is_empty = matches!(ev, Event::Empty(_));
                let mut id: Option<u32> = None;
                let mut attrs: Vec<(String, String)> = Vec::new();
                for a in e.attributes().flatten() {
                    let k = a.key.as_ref().to_string();
                    let v = a
                        .normalized_value(XmlVersion::Implicit1_0)
                        .unwrap_or_default()
                        .into_owned();
                    if k == "id" {
                        id = v.parse::<u32>().ok();
                    }
                    attrs.push((k, v));
                }
                if let Some(aid) = id
                    && let Some(&last) = author_last_idx.get(&aid)
                {
                    let mut ne = BytesStart::new(e.name().as_ref()).into_owned();
                    let ls = last.to_string();
                    let mut saw_last = false;
                    for (k, v) in &attrs {
                        if k == "lastIdx" {
                            ne.push_attribute((k.as_str(), ls.as_str()));
                            saw_last = true;
                        } else {
                            ne.push_attribute((k.as_str(), v.as_str()));
                        }
                    }
                    if !saw_last {
                        ne.push_attribute(("lastIdx", ls.as_str()));
                    }
                    writer.write_event(if is_empty {
                        Event::Empty(ne)
                    } else {
                        Event::Start(ne)
                    })?;
                } else {
                    writer.write_event(ev)?;
                }
            }
            other => writer.write_event(other)?,
        }
    }
    String::from_utf8(writer.into_inner().into_inner())
        .map_err(|_| OpsError::Utf8("rewrite_comment_authors_last_idx".to_string()))
}

fn lookup_content_type_overrides(ct_xml: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok(doc) = roxmltree::Document::parse(ct_xml) else {
        return map;
    };
    for node in doc.descendants() {
        if node.tag_name().name() == "Override"
            && let (Some(pn), Some(ct)) =
                (node.attribute("PartName"), node.attribute("ContentType"))
        {
            map.insert(pn.trim_start_matches('/').to_string(), ct.to_string());
        }
    }
    map
}

fn allocate_cloned_part_name(orig: &str, used: &mut HashSet<String>) -> String {
    let (dir, file) = match orig.rsplit_once('/') {
        Some((d, f)) => (d, f),
        None => ("", orig),
    };
    let (base, ext) = match file.rsplit_once('.') {
        Some((b, e)) => (b, format!(".{e}")),
        None => (file, String::new()),
    };
    let stem = base.trim_end_matches(|c: char| c.is_ascii_digit());
    let has_digits = stem.len() < base.len();
    let mut n = 2usize;
    loop {
        let cand_file = if has_digits {
            format!("{stem}{n}{ext}")
        } else {
            format!("{base}_{n}{ext}")
        };
        let cand = if dir.is_empty() {
            cand_file
        } else {
            format!("{dir}/{cand_file}")
        };
        if used.insert(cand.clone()) {
            return cand;
        }
        n += 1;
    }
}

#[derive(Debug, Error)]
pub enum OpsError {
    #[error(transparent)]
    Security(#[from] SecurityError),
    #[error(transparent)]
    Read(#[from] ReadPptxError),
    #[error("ZIP error: {0}")]
    Zip(#[from] zip::result::ZipError),
    #[error("XML error: {0}")]
    Xml(#[from] quick_xml::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid UTF-8 in '{0}'")]
    Utf8(String),
    #[error("slide index {index} out of bounds (deck has {count} slides)")]
    SlideIndexOutOfBounds { index: usize, count: usize },
    #[error("slide layout '{0}' not found in presentation")]
    LayoutNotFound(String),
    #[error("validation failed with {0} error(s)")]
    ValidationFailed(usize),
    #[error("input directory does not exist: {0}")]
    MissingDir(PathBuf),
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct UnpackReport {
    pub files_written: usize,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PackReport {
    pub files_packed: usize,
    pub bytes_written: u64,
    pub validated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ValidationReport {
    pub valid: bool,
    pub slide_count: usize,
    pub part_count: usize,
    pub total_uncompressed_bytes: u64,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
pub struct CleanOptions {
    /// Optional target DPI cap (e.g. `220.0`) to downsample oversized embedded images inside `ppt/media/*`.
    pub max_image_dpi: Option<f32>,
    /// JPEG quality (`1..=100`, default `85`) used when re-encoding opaque photographic images.
    pub image_quality: u8,
}

impl Default for CleanOptions {
    fn default() -> Self {
        Self {
            max_image_dpi: None,
            image_quality: 85,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CleanReport {
    pub removed_parts: Vec<String>,
    pub deduplicated_media: usize,
    #[serde(default)]
    pub images_downsampled: usize,
    pub bytes_before: u64,
    pub bytes_after: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ReplaceSpec {
    /// Global `{{key}}` -> `value` replacements across slides, tables, and speaker notes (handles split runs).
    #[serde(default)]
    pub variables: BTreeMap<String, String>,
    /// Per-slide shape replacements: `"slide-1"` (1-based) -> `"shape-name-or-id"` -> paragraphs.
    #[serde(default)]
    pub shapes: BTreeMap<String, BTreeMap<String, Vec<String>>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ReplaceReport {
    pub variable_replacements: usize,
    pub shape_replacements: usize,
    pub slides_modified: usize,
}

#[derive(Debug, Clone)]
pub enum AddSlideSource {
    Layout(String),
    Duplicate(usize),
}

#[derive(Debug, Clone)]
pub struct FixOptions {
    pub min_font_pt: f32,
    pub min_caption_font_pt: f32,
    pub gap_pt: f32,
    pub margin_pt: f32,
    pub max_iters: usize,
    /// Convert proportional `<a:spcPct>` line spacing to exact `<a:spcPts>` to prevent PowerPoint CJK bloat.
    pub normalize_line_spacing: bool,
}

impl Default for FixOptions {
    fn default() -> Self {
        Self {
            min_font_pt: DEFAULT_MIN_FONT_PT,
            min_caption_font_pt: DEFAULT_MIN_CAPTION_FONT_PT,
            gap_pt: 8.0,
            margin_pt: 12.0,
            max_iters: 6,
            normalize_line_spacing: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct FixReport {
    pub iterations: usize,
    pub shapes_modified: usize,
    pub slides_modified: usize,
    pub before: CritiqueReport,
    pub after: CritiqueReport,
}

/// Safely unpack a `.pptx`/`.potx` archive into `out_dir`, pretty-printing `.xml`/`.rels` (replaces `unpack.py`).
fn open_pptx_archive(bytes: &[u8]) -> Result<ZipArchive<Cursor<&[u8]>>, OpsError> {
    if bytes.starts_with(OLE2_MAGIC) {
        return Err(OpsError::Read(ReadPptxError::EncryptedOrLegacyBinary));
    }
    Ok(ZipArchive::new(Cursor::new(bytes))?)
}

pub fn unpack_pptx(input: &Path, out_dir: &Path) -> Result<UnpackReport, OpsError> {
    let bytes = read_file_bounded(input, MAX_ZIP_TOTAL_BYTES)?;
    let mut archive = open_pptx_archive(&bytes)?;
    let mut budget = ZipBudget::standard();
    let names = scan_archive_names(&mut archive)?;
    fs::create_dir_all(out_dir)?;

    let mut files_written = 0usize;
    let mut total_bytes = 0u64;
    for name in names {
        let data = read_zip_entry_bounded(&mut archive, &name, MAX_ZIP_ENTRY_BYTES, &mut budget)?;
        let out_bytes = if name.ends_with(".xml") || name.ends_with(".rels") {
            let xml = String::from_utf8(data).map_err(|_| OpsError::Utf8(name.clone()))?;
            reject_xml_dtd_and_check_depth(&xml, &name)?;
            pretty_print_xml(&xml).unwrap_or_else(|_| xml.into_bytes())
        } else {
            data
        };
        let dest = out_dir.join(&name);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&dest, &out_bytes)?;
        files_written += 1;
        total_bytes += out_bytes.len() as u64;
    }

    Ok(UnpackReport {
        files_written,
        total_bytes,
    })
}

/// Safely repack an unpacked PPTX directory into a valid `.pptx` atomically (replaces `pack.py`).
pub fn pack_pptx(in_dir: &Path, output: &Path, run_validate: bool) -> Result<PackReport, OpsError> {
    if !in_dir.is_dir() {
        return Err(OpsError::MissingDir(in_dir.to_path_buf()));
    }
    let mut rel_files = Vec::new();
    collect_files_no_symlinks(in_dir, in_dir, &mut rel_files)?;
    rel_files.sort();

    let mut cur = Cursor::new(Vec::new());
    let mut zw = ZipWriter::new(&mut cur);
    let deflated = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);

    for rel in &rel_files {
        validate_zip_entry_name(rel)?;
        let full = in_dir.join(rel);
        let data = read_file_bounded(&full, MAX_ZIP_ENTRY_BYTES)?;
        if rel.ends_with(".xml") || rel.ends_with(".rels") {
            let xml = String::from_utf8(data.clone()).map_err(|_| OpsError::Utf8(rel.clone()))?;
            reject_xml_dtd_and_check_depth(&xml, rel)?;
            zw.start_file(rel, deflated)?;
            zw.write_all(&data)?;
        } else if is_precompressed_media(rel) {
            zw.start_file(rel, stored)?;
            zw.write_all(&data)?;
        } else {
            zw.start_file(rel, deflated)?;
            zw.write_all(&data)?;
        }
    }
    zw.finish()?;
    let bytes = cur.into_inner();

    if run_validate {
        let rep = validate_pptx_bytes(&bytes)?;
        if !rep.valid {
            return Err(OpsError::ValidationFailed(rep.errors.len()));
        }
    }

    write_file_atomic(output, &bytes)?;
    Ok(PackReport {
        files_packed: rel_files.len(),
        bytes_written: bytes.len() as u64,
        validated: run_validate,
    })
}

fn collect_files_no_symlinks(
    root: &Path,
    dir: &Path,
    out: &mut Vec<String>,
) -> Result<(), OpsError> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let fname = entry.file_name();
        let fname_s = fname.to_string_lossy();
        if matches!(
            fname_s.as_ref(),
            ".DS_Store" | "Thumbs.db" | "desktop.ini" | ".git" | "__MACOSX"
        ) {
            continue;
        }
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            collect_files_no_symlinks(root, &path, out)?;
        } else if meta.is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(|_| SecurityError::UnsafeArchivePath(path.display().to_string()))?;
            let normalized = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            out.push(normalized);
        }
    }
    Ok(())
}

/// Strict OPC/OOXML structural validation (replaces `validate.py`).
pub fn validate_pptx(path: &Path) -> Result<ValidationReport, OpsError> {
    let bytes = read_file_bounded(path, MAX_ZIP_TOTAL_BYTES)?;
    validate_pptx_bytes(&bytes)
}

pub fn validate_pptx_bytes(bytes: &[u8]) -> Result<ValidationReport, OpsError> {
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    let mut archive = open_pptx_archive(bytes)?;
    let mut budget = ZipBudget::standard();
    let names = scan_archive_names(&mut archive)?;
    let part_set: HashSet<String> = names.iter().cloned().collect();

    for req in [
        "[Content_Types].xml",
        "_rels/.rels",
        "ppt/presentation.xml",
        "ppt/_rels/presentation.xml.rels",
    ] {
        if !part_set.contains(req) {
            errors.push(format!("missing required OPC part '{req}'"));
        }
    }

    let mut default_exts = HashSet::new();
    let mut override_parts = HashSet::new();
    if part_set.contains("[Content_Types].xml") {
        match read_zip_xml(&mut archive, "[Content_Types].xml", &mut budget) {
            Ok(ct_xml) => {
                if let Ok(doc) = parse_doc(&ct_xml, "[Content_Types].xml") {
                    for n in doc.descendants() {
                        match n.tag_name().name() {
                            "Default" => {
                                if let Some(ext) = n.attribute("Extension") {
                                    default_exts.insert(ext.to_lowercase());
                                }
                            }
                            "Override" => {
                                if let Some(pn) = n.attribute("PartName") {
                                    let trimmed = pn.trim_start_matches('/').to_string();
                                    if !override_parts.insert(trimmed.clone()) {
                                        errors.push(format!(
                                            "duplicate Content_Types Override for '/{trimmed}'"
                                        ));
                                    }
                                    if !part_set.contains(&trimmed) {
                                        warnings.push(format!(
                                            "Content_Types Override references missing part '/{trimmed}'"
                                        ));
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            Err(e) => errors.push(format!("[Content_Types].xml: {e}")),
        }
    }

    // Check every part for content type coverage, XML well-formedness, DTD absence, and rels targets.
    let mut rels_map: HashMap<String, Vec<ParsedRel>> = HashMap::new();
    for name in &names {
        if name != "[Content_Types].xml" {
            let ext = name.rsplit('.').next().unwrap_or("").to_lowercase();
            if !override_parts.contains(name) && !default_exts.contains(&ext) {
                errors.push(format!("part '{name}' has no matching Content_Types entry"));
            }
        }
        if name.ends_with(".xml") || name.ends_with(".rels") {
            let xml = match read_zip_xml(&mut archive, name, &mut budget) {
                Ok(s) => s,
                Err(e) => {
                    errors.push(format!("{name}: {e}"));
                    continue;
                }
            };
            if name.ends_with(".rels") {
                match parse_rels(&xml, name) {
                    Ok(rels) => {
                        let owner = owner_part_for_rels(name).unwrap_or_default();
                        let mut seen_ids = HashSet::new();
                        for r in &rels {
                            if !seen_ids.insert(r.id.clone()) {
                                errors
                                    .push(format!("{name}: duplicate Relationship Id '{}'", r.id));
                            }
                            if !r.external {
                                match resolve_opc_target(&owner, &r.target) {
                                    Ok(target_part) => {
                                        if !part_set.contains(&target_part) {
                                            errors.push(format!(
                                                "{name}: broken target '{}' (resolved '{target_part}')",
                                                r.target
                                            ));
                                        }
                                    }
                                    Err(e) => errors.push(format!("{name}: {e}")),
                                }
                            }
                        }
                        rels_map.insert(name.clone(), rels);
                    }
                    Err(e) => errors.push(format!("{name}: {e}")),
                }
            } else if name.starts_with("ppt/slides/slide")
                && let Ok(doc) = parse_doc(&xml, name)
            {
                let mut seen_cnv = HashSet::new();
                for n in doc.descendants().filter(|n| n.tag_name().name() == "cNvPr") {
                    if let Some(id) = n.attribute("id")
                        && !seen_cnv.insert(id.to_string())
                    {
                        errors.push(format!("{name}: duplicate cNvPr id='{id}'"));
                    }
                }
            }
        } else if let Err(e) =
            read_zip_entry_bounded(&mut archive, name, MAX_ZIP_ENTRY_BYTES, &mut budget)
        {
            errors.push(format!("{name}: {e}"));
        }
    }

    // Check presentation.xml invariants.
    let mut slide_count = 0usize;
    if part_set.contains("ppt/presentation.xml")
        && let Ok(pxml) = read_zip_xml(
            &mut archive,
            "ppt/presentation.xml",
            &mut ZipBudget::standard(),
        )
        && let Ok(pdoc) = parse_doc(&pxml, "ppt/presentation.xml")
    {
        if !pdoc.descendants().any(|n| n.tag_name().name() == "sldSz") {
            errors.push("ppt/presentation.xml: missing <p:sldSz>".to_string());
        }
        if !pdoc
            .descendants()
            .any(|n| n.tag_name().name() == "sldMasterIdLst")
        {
            errors.push("ppt/presentation.xml: missing <p:sldMasterIdLst>".to_string());
        }
        let pres_rel_ids: HashSet<&str> = rels_map
            .get("ppt/_rels/presentation.xml.rels")
            .map(|v| v.iter().map(|r| r.id.as_str()).collect())
            .unwrap_or_default();
        let mut seen_sld_ids = HashSet::new();
        for n in pdoc
            .descendants()
            .filter(|n| n.tag_name().name() == "sldId")
        {
            slide_count += 1;
            if let Some(id) = n.attribute("id")
                && !seen_sld_ids.insert(id.to_string())
            {
                errors.push(format!("ppt/presentation.xml: duplicate sldId id='{id}'"));
            }
            if let Some(rid) = n
                .attributes()
                .find(|a| a.name() == "id" && a.namespace().is_some())
                .map(|a| a.value())
                && !pres_rel_ids.contains(rid)
            {
                errors.push(format!(
                    "ppt/presentation.xml: sldId references unknown r:id='{rid}'"
                ));
            }
        }
    }

    // PowerPoint rejects a notesMaster sharing the exact same theme part as a slideMaster (0x80070570).
    let mut slide_master_themes: HashSet<String> = HashSet::new();
    for (rels_name, rels) in &rels_map {
        let Some(owner) = owner_part_for_rels(rels_name) else {
            continue;
        };
        if owner.starts_with("ppt/slideMasters/") {
            for r in rels {
                if !r.external
                    && r.rel_type.ends_with("/theme")
                    && let Ok(t) = resolve_opc_target(&owner, &r.target)
                {
                    slide_master_themes.insert(t);
                }
            }
        }
    }
    for (rels_name, rels) in &rels_map {
        let Some(owner) = owner_part_for_rels(rels_name) else {
            continue;
        };
        if owner.starts_with("ppt/notesMasters/") {
            for r in rels {
                if !r.external
                    && r.rel_type.ends_with("/theme")
                    && let Ok(t) = resolve_opc_target(&owner, &r.target)
                    && slide_master_themes.contains(&t)
                {
                    errors.push(format!(
                        "{owner}: shares theme part '{t}' with a slideMaster (PowerPoint rejects shared master themes with 0x80070570)"
                    ));
                }
            }
        }
    }

    // PowerPoint requires each chart, notesSlide, SmartArt diagram, and comments part to belong to a single slide.
    let mut exclusive_owners: HashMap<String, String> = HashMap::new();
    for (rels_name, rels) in &rels_map {
        let Some(owner) = owner_part_for_rels(rels_name) else {
            continue;
        };
        if owner.starts_with("ppt/slides/") {
            for r in rels {
                if !r.external
                    && (r.rel_type == REL_CHART
                        || r.rel_type == REL_NOTES
                        || is_diagram_or_comment_rel(&r.rel_type))
                    && let Ok(t) = resolve_opc_target(&owner, &r.target)
                    && let Some(prev) = exclusive_owners.insert(t.clone(), owner.clone())
                    && prev != owner
                {
                    errors.push(format!(
                        "{owner}: shares exclusive part '{t}' with '{prev}' (PowerPoint requires per-slide chart/notesSlide/diagram/comments parts)"
                    ));
                }
            }
        } else if owner.starts_with("ppt/charts/") {
            for r in rels {
                if !r.external
                    && let Ok(t) = resolve_opc_target(&owner, &r.target)
                    && ((r.rel_type == REL_PACKAGE && t.starts_with("ppt/embeddings/"))
                        || is_exclusive_chart_sub_rel(&r.rel_type))
                    && let Some(prev) = exclusive_owners.insert(t.clone(), owner.clone())
                    && prev != owner
                {
                    errors.push(format!(
                        "{owner}: shares exclusive chart sub-part '{t}' with '{prev}' (each chart must own its own embedded workbook/package, style, and colors)"
                    ));
                }
            }
        }
    }

    // Reachability check for orphan warnings.
    let reachable = compute_reachable_parts(&rels_map, &part_set);
    for name in &names {
        if !reachable.contains(name) {
            warnings.push(format!("orphaned/unreferenced part '{name}'"));
        }
    }

    Ok(ValidationReport {
        valid: errors.is_empty(),
        slide_count,
        part_count: names.len(),
        total_uncompressed_bytes: budget.bytes_read,
        errors,
        warnings,
    })
}

fn compute_reachable_parts(
    rels_map: &HashMap<String, Vec<ParsedRel>>,
    part_set: &HashSet<String>,
) -> HashSet<String> {
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    visited.insert("[Content_Types].xml".to_string());
    if part_set.contains("_rels/.rels") {
        visited.insert("_rels/.rels".to_string());
    }
    queue.push_back(String::new()); // package root owns _rels/.rels

    while let Some(part) = queue.pop_front() {
        let rpath = rels_path_for_part(&part);
        if let Some(rels) = rels_map.get(&rpath) {
            if part_set.contains(&rpath) {
                visited.insert(rpath);
            }
            for r in rels {
                if !r.external
                    && let Ok(target) = resolve_opc_target(&part, &r.target)
                    && part_set.contains(&target)
                    && visited.insert(target.clone())
                {
                    queue.push_back(target);
                }
            }
        }
    }
    visited
}

/// Remove unreferenced/orphaned parts and SHA-256 deduplicate `ppt/media/*` (replaces `clean.py`).
pub fn clean_pptx(input: &Path, output: &Path) -> Result<CleanReport, OpsError> {
    clean_pptx_with_options(input, output, &CleanOptions::default())
}

/// Clean an existing `.pptx`, optionally downsampling oversized `ppt/media/*` images to `max_image_dpi`.
pub fn clean_pptx_with_options(
    input: &Path,
    output: &Path,
    opts: &CleanOptions,
) -> Result<CleanReport, OpsError> {
    let bytes = read_file_bounded(input, MAX_ZIP_TOTAL_BYTES)?;
    let (out, rep) = clean_pptx_bytes_with_options(&bytes, opts)?;
    write_file_atomic(output, &out)?;
    Ok(rep)
}

pub fn clean_pptx_bytes(bytes: &[u8]) -> Result<(Vec<u8>, CleanReport), OpsError> {
    clean_pptx_bytes_with_options(bytes, &CleanOptions::default())
}

pub fn clean_pptx_bytes_with_options(
    bytes: &[u8],
    opts: &CleanOptions,
) -> Result<(Vec<u8>, CleanReport), OpsError> {
    let bytes_before = bytes.len() as u64;
    let mut archive = open_pptx_archive(bytes)?;
    let mut budget = ZipBudget::standard();
    let names = scan_archive_names(&mut archive)?;
    let part_set: HashSet<String> = names.iter().cloned().collect();

    let mut rels_map: HashMap<String, Vec<ParsedRel>> = HashMap::new();
    for name in &names {
        if name.ends_with(".rels")
            && let Ok(xml) = read_zip_xml(&mut archive, name, &mut budget)
            && let Ok(rels) = parse_rels(&xml, name)
        {
            rels_map.insert(name.clone(), rels);
        }
    }

    let reachable = compute_reachable_parts(&rels_map, &part_set);

    // SHA-256 deduplicate reachable `ppt/media/*`.
    let mut canonical_by_hash: HashMap<String, String> = HashMap::new();
    let mut media_remap: HashMap<String, String> = HashMap::new();
    let mut sorted_media: Vec<&String> = names
        .iter()
        .filter(|n| n.starts_with("ppt/media/") && reachable.contains(*n))
        .collect();
    sorted_media.sort();
    for m in &sorted_media {
        if let Ok(data) = read_zip_entry_bounded(&mut archive, m, MAX_ZIP_ENTRY_BYTES, &mut budget)
        {
            let hash = sha256_hex(&data);
            if let Some(canon) = canonical_by_hash.get(&hash) {
                media_remap.insert((*m).clone(), canon.clone());
            } else {
                canonical_by_hash.insert(hash, (*m).clone());
            }
        }
    }
    let deduplicated_media = media_remap.len();

    // Optional on-demand image downsampling for surviving canonical `ppt/media/*`.
    let mut rewritten_media: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut new_media_parts: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut add_defaults: BTreeMap<String, String> = BTreeMap::new();
    let mut images_downsampled = 0usize;
    let mut extra_dropped: BTreeSet<String> = BTreeSet::new();

    if let Some(max_dpi) = opts.max_image_dpi.filter(|d| d.is_finite() && *d >= 36.0) {
        let (canvas_w, canvas_h) = read_presentation_canvas_pt(&mut archive);
        let max_display =
            collect_media_max_display_pt(&mut archive, &rels_map, &media_remap, canvas_w, canvas_h);
        let mut used_names: HashSet<String> = names.iter().cloned().collect();

        for m in &sorted_media {
            if media_remap.contains_key(*m) {
                continue;
            }
            let Ok(data) = read_zip_entry_bounded(
                &mut archive,
                m,
                MAX_ZIP_ENTRY_BYTES,
                &mut ZipBudget::standard(),
            ) else {
                continue;
            };
            let (mw, mh) = max_display.get(*m).copied().unwrap_or((canvas_w, canvas_h));
            if let Ok(Some(prep)) =
                optimize_raw_media_bytes(&data, mw, mh, max_dpi, opts.image_quality)
            {
                images_downsampled += 1;
                let cur_ext = Path::new(m.as_str())
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.to_ascii_lowercase())
                    .unwrap_or_default();
                let same_ext = cur_ext == prep.ext || (cur_ext == "jpeg" && prep.ext == "jpg");
                if same_ext {
                    rewritten_media.insert((*m).clone(), prep.bytes);
                } else {
                    let stem = match m.rsplit_once('.') {
                        Some((s, _)) => s,
                        None => m.as_str(),
                    };
                    let mut cand = format!("{stem}.{}", prep.ext);
                    if !used_names.insert(cand.clone()) {
                        cand = allocate_cloned_part_name(&cand, &mut used_names);
                    }
                    for target in media_remap.values_mut() {
                        if target == *m {
                            *target = cand.clone();
                        }
                    }
                    media_remap.insert((*m).clone(), cand.clone());
                    extra_dropped.insert((*m).clone());
                    new_media_parts.insert(cand, prep.bytes);
                    add_defaults.insert(prep.ext.to_string(), prep.content_type.to_string());
                }
            }
        }
    }

    let mut dropped = BTreeSet::new();
    for name in &names {
        if !reachable.contains(name)
            || media_remap.contains_key(name)
            || extra_dropped.contains(name)
        {
            dropped.insert(name.clone());
        }
    }

    let mut cur = Cursor::new(Vec::new());
    let mut zw = ZipWriter::new(&mut cur);
    let deflated = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);

    for i in 0..archive.len() {
        let entry = archive.by_index_raw(i)?;
        let name = entry.name()?.into_owned();
        drop(entry);
        if name.ends_with('/') || dropped.contains(&name) {
            continue;
        }
        if name == "[Content_Types].xml" {
            let xml = read_zip_xml(&mut archive, &name, &mut ZipBudget::standard())?;
            let drop_prefixed: HashSet<String> = dropped.iter().map(|d| format!("/{d}")).collect();
            let mut patched = strip_content_type_overrides(&xml, &drop_prefixed)?;
            if !add_defaults.is_empty() {
                patched = add_content_type_defaults(&patched, &add_defaults)?;
            }
            zw.start_file(&name, deflated)?;
            zw.write_all(patched.as_bytes())?;
        } else if name.ends_with(".rels") && !media_remap.is_empty() {
            let xml = read_zip_xml(&mut archive, &name, &mut ZipBudget::standard())?;
            let owner = owner_part_for_rels(&name).unwrap_or_default();
            let patched = rewrite_rels_targets(&xml, &owner, &media_remap)?;
            zw.start_file(&name, deflated)?;
            zw.write_all(patched.as_bytes())?;
        } else if let Some(new_bytes) = rewritten_media.get(&name) {
            zw.start_file(&name, stored)?;
            zw.write_all(new_bytes)?;
        } else {
            let file = archive.by_index(i)?;
            zw.raw_copy_file(file)?;
        }
    }

    for (part, data) in new_media_parts {
        zw.start_file(&part, stored)?;
        zw.write_all(&data)?;
    }

    zw.finish()?;
    let out = cur.into_inner();
    let report = CleanReport {
        removed_parts: dropped.into_iter().collect(),
        deduplicated_media,
        images_downsampled,
        bytes_before,
        bytes_after: out.len() as u64,
    };
    Ok((out, report))
}

fn read_presentation_canvas_pt(archive: &mut ZipArchive<Cursor<&[u8]>>) -> (f32, f32) {
    let Ok(xml) = read_zip_xml(archive, "ppt/presentation.xml", &mut ZipBudget::standard()) else {
        return (960.0, 540.0);
    };
    let Ok(doc) = parse_doc(&xml, "ppt/presentation.xml") else {
        return (960.0, 540.0);
    };
    for node in doc.descendants() {
        if node.tag_name().name() == "sldSz" {
            let w = node
                .attribute("cx")
                .and_then(|v| v.parse::<f64>().ok())
                .map(|emu| (emu / 12_700.0) as f32)
                .unwrap_or(960.0);
            let h = node
                .attribute("cy")
                .and_then(|v| v.parse::<f64>().ok())
                .map(|emu| (emu / 12_700.0) as f32)
                .unwrap_or(540.0);
            return (w.max(64.0), h.max(64.0));
        }
    }
    (960.0, 540.0)
}

fn collect_media_max_display_pt(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    rels_map: &HashMap<String, Vec<ParsedRel>>,
    media_remap: &HashMap<String, String>,
    canvas_w: f32,
    canvas_h: f32,
) -> HashMap<String, (f32, f32)> {
    let mut max_dims: HashMap<String, (f32, f32)> = HashMap::new();
    let record = |map: &mut HashMap<String, (f32, f32)>, part: &str, w: f32, h: f32| {
        let canon = media_remap.get(part).map(String::as_str).unwrap_or(part);
        let entry = map.entry(canon.to_string()).or_insert((0.0, 0.0));
        entry.0 = entry.0.max(w);
        entry.1 = entry.1.max(h);
    };

    for (rels_part, rels) in rels_map {
        let Some(owner) = owner_part_for_rels(rels_part) else {
            continue;
        };
        let is_slide = owner.starts_with("ppt/slides/slide") && owner.ends_with(".xml");
        if !is_slide {
            for r in rels {
                if !r.external
                    && let Ok(target) = resolve_opc_target(&owner, &r.target)
                    && target.starts_with("ppt/media/")
                {
                    record(&mut max_dims, &target, canvas_w, canvas_h);
                }
            }
            continue;
        }
        let Ok(xml) = read_zip_xml(archive, &owner, &mut ZipBudget::standard()) else {
            continue;
        };
        let Ok(doc) = parse_doc(&xml, &owner) else {
            continue;
        };
        let rid_to_media: HashMap<&str, String> = rels
            .iter()
            .filter(|r| !r.external)
            .filter_map(|r| {
                let t = resolve_opc_target(&owner, &r.target).ok()?;
                t.starts_with("ppt/media/").then_some((r.id.as_str(), t))
            })
            .collect();
        let mut seen_rids: HashSet<&str> = HashSet::new();
        for node in doc.descendants() {
            if node.tag_name().name() != "pic" {
                continue;
            }
            let rid = node
                .descendants()
                .find(|d| d.tag_name().name() == "blip")
                .and_then(|b| {
                    b.attributes()
                        .find(|a| a.name() == "embed" || a.name() == "r:embed")
                        .map(|a| a.value())
                });
            let Some(rid) = rid else { continue };
            let Some(media_part) = rid_to_media.get(rid) else {
                continue;
            };
            seen_rids.insert(rid);
            let ext = node.descendants().find(|d| d.tag_name().name() == "ext");
            let mut w_pt = ext
                .and_then(|e| e.attribute("cx"))
                .and_then(|v| v.parse::<f64>().ok())
                .map(|emu| (emu / 12_700.0) as f32)
                .unwrap_or(canvas_w);
            let mut h_pt = ext
                .and_then(|e| e.attribute("cy"))
                .and_then(|v| v.parse::<f64>().ok())
                .map(|emu| (emu / 12_700.0) as f32)
                .unwrap_or(canvas_h);
            if let Some(sr) = node
                .descendants()
                .find(|d| d.tag_name().name() == "srcRect")
            {
                let pct = |attr: &str| -> f32 {
                    sr.attribute(attr)
                        .and_then(|v| v.parse::<f32>().ok())
                        .map(|n| n / 100_000.0)
                        .unwrap_or(0.0)
                };
                let vis_w = (1.0 - pct("l") - pct("r")).clamp(0.05, 1.0);
                let vis_h = (1.0 - pct("t") - pct("b")).clamp(0.05, 1.0);
                w_pt /= vis_w;
                h_pt /= vis_h;
            }
            record(&mut max_dims, media_part, w_pt, h_pt);
        }
        for (rid, media_part) in rid_to_media {
            if !seen_rids.contains(rid) {
                record(&mut max_dims, &media_part, canvas_w, canvas_h);
            }
        }
    }
    max_dims
}

/// Reorder, duplicate, or omit slides by index sequence (e.g. `0,2,2,1`, replaces `rearrange.py`).
pub fn rearrange_pptx(
    input: &Path,
    output: &Path,
    indices: &[usize],
    one_based: bool,
) -> Result<CleanReport, OpsError> {
    let bytes = read_file_bounded(input, MAX_ZIP_TOTAL_BYTES)?;
    let (out, rep) = rearrange_pptx_bytes(&bytes, indices, one_based)?;
    write_file_atomic(output, &out)?;
    Ok(rep)
}

pub fn rearrange_pptx_bytes(
    bytes: &[u8],
    indices: &[usize],
    one_based: bool,
) -> Result<(Vec<u8>, CleanReport), OpsError> {
    let mut archive = open_pptx_archive(bytes)?;
    let mut budget = ZipBudget::standard();
    let names = scan_archive_names(&mut archive)?;
    let part_set: HashSet<String> = names.iter().cloned().collect();

    let pres_xml = read_zip_xml(&mut archive, "ppt/presentation.xml", &mut budget)?;
    let pres_rels_xml = read_zip_xml(&mut archive, "ppt/_rels/presentation.xml.rels", &mut budget)?;
    let ct_xml = read_zip_xml(&mut archive, "[Content_Types].xml", &mut budget)?;
    let pres_doc = parse_doc(&pres_xml, "ppt/presentation.xml")?;
    let pres_rels = parse_rels(&pres_rels_xml, "ppt/_rels/presentation.xml.rels")?;
    let rel_map: HashMap<String, ParsedRel> =
        pres_rels.into_iter().map(|r| (r.id.clone(), r)).collect();

    // Existing slides in display order: (sld_id, rId, part_name).
    let mut current_slides: Vec<(u32, String, String)> = Vec::new();
    for n in pres_doc
        .descendants()
        .filter(|n| n.tag_name().name() == "sldId")
    {
        let sid = n
            .attribute("id")
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(256);
        if let Some(rid) = n
            .attributes()
            .find(|a| a.name() == "id" && a.namespace().is_some())
            .map(|a| a.value())
            && let Some(rel) = rel_map.get(rid)
            && !rel.external
            && let Ok(part) = resolve_opc_target("ppt/presentation.xml", &rel.target)
        {
            current_slides.push((sid, rid.to_string(), part));
        }
    }

    let (max_rid, _) = inspect_presentation_rels(&pres_rels_xml)?;
    let mut next_rid = max_rid + 1;
    let mut next_sld_id = inspect_max_slide_id(&pres_xml)?.max(255) + 1;
    let mut next_slide_num = max_numbered_part(&names, "ppt/slides/slide", ".xml") + 1;
    let mut next_notes_num = max_numbered_part(&names, "ppt/notesSlides/notesSlide", ".xml") + 1;
    let mut next_chart_num = max_numbered_part(&names, "ppt/charts/chart", ".xml") + 1;
    let mut next_embed_num =
        max_numbered_part(&names, "ppt/embeddings/Microsoft_Excel_Worksheet", ".xlsx") + 1;

    let mut allocated_parts: HashSet<String> = part_set.clone();
    let ct_overrides = lookup_content_type_overrides(&ct_xml);
    let authors_xml = if part_set.contains("ppt/commentAuthors.xml") {
        Some(read_zip_xml(
            &mut archive,
            "ppt/commentAuthors.xml",
            &mut budget,
        )?)
    } else {
        None
    };
    let mut existing_comment_xmls = Vec::new();
    for p in &names {
        if p.starts_with("ppt/comments/")
            && p.ends_with(".xml")
            && !p.contains("/_rels/")
            && let Ok(cx) = read_zip_xml(&mut archive, p, &mut budget)
        {
            existing_comment_xmls.push(cx);
        }
    }
    let mut author_last_idx =
        scan_comment_author_max_idx(authors_xml.as_deref(), &existing_comment_xmls);
    let mut authors_dirty = false;

    let mut used_orig: HashSet<usize> = HashSet::new();
    let mut final_order: Vec<(u32, String)> = Vec::with_capacity(indices.len());
    let mut kept_slide_rids: HashSet<String> = HashSet::new();
    let mut new_parts: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut add_pres_rels: Vec<(String, String, String)> = Vec::new();
    let mut add_overrides: Vec<(String, String)> = Vec::new();

    for &raw_idx in indices {
        let idx = if one_based {
            if raw_idx == 0 {
                return Err(OpsError::SlideIndexOutOfBounds {
                    index: 0,
                    count: current_slides.len(),
                });
            }
            raw_idx - 1
        } else {
            raw_idx
        };
        let Some((orig_sid, orig_rid, orig_part)) = current_slides.get(idx).cloned() else {
            return Err(OpsError::SlideIndexOutOfBounds {
                index: raw_idx,
                count: current_slides.len(),
            });
        };

        if used_orig.insert(idx) {
            kept_slide_rids.insert(orig_rid.clone());
            final_order.push((orig_sid, orig_rid));
        } else {
            // Duplicate: clone slide XML, its .rels, and any linked notesSlide + .rels.
            let new_num = next_slide_num;
            next_slide_num += 1;
            let new_file = format!("slide{new_num}.xml");
            let new_part = format!("ppt/slides/{new_file}");
            let new_rels_part = format!("ppt/slides/_rels/{new_file}.rels");
            let new_rid = format!("rId{next_rid}");
            next_rid += 1;
            let new_sid = next_sld_id;
            next_sld_id += 1;

            let orig_bytes =
                read_zip_entry_bounded(&mut archive, &orig_part, MAX_ZIP_ENTRY_BYTES, &mut budget)?;
            new_parts.insert(new_part.clone(), orig_bytes);

            let orig_rels_part = rels_path_for_part(&orig_part);
            if part_set.contains(&orig_rels_part) {
                let rxml = read_zip_xml(&mut archive, &orig_rels_part, &mut budget)?;
                let mut rels_remap: HashMap<String, String> = HashMap::new();
                if let Ok(parsed) = parse_rels(&rxml, &orig_rels_part) {
                    for r in parsed {
                        if !r.external
                            && r.rel_type == REL_NOTES
                            && let Ok(np) = resolve_opc_target(&orig_part, &r.target)
                            && part_set.contains(&np)
                        {
                            let nn = next_notes_num;
                            next_notes_num += 1;
                            let new_np = format!("ppt/notesSlides/notesSlide{nn}.xml");
                            let nbytes = read_zip_entry_bounded(
                                &mut archive,
                                &np,
                                MAX_ZIP_ENTRY_BYTES,
                                &mut budget,
                            )?;
                            new_parts.insert(new_np.clone(), nbytes);
                            let nrels_p = rels_path_for_part(&np);
                            if part_set.contains(&nrels_p) {
                                let nrxml = read_zip_xml(&mut archive, &nrels_p, &mut budget)?;
                                let mut back_remap = HashMap::new();
                                back_remap.insert(orig_part.clone(), new_part.clone());
                                let patched_nr = rewrite_rels_targets(&nrxml, &np, &back_remap)?;
                                new_parts
                                    .insert(rels_path_for_part(&new_np), patched_nr.into_bytes());
                            }
                            add_overrides.push((format!("/{new_np}"), CT_NOTES.to_string()));
                            rels_remap.insert(np, new_np);
                        } else if !r.external
                            && r.rel_type == REL_CHART
                            && let Ok(cp) = resolve_opc_target(&orig_part, &r.target)
                            && part_set.contains(&cp)
                        {
                            // PowerPoint forbids two slides referencing the same chartN.xml part.
                            let cn = next_chart_num;
                            next_chart_num += 1;
                            let new_cp = format!("ppt/charts/chart{cn}.xml");
                            let cbytes = read_zip_entry_bounded(
                                &mut archive,
                                &cp,
                                MAX_ZIP_ENTRY_BYTES,
                                &mut budget,
                            )?;
                            new_parts.insert(new_cp.clone(), cbytes);
                            let crels_p = rels_path_for_part(&cp);
                            if part_set.contains(&crels_p) {
                                let crxml = read_zip_xml(&mut archive, &crels_p, &mut budget)?;
                                let mut crels_remap: HashMap<String, String> = HashMap::new();
                                if let Ok(cparsed) = parse_rels(&crxml, &crels_p) {
                                    for cr in cparsed {
                                        if !cr.external
                                            && cr.rel_type == REL_PACKAGE
                                            && let Ok(ep) = resolve_opc_target(&cp, &cr.target)
                                            && ep.starts_with("ppt/embeddings/")
                                            && part_set.contains(&ep)
                                        {
                                            let en = next_embed_num;
                                            next_embed_num += 1;
                                            let ext = ep.rsplit('.').next().unwrap_or("xlsx");
                                            let new_ep = format!(
                                                "ppt/embeddings/Microsoft_Excel_Worksheet{en}.{ext}"
                                            );
                                            let ebytes = read_zip_entry_bounded(
                                                &mut archive,
                                                &ep,
                                                MAX_ZIP_ENTRY_BYTES,
                                                &mut budget,
                                            )?;
                                            new_parts.insert(new_ep.clone(), ebytes);
                                            crels_remap.insert(ep, new_ep);
                                        } else if !cr.external
                                            && is_exclusive_chart_sub_rel(&cr.rel_type)
                                            && let Ok(sp) = resolve_opc_target(&cp, &cr.target)
                                            && part_set.contains(&sp)
                                        {
                                            let new_sp = allocate_cloned_part_name(
                                                &sp,
                                                &mut allocated_parts,
                                            );
                                            let sbytes = read_zip_entry_bounded(
                                                &mut archive,
                                                &sp,
                                                MAX_ZIP_ENTRY_BYTES,
                                                &mut budget,
                                            )?;
                                            new_parts.insert(new_sp.clone(), sbytes);
                                            if let Some(ct) = ct_overrides.get(&sp) {
                                                add_overrides
                                                    .push((format!("/{new_sp}"), ct.clone()));
                                            }
                                            crels_remap.insert(sp, new_sp);
                                        }
                                    }
                                }
                                let patched_cr = rewrite_rels_targets(&crxml, &cp, &crels_remap)?;
                                new_parts
                                    .insert(rels_path_for_part(&new_cp), patched_cr.into_bytes());
                            }
                            add_overrides.push((format!("/{new_cp}"), CT_CHART.to_string()));
                            rels_remap.insert(cp, new_cp);
                        } else if !r.external
                            && is_diagram_or_comment_rel(&r.rel_type)
                            && let Ok(dp) = resolve_opc_target(&orig_part, &r.target)
                            && part_set.contains(&dp)
                        {
                            // PowerPoint forbids two slides sharing the same SmartArt diagram or comments part.
                            let new_dp = allocate_cloned_part_name(&dp, &mut allocated_parts);
                            let mut dbytes = read_zip_entry_bounded(
                                &mut archive,
                                &dp,
                                MAX_ZIP_ENTRY_BYTES,
                                &mut budget,
                            )?;
                            if r.rel_type == REL_COMMENTS_LEGACY
                                && let Ok(cxml) = std::str::from_utf8(&dbytes)
                                && let Ok((renum, did)) =
                                    renumber_cloned_comments_xml(cxml, &mut author_last_idx)
                                && did
                            {
                                dbytes = renum.into_bytes();
                                authors_dirty = true;
                            }
                            new_parts.insert(new_dp.clone(), dbytes);
                            let drels_p = rels_path_for_part(&dp);
                            if part_set.contains(&drels_p) {
                                let drbytes = read_zip_entry_bounded(
                                    &mut archive,
                                    &drels_p,
                                    MAX_ZIP_ENTRY_BYTES,
                                    &mut budget,
                                )?;
                                new_parts.insert(rels_path_for_part(&new_dp), drbytes);
                            }
                            if let Some(ct) = ct_overrides.get(&dp) {
                                add_overrides.push((format!("/{new_dp}"), ct.clone()));
                            }
                            rels_remap.insert(dp, new_dp);
                        }
                    }
                }
                let cloned_rxml = rewrite_rels_targets(&rxml, &orig_part, &rels_remap)?;
                new_parts.insert(new_rels_part, cloned_rxml.into_bytes());
            }

            add_pres_rels.push((
                new_rid.clone(),
                REL_SLIDE.to_string(),
                format!("slides/{new_file}"),
            ));
            add_overrides.push((format!("/{new_part}"), CT_SLIDE.to_string()));
            kept_slide_rids.insert(new_rid.clone());
            final_order.push((new_sid, new_rid));
        }
    }

    let dropped_rids: HashSet<String> = current_slides
        .iter()
        .map(|(_, rid, _)| rid.clone())
        .filter(|rid| !kept_slide_rids.contains(rid))
        .collect();

    let patched_pres = rewrite_presentation_slide_list(&pres_xml, &final_order)?;
    let patched_rels = rewrite_pres_rels(&pres_rels_xml, &dropped_rids, &add_pres_rels)?;
    let patched_ct = add_content_type_overrides(&ct_xml, &add_overrides)?;

    let mut cur = Cursor::new(Vec::new());
    let mut zw = ZipWriter::new(&mut cur);
    let deflated = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    for i in 0..archive.len() {
        let entry = archive.by_index_raw(i)?;
        let name = entry.name()?.into_owned();
        drop(entry);
        if matches!(
            name.as_str(),
            "[Content_Types].xml" | "ppt/presentation.xml" | "ppt/_rels/presentation.xml.rels"
        ) || (authors_dirty && name == "ppt/commentAuthors.xml")
            || name.ends_with('/')
        {
            continue;
        }
        let file = archive.by_index(i)?;
        zw.raw_copy_file(file)?;
    }
    zw.start_file("[Content_Types].xml", deflated)?;
    zw.write_all(patched_ct.as_bytes())?;
    zw.start_file("ppt/presentation.xml", deflated)?;
    zw.write_all(patched_pres.as_bytes())?;
    zw.start_file("ppt/_rels/presentation.xml.rels", deflated)?;
    zw.write_all(patched_rels.as_bytes())?;
    if authors_dirty && let Some(ax) = authors_xml.as_deref() {
        let patched_authors = rewrite_comment_authors_last_idx(ax, &author_last_idx)?;
        zw.start_file("ppt/commentAuthors.xml", deflated)?;
        zw.write_all(patched_authors.as_bytes())?;
    }
    let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    for (p, data) in new_parts {
        let opts = if p.ends_with(".xlsx")
            || p.ends_with(".png")
            || p.ends_with(".jpg")
            || p.ends_with(".jpeg")
        {
            stored
        } else {
            deflated
        };
        zw.start_file(p, opts)?;
        zw.write_all(&data)?;
    }
    zw.finish()?;

    clean_pptx_bytes(&cur.into_inner())
}

/// Add a slide from a template `slideLayout` (by name, 0-based index, or part path) or duplicate an existing slide (replaces `add_slide.py`).
pub fn add_slide_pptx(
    input: &Path,
    output: &Path,
    source: AddSlideSource,
    insert_at: Option<usize>,
) -> Result<(), OpsError> {
    let bytes = read_file_bounded(input, MAX_ZIP_TOTAL_BYTES)?;
    match source {
        AddSlideSource::Duplicate(idx) => {
            let loaded = read_pptx_bytes(&bytes, None)?;
            let count = loaded.inventory.slide_count;
            if idx >= count {
                return Err(OpsError::SlideIndexOutOfBounds { index: idx, count });
            }
            let mut seq: Vec<usize> = (0..count).collect();
            let pos = insert_at.unwrap_or(count).min(count);
            seq.insert(pos, idx);
            let (out, _) = rearrange_pptx_bytes(&bytes, &seq, false)?;
            write_file_atomic(output, &out)?;
            Ok(())
        }
        AddSlideSource::Layout(selector) => {
            let mut archive = open_pptx_archive(&bytes)?;
            let mut budget = ZipBudget::standard();
            let names = scan_archive_names(&mut archive)?;
            let mut layouts: Vec<(String, String)> = Vec::new();
            for n in &names {
                if n.starts_with("ppt/slideLayouts/slideLayout")
                    && n.ends_with(".xml")
                    && let Ok(xml) = read_zip_xml(&mut archive, n, &mut budget)
                    && let Ok(doc) = parse_doc(&xml, n)
                {
                    let lname = doc
                        .descendants()
                        .find(|e| e.tag_name().name() == "cSld")
                        .and_then(|e| e.attribute("name"))
                        .unwrap_or("")
                        .to_string();
                    layouts.push((n.clone(), lname));
                }
            }
            layouts.sort_by(|a, b| a.0.cmp(&b.0));

            let chosen = if let Ok(li) = selector.parse::<usize>() {
                layouts.get(li).map(|(p, _)| p.clone())
            } else {
                let lc = selector.to_lowercase();
                layouts
                    .iter()
                    .find(|(p, n)| p.to_lowercase() == lc || n.to_lowercase() == lc)
                    .map(|(p, _)| p.clone())
            }
            .ok_or(OpsError::LayoutNotFound(selector))?;

            let pres_xml = read_zip_xml(&mut archive, "ppt/presentation.xml", &mut budget)?;
            let pres_rels_xml =
                read_zip_xml(&mut archive, "ppt/_rels/presentation.xml.rels", &mut budget)?;
            let ct_xml = read_zip_xml(&mut archive, "[Content_Types].xml", &mut budget)?;
            let pdoc = parse_doc(&pres_xml, "ppt/presentation.xml")?;

            let mut order: Vec<(u32, String)> = pdoc
                .descendants()
                .filter(|n| n.tag_name().name() == "sldId")
                .filter_map(|n| {
                    let id = n.attribute("id")?.parse::<u32>().ok()?;
                    let rid = n
                        .attributes()
                        .find(|a| a.name() == "id" && a.namespace().is_some())?
                        .value()
                        .to_string();
                    Some((id, rid))
                })
                .collect();

            let (max_rid, _) = inspect_presentation_rels(&pres_rels_xml)?;
            let new_rid = format!("rId{}", max_rid + 1);
            let new_sid = inspect_max_slide_id(&pres_xml)?.max(255) + 1;
            let new_num = max_numbered_part(&names, "ppt/slides/slide", ".xml") + 1;
            let new_file = format!("slide{new_num}.xml");
            let new_part = format!("ppt/slides/{new_file}");
            let new_rels_part = format!("ppt/slides/_rels/{new_file}.rels");
            let pos = insert_at.unwrap_or(order.len()).min(order.len());
            order.insert(pos, (new_sid, new_rid.clone()));

            let blank_slide = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"><p:cSld><p:spTree><p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="0" cy="0"/><a:chOff x="0" y="0"/><a:chExt cx="0" cy="0"/></a:xfrm></p:grpSpPr></p:spTree></p:cSld><p:clrMapOvr><a:masterClrMapping/></p:clrMapOvr></p:sld>"#;
            let layout_rel = format!("../{}", chosen.strip_prefix("ppt/").unwrap_or(&chosen));
            let srels = format!(
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="{REL_LAYOUT}" Target="{layout_rel}"/></Relationships>"#
            );

            let patched_pres = rewrite_presentation_slide_list(&pres_xml, &order)?;
            let patched_rels = rewrite_pres_rels(
                &pres_rels_xml,
                &HashSet::new(),
                &[(new_rid, REL_SLIDE.to_string(), format!("slides/{new_file}"))],
            )?;
            let patched_ct = add_content_type_overrides(
                &ct_xml,
                &[(format!("/{new_part}"), CT_SLIDE.to_string())],
            )?;

            let mut cur = Cursor::new(Vec::new());
            let mut zw = ZipWriter::new(&mut cur);
            let deflated =
                SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            for i in 0..archive.len() {
                let entry = archive.by_index_raw(i)?;
                let name = entry.name()?.into_owned();
                drop(entry);
                if matches!(
                    name.as_str(),
                    "[Content_Types].xml"
                        | "ppt/presentation.xml"
                        | "ppt/_rels/presentation.xml.rels"
                ) || name.ends_with('/')
                {
                    continue;
                }
                zw.raw_copy_file(archive.by_index(i)?)?;
            }
            zw.start_file("[Content_Types].xml", deflated)?;
            zw.write_all(patched_ct.as_bytes())?;
            zw.start_file("ppt/presentation.xml", deflated)?;
            zw.write_all(patched_pres.as_bytes())?;
            zw.start_file("ppt/_rels/presentation.xml.rels", deflated)?;
            zw.write_all(patched_rels.as_bytes())?;
            zw.start_file(new_part, deflated)?;
            zw.write_all(blank_slide.as_bytes())?;
            zw.start_file(new_rels_part, deflated)?;
            zw.write_all(srels.as_bytes())?;
            zw.finish()?;
            write_file_atomic(output, &cur.into_inner())?;
            Ok(())
        }
    }
}

/// Replace `{{variables}}` (including split PowerPoint runs) and/or per-shape paragraphs in an existing `.pptx` (replaces `replace.py`).
pub fn replace_pptx(
    input: &Path,
    output: &Path,
    spec: &ReplaceSpec,
) -> Result<ReplaceReport, OpsError> {
    let bytes = read_file_bounded(input, MAX_ZIP_TOTAL_BYTES)?;
    let (out, rep) = replace_pptx_bytes(&bytes, spec)?;
    write_file_atomic(output, &out)?;
    Ok(rep)
}

pub fn replace_pptx_bytes(
    bytes: &[u8],
    spec: &ReplaceSpec,
) -> Result<(Vec<u8>, ReplaceReport), OpsError> {
    let loaded = read_pptx_bytes(bytes, None)?;
    let mut part_to_slide_key: HashMap<String, Vec<String>> = HashMap::new();
    for s in &loaded.inventory.slides {
        part_to_slide_key.insert(
            s.part.clone(),
            vec![
                format!("slide-{}", s.slide_number),
                format!("slide-{}", s.index),
                s.part.clone(),
                s.slide_number.to_string(),
            ],
        );
    }

    let mut archive = open_pptx_archive(bytes)?;
    let mut budget = ZipBudget::standard();
    let _ = scan_archive_names(&mut archive)?;

    let mut cur = Cursor::new(Vec::new());
    let mut zw = ZipWriter::new(&mut cur);
    let deflated = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    let mut var_count = 0usize;
    let mut shape_count = 0usize;
    let mut slides_modified = 0usize;

    for i in 0..archive.len() {
        let entry = archive.by_index_raw(i)?;
        let name = entry.name()?.into_owned();
        drop(entry);
        let is_slide = name.starts_with("ppt/slides/slide") && name.ends_with(".xml");
        let is_notes = name.starts_with("ppt/notesSlides/notesSlide") && name.ends_with(".xml");
        if !(is_slide || is_notes) {
            if !name.ends_with('/') {
                zw.raw_copy_file(archive.by_index(i)?)?;
            }
            continue;
        }
        let mut xml = read_zip_xml(&mut archive, &name, &mut budget)?;
        let mut modified = false;

        if is_slide && let Some(keys) = part_to_slide_key.get(&name) {
            for k in keys {
                if let Some(shape_map) = spec.shapes.get(k) {
                    let (next_xml, cnt) = replace_shapes_in_slide_xml(&xml, shape_map)?;
                    if cnt > 0 {
                        xml = next_xml;
                        shape_count += cnt;
                        modified = true;
                    }
                }
            }
        }
        if !spec.variables.is_empty() {
            let (next_xml, cnt) = replace_variables_in_xml(&xml, &spec.variables)?;
            if cnt > 0 {
                xml = next_xml;
                var_count += cnt;
                modified = true;
            }
        }

        if modified {
            slides_modified += 1;
            zw.start_file(&name, deflated)?;
            zw.write_all(xml.as_bytes())?;
        } else {
            zw.raw_copy_file(archive.by_index(i)?)?;
        }
    }
    zw.finish()?;
    Ok((
        cur.into_inner(),
        ReplaceReport {
            variable_replacements: var_count,
            shape_replacements: shape_count,
            slides_modified,
        },
    ))
}

/// Replace `{{var}}` across `<a:p>` paragraphs even if PowerPoint split tokens across adjacent `<a:r>` runs.
fn replace_variables_in_xml(
    xml: &str,
    vars: &BTreeMap<String, String>,
) -> Result<(String, usize), OpsError> {
    let mut reader = Reader::from_str(xml);
    let mut writer = Writer::new(Cursor::new(Vec::new()));
    let mut count = 0usize;
    let mut in_para = false;
    let mut para_depth = 0usize;
    let mut para_events: Vec<Event<'static>> = Vec::new();

    loop {
        let ev = reader.read_event()?;
        match &ev {
            Event::Eof => break,
            Event::Start(e)
                if !in_para
                    && e.name().as_ref().ends_with("p")
                    && (e.name().as_ref() == "a:p" || e.name().as_ref() == "p") =>
            {
                in_para = true;
                para_depth = 1;
                para_events.clear();
                para_events.push(ev.into_owned());
            }
            _ if in_para => {
                if let Event::Start(_) = &ev {
                    para_depth += 1;
                } else if let Event::End(_) = &ev {
                    para_depth -= 1;
                }
                para_events.push(ev.into_owned());
                if para_depth == 0 {
                    let (rewritten, c) =
                        rewrite_paragraph_vars(std::mem::take(&mut para_events), vars);
                    count += c;
                    for re in rewritten {
                        writer.write_event(re)?;
                    }
                    in_para = false;
                }
            }
            _ => writer.write_event(ev)?,
        }
    }
    let out = String::from_utf8(writer.into_inner().into_inner())
        .map_err(|_| OpsError::Utf8("replace_variables".to_string()))?;
    Ok((out, count))
}

fn rewrite_paragraph_vars(
    mut events: Vec<Event<'static>>,
    vars: &BTreeMap<String, String>,
) -> (Vec<Event<'static>>, usize) {
    // Collect positions of `<a:t>` inner text slices.
    let mut t_spans: Vec<(usize, usize)> = Vec::new(); // (event_idx, byte_len)
    let mut combined = String::new();
    let mut in_t = false;
    for (idx, ev) in events.iter().enumerate() {
        match ev {
            Event::Start(e) if e.name().as_ref().ends_with(":t") || e.name().as_ref() == "t" => {
                in_t = true;
            }
            Event::End(e) if e.name().as_ref().ends_with(":t") || e.name().as_ref() == "t" => {
                in_t = false;
            }
            Event::Text(t) if in_t => {
                let s = t.xml10_content();
                combined.push_str(&s);
                t_spans.push((idx, s.len()));
            }
            _ => {}
        }
    }
    if t_spans.is_empty() || !combined.contains("{{") {
        return (events, 0);
    }

    let mut replaced = combined.clone();
    let mut hits = 0usize;
    for (k, v) in vars {
        let needle = format!("{{{{{k}}}}}");
        let n = replaced.matches(&needle).count();
        if n > 0 {
            let clean = sanitize_xml_text(v);
            replaced = replaced.replace(&needle, &clean);
            hits += n;
        }
    }
    if hits == 0 {
        return (events, 0);
    }

    // Try per-run replacement first when no placeholder crosses a run boundary (preserves mixed styling!).
    let mut run_hits = 0usize;
    let mut per_run_clone = events.clone();
    for &(eidx, _) in &t_spans {
        if let Event::Text(ref t) = events[eidx] {
            let mut cur = t.xml10_content().into_owned();
            for (k, v) in vars {
                let needle = format!("{{{{{k}}}}}");
                let n = cur.matches(&needle).count();
                if n > 0 {
                    cur = cur.replace(&needle, &sanitize_xml_text(v));
                    run_hits += n;
                }
            }
            per_run_clone[eidx] = Event::Text(BytesText::new(&cur).into_owned());
        }
    }
    if run_hits == hits {
        return (per_run_clone, hits);
    }

    // Otherwise placeholder was split across runs: put full replaced text into the first `<a:t>` (keeps its `<a:rPr>`) and blank subsequent `<a:t>`.
    if let Some(&(first_idx, _)) = t_spans.first() {
        events[first_idx] = Event::Text(BytesText::new(&replaced).into_owned());
        for &(other_idx, _) in &t_spans[1..] {
            events[other_idx] = Event::Text(BytesText::new("").into_owned());
        }
    }
    (events, hits)
}

/// Replace `<p:txBody>` paragraphs of named shapes while preserving `<a:bodyPr>`, first `<a:pPr>`, and first `<a:rPr>`.
fn replace_shapes_in_slide_xml(
    xml: &str,
    shape_map: &BTreeMap<String, Vec<String>>,
) -> Result<(String, usize), OpsError> {
    let mut reader = Reader::from_str(xml);
    let mut writer = Writer::new(Cursor::new(Vec::new()));
    let mut in_sp = false;
    let mut sp_depth = 0usize;
    let mut sp_events: Vec<Event<'static>> = Vec::new();
    let mut replaced = 0usize;

    loop {
        let ev = reader.read_event()?;
        match &ev {
            Event::Eof => break,
            Event::Start(e) if !in_sp && e.name().as_ref().ends_with(":sp") => {
                in_sp = true;
                sp_depth = 1;
                sp_events.clear();
                sp_events.push(ev.into_owned());
            }
            _ if in_sp => {
                if let Event::Start(_) = &ev {
                    sp_depth += 1;
                } else if let Event::End(_) = &ev {
                    sp_depth -= 1;
                }
                sp_events.push(ev.into_owned());
                if sp_depth == 0 {
                    let (out_ev, did) =
                        maybe_replace_shape_events(std::mem::take(&mut sp_events), shape_map);
                    if did {
                        replaced += 1;
                    }
                    for oe in out_ev {
                        writer.write_event(oe)?;
                    }
                    in_sp = false;
                }
            }
            _ => writer.write_event(ev)?,
        }
    }
    let out = String::from_utf8(writer.into_inner().into_inner())
        .map_err(|_| OpsError::Utf8("replace_shapes".to_string()))?;
    Ok((out, replaced))
}

fn maybe_replace_shape_events(
    events: Vec<Event<'static>>,
    shape_map: &BTreeMap<String, Vec<String>>,
) -> (Vec<Event<'static>>, bool) {
    let mut shape_id = String::new();
    let mut shape_name = String::new();
    for ev in &events {
        if let Event::Start(e) | Event::Empty(e) = ev
            && e.name().as_ref().ends_with(":cNvPr")
        {
            for a in e.attributes().flatten() {
                let v = a
                    .normalized_value(XmlVersion::Implicit1_0)
                    .unwrap_or_default()
                    .into_owned();
                if a.key.as_ref() == "id" {
                    shape_id = v;
                } else if a.key.as_ref() == "name" {
                    shape_name = v;
                }
            }
            break;
        }
    }
    let Some(new_paras) = shape_map
        .get(&shape_name)
        .or_else(|| shape_map.get(&shape_id))
    else {
        return (events, false);
    };

    // Extract first <a:pPr> and first <a:rPr> inside <p:txBody> to preserve formatting.
    let first_ppr = extract_first_subtree(&events, "pPr");
    let first_rpr = extract_first_subtree(&events, "rPr");

    let mut out = Vec::with_capacity(events.len());
    let mut in_tx = false;
    let mut skip_old_p = false;
    let mut p_depth = 0usize;
    let mut wrote_new = false;

    for ev in events {
        if !in_tx {
            if let Event::Start(ref e) = ev
                && e.name().as_ref().ends_with(":txBody")
            {
                in_tx = true;
            }
            out.push(ev);
            continue;
        }
        if skip_old_p {
            if let Event::Start(_) = &ev {
                p_depth += 1;
            } else if let Event::End(_) = &ev {
                p_depth -= 1;
                if p_depth == 0 {
                    skip_old_p = false;
                }
            }
            continue;
        }
        match &ev {
            Event::Start(e) if e.name().as_ref().ends_with(":p") => {
                skip_old_p = true;
                p_depth = 1;
                continue;
            }
            Event::Empty(e) if e.name().as_ref().ends_with(":p") => continue,
            Event::End(e) if e.name().as_ref().ends_with(":txBody") => {
                if !wrote_new {
                    for line in new_paras {
                        out.push(Event::Start(BytesStart::new("a:p").into_owned()));
                        for pe in &first_ppr {
                            out.push(pe.clone());
                        }
                        out.push(Event::Start(BytesStart::new("a:r").into_owned()));
                        for re in &first_rpr {
                            out.push(re.clone());
                        }
                        out.push(Event::Start(BytesStart::new("a:t").into_owned()));
                        out.push(Event::Text(
                            BytesText::new(&sanitize_xml_text(line)).into_owned(),
                        ));
                        out.push(Event::End(BytesEnd::new("a:t").into_owned()));
                        out.push(Event::End(BytesEnd::new("a:r").into_owned()));
                        out.push(Event::End(BytesEnd::new("a:p").into_owned()));
                    }
                    wrote_new = true;
                }
                in_tx = false;
                out.push(ev);
            }
            _ => out.push(ev),
        }
    }
    (out, wrote_new)
}

fn extract_first_subtree(events: &[Event<'static>], local: &str) -> Vec<Event<'static>> {
    let mut out = Vec::new();
    let mut active = false;
    let mut depth = 0usize;
    let suffix = format!(":{local}");
    for ev in events {
        if !active {
            match ev {
                Event::Empty(e)
                    if e.name().as_ref() == local || e.name().as_ref().ends_with(&suffix) =>
                {
                    out.push(ev.clone());
                    break;
                }
                Event::Start(e)
                    if e.name().as_ref() == local || e.name().as_ref().ends_with(&suffix) =>
                {
                    active = true;
                    depth = 1;
                    out.push(ev.clone());
                }
                _ => {}
            }
        } else {
            if let Event::Start(_) = ev {
                depth += 1;
            } else if let Event::End(_) = ev {
                depth -= 1;
            }
            out.push(ev.clone());
            if depth == 0 {
                break;
            }
        }
    }
    out
}

#[derive(Debug, Default, Clone)]
struct ShapeXmlPatch {
    x_pt: Option<f32>,
    y_pt: Option<f32>,
    w_pt: Option<f32>,
    h_pt: Option<f32>,
    font_scale: Option<f32>,
    min_font_pt: f32,
    lift_font_to_pt: Option<f32>,
    exact_line_height: Option<f32>,
    normalize_spc_pct: bool,
}

/// In-place anti-overlap & anti-overflow repair for arbitrary existing `.pptx` files.
/// Rewrites only modified `slideN.xml` entries and `raw_copy_file`-preserves all untouched parts.
pub fn fix_pptx(
    input: &Path,
    output: &Path,
    measurer: &mut dyn TextMeasurer,
    opts: &FixOptions,
) -> Result<FixReport, OpsError> {
    let bytes = read_file_bounded(input, MAX_ZIP_TOTAL_BYTES)?;
    let (out, rep) = fix_pptx_bytes(&bytes, measurer, opts)?;
    write_file_atomic(output, &out)?;
    Ok(rep)
}

pub fn fix_pptx_bytes(
    bytes: &[u8],
    measurer: &mut dyn TextMeasurer,
    opts: &FixOptions,
) -> Result<(Vec<u8>, FixReport), OpsError> {
    fix_pptx_bytes_scoped(bytes, measurer, opts, None, None)
}

/// Scoped variant of `fix_pptx_bytes` used by surgical `edit_pptx` reflow:
/// - `allowed_slides`: when `Some`, untouched slides are never modified.
/// - `allowed_shapes`: when `Some`, only listed `(slide_part, shape_id)` shapes (and immediate
///   collision neighbors overlapping a listed shape) may be adjusted.
pub(crate) fn fix_pptx_bytes_scoped(
    bytes: &[u8],
    measurer: &mut dyn TextMeasurer,
    opts: &FixOptions,
    allowed_slides: Option<&HashSet<String>>,
    allowed_shapes: Option<&HashMap<String, HashSet<u32>>>,
) -> Result<(Vec<u8>, FixReport), OpsError> {
    let constraints = DeckConstraints {
        min_font_pt: opts.min_font_pt,
        min_caption_font_pt: opts.min_caption_font_pt,
        check_safe_margin: false, // respect original deck margins; fix canvas clips & overlaps
        ..DeckConstraints::default()
    };
    let mut cur_bytes = bytes.to_vec();
    let initial = read_pptx_bytes(&cur_bytes, Some(measurer))?;
    let before = critique_resolved(&constraints, &initial.resolved);
    let mut cur_loaded = initial;
    let mut cur_report = before.clone();
    let mut cur_score = critique_score(&cur_report);
    let mut total_shapes = 0usize;
    let mut modified_slide_parts = HashSet::new();
    let mut iterations = 0usize;

    let shape_allowed = |part: &str, sid: u32| -> bool {
        if let Some(slides) = allowed_slides
            && !slides.contains(part)
        {
            return false;
        }
        if let Some(map) = allowed_shapes {
            map.get(part).is_some_and(|set| set.contains(&sid))
        } else {
            true
        }
    };

    for iter in 0..opts.max_iters.max(1) {
        let mut slide_patches: HashMap<String, HashMap<u32, ShapeXmlPatch>> = HashMap::new();
        let canvas = cur_loaded.resolved.canvas;

        for slide in &cur_loaded.resolved.slides {
            let Some(part) = slide.nodes.iter().find_map(|n| n.source_part.clone()) else {
                continue;
            };
            if let Some(slides) = allowed_slides
                && !slides.contains(&part)
            {
                continue;
            }
            if let Some(map) = allowed_shapes
                && !map.contains_key(&part)
            {
                continue;
            }
            let s_issues: Vec<_> = cur_report
                .issues
                .iter()
                .filter(|i| i.slide_id == slide.id)
                .collect();
            if s_issues.is_empty() && !(iter == 0 && opts.normalize_line_spacing) {
                continue;
            }
            let entry = slide_patches.entry(part.clone()).or_default();

            for issue in &s_issues {
                match &issue.detail {
                    IssueDetail::TextOverflow {
                        overflow_pt,
                        content_size_pt,
                        box_size_pt,
                        ..
                    } => {
                        if let Some(nid) = &issue.node_id
                            && let Some(node) = slide.find_node(nid)
                            && let Some(sid) = node.source_shape_id
                            && shape_allowed(&part, sid)
                        {
                            let shape_min_pt = if node.text_slots.first().is_some_and(|s| {
                                matches!(s.role.as_str(), "caption" | "footnote" | "badge")
                            }) {
                                opts.min_caption_font_pt
                            } else {
                                opts.min_font_pt
                            };
                            let p = entry.entry(sid).or_default();
                            p.min_font_pt = shape_min_pt;
                            p.normalize_spc_pct = opts.normalize_line_spacing;
                            p.exact_line_height = Some(1.2);
                            let room_below =
                                (canvas.height_pt - opts.margin_pt - node.rect.bottom()).max(0.0);
                            let cur_sz = node
                                .text_slots
                                .first()
                                .map(|s| s.style.size_pt)
                                .unwrap_or(14.0);
                            let cur_lh = node
                                .text_slots
                                .first()
                                .map(|s| s.style.line_height.max(0.8))
                                .unwrap_or(1.3);
                            if cur_sz > shape_min_pt + 0.4 && *content_size_pt > 0.0 {
                                let factor = (*box_size_pt / *content_size_pt)
                                    .clamp(0.45, 0.94)
                                    .sqrt()
                                    .clamp(0.76, 0.93);
                                p.font_scale = Some(factor);
                            }
                            let mut grown_bottom = node.rect.bottom();
                            if room_below > 2.0 {
                                // Account for expected area shrinkage when scaling font in the same pass
                                // so boxes don't over-stretch; subsequent iterations add any residual deficit.
                                let target_overflow = if let Some(f) = p.font_scale {
                                    let est_h = *content_size_pt * f * f * (1.2 / cur_lh).min(1.0);
                                    (est_h - *box_size_pt).max(0.0)
                                } else {
                                    *overflow_pt
                                };
                                if target_overflow > 0.5 || p.font_scale.is_none() {
                                    let grow = (target_overflow + 4.0).min(room_below);
                                    let new_h = node.rect.height + grow;
                                    p.h_pt = Some(new_h);
                                    grown_bottom = node.rect.y + new_h;
                                }
                            }
                            // Grow an enclosing non-background card shape so borders keep wrapping the text.
                            if grown_bottom > node.rect.bottom() + 0.5 {
                                let enclosing: Vec<(u32, f32)> = slide
                                    .nodes
                                    .iter()
                                    .filter_map(|card| {
                                        let csid = card.source_shape_id?;
                                        if csid == sid
                                            || card.z_index >= node.z_index
                                            || !card.text_slots.is_empty()
                                            || card.is_background()
                                            || card.rect.width >= canvas.width_pt * 0.90
                                            || card.rect.height >= canvas.height_pt * 0.85
                                        {
                                            return None;
                                        }
                                        let contains = card.rect.x <= node.rect.x + 2.0
                                            && card.rect.y <= node.rect.y + 2.0
                                            && card.rect.right() >= node.rect.right() - 2.0
                                            && card.rect.bottom() >= node.rect.bottom() - 2.0;
                                        let needed_bottom = (grown_bottom + 14.0)
                                            .min(canvas.height_pt - opts.margin_pt);
                                        if contains && needed_bottom > card.rect.bottom() + 1.0 {
                                            Some((
                                                csid,
                                                (needed_bottom - card.rect.y).max(card.rect.height),
                                            ))
                                        } else {
                                            None
                                        }
                                    })
                                    .collect();
                                for (csid, target_h) in enclosing {
                                    let cp = entry.entry(csid).or_default();
                                    let cur_h = cp.h_pt.unwrap_or(0.0);
                                    cp.h_pt = Some(cur_h.max(target_h));
                                }
                            }
                        }
                    }
                    IssueDetail::ElementOverlap {
                        pair,
                        overlap_rect,
                        caused_by_overflow,
                        ..
                    } => {
                        if *caused_by_overflow && iter == 0 {
                            continue;
                        }
                        if let (Some(a), Some(b)) =
                            (slide.find_node(&pair[0]), slide.find_node(&pair[1]))
                        {
                            let a_allowed =
                                a.source_shape_id.is_some_and(|s| shape_allowed(&part, s));
                            let b_allowed =
                                b.source_shape_id.is_some_and(|s| shape_allowed(&part, s));
                            if allowed_shapes.is_some() && !a_allowed && !b_allowed {
                                continue;
                            }
                            let (upper, target) =
                                if b.rect.y >= a.rect.y { (a, b) } else { (b, a) };
                            if let Some(sid) = target.source_shape_id {
                                let p = entry.entry(sid).or_default();
                                p.min_font_pt = opts.min_font_pt;
                                let push_y = upper.visual_rect.bottom() + opts.gap_pt;
                                let max_y =
                                    (canvas.height_pt - opts.margin_pt - target.rect.height)
                                        .max(opts.margin_pt);
                                if push_y <= max_y + 0.5 {
                                    let cur_ny = p.y_pt.unwrap_or(target.rect.y);
                                    p.y_pt = Some(cur_ny.max(push_y));
                                } else {
                                    // Try pushing rightward if room exists.
                                    let push_x = upper.visual_rect.right() + opts.gap_pt;
                                    let max_x =
                                        (canvas.width_pt - opts.margin_pt - target.rect.width)
                                            .max(opts.margin_pt);
                                    if push_x <= max_x + 0.5 {
                                        p.x_pt = Some(push_x);
                                    } else if overlap_rect.height > 1.0 && target.rect.y < max_y {
                                        p.y_pt = Some(max_y);
                                    }
                                }
                            }
                        }
                    }
                    IssueDetail::ClippedSlide { edge, clip_pt, .. } => {
                        if let Some(nid) = &issue.node_id
                            && let Some(node) = slide.find_node(nid)
                            && let Some(sid) = node.source_shape_id
                            && shape_allowed(&part, sid)
                        {
                            let p = entry.entry(sid).or_default();
                            p.min_font_pt = opts.min_font_pt;
                            match edge {
                                SlideEdge::Left => {
                                    p.x_pt = Some(
                                        (node.rect.x + *clip_pt + opts.margin_pt)
                                            .min(canvas.width_pt - opts.margin_pt),
                                    )
                                }
                                SlideEdge::Right => {
                                    let nx = node.rect.x - *clip_pt - opts.margin_pt;
                                    if nx >= opts.margin_pt {
                                        p.x_pt = Some(nx);
                                    } else {
                                        p.x_pt = Some(opts.margin_pt);
                                        p.w_pt = Some(
                                            (canvas.width_pt - 2.0 * opts.margin_pt).max(20.0),
                                        );
                                    }
                                }
                                SlideEdge::Top => p.y_pt = Some(opts.margin_pt),
                                SlideEdge::Bottom => {
                                    let ny = node.rect.y - *clip_pt - opts.margin_pt;
                                    if ny >= opts.margin_pt {
                                        p.y_pt = Some(ny);
                                    } else {
                                        p.y_pt = Some(opts.margin_pt);
                                        p.h_pt = Some(
                                            (canvas.height_pt - 2.0 * opts.margin_pt).max(20.0),
                                        );
                                    }
                                }
                            }
                        }
                    }
                    IssueDetail::FontTooSmall { min_pt, .. } => {
                        if let Some(nid) = &issue.node_id
                            && let Some(node) = slide.find_node(nid)
                            && let Some(sid) = node.source_shape_id
                            && shape_allowed(&part, sid)
                        {
                            let p = entry.entry(sid).or_default();
                            if p.font_scale.is_none() {
                                p.lift_font_to_pt = Some(*min_pt);
                            }
                        }
                    }
                    _ => {}
                }
            }
            if entry.is_empty() {
                // Keep empty map pruned unless normalize pass had no issues.
            }
        }
        slide_patches.retain(|_, m| !m.is_empty());
        if slide_patches.is_empty() {
            break;
        }

        let (cand_bytes, changed_shapes, changed_parts) =
            apply_shape_patches_to_pptx(&cur_bytes, &slide_patches)?;
        if changed_shapes == 0 {
            break;
        }
        let cand_loaded = read_pptx_bytes(&cand_bytes, Some(measurer))?;
        let cand_report = critique_resolved(&constraints, &cand_loaded.resolved);
        let cand_score = critique_score(&cand_report);

        iterations += 1;
        if cand_score < cur_score - 1e-3 {
            cur_bytes = cand_bytes;
            cur_loaded = cand_loaded;
            cur_report = cand_report;
            cur_score = cand_score;
            total_shapes += changed_shapes;
            modified_slide_parts.extend(changed_parts);
            if cur_report.summary.error_count == 0 {
                break;
            }
        } else {
            break;
        }
    }

    Ok((
        cur_bytes,
        FixReport {
            iterations,
            shapes_modified: total_shapes,
            slides_modified: modified_slide_parts.len(),
            before,
            after: cur_report,
        },
    ))
}

fn apply_shape_patches_to_pptx(
    bytes: &[u8],
    slide_patches: &HashMap<String, HashMap<u32, ShapeXmlPatch>>,
) -> Result<(Vec<u8>, usize, Vec<String>), OpsError> {
    let mut archive = open_pptx_archive(bytes)?;
    let mut budget = ZipBudget::standard();
    let _ = scan_archive_names(&mut archive)?;

    let mut cur = Cursor::new(Vec::new());
    let mut zw = ZipWriter::new(&mut cur);
    let deflated = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    let mut changed_shapes = 0usize;
    let mut changed_parts = Vec::new();

    for i in 0..archive.len() {
        let entry = archive.by_index_raw(i)?;
        let name = entry.name()?.into_owned();
        drop(entry);
        if let Some(patches) = slide_patches.get(&name) {
            let xml = read_zip_xml(&mut archive, &name, &mut budget)?;
            let (patched_xml, cnt) = rewrite_slide_shapes(&xml, patches)?;
            if cnt > 0 {
                changed_shapes += cnt;
                changed_parts.push(name.clone());
                zw.start_file(&name, deflated)?;
                zw.write_all(patched_xml.as_bytes())?;
                continue;
            }
        }
        if !name.ends_with('/') {
            zw.raw_copy_file(archive.by_index(i)?)?;
        }
    }
    zw.finish()?;
    Ok((cur.into_inner(), changed_shapes, changed_parts))
}

fn rewrite_slide_shapes(
    xml: &str,
    patches: &HashMap<u32, ShapeXmlPatch>,
) -> Result<(String, usize), OpsError> {
    let mut reader = Reader::from_str(xml);
    let mut writer = Writer::new(Cursor::new(Vec::new()));
    let mut in_sp = false;
    let mut sp_depth = 0usize;
    let mut grp_depth = 0usize;
    let mut sp_events: Vec<Event<'static>> = Vec::new();
    let mut changed = 0usize;

    loop {
        let ev = reader.read_event()?;
        match &ev {
            Event::Eof => break,
            Event::Start(e) if !in_sp && e.name().as_ref().ends_with(":grpSp") => {
                grp_depth += 1;
                writer.write_event(ev)?;
            }
            Event::End(e) if !in_sp && e.name().as_ref().ends_with(":grpSp") => {
                grp_depth = grp_depth.saturating_sub(1);
                writer.write_event(ev)?;
            }
            Event::Start(e)
                if !in_sp
                    && (e.name().as_ref().ends_with(":sp")
                        || e.name().as_ref().ends_with(":pic")
                        || e.name().as_ref().ends_with(":graphicFrame")) =>
            {
                in_sp = true;
                sp_depth = 1;
                sp_events.clear();
                sp_events.push(ev.into_owned());
            }
            _ if in_sp => {
                if let Event::Start(_) = &ev {
                    sp_depth += 1;
                } else if let Event::End(_) = &ev {
                    sp_depth -= 1;
                }
                sp_events.push(ev.into_owned());
                if sp_depth == 0 {
                    let (out_ev, did) = patch_single_shape_events(
                        std::mem::take(&mut sp_events),
                        patches,
                        grp_depth > 0,
                    );
                    if did {
                        changed += 1;
                    }
                    for oe in out_ev {
                        writer.write_event(oe)?;
                    }
                    in_sp = false;
                }
            }
            _ => writer.write_event(ev)?,
        }
    }
    let out = String::from_utf8(writer.into_inner().into_inner())
        .map_err(|_| OpsError::Utf8("rewrite_slide_shapes".to_string()))?;
    Ok((out, changed))
}

fn patch_single_shape_events(
    events: Vec<Event<'static>>,
    patches: &HashMap<u32, ShapeXmlPatch>,
    in_group: bool,
) -> (Vec<Event<'static>>, bool) {
    let mut sid: Option<u32> = None;
    let mut sample_sz_hundredths: f32 = 1400.0;
    for ev in &events {
        if let Event::Start(e) | Event::Empty(e) = ev {
            if sid.is_none() && e.name().as_ref().ends_with(":cNvPr") {
                for a in e.attributes().flatten() {
                    if a.key.as_ref() == "id"
                        && let Ok(v) = a.normalized_value(XmlVersion::Implicit1_0)
                    {
                        sid = v.parse::<u32>().ok();
                    }
                }
            } else if e.name().as_ref().ends_with(":rPr") {
                for a in e.attributes().flatten() {
                    if a.key.as_ref() == "sz"
                        && let Ok(v) = a.normalized_value(XmlVersion::Implicit1_0)
                        && let Ok(n) = v.parse::<f32>()
                    {
                        sample_sz_hundredths = n;
                    }
                }
            }
        }
    }
    let Some(id) = sid else {
        return (events, false);
    };
    let Some(patch) = patches.get(&id) else {
        return (events, false);
    };

    let mut out = Vec::with_capacity(events.len() + 2);
    let mut did = false;
    let mut in_ln_spc = false;

    for ev in events {
        match ev {
            Event::Start(ref e) | Event::Empty(ref e) if e.name().as_ref().ends_with(":off") => {
                let is_empty = matches!(ev, Event::Empty(_));
                if !in_group && (patch.x_pt.is_some() || patch.y_pt.is_some()) {
                    let mut ne = BytesStart::new(e.name().as_ref()).into_owned();
                    let mut saw_x = false;
                    let mut saw_y = false;
                    for a in e.attributes().flatten() {
                        let k = a.key.as_ref();
                        let v = a
                            .normalized_value(XmlVersion::Implicit1_0)
                            .unwrap_or_default();
                        if k == "x"
                            && let Some(nx) = patch.x_pt
                        {
                            let s = pt_to_emu(nx).to_string();
                            ne.push_attribute(("x", s.as_str()));
                            saw_x = true;
                            did = true;
                        } else if k == "y"
                            && let Some(ny) = patch.y_pt
                        {
                            let s = pt_to_emu(ny).to_string();
                            ne.push_attribute(("y", s.as_str()));
                            saw_y = true;
                            did = true;
                        } else {
                            ne.push_attribute((k, v.as_ref()));
                        }
                    }
                    if !saw_x && let Some(nx) = patch.x_pt {
                        let s = pt_to_emu(nx).to_string();
                        ne.push_attribute(("x", s.as_str()));
                        did = true;
                    }
                    if !saw_y && let Some(ny) = patch.y_pt {
                        let s = pt_to_emu(ny).to_string();
                        ne.push_attribute(("y", s.as_str()));
                        did = true;
                    }
                    out.push(if is_empty {
                        Event::Empty(ne)
                    } else {
                        Event::Start(ne)
                    });
                } else {
                    out.push(ev);
                }
            }
            Event::Start(ref e) | Event::Empty(ref e) if e.name().as_ref().ends_with(":ext") => {
                let is_empty = matches!(ev, Event::Empty(_));
                if !in_group && (patch.w_pt.is_some() || patch.h_pt.is_some()) {
                    let mut ne = BytesStart::new(e.name().as_ref()).into_owned();
                    for a in e.attributes().flatten() {
                        let k = a.key.as_ref();
                        let v = a
                            .normalized_value(XmlVersion::Implicit1_0)
                            .unwrap_or_default();
                        if k == "cx"
                            && let Some(nw) = patch.w_pt
                        {
                            let s = pt_to_emu(nw.max(10.0)).to_string();
                            ne.push_attribute(("cx", s.as_str()));
                            did = true;
                        } else if k == "cy"
                            && let Some(nh) = patch.h_pt
                        {
                            let s = pt_to_emu(nh.max(10.0)).to_string();
                            ne.push_attribute(("cy", s.as_str()));
                            did = true;
                        } else {
                            ne.push_attribute((k, v.as_ref()));
                        }
                    }
                    out.push(if is_empty {
                        Event::Empty(ne)
                    } else {
                        Event::Start(ne)
                    });
                } else {
                    out.push(ev);
                }
            }
            Event::Start(ref e) | Event::Empty(ref e)
                if (e.name().as_ref().ends_with(":rPr")
                    || e.name().as_ref().ends_with(":endParaRPr"))
                    && (patch.font_scale.is_some() || patch.lift_font_to_pt.is_some()) =>
            {
                let is_empty = matches!(ev, Event::Empty(_));
                let mut ne = BytesStart::new(e.name().as_ref()).into_owned();
                let mut saw_sz = false;
                for a in e.attributes().flatten() {
                    let k = a.key.as_ref();
                    let v = a
                        .normalized_value(XmlVersion::Implicit1_0)
                        .unwrap_or_default();
                    if k == "sz"
                        && let Ok(cur) = v.parse::<f32>()
                    {
                        saw_sz = true;
                        let next = compute_patched_sz(cur, patch);
                        sample_sz_hundredths = next;
                        let s = (next.round() as i32).to_string();
                        ne.push_attribute(("sz", s.as_str()));
                        if (next - cur).abs() >= 1.0 {
                            did = true;
                        }
                    } else {
                        ne.push_attribute((k, v.as_ref()));
                    }
                }
                if !saw_sz {
                    let next = compute_patched_sz(sample_sz_hundredths, patch);
                    let s = (next.round() as i32).to_string();
                    ne.push_attribute(("sz", s.as_str()));
                    did = true;
                }
                out.push(if is_empty {
                    Event::Empty(ne)
                } else {
                    Event::Start(ne)
                });
            }
            Event::Start(ref e) if e.name().as_ref().ends_with(":lnSpc") => {
                in_ln_spc = true;
                out.push(ev);
            }
            Event::End(ref e) if e.name().as_ref().ends_with(":lnSpc") => {
                in_ln_spc = false;
                out.push(ev);
            }
            Event::Empty(ref e)
                if in_ln_spc
                    && (e.name().as_ref().ends_with(":spcPct")
                        || e.name().as_ref().ends_with(":spcPts"))
                    && (patch.exact_line_height.is_some() || patch.normalize_spc_pct) =>
            {
                let lh = patch.exact_line_height.unwrap_or(1.22);
                let val = (sample_sz_hundredths * lh).round().max(800.0) as i32;
                let mut sp = BytesStart::new("a:spcPts").into_owned();
                let vs = val.to_string();
                sp.push_attribute(("val", vs.as_str()));
                out.push(Event::Empty(sp));
                did = true;
            }
            other => out.push(other),
        }
    }
    (out, did)
}

fn compute_patched_sz(cur_hundredths: f32, patch: &ShapeXmlPatch) -> f32 {
    let mut v = cur_hundredths;
    if let Some(scale) = patch.font_scale {
        let floor = (patch.min_font_pt * 100.0).max(600.0);
        v = (v * scale).max(floor).min(v.max(floor));
    }
    if let Some(lift) = patch.lift_font_to_pt {
        v = v.max(lift * 100.0);
    }
    (v / 50.0).round() * 50.0
}

fn pretty_print_xml(xml: &str) -> Result<Vec<u8>, quick_xml::Error> {
    let mut reader = Reader::from_str(xml);
    let mut writer = Writer::new_with_indent(Cursor::new(Vec::new()), b' ', 2);
    let mut in_text_leaf = false;
    loop {
        match reader.read_event()? {
            Event::Eof => break,
            Event::Start(e) => {
                if e.name().as_ref().ends_with(":t") || e.name().as_ref() == "t" {
                    in_text_leaf = true;
                }
                writer.write_event(Event::Start(e))?;
            }
            Event::End(e) => {
                if e.name().as_ref().ends_with(":t") || e.name().as_ref() == "t" {
                    in_text_leaf = false;
                }
                writer.write_event(Event::End(e))?;
            }
            Event::Text(t)
                if !in_text_leaf && t.as_ref().chars().all(|c| c.is_ascii_whitespace()) => {}
            ev => writer.write_event(ev)?,
        }
    }
    Ok(writer.into_inner().into_inner())
}

pub(crate) fn strip_content_type_overrides(
    xml: &str,
    dropped: &HashSet<String>,
) -> Result<String, OpsError> {
    let mut reader = Reader::from_str(xml);
    let mut writer = Writer::new(Cursor::new(Vec::new()));
    loop {
        match reader.read_event()? {
            Event::Eof => break,
            Event::Empty(e) if e.name().as_ref().ends_with("Override") => {
                let drop_it = e.attributes().flatten().any(|a| {
                    a.key.as_ref() == "PartName"
                        && a.normalized_value(XmlVersion::Implicit1_0)
                            .map(|v| dropped.iter().any(|d| d.eq_ignore_ascii_case(v.as_ref())))
                            .unwrap_or(false)
                });
                if !drop_it {
                    writer.write_event(Event::Empty(e))?;
                }
            }
            ev => writer.write_event(ev)?,
        }
    }
    String::from_utf8(writer.into_inner().into_inner())
        .map_err(|_| OpsError::Utf8("[Content_Types].xml".to_string()))
}

pub(crate) fn add_content_type_defaults(
    xml: &str,
    add: &BTreeMap<String, String>,
) -> Result<String, OpsError> {
    let mut reader = Reader::from_str(xml);
    let mut writer = Writer::new(Cursor::new(Vec::new()));
    let mut existing = BTreeSet::new();
    let mut inserted = false;
    let emit_missing =
        |w: &mut Writer<Cursor<Vec<u8>>>, seen: &mut BTreeSet<String>| -> Result<(), OpsError> {
            for (ext, ct) in add {
                let lc = ext.to_ascii_lowercase();
                if seen.insert(lc.clone()) {
                    let mut el = BytesStart::new("Default");
                    el.push_attribute(("Extension", lc.as_str()));
                    el.push_attribute(("ContentType", ct.as_str()));
                    w.write_event(Event::Empty(el))?;
                }
            }
            Ok(())
        };
    loop {
        match reader.read_event()? {
            Event::Eof => break,
            Event::Empty(e) if e.name().as_ref().ends_with("Default") => {
                for a in e.attributes().flatten() {
                    if a.key.as_ref() == "Extension"
                        && let Ok(v) = a.normalized_value(XmlVersion::Implicit1_0)
                    {
                        existing.insert(v.to_ascii_lowercase());
                    }
                }
                writer.write_event(Event::Empty(e))?;
            }
            Event::Empty(e) if e.name().as_ref().ends_with("Override") => {
                if !inserted {
                    emit_missing(&mut writer, &mut existing)?;
                    inserted = true;
                }
                writer.write_event(Event::Empty(e))?;
            }
            Event::Start(e) if e.name().as_ref().ends_with("Override") => {
                if !inserted {
                    emit_missing(&mut writer, &mut existing)?;
                    inserted = true;
                }
                writer.write_event(Event::Start(e))?;
            }
            Event::End(e) if e.name().as_ref().ends_with("Types") => {
                if !inserted {
                    emit_missing(&mut writer, &mut existing)?;
                    inserted = true;
                }
                writer.write_event(Event::End(e))?;
            }
            ev => writer.write_event(ev)?,
        }
    }
    String::from_utf8(writer.into_inner().into_inner())
        .map_err(|_| OpsError::Utf8("[Content_Types].xml".to_string()))
}

pub(crate) fn add_content_type_overrides(
    xml: &str,
    add: &[(String, String)],
) -> Result<String, OpsError> {
    let mut reader = Reader::from_str(xml);
    let mut writer = Writer::new(Cursor::new(Vec::new()));
    let mut seen = HashSet::new();
    loop {
        match reader.read_event()? {
            Event::Eof => break,
            Event::Empty(e) if e.name().as_ref().ends_with("Override") => {
                for a in e.attributes().flatten() {
                    if a.key.as_ref() == "PartName"
                        && let Ok(v) = a.normalized_value(XmlVersion::Implicit1_0)
                    {
                        seen.insert(v.into_owned());
                    }
                }
                writer.write_event(Event::Empty(e))?;
            }
            Event::End(e) if e.name().as_ref().ends_with("Types") => {
                for (pn, ct) in add {
                    if seen.insert(pn.clone()) {
                        let mut ov = BytesStart::new("Override");
                        ov.push_attribute(("PartName", pn.as_str()));
                        ov.push_attribute(("ContentType", ct.as_str()));
                        writer.write_event(Event::Empty(ov))?;
                    }
                }
                writer.write_event(Event::End(e))?;
            }
            ev => writer.write_event(ev)?,
        }
    }
    String::from_utf8(writer.into_inner().into_inner())
        .map_err(|_| OpsError::Utf8("[Content_Types].xml".to_string()))
}

fn rewrite_rels_targets(
    xml: &str,
    owner_part: &str,
    remap: &HashMap<String, String>,
) -> Result<String, OpsError> {
    let mut reader = Reader::from_str(xml);
    let mut writer = Writer::new(Cursor::new(Vec::new()));
    loop {
        match reader.read_event()? {
            Event::Eof => break,
            Event::Empty(e) if e.name().as_ref().ends_with("Relationship") => {
                let mut is_ext = false;
                let mut target_val = String::new();
                for a in e.attributes().flatten() {
                    let v = a
                        .normalized_value(XmlVersion::Implicit1_0)
                        .unwrap_or_default();
                    if a.key.as_ref() == "TargetMode" && v == "External" {
                        is_ext = true;
                    } else if a.key.as_ref() == "Target" {
                        target_val = v.into_owned();
                    }
                }
                if !is_ext
                    && let Ok(resolved) = resolve_opc_target(owner_part, &target_val)
                    && let Some(replacement) = remap.get(&resolved)
                {
                    let rel_target = relative_opc_path(owner_part, replacement);
                    let mut ne = BytesStart::new("Relationship");
                    for a in e.attributes().flatten() {
                        let k = a.key.as_ref();
                        if k == "Target" {
                            ne.push_attribute(("Target", rel_target.as_str()));
                        } else {
                            let v = a
                                .normalized_value(XmlVersion::Implicit1_0)
                                .unwrap_or_default();
                            ne.push_attribute((k, v.as_ref()));
                        }
                    }
                    writer.write_event(Event::Empty(ne))?;
                } else {
                    writer.write_event(Event::Empty(e))?;
                }
            }
            ev => writer.write_event(ev)?,
        }
    }
    String::from_utf8(writer.into_inner().into_inner())
        .map_err(|_| OpsError::Utf8(owner_part.to_string()))
}

pub(crate) fn rewrite_pres_rels(
    xml: &str,
    dropped_rids: &HashSet<String>,
    add: &[(String, String, String)],
) -> Result<String, OpsError> {
    let mut reader = Reader::from_str(xml);
    let mut writer = Writer::new(Cursor::new(Vec::new()));
    loop {
        match reader.read_event()? {
            Event::Eof => break,
            Event::Empty(e) if e.name().as_ref().ends_with("Relationship") => {
                let drop_it = e.attributes().flatten().any(|a| {
                    a.key.as_ref() == "Id"
                        && a.normalized_value(XmlVersion::Implicit1_0)
                            .map(|v| dropped_rids.contains(v.as_ref()))
                            .unwrap_or(false)
                });
                if !drop_it {
                    writer.write_event(Event::Empty(e))?;
                }
            }
            Event::End(e) if e.name().as_ref().ends_with("Relationships") => {
                for (id, ty, target) in add {
                    let mut rel = BytesStart::new("Relationship");
                    rel.push_attribute(("Id", id.as_str()));
                    rel.push_attribute(("Type", ty.as_str()));
                    rel.push_attribute(("Target", target.as_str()));
                    writer.write_event(Event::Empty(rel))?;
                }
                writer.write_event(Event::End(e))?;
            }
            ev => writer.write_event(ev)?,
        }
    }
    String::from_utf8(writer.into_inner().into_inner())
        .map_err(|_| OpsError::Utf8("ppt/_rels/presentation.xml.rels".to_string()))
}

pub(crate) fn rewrite_presentation_slide_list(
    xml: &str,
    order: &[(u32, String)],
) -> Result<String, OpsError> {
    let mut reader = Reader::from_str(xml);
    let mut writer = Writer::new(Cursor::new(Vec::new()));
    let mut in_lst = false;
    let mut wrote = false;
    let emit = |w: &mut Writer<Cursor<Vec<u8>>>| -> Result<(), quick_xml::Error> {
        w.write_event(Event::Start(BytesStart::new("p:sldIdLst")))?;
        for (id, rid) in order {
            let mut el = BytesStart::new("p:sldId");
            let id_s = id.to_string();
            el.push_attribute(("id", id_s.as_str()));
            el.push_attribute(("r:id", rid.as_str()));
            w.write_event(Event::Empty(el))?;
        }
        w.write_event(Event::End(BytesEnd::new("p:sldIdLst")))?;
        Ok(())
    };
    loop {
        match reader.read_event()? {
            Event::Eof => break,
            Event::Empty(e) if e.name().as_ref().ends_with("sldIdLst") => {
                emit(&mut writer)?;
                wrote = true;
            }
            Event::Start(e) if e.name().as_ref().ends_with("sldIdLst") => {
                in_lst = true;
                wrote = true;
                emit(&mut writer)?;
            }
            Event::End(e) if in_lst && e.name().as_ref().ends_with("sldIdLst") => {
                in_lst = false;
            }
            Event::Empty(e) if !wrote && e.name().as_ref().ends_with("sldSz") => {
                emit(&mut writer)?;
                wrote = true;
                writer.write_event(Event::Empty(e))?;
            }
            ev if !in_lst => writer.write_event(ev)?,
            _ => {}
        }
    }
    String::from_utf8(writer.into_inner().into_inner())
        .map_err(|_| OpsError::Utf8("ppt/presentation.xml".to_string()))
}

fn relative_opc_path(from_part: &str, to_part: &str) -> String {
    let from_dir: Vec<&str> = from_part
        .rsplit_once('/')
        .map(|(d, _)| d.split('/').filter(|s| !s.is_empty()).collect())
        .unwrap_or_default();
    let to_segs: Vec<&str> = to_part.split('/').filter(|s| !s.is_empty()).collect();
    let mut common = 0usize;
    while common < from_dir.len()
        && common + 1 < to_segs.len()
        && from_dir[common] == to_segs[common]
    {
        common += 1;
    }
    let mut out = vec![".."; from_dir.len() - common];
    out.extend_from_slice(&to_segs[common..]);
    out.join("/")
}

fn is_precompressed_media(name: &str) -> bool {
    let lc = name.to_ascii_lowercase();
    lc.ends_with(".png")
        || lc.ends_with(".jpg")
        || lc.ends_with(".jpeg")
        || lc.ends_with(".webp")
        || lc.ends_with(".gif")
        || lc.ends_with(".mp4")
        || lc.ends_with(".mp3")
}
