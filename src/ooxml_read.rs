use crate::assets::AssetStore;
use crate::ir::{
    BoxStyle, BulletItem, BulletMarker, Canvas, CellBorders, ChartData, ChartKind, ChartSeries,
    DecorRole, DecorShape, Edges, Fill, FontWeight, GradientSpec, GradientStop, HexColor, ImageFit,
    LineSpacingMode, LinearGradient, NodeConstraints, Rect, RichBulletItem, Stroke, TextAlign,
    TextRole, TextRun, TextStyle, TextStyleOverride, TextWrap, Theme, VerticalAlign, emu_to_pt,
};
use crate::layout::{
    MeasuredTextSlot, ResolvedContent, ResolvedDeck, ResolvedNode, ResolvedSlide,
    ResolvedTableCell, resolve_runs_contrast,
};
use crate::measure::{TextMeasurer, measure_bullet_list};
use crate::ooxml_geom::{build_connector_path, parse_custom_geom, parse_preset_geom};
use crate::ooxml_table_styles::{
    TableFlags, TableStyleBook, parse_table_styles_doc, resolve_cell_style,
};
use crate::security::{
    MAX_ASSET_BYTES, MAX_ZIP_TOTAL_BYTES, SecurityError, ZipBudget, read_file_bounded,
    read_zip_entry_bounded, read_zip_xml, rels_path_for_part, resolve_opc_target,
    scan_archive_names,
};
use roxmltree::{Document, Node as XmlNode, ParsingOptions};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{Cursor, Read, Seek};
use std::path::Path;
use thiserror::Error;
use zip::ZipArchive;

pub(crate) const OLE2_MAGIC: &[u8; 8] = b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1";

#[derive(Debug, Error)]
pub enum ReadPptxError {
    #[error(transparent)]
    Security(#[from] SecurityError),
    #[error(
        "file is an OLE2 Compound Binary container (password-protected/encrypted PPTX or legacy binary .ppt), not an unencrypted OOXML .pptx"
    )]
    EncryptedOrLegacyBinary,
    #[error("ZIP error: {0}")]
    Zip(#[from] zip::result::ZipError),
    #[error("XML parse error in '{part}': {reason}")]
    XmlParse { part: String, reason: String },
    #[error("missing required PPTX part '{0}'")]
    MissingPart(String),
}

/// Structured inventory of an existing `.pptx` (replaces `inventory.py` + `slide_text.py`).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DeckInventory {
    pub canvas_width_pt: f32,
    pub canvas_height_pt: f32,
    pub slide_count: usize,
    pub layouts: Vec<LayoutInfo>,
    pub fonts_referenced: Vec<String>,
    pub media_parts: Vec<String>,
    pub slides: Vec<SlideInventory>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct LayoutInfo {
    pub part: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SlideInventory {
    pub index: usize,
    pub slide_number: usize,
    pub part: String,
    pub name: String,
    pub layout_part: Option<String>,
    pub hidden: bool,
    pub notes: Option<String>,
    pub shapes: Vec<ShapeInventory>,
    pub tables: Vec<TableInventory>,
    pub charts: Vec<ChartInventory>,
    pub images: Vec<ImageInventory>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ShapeInventory {
    pub id: u32,
    pub name: String,
    pub placeholder: Option<String>,
    pub x_pt: f32,
    pub y_pt: f32,
    pub width_pt: f32,
    pub height_pt: f32,
    pub font_size_pt: Option<f32>,
    pub color: Option<String>,
    pub text: String,
    pub paragraphs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TableInventory {
    pub id: u32,
    pub name: String,
    pub rows: usize,
    pub cols: usize,
    pub data: Vec<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ChartInventory {
    pub id: u32,
    pub name: String,
    pub part: String,
    pub title: String,
    pub kind: String,
    pub categories: Vec<String>,
    pub series: Vec<ChartSeries>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ImageInventory {
    pub id: u32,
    pub name: String,
    pub part: String,
    pub alt: Option<String>,
    pub x_pt: f32,
    pub y_pt: f32,
    pub width_pt: f32,
    pub height_pt: f32,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ThemeContext {
    colors: HashMap<String, HexColor>,
    clr_map: HashMap<String, String>,
    major_latin: String,
    minor_latin: String,
    major_ea: String,
    minor_ea: String,
}

impl ThemeContext {
    pub(crate) fn resolve_scheme(&self, key: &str) -> Option<HexColor> {
        let mapped = self.clr_map.get(key).map(String::as_str).unwrap_or(key);
        self.colors
            .get(mapped)
            .or_else(|| self.colors.get(key))
            .cloned()
    }

    fn resolve_font(&self, name: &str) -> String {
        match name {
            "+mj-lt" => non_empty(&self.major_latin, "Calibri"),
            "+mn-lt" => non_empty(&self.minor_latin, "Calibri"),
            "+mj-ea" => non_empty(&self.major_ea, "Noto Sans SC"),
            "+mn-ea" => non_empty(&self.minor_ea, "Noto Sans SC"),
            other => other.to_string(),
        }
    }
}

fn non_empty(s: &str, fallback: &str) -> String {
    if s.trim().is_empty() {
        fallback.to_string()
    } else {
        s.to_string()
    }
}

/// Full 2D affine group transform (`off`/`ext`/`chOff`/`chExt` + `flipH`/`flipV` + `rot`)
/// with exact O(2) orientation tracking so geometry flips accurately while text glyphs stay un-mirrored.
#[derive(Debug, Clone, Copy)]
struct GroupTransform {
    a: f64,
    b: f64,
    c: f64,
    d: f64,
    tx: f64,
    ty: f64,
    rot_deg: f64,
    flip_h: bool,
    flip_v: bool,
}

impl Default for GroupTransform {
    fn default() -> Self {
        Self {
            a: 1.0,
            b: 0.0,
            c: 0.0,
            d: 1.0,
            tx: 0.0,
            ty: 0.0,
            rot_deg: 0.0,
            flip_h: false,
            flip_v: false,
        }
    }
}

impl GroupTransform {
    fn mul_mat(self, o: [f64; 6]) -> [f64; 6] {
        [
            self.a * o[0] + self.c * o[1],
            self.b * o[0] + self.d * o[1],
            self.a * o[2] + self.c * o[3],
            self.b * o[2] + self.d * o[3],
            self.a * o[4] + self.c * o[5] + self.tx,
            self.b * o[4] + self.d * o[5] + self.ty,
        ]
    }

    fn map_point(self, x: f64, y: f64) -> (f64, f64) {
        (
            self.a * x + self.c * y + self.tx,
            self.b * x + self.d * y + self.ty,
        )
    }

    /// Map a child shape's local `(off, ext, rot, flipH, flipV)` into slide-global `(Rect, rot_deg, flip_h, flip_v)`.
    #[allow(clippy::too_many_arguments)]
    fn map_shape(
        self,
        ox: f64,
        oy: f64,
        ex: f64,
        ey: f64,
        child_rot_deg: f64,
        child_flip_h: bool,
        child_flip_v: bool,
    ) -> (Rect, f32, bool, bool) {
        let (cx, cy) = self.map_point(ox + ex * 0.5, oy + ey * 0.5);
        let sx = self.a.hypot(self.b);
        let sy = self.c.hypot(self.d);
        let w = (ex * sx).abs();
        let h = (ey * sy).abs();
        let rect = Rect::new(
            (cx - w * 0.5) as f32,
            (cy - h * 0.5) as f32,
            w as f32,
            h as f32,
        );
        // O(2) homomorphism: R(p_rot) * S(p_fh, p_fv) * R(c_rot) * S(c_fh, c_fv)
        // = R(p_rot +/- c_rot) * S(p_fh ^ c_fh, p_fv ^ c_fv).
        let signed_c_rot = if self.flip_h ^ self.flip_v {
            -child_rot_deg
        } else {
            child_rot_deg
        };
        let eff_rot = normalize_deg(self.rot_deg + signed_c_rot) as f32;
        (
            rect,
            eff_rot,
            self.flip_h ^ child_flip_h,
            self.flip_v ^ child_flip_v,
        )
    }

    /// Compose a nested `<p:grpSp>` or `<p:graphicFrame>` transform onto `self`
    /// in ISO/IEC 29500-1 §20.1.7.6 order: map child space -> flip around center -> rotate clockwise around center.
    #[allow(clippy::too_many_arguments)]
    fn compose(
        self,
        off_x: f64,
        off_y: f64,
        ext_x: f64,
        ext_y: f64,
        ch_off_x: f64,
        ch_off_y: f64,
        ch_ext_x: f64,
        ch_ext_y: f64,
        rot_deg: f64,
        flip_h: bool,
        flip_v: bool,
    ) -> Self {
        let sx = if ch_ext_x.abs() > 1e-6 {
            ext_x / ch_ext_x
        } else {
            1.0
        };
        let sy = if ch_ext_y.abs() > 1e-6 {
            ext_y / ch_ext_y
        } else {
            1.0
        };
        let gcx = off_x + ext_x * 0.5;
        let gcy = off_y + ext_y * 0.5;
        let fx = if flip_h { -1.0 } else { 1.0 };
        let fy = if flip_v { -1.0 } else { 1.0 };
        let (sin_r, cos_r) = rot_deg.to_radians().sin_cos();

        // Linear part: R(rot) * S(fx, fy) * S(sx, sy)
        let lsx = fx * sx;
        let lsy = fy * sy;
        let la = cos_r * lsx;
        let lb = sin_r * lsx;
        let lc = -sin_r * lsy;
        let ld = cos_r * lsy;

        // Translation: map child origin (0,0) through M_map -> shift by -gc -> flip -> rot -> +gc.
        let mx0 = off_x - ch_off_x * sx - gcx;
        let my0 = off_y - ch_off_y * sy - gcy;
        let fmx0 = fx * mx0;
        let fmy0 = fy * my0;
        let ltx = cos_r * fmx0 - sin_r * fmy0 + gcx;
        let lty = sin_r * fmx0 + cos_r * fmy0 + gcy;

        let m = self.mul_mat([la, lb, lc, ld, ltx, lty]);
        let signed_rot = if self.flip_h ^ self.flip_v {
            -rot_deg
        } else {
            rot_deg
        };
        Self {
            a: m[0],
            b: m[1],
            c: m[2],
            d: m[3],
            tx: m[4],
            ty: m[5],
            rot_deg: normalize_deg(self.rot_deg + signed_rot),
            flip_h: self.flip_h ^ flip_h,
            flip_v: self.flip_v ^ flip_v,
        }
    }
}

fn normalize_deg(deg: f64) -> f64 {
    let mut r = deg % 360.0;
    if r > 180.0 {
        r -= 360.0;
    } else if r <= -180.0 {
        r += 360.0;
    }
    if r.abs() < 1e-4 { 0.0 } else { r }
}

fn read_xfrm_orient(xfrm: XmlNode<'_, '_>) -> (f64, bool, bool) {
    let rot = xfrm
        .attribute("rot")
        .and_then(|v| v.parse::<f64>().ok())
        .map(|r| r / 60_000.0)
        .unwrap_or(0.0);
    let fh = matches!(xfrm.attribute("flipH"), Some("1" | "true"));
    let fv = matches!(xfrm.attribute("flipV"), Some("1" | "true"));
    (rot, fh, fv)
}

#[derive(Debug, Clone)]
pub(crate) struct ParsedRel {
    pub id: String,
    pub rel_type: String,
    pub target: String,
    pub external: bool,
}

/// Complete result of loading an existing `.pptx` file.
pub struct LoadedPptx {
    pub inventory: DeckInventory,
    pub resolved: ResolvedDeck,
    pub assets: AssetStore,
}

pub fn read_pptx(
    path: &Path,
    measurer: Option<&mut dyn TextMeasurer>,
) -> Result<LoadedPptx, ReadPptxError> {
    let bytes = read_file_bounded(path, MAX_ZIP_TOTAL_BYTES)?;
    read_pptx_bytes(&bytes, measurer)
}

pub fn read_pptx_bytes(
    bytes: &[u8],
    mut measurer: Option<&mut dyn TextMeasurer>,
) -> Result<LoadedPptx, ReadPptxError> {
    if bytes.starts_with(OLE2_MAGIC) {
        return Err(ReadPptxError::EncryptedOrLegacyBinary);
    }
    let mut archive = ZipArchive::new(Cursor::new(bytes))?;
    let mut budget = ZipBudget::standard();
    let parts = scan_archive_names(&mut archive)?;

    let pres_xml = read_req_xml(&mut archive, "ppt/presentation.xml", &mut budget)?;
    let pres_rels_xml = read_req_xml(&mut archive, "ppt/_rels/presentation.xml.rels", &mut budget)?;
    let pres_doc = parse_doc(&pres_xml, "ppt/presentation.xml")?;
    let pres_rels = parse_rels(&pres_rels_xml, "ppt/_rels/presentation.xml.rels")?;

    let (width_pt, height_pt) = pres_doc
        .descendants()
        .find(|n| n.tag_name().name() == "sldSz")
        .map(|n| {
            let cx = n
                .attribute("cx")
                .and_then(|v| v.parse::<i64>().ok())
                .unwrap_or(12_192_000);
            let cy = n
                .attribute("cy")
                .and_then(|v| v.parse::<i64>().ok())
                .unwrap_or(6_858_000);
            (emu_to_pt(cx).max(1.0), emu_to_pt(cy).max(1.0))
        })
        .unwrap_or((960.0, 540.0));
    let canvas = Canvas::from_dimensions(width_pt, height_pt);

    let mut theme_ctx = ThemeContext::default();
    if let Some(theme_part) = parts
        .iter()
        .find(|p| p.starts_with("ppt/theme/theme") && p.ends_with(".xml"))
        && let Ok(txml) = read_zip_xml(&mut archive, theme_part, &mut budget)
        && let Ok(tdoc) = parse_doc(&txml, theme_part)
    {
        parse_theme(&tdoc, &mut theme_ctx);
    }
    if let Some(master_part) = parts
        .iter()
        .find(|p| p.starts_with("ppt/slideMasters/slideMaster") && p.ends_with(".xml"))
        && let Ok(mxml) = read_zip_xml(&mut archive, master_part, &mut budget)
        && let Ok(mdoc) = parse_doc(&mxml, master_part)
        && let Some(cmap) = mdoc.descendants().find(|n| n.tag_name().name() == "clrMap")
    {
        for a in cmap.attributes() {
            theme_ctx
                .clr_map
                .insert(a.name().to_string(), a.value().to_string());
        }
    }

    let mut layouts = Vec::new();
    for p in &parts {
        if p.starts_with("ppt/slideLayouts/slideLayout")
            && p.ends_with(".xml")
            && let Ok(lxml) = read_zip_xml(&mut archive, p, &mut budget)
            && let Ok(ldoc) = parse_doc(&lxml, p)
        {
            let name = ldoc
                .descendants()
                .find(|n| n.tag_name().name() == "cSld")
                .and_then(|n| n.attribute("name"))
                .unwrap_or("Layout")
                .to_string();
            layouts.push(LayoutInfo {
                part: p.clone(),
                name,
            });
        }
    }

    let rel_map: HashMap<&str, &ParsedRel> = pres_rels.iter().map(|r| (r.id.as_str(), r)).collect();
    let mut slide_targets: Vec<String> = Vec::new();
    for n in pres_doc
        .descendants()
        .filter(|n| n.tag_name().name() == "sldId")
    {
        if let Some(rid) = attr_ns_id(n)
            && let Some(rel) = rel_map.get(rid)
            && !rel.external
            && let Ok(resolved_part) = resolve_opc_target("ppt/presentation.xml", &rel.target)
        {
            slide_targets.push(resolved_part);
        }
    }

    let mut theme = Theme::default();
    if !theme_ctx.minor_latin.is_empty() {
        theme.latin_font = theme_ctx.minor_latin.clone();
    }
    if !theme_ctx.minor_ea.is_empty() {
        theme.ea_font = theme_ctx.minor_ea.clone();
    }
    if let Some(bg) = theme_ctx.resolve_scheme("bg1") {
        theme.background = bg;
    }
    if let Some(bg2) = theme_ctx.resolve_scheme("bg2") {
        theme.surface = bg2;
    }
    if let Some(tx) = theme_ctx.resolve_scheme("tx1") {
        theme.text_primary = tx;
    }
    if let Some(tx2) = theme_ctx.resolve_scheme("tx2") {
        theme.text_muted = tx2;
    }
    if let Some(ac) = theme_ctx.resolve_scheme("accent1") {
        theme.accent = ac;
    }

    if let Some(m) = measurer.as_deref_mut() {
        m.reset_usage();
    }

    let table_styles_xml = if parts.iter().any(|p| p == "ppt/tableStyles.xml") {
        read_zip_xml(&mut archive, "ppt/tableStyles.xml", &mut budget).ok()
    } else {
        None
    };
    let default_table_styles = table_styles_xml
        .as_deref()
        .and_then(|xml| parse_doc(xml, "ppt/tableStyles.xml").ok())
        .map(|doc| parse_table_styles_doc(&doc, &theme_ctx))
        .unwrap_or_default();

    let mut assets = AssetStore::new();
    let mut fonts_referenced: BTreeSet<String> = BTreeSet::new();
    let mut resolved_slides = Vec::with_capacity(slide_targets.len());
    let mut inv_slides = Vec::with_capacity(slide_targets.len());

    for (idx, slide_part) in slide_targets.iter().enumerate() {
        let sxml = read_req_xml(&mut archive, slide_part, &mut budget)?;
        let sdoc = parse_doc(&sxml, slide_part)?;
        let srels_path = rels_path_for_part(slide_part);
        let srels = if let Ok(rxml) = read_zip_xml(&mut archive, &srels_path, &mut budget) {
            parse_rels(&rxml, &srels_path).unwrap_or_default()
        } else {
            Vec::new()
        };
        let srel_map: HashMap<String, ParsedRel> =
            srels.into_iter().map(|r| (r.id.clone(), r)).collect();

        let layout_part = srel_map.values().find_map(|r| {
            if !r.external && r.rel_type.ends_with("/slideLayout") {
                resolve_opc_target(slide_part, &r.target).ok()
            } else {
                None
            }
        });
        let notes = srel_map.values().find_map(|r| {
            if !r.external && r.rel_type.ends_with("/notesSlide") {
                let np = resolve_opc_target(slide_part, &r.target).ok()?;
                let nxml = read_zip_xml(&mut archive, &np, &mut budget).ok()?;
                let ndoc = parse_doc(&nxml, &np).ok()?;
                let txt = extract_notes_text(&ndoc);
                if txt.trim().is_empty() {
                    None
                } else {
                    Some(txt)
                }
            } else {
                None
            }
        });

        let hidden = sdoc.root_element().attribute("show") == Some("0");
        let sname = sdoc
            .descendants()
            .find(|n| n.tag_name().name() == "cSld")
            .and_then(|n| n.attribute("name"))
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("slide-{}", idx + 1));

        let (slide_theme_ctx, has_clr_ovr) = if let Some(ovr) = sdoc
            .descendants()
            .find(|n| n.tag_name().name() == "overrideClrMapping")
        {
            let mut cloned = theme_ctx.clone();
            for a in ovr.attributes() {
                cloned
                    .clr_map
                    .insert(a.name().to_string(), a.value().to_string());
            }
            (cloned, true)
        } else {
            (theme_ctx.clone(), false)
        };
        let slide_table_styles_owned = if has_clr_ovr {
            table_styles_xml
                .as_deref()
                .and_then(|xml| parse_doc(xml, "ppt/tableStyles.xml").ok())
                .map(|doc| parse_table_styles_doc(&doc, &slide_theme_ctx))
        } else {
            None
        };
        let slide_table_styles = slide_table_styles_owned
            .as_ref()
            .unwrap_or(&default_table_styles);

        let background = sdoc
            .descendants()
            .find(|n| n.tag_name().name() == "bgPr")
            .and_then(|bgpr| parse_fill(bgpr, &slide_theme_ctx))
            .unwrap_or_else(|| Fill::Solid(HexColor::from("#FFFFFF")));

        let mut nodes = Vec::new();
        let mut shapes_inv = Vec::new();
        let mut tables_inv = Vec::new();
        let mut charts_inv = Vec::new();
        let mut images_inv = Vec::new();
        let mut tree_order = 0usize;

        if let Some(sp_tree) = sdoc.descendants().find(|n| n.tag_name().name() == "spTree") {
            let mut parse_ctx = SlideParseCtx {
                slide_id: format!("slide-{}", idx + 1),
                slide_part: slide_part.clone(),
                canvas,
                theme: &theme,
                theme_ctx: &slide_theme_ctx,
                table_styles: slide_table_styles,
                srel_map: &srel_map,
                archive: &mut archive,
                budget: &mut budget,
                assets: &mut assets,
                measurer: measurer.as_deref_mut(),
                fonts_referenced: &mut fonts_referenced,
                nodes: &mut nodes,
                shapes_inv: &mut shapes_inv,
                tables_inv: &mut tables_inv,
                charts_inv: &mut charts_inv,
                images_inv: &mut images_inv,
                tree_order: &mut tree_order,
                diagram_depth: 0,
            };
            walk_shape_container(sp_tree, GroupTransform::default(), &mut parse_ctx);
        }

        // Promote textless rectangular card backing shapes that sit behind and enclose
        // foreground content nodes to `ResolvedContent::Container`, matching Layout IR
        // semantics so card panels are not double-counted in foreground density checks
        // while keeping their fill/border/radius identical for rendering and contrast.
        let mut promote_indices = Vec::new();
        for (i, n) in nodes.iter().enumerate() {
            if n.style.custom_path.is_some() {
                continue;
            }
            let Some(shape) = (match &n.content {
                ResolvedContent::Decor {
                    role: DecorRole::Accent,
                    shape: s @ (DecorShape::Rect | DecorShape::RoundRect),
                    label: None,
                    svg_key: None,
                    ..
                } => Some(*s),
                _ => None,
            }) else {
                continue;
            };
            let n_area = n.rect.area();
            if n_area < 400.0 {
                continue;
            }
            let encloses_content = nodes.iter().enumerate().any(|(j, other)| {
                if j == i || (other.z_index, other.tree_order) <= (n.z_index, n.tree_order) {
                    return false;
                }
                if other.is_background() || matches!(other.content, ResolvedContent::Container) {
                    return false;
                }
                let o_area = other.rect.area();
                if o_area <= 0.0 || o_area >= n_area * 0.95 {
                    return false;
                }
                n.rect
                    .intersect(&other.rect)
                    .is_some_and(|inter| inter.area() >= o_area * 0.85)
            });
            if encloses_content {
                promote_indices.push((i, shape));
            }
        }
        for (i, shape) in promote_indices {
            if let Some(n) = nodes.get_mut(i) {
                if shape == DecorShape::RoundRect && n.style.radius_pt <= 0.0 {
                    n.style.radius_pt = 8.0;
                }
                n.content = ResolvedContent::Container;
            }
        }

        let safe_rect = Edges {
            top: 24.0,
            right: 24.0,
            bottom: 24.0,
            left: 24.0,
        }
        .inset_rect(canvas.rect());

        inv_slides.push(SlideInventory {
            index: idx,
            slide_number: idx + 1,
            part: slide_part.clone(),
            name: sname.clone(),
            layout_part: layout_part.clone(),
            hidden,
            notes: notes.clone(),
            shapes: shapes_inv,
            tables: tables_inv,
            charts: charts_inv,
            images: images_inv,
        });

        resolved_slides.push(ResolvedSlide {
            id: format!("slide-{}", idx + 1),
            index: idx,
            title: Some(sname),
            layout_name: layout_part,
            background,
            pattern: None,
            safe_rect,
            notes,
            transition: None,
            hidden,
            nodes,
            connectors: Vec::new(),
        });
    }

    let media_parts: Vec<String> = parts
        .into_iter()
        .filter(|p| p.starts_with("ppt/media/"))
        .collect();

    let (effective_fonts, missing_glyphs) = match measurer {
        Some(m) => (m.effective_fonts(), m.missing_glyphs()),
        None => (Vec::new(), Vec::new()),
    };

    let inventory = DeckInventory {
        canvas_width_pt: round2(width_pt),
        canvas_height_pt: round2(height_pt),
        slide_count: inv_slides.len(),
        layouts,
        fonts_referenced: fonts_referenced.into_iter().collect(),
        media_parts,
        slides: inv_slides,
    };

    let resolved = ResolvedDeck {
        schema_version: crate::ir::IR_SCHEMA_VERSION.to_string(),
        locale: "zh-CN".to_string(),
        title: "Imported PPTX".to_string(),
        canvas,
        theme,
        line_spacing_mode: LineSpacingMode::ExactPt,
        slides: resolved_slides,
        effective_fonts,
        missing_glyphs,
    };

    Ok(LoadedPptx {
        inventory,
        resolved,
        assets,
    })
}

/// Format a `DeckInventory` as concise readable Markdown (replaces `markitdown` / `slide_text.py`).
pub fn format_inventory_markdown(inv: &DeckInventory) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "# Presentation ({} slides, {:.0} × {:.0} pt)\n\n",
        inv.slide_count, inv.canvas_width_pt, inv.canvas_height_pt
    ));
    if !inv.fonts_referenced.is_empty() {
        out.push_str(&format!("Fonts: {}\n\n", inv.fonts_referenced.join(", ")));
    }
    for s in &inv.slides {
        out.push_str(&format!(
            "## Slide {}: {}{}\n\n",
            s.slide_number,
            s.name,
            if s.hidden { " *(hidden)*" } else { "" }
        ));
        for sh in &s.shapes {
            if sh.text.trim().is_empty() {
                continue;
            }
            for p in &sh.paragraphs {
                if !p.trim().is_empty() {
                    out.push_str(&format!("- {}\n", p.trim()));
                }
            }
        }
        for t in &s.tables {
            if t.data.is_empty() {
                continue;
            }
            out.push('\n');
            for (ri, row) in t.data.iter().enumerate() {
                out.push_str("| ");
                out.push_str(&row.join(" | "));
                out.push_str(" |\n");
                if ri == 0 {
                    out.push_str("| ");
                    out.push_str(&vec!["---"; row.len().max(1)].join(" | "));
                    out.push_str(" |\n");
                }
            }
            out.push('\n');
        }
        for c in &s.charts {
            out.push_str(&format!(
                "- [Chart ({}) {}]: categories={:?}, series={}\n",
                c.kind,
                c.title,
                c.categories,
                c.series
                    .iter()
                    .map(|sr| format!("{}={:?}", sr.name, sr.values))
                    .collect::<Vec<_>>()
                    .join("; ")
            ));
        }
        for img in &s.images {
            out.push_str(&format!(
                "- [Image {}]: {}\n",
                img.name,
                img.alt.as_deref().unwrap_or(&img.part)
            ));
        }
        if let Some(notes) = &s.notes {
            out.push_str(&format!("\n> Notes: {}\n", notes.replace('\n', " ")));
        }
        out.push('\n');
    }
    out
}

struct SlideParseCtx<'a, 'm, R: Read + Seek> {
    slide_id: String,
    slide_part: String,
    canvas: Canvas,
    theme: &'a Theme,
    theme_ctx: &'a ThemeContext,
    table_styles: &'a TableStyleBook,
    srel_map: &'a HashMap<String, ParsedRel>,
    archive: &'a mut ZipArchive<R>,
    budget: &'a mut ZipBudget,
    assets: &'a mut AssetStore,
    measurer: Option<&'a mut (dyn TextMeasurer + 'm)>,
    fonts_referenced: &'a mut BTreeSet<String>,
    nodes: &'a mut Vec<ResolvedNode>,
    shapes_inv: &'a mut Vec<ShapeInventory>,
    tables_inv: &'a mut Vec<TableInventory>,
    charts_inv: &'a mut Vec<ChartInventory>,
    images_inv: &'a mut Vec<ImageInventory>,
    tree_order: &'a mut usize,
    diagram_depth: u8,
}

fn walk_shape_container<R: Read + Seek>(
    container: XmlNode<'_, '_>,
    gtf: GroupTransform,
    ctx: &mut SlideParseCtx<'_, '_, R>,
) {
    for child in container.children().filter(|n| n.is_element()) {
        match child.tag_name().name() {
            "grpSp" => {
                let next_tf = child
                    .children()
                    .find(|n| n.tag_name().name() == "grpSpPr")
                    .and_then(|gp| gp.children().find(|n| n.tag_name().name() == "xfrm"))
                    .map(|xf| {
                        let (ox, oy) = read_off(xf);
                        let (ex, ey) = read_ext(xf);
                        let (cox, coy) = xf
                            .children()
                            .find(|n| n.tag_name().name() == "chOff")
                            .map(read_xy_node)
                            .unwrap_or((0.0, 0.0));
                        let (cex, cey) = xf
                            .children()
                            .find(|n| n.tag_name().name() == "chExt")
                            .map(read_cxcy_node)
                            .unwrap_or((ex, ey));
                        let (rot, fh, fv) = read_xfrm_orient(xf);
                        gtf.compose(ox, oy, ex, ey, cox, coy, cex, cey, rot, fh, fv)
                    })
                    .unwrap_or(gtf);
                walk_shape_container(child, next_tf, ctx);
            }
            "AlternateContent" => {
                // Prefer `<mc:Fallback>` when `<mc:Choice>` wraps unsupported extensions (e.g. chartEx),
                // otherwise walk whichever branch holds supported shape/table/chart/diagram content.
                let choice = child.children().find(|n| n.tag_name().name() == "Choice");
                let fallback = child.children().find(|n| n.tag_name().name() == "Fallback");
                let choice_supported = choice.is_some_and(|ch| {
                    !ch.descendants().any(|d| d.tag_name().name() == "chartEx")
                        && ch.descendants().any(|d| {
                            matches!(
                                d.tag_name().name(),
                                "sp" | "grpSp" | "pic" | "cxnSp" | "tbl" | "chart" | "relIds"
                            )
                        })
                });
                if choice_supported && let Some(ch) = choice {
                    walk_shape_container(ch, gtf, ctx);
                } else if let Some(fb) = fallback {
                    walk_shape_container(fb, gtf, ctx);
                } else if let Some(ch) = choice {
                    walk_shape_container(ch, gtf, ctx);
                }
            }
            "sp" => parse_sp(child, gtf, ctx),
            "pic" => parse_pic(child, gtf, ctx),
            "graphicFrame" => parse_graphic_frame(child, gtf, ctx),
            "cxnSp" => parse_cxn(child, gtf, ctx),
            _ => {}
        }
    }
}

fn parse_sp<R: Read + Seek>(
    sp: XmlNode<'_, '_>,
    gtf: GroupTransform,
    ctx: &mut SlideParseCtx<'_, '_, R>,
) {
    let (id, name, _descr, ph_type) = read_nv_pr(sp, "nvSpPr");
    let Some(sp_pr) = sp.children().find(|n| n.tag_name().name() == "spPr") else {
        return;
    };
    let Some(xfrm) = sp_pr.children().find(|n| n.tag_name().name() == "xfrm") else {
        return;
    };
    let (ox, oy) = read_off(xfrm);
    let (ex, ey) = read_ext(xfrm);
    let (mut c_rot, c_fh, c_fv) = read_xfrm_orient(xfrm);
    if c_rot.abs() < 1e-4
        && let Some(tx_xf) = sp.children().find(|n| n.tag_name().name() == "txXfrm")
    {
        let (tr, _, _) = read_xfrm_orient(tx_xf);
        if tr.abs() > 1e-4 {
            c_rot = tr;
        }
    }
    let (rect, rotation_deg, flip_h, flip_v) = gtf.map_shape(ox, oy, ex, ey, c_rot, c_fh, c_fv);
    if rect.width <= 0.0 && rect.height <= 0.0 {
        return;
    }

    let custom_path = parse_custom_geom(sp_pr, ex, ey);
    let (shape, radius_pt) = parse_preset_geom(sp_pr, rect);
    let mut fill = parse_fill(sp_pr, ctx.theme_ctx);
    let sp_style = sp.children().find(|n| n.tag_name().name() == "style");
    let explicit_no_fill = sp_pr.children().any(|n| n.tag_name().name() == "noFill");
    if fill.is_none()
        && !explicit_no_fill
        && let Some(st) = sp_style
        && let Some(fr) = st.children().find(|n| n.tag_name().name() == "fillRef")
        && fr.attribute("idx").is_some_and(|v| v != "0")
        && let Some(c) = parse_color_node(fr, ctx.theme_ctx)
    {
        fill = Some(Fill::Solid(c));
    }
    let has_explicit_ln = sp_pr.children().any(|n| n.tag_name().name() == "ln");
    let mut stroke = sp_pr
        .children()
        .find(|n| n.tag_name().name() == "ln")
        .and_then(|ln| parse_stroke(ln, ctx.theme_ctx));
    if stroke.is_none()
        && !has_explicit_ln
        && fill.is_some()
        && let Some(st) = sp_style
        && let Some(lr) = st.children().find(|n| n.tag_name().name() == "lnRef")
        && lr.attribute("idx").is_some_and(|v| v != "0")
        && let Some(c) = parse_color_node(lr, ctx.theme_ctx)
    {
        stroke = Some(Stroke {
            color: c,
            width_pt: 0.75,
            dashed: false,
        });
    }

    let tx_body = sp.children().find(|n| n.tag_name().name() == "txBody");
    let mut padding = Edges {
        left: 7.2,
        right: 7.2,
        top: 3.6,
        bottom: 3.6,
    };
    let mut wrap = TextWrap::Word;
    let mut valign = VerticalAlign::Top;
    let mut paragraphs: Vec<String> = Vec::new();
    let mut bullet_items: Vec<BulletItem> = Vec::new();
    let mut has_bullets = false;
    let mut all_runs: Vec<TextRun> = Vec::new();
    let mut base_style = TextStyle {
        size_pt: match ph_type.as_deref() {
            Some("title") | Some("ctrTitle") => 32.0,
            Some("subTitle") => 18.0,
            _ => 14.0,
        },
        line_height: 1.3,
        ..TextStyle::default()
    };
    let mut first_font_sz: Option<f32> = None;
    let mut first_color: Option<HexColor> = None;
    let mut pending_spc_pts: Option<f32> = None;
    let mut pending_spc_pct: Option<f32> = None;
    let mut first_marker = BulletMarker::None;
    let mut item_gap_pt = 4.0f32;
    let mut indent_pt = 16.0f32;

    if let Some(tb) = tx_body {
        if let Some(bp) = tb.children().find(|n| n.tag_name().name() == "bodyPr") {
            if let Some(v) = bp.attribute("lIns").and_then(|s| s.parse::<i64>().ok()) {
                padding.left = emu_to_pt(v);
            }
            if let Some(v) = bp.attribute("rIns").and_then(|s| s.parse::<i64>().ok()) {
                padding.right = emu_to_pt(v);
            }
            if let Some(v) = bp.attribute("tIns").and_then(|s| s.parse::<i64>().ok()) {
                padding.top = emu_to_pt(v);
            }
            if let Some(v) = bp.attribute("bIns").and_then(|s| s.parse::<i64>().ok()) {
                padding.bottom = emu_to_pt(v);
            }
            if bp.attribute("wrap") == Some("none") {
                wrap = TextWrap::None;
            }
            valign = match bp.attribute("anchor") {
                Some("ctr") => VerticalAlign::Middle,
                Some("b") => VerticalAlign::Bottom,
                _ => VerticalAlign::Top,
            };
        }

        for (pi, p) in tb
            .children()
            .filter(|n| n.tag_name().name() == "p")
            .enumerate()
        {
            let mut p_level = 0u8;
            let mut p_marker: Option<BulletMarker> = None;
            if let Some(ppr) = p.children().find(|n| n.tag_name().name() == "pPr") {
                if pi == 0 {
                    base_style.align = match ppr.attribute("algn") {
                        Some("ctr") => TextAlign::Center,
                        Some("r") => TextAlign::Right,
                        Some("l") => TextAlign::Left,
                        _ if ppr.attribute("rtl") == Some("1") => TextAlign::Right,
                        _ => TextAlign::Left,
                    };
                }
                if let Some(lvl) = ppr.attribute("lvl").and_then(|s| s.parse::<u8>().ok()) {
                    p_level = lvl.min(8);
                }
                if let Some(mar) = ppr.attribute("marL").and_then(|s| s.parse::<i64>().ok()) {
                    let mpt = emu_to_pt(mar);
                    if mpt > 4.0 && p_level == 0 {
                        indent_pt = mpt;
                    }
                }
                if let Some(ln_spc) = ppr.children().find(|n| n.tag_name().name() == "lnSpc") {
                    if let Some(pts) = ln_spc
                        .children()
                        .find(|n| n.tag_name().name() == "spcPts")
                        .and_then(|n| n.attribute("val"))
                        .and_then(|v| v.parse::<f32>().ok())
                    {
                        pending_spc_pts.get_or_insert(pts);
                    } else if let Some(pct) = ln_spc
                        .children()
                        .find(|n| n.tag_name().name() == "spcPct")
                        .and_then(|n| n.attribute("val"))
                        .and_then(|v| v.parse::<f32>().ok())
                    {
                        pending_spc_pct.get_or_insert(pct);
                    }
                }
                if let Some(spc_aft) = ppr
                    .children()
                    .find(|n| n.tag_name().name() == "spcAft")
                    .and_then(|n| n.children().find(|c| c.tag_name().name() == "spcPts"))
                    .and_then(|n| n.attribute("val"))
                    .and_then(|v| v.parse::<f32>().ok())
                {
                    item_gap_pt = (spc_aft / 100.0).max(0.0);
                }
                if let Some(bc) = ppr.children().find(|n| n.tag_name().name() == "buChar") {
                    has_bullets = true;
                    p_marker = Some(match bc.attribute("char") {
                        Some("–") | Some("-") => BulletMarker::Dash,
                        Some("✓") => BulletMarker::Check,
                        _ => BulletMarker::Disc,
                    });
                } else if ppr.children().any(|n| n.tag_name().name() == "buAutoNum") {
                    has_bullets = true;
                    p_marker = Some(BulletMarker::Numbered);
                } else if ppr.children().any(|n| n.tag_name().name() == "buNone") {
                    p_marker = Some(BulletMarker::None);
                }
            }
            if first_marker == BulletMarker::None
                && let Some(pm) = p_marker
            {
                first_marker = pm;
            }

            let mut p_text = String::new();
            let mut p_runs = Vec::new();
            for r in p.children().filter(|n| n.is_element()) {
                match r.tag_name().name() {
                    "br" => {
                        p_text.push('\n');
                        continue;
                    }
                    "oMath" | "oMathPara" | "m" | "AlternateContent" => {
                        let math_src = if r.tag_name().name() == "AlternateContent" {
                            r.descendants()
                                .find(|n| matches!(n.tag_name().name(), "oMathPara" | "oMath"))
                        } else {
                            Some(r)
                        };
                        if let Some(mnode) = math_src {
                            let mt = extract_omml_text(mnode);
                            if !mt.is_empty() {
                                p_text.push_str(&mt);
                                p_runs.push(TextRun {
                                    text: mt,
                                    italic: Some(true),
                                    ..Default::default()
                                });
                            }
                        } else if r.tag_name().name() == "AlternateContent"
                            && let Some(fb) =
                                r.children().find(|n| n.tag_name().name() == "Fallback")
                        {
                            let ft: String = fb
                                .descendants()
                                .filter(|n| n.tag_name().name() == "t")
                                .filter_map(|n| n.text())
                                .collect();
                            if !ft.is_empty() {
                                p_text.push_str(&ft);
                                p_runs.push(TextRun {
                                    text: ft,
                                    ..Default::default()
                                });
                            }
                        }
                        continue;
                    }
                    "r" | "fld" => {}
                    _ => continue,
                }
                let t = r
                    .children()
                    .find(|n| n.tag_name().name() == "t")
                    .and_then(|n| n.text())
                    .unwrap_or("");
                p_text.push_str(t);
                let mut tr = TextRun {
                    text: t.to_string(),
                    ..Default::default()
                };
                if let Some(rpr) = r.children().find(|n| n.tag_name().name() == "rPr") {
                    if let Some(sz) = rpr.attribute("sz").and_then(|v| v.parse::<f32>().ok()) {
                        let pt = sz / 100.0;
                        tr.size_pt = Some(pt);
                        if first_font_sz.is_none() {
                            first_font_sz = Some(pt);
                            base_style.size_pt = pt;
                        }
                    }
                    if rpr.attribute("b") == Some("1") {
                        tr.bold = Some(true);
                        if pi == 0 && p_runs.is_empty() {
                            base_style.weight = FontWeight::Bold;
                        }
                    }
                    if rpr.attribute("i") == Some("1") {
                        tr.italic = Some(true);
                    }
                    if rpr.attribute("u").is_some_and(|v| v != "none") {
                        tr.underline = Some(true);
                    }
                    if rpr.attribute("strike").is_some_and(|v| v != "noStrike") {
                        tr.strikethrough = Some(true);
                    }
                    if let Some(hl) = rpr.children().find(|n| n.tag_name().name() == "highlight")
                        && let Some(c) = parse_color_node(hl, ctx.theme_ctx)
                    {
                        tr.highlight = Some(c);
                    }
                    if let Some(Fill::Solid(c)) = parse_fill(rpr, ctx.theme_ctx) {
                        if first_color.is_none() {
                            first_color = Some(c.clone());
                            base_style.color = Some(c.clone());
                        }
                        tr.color = Some(c);
                    }
                    if let Some(lat) = rpr
                        .children()
                        .find(|n| n.tag_name().name() == "latin")
                        .and_then(|n| n.attribute("typeface"))
                    {
                        let rf = ctx.theme_ctx.resolve_font(lat);
                        ctx.fonts_referenced.insert(rf.clone());
                        tr.font_family = Some(rf);
                    }
                    if let Some(ea) = rpr
                        .children()
                        .find(|n| n.tag_name().name() == "ea")
                        .and_then(|n| n.attribute("typeface"))
                    {
                        let rf = ctx.theme_ctx.resolve_font(ea);
                        ctx.fonts_referenced.insert(rf.clone());
                        tr.ea_font_family = Some(rf);
                    }
                }
                p_runs.push(tr);
            }

            if pi > 0 {
                all_runs.push(TextRun {
                    text: "\n".to_string(),
                    ..Default::default()
                });
            }
            all_runs.extend(p_runs.iter().cloned());
            bullet_items.push(BulletItem::Rich(RichBulletItem {
                text: p_text.clone(),
                runs: p_runs,
                level: p_level,
                marker: p_marker,
            }));
            paragraphs.push(p_text);
        }
    }

    if let Some(pts) = pending_spc_pts {
        base_style.line_height = ((pts / 100.0) / base_style.size_pt.max(1.0)).clamp(0.85, 3.0);
    } else if let Some(pct) = pending_spc_pct {
        base_style.line_height = ((pct / 100_000.0) * 1.22).clamp(0.9, 3.0);
    }
    base_style.wrap = wrap;
    base_style.valign = valign;
    let joined_text = paragraphs.join("\n");
    let has_text = !joined_text.trim().is_empty();
    let area_ratio = rect.area() / ctx.canvas.rect().area().max(1.0);
    let is_bg = !has_text
        && (area_ratio >= 0.80
            || (rect.width >= ctx.canvas.width_pt * 0.95 && rect.height <= 40.0)
            || (rect.height >= ctx.canvas.height_pt * 0.95 && rect.width <= 40.0));

    let content_rect = padding.inset_rect(rect);
    let node_id = if name.is_empty() {
        format!("shape-{id}")
    } else {
        name.clone()
    };

    let ph_type_lc = ph_type.as_deref().map(str::to_ascii_lowercase);

    if has_text {
        ctx.shapes_inv.push(ShapeInventory {
            id,
            name: node_id.clone(),
            placeholder: ph_type,
            x_pt: round2(rect.x),
            y_pt: round2(rect.y),
            width_pt: round2(rect.width),
            height_pt: round2(rect.height),
            font_size_pt: Some(round2(base_style.size_pt)),
            color: first_color.as_ref().map(|c| c.as_str().to_string()),
            text: joined_text.clone(),
            paragraphs: paragraphs.clone(),
        });
    }

    let mut text_slots = Vec::new();
    let mut visual_rect = rect;
    let (content, is_bg_node) = if has_text && has_bullets {
        let m = if let Some(meas) = ctx.measurer.as_deref_mut() {
            let (tm, ih) = measure_bullet_list(
                meas,
                &bullet_items,
                first_marker,
                item_gap_pt,
                indent_pt,
                &base_style,
                ctx.theme,
                Some(content_rect.width.max(1.0)),
                true,
                Some((&ctx.slide_id, &node_id)),
            );
            (tm, ih)
        } else {
            (
                Default::default(),
                vec![base_style.size_pt * base_style.line_height; bullet_items.len()],
            )
        };
        let (tm, ih) = m;
        let style_font_color = if fill.is_some() && base_style.color.is_none() {
            sp_style
                .and_then(|st| st.children().find(|n| n.tag_name().name() == "fontRef"))
                .and_then(|fr| parse_color_node(fr, ctx.theme_ctx))
        } else {
            None
        };
        let base_fg = base_style
            .color
            .clone()
            .or(style_font_color.clone())
            .unwrap_or_else(|| ctx.theme.text_primary.clone());
        if base_style.color.is_none() && style_font_color.is_some() {
            base_style.color = Some(base_fg.clone());
        }
        let (fg, extra_fg_samples, min_run_size_pt) = resolve_runs_contrast(
            bullet_items.iter().flat_map(|it| it.runs().iter()),
            &base_style,
            &base_fg,
        );
        if tm.height_pt > content_rect.height + 0.5 {
            visual_rect.height = (content_rect.y + tm.height_pt) - rect.y;
        }
        text_slots.push(MeasuredTextSlot {
            role: "bullet".to_string(),
            style: base_style.clone(),
            slot_rect: content_rect,
            box_width_pt: content_rect.width,
            box_height_pt: content_rect.height,
            measured: tm.clone(),
            parity_overflow_pt: 0.0,
            check_vertical_overflow: true,
            check_horizontal_overflow: true,
            effective_fg: fg,
            extra_fg_samples,
            min_run_size_pt,
            local_bg: None,
        });
        (
            ResolvedContent::BulletList {
                items: bullet_items,
                marker: first_marker,
                item_gap_pt,
                indent_pt,
                style: base_style,
                item_heights_pt: ih,
                resolved_latin: tm.resolved_latin,
                resolved_ea: tm.resolved_ea,
            },
            false,
        )
    } else if has_text {
        let tm = if let Some(meas) = ctx.measurer.as_deref_mut() {
            meas.measure_runs(
                &all_runs,
                &base_style,
                ctx.theme,
                Some(content_rect.width.max(1.0)),
                true,
                Some((&ctx.slide_id, &node_id)),
            )
        } else {
            Default::default()
        };
        let style_font_color = if fill.is_some() && base_style.color.is_none() {
            sp_style
                .and_then(|st| st.children().find(|n| n.tag_name().name() == "fontRef"))
                .and_then(|fr| parse_color_node(fr, ctx.theme_ctx))
        } else {
            None
        };
        let base_fg = base_style
            .color
            .clone()
            .or(style_font_color.clone())
            .unwrap_or_else(|| ctx.theme.text_primary.clone());
        if base_style.color.is_none() && style_font_color.is_some() {
            base_style.color = Some(base_fg.clone());
        }
        let (fg, extra_fg_samples, min_run_size_pt) =
            resolve_runs_contrast(&all_runs, &base_style, &base_fg);
        if tm.height_pt > content_rect.height + 0.5 {
            visual_rect.height = (content_rect.y + tm.height_pt) - rect.y;
        }
        let name_lc = node_id.to_ascii_lowercase();
        let role_str = match ph_type_lc.as_deref() {
            Some("title" | "ctrtitle") => "title",
            Some("subtitle") => "subtitle",
            Some("ftr" | "sldnum" | "dt") => "footnote",
            _ if base_style.size_pt >= 24.0 => "title",
            _ if name_lc.contains("footnote")
                || name_lc.contains("footer")
                || name_lc.contains("slide-num")
                || name_lc.contains("slide_num")
                || name_lc.contains("page-num")
                || name_lc.contains("pagenum") =>
            {
                "footnote"
            }
            _ if name_lc.contains("caption") => "caption",
            _ if name_lc.contains("badge") || name_lc.contains("pill") => "badge",
            _ => "body",
        };
        text_slots.push(MeasuredTextSlot {
            role: role_str.to_string(),
            style: base_style.clone(),
            slot_rect: content_rect,
            box_width_pt: content_rect.width,
            box_height_pt: content_rect.height,
            measured: tm.clone(),
            parity_overflow_pt: 0.0,
            check_vertical_overflow: true,
            check_horizontal_overflow: true,
            effective_fg: fg,
            extra_fg_samples,
            min_run_size_pt,
            local_bg: None,
        });
        let is_labeled_non_rect = !matches!(shape, DecorShape::Rect | DecorShape::RoundRect)
            && paragraphs.len() <= 2
            && all_runs.iter().all(|r| r.link.is_none());
        if is_labeled_non_rect {
            (
                ResolvedContent::Decor {
                    role: DecorRole::Accent,
                    shape,
                    label: Some(joined_text),
                    style: Some(base_style),
                    resolved_latin: Some(tm.resolved_latin),
                    resolved_ea: Some(tm.resolved_ea),
                    svg_key: None,
                },
                false,
            )
        } else {
            (
                ResolvedContent::Text {
                    role: if base_style.size_pt >= 24.0 {
                        TextRole::Title
                    } else {
                        TextRole::Body
                    },
                    text: joined_text,
                    runs: all_runs,
                    style: base_style,
                    resolved_latin: tm.resolved_latin,
                    resolved_ea: tm.resolved_ea,
                },
                false,
            )
        }
    } else {
        (
            ResolvedContent::Decor {
                role: if is_bg {
                    DecorRole::Background
                } else {
                    DecorRole::Accent
                },
                shape,
                label: None,
                style: None,
                resolved_latin: None,
                resolved_ea: None,
                svg_key: None,
            },
            is_bg,
        )
    };

    let order = *ctx.tree_order;
    *ctx.tree_order += 1;
    let unique_id = ensure_unique_node_id(&node_id, id, order, ctx.nodes);
    ctx.nodes.push(ResolvedNode {
        id: unique_id,
        parent_id: None,
        ancestors: Vec::new(),
        tree_order: order,
        z_index: order as i32,
        is_absolute: true,
        has_fixed_height: true,
        rect,
        visual_rect,
        content_rect,
        style: BoxStyle {
            fill,
            stroke,
            borders: None,
            pattern: None,
            radius_pt,
            padding,
            opacity: 1.0,
            shadow: None,
            rotation_deg,
            flip_h,
            flip_v,
            custom_path,
        },
        constraints: NodeConstraints {
            bleed: is_bg_node,
            allow_overlap: is_bg_node || !has_text,
            ..Default::default()
        },
        content,
        text_slots,
        source_shape_id: Some(id),
        source_part: Some(ctx.slide_part.clone()),
    });
}

fn parse_pic<R: Read + Seek>(
    pic: XmlNode<'_, '_>,
    gtf: GroupTransform,
    ctx: &mut SlideParseCtx<'_, '_, R>,
) {
    let (id, name, descr, _) = read_nv_pr(pic, "nvPicPr");
    let Some(sp_pr) = pic.children().find(|n| n.tag_name().name() == "spPr") else {
        return;
    };
    let Some(xfrm) = sp_pr.children().find(|n| n.tag_name().name() == "xfrm") else {
        return;
    };
    let (ox, oy) = read_off(xfrm);
    let (ex, ey) = read_ext(xfrm);
    let (c_rot, c_fh, c_fv) = read_xfrm_orient(xfrm);
    let (rect, pic_rot, flip_h, flip_v) = gtf.map_shape(ox, oy, ex, ey, c_rot, c_fh, c_fv);
    let Some(blip_fill) = pic.children().find(|n| n.tag_name().name() == "blipFill") else {
        return;
    };
    let Some(rid) = blip_fill
        .children()
        .find(|n| n.tag_name().name() == "blip")
        .and_then(|b| attr_local(b, "embed"))
    else {
        return;
    };
    let Some(rel) = ctx.srel_map.get(rid) else {
        return;
    };
    if rel.external {
        return;
    }
    let Ok(media_part) = resolve_opc_target(&ctx.slide_part, &rel.target) else {
        return;
    };
    if ctx.assets.get(&media_part).is_none()
        && let Ok(bytes) =
            read_zip_entry_bounded(ctx.archive, &media_part, MAX_ASSET_BYTES, ctx.budget)
    {
        let _ = ctx.assets.insert_bytes(media_part.clone(), bytes);
    }
    let (iw, ih) = ctx
        .assets
        .get(&media_part)
        .map(|a| (a.width_px, a.height_px))
        .unwrap_or((1, 1));
    let crop = blip_fill
        .children()
        .find(|n| n.tag_name().name() == "srcRect")
        .and_then(|sr| {
            let parse_edge = |k: &str| {
                sr.attribute(k)
                    .and_then(|v| v.parse::<f32>().ok())
                    .map(|v| (v / 100_000.0).clamp(-2.0, 0.99))
                    .unwrap_or(0.0)
            };
            let vals = [
                parse_edge("l"),
                parse_edge("t"),
                parse_edge("r"),
                parse_edge("b"),
            ];
            if vals.iter().any(|v| v.abs() > 1e-5) {
                Some(vals)
            } else {
                None
            }
        });

    let node_id = if name.is_empty() {
        format!("pic-{id}")
    } else {
        name
    };
    ctx.images_inv.push(ImageInventory {
        id,
        name: node_id.clone(),
        part: media_part.clone(),
        alt: descr.clone(),
        x_pt: round2(rect.x),
        y_pt: round2(rect.y),
        width_pt: round2(rect.width),
        height_pt: round2(rect.height),
    });

    let order = *ctx.tree_order;
    *ctx.tree_order += 1;
    let unique_id = ensure_unique_node_id(&node_id, id, order, ctx.nodes);
    let custom_path = parse_custom_geom(sp_pr, ex, ey);
    let (pic_shape, mut pic_radius) = parse_preset_geom(sp_pr, rect);
    if pic_shape == DecorShape::Ellipse {
        pic_radius = rect.width.min(rect.height) * 0.5;
    }
    let area_ratio = rect.area() / ctx.canvas.rect().area().max(1.0);
    ctx.nodes.push(ResolvedNode {
        id: unique_id,
        parent_id: None,
        ancestors: Vec::new(),
        tree_order: order,
        z_index: order as i32,
        is_absolute: true,
        has_fixed_height: true,
        rect,
        visual_rect: rect,
        content_rect: rect,
        style: BoxStyle {
            radius_pt: pic_radius,
            rotation_deg: pic_rot,
            flip_h,
            flip_v,
            custom_path,
            ..BoxStyle::default()
        },
        constraints: NodeConstraints {
            allow_overlap: area_ratio >= 0.80,
            bleed: area_ratio >= 0.80,
            ..Default::default()
        },
        content: ResolvedContent::Image {
            asset_key: media_part,
            fit: if crop.is_some() {
                ImageFit::Cover
            } else {
                ImageFit::Stretch
            },
            alt: descr,
            intrinsic_w: iw,
            intrinsic_h: ih,
            crop,
            clip_shape: pic_shape,
        },
        text_slots: Vec::new(),
        source_shape_id: Some(id),
        source_part: Some(ctx.slide_part.clone()),
    });
}

fn parse_graphic_frame<R: Read + Seek>(
    gf: XmlNode<'_, '_>,
    gtf: GroupTransform,
    ctx: &mut SlideParseCtx<'_, '_, R>,
) {
    let (id, name, _, _) = read_nv_pr(gf, "nvGraphicFramePr");
    let Some(xfrm) = gf.children().find(|n| n.tag_name().name() == "xfrm") else {
        return;
    };
    let (ox, oy) = read_off(xfrm);
    let (ex, ey) = read_ext(xfrm);
    let (gf_rot, gf_fh, gf_fv) = read_xfrm_orient(xfrm);
    let (rect, _, _, _) = gtf.map_shape(ox, oy, ex, ey, gf_rot, gf_fh, gf_fv);
    let node_id = if name.is_empty() {
        format!("frame-{id}")
    } else {
        name
    };

    if let Some(tbl) = gf.descendants().find(|n| n.tag_name().name() == "tbl") {
        let col_widths: Vec<f32> = tbl
            .descendants()
            .filter(|n| n.tag_name().name() == "gridCol")
            .filter_map(|n| n.attribute("w")?.parse::<i64>().ok().map(emu_to_pt))
            .collect();
        let tbl_pr = tbl.children().find(|n| n.tag_name().name() == "tblPr");
        let tbl_flags = tbl_pr
            .map(|tp| TableFlags {
                first_row: matches!(tp.attribute("firstRow"), Some("1" | "true")),
                last_row: matches!(tp.attribute("lastRow"), Some("1" | "true")),
                first_col: matches!(tp.attribute("firstCol"), Some("1" | "true")),
                last_col: matches!(tp.attribute("lastCol"), Some("1" | "true")),
                band_row: matches!(tp.attribute("bandRow"), Some("1" | "true")),
                band_col: matches!(tp.attribute("bandCol"), Some("1" | "true")),
            })
            .unwrap_or_default();
        let style_id = tbl_pr.and_then(|tp| {
            tp.children()
                .find(|n| n.tag_name().name() == "tableStyleId")
                .and_then(|n| n.text())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        });
        let resolved_table_style = ctx.table_styles.lookup(style_id, ctx.theme_ctx);
        let tr_nodes: Vec<XmlNode<'_, '_>> = tbl
            .children()
            .filter(|n| n.tag_name().name() == "tr")
            .collect();
        let num_rows = tr_nodes.len();
        let num_cols = col_widths.len().max(
            tr_nodes
                .iter()
                .map(|tr| {
                    tr.children()
                        .filter(|n| n.tag_name().name() == "tc")
                        .count()
                })
                .max()
                .unwrap_or(0),
        );

        let mut row_heights = Vec::with_capacity(num_rows);
        let mut rows_inv: Vec<Vec<String>> = Vec::with_capacity(num_rows);
        let mut rows_res: Vec<Vec<ResolvedTableCell>> = Vec::with_capacity(num_rows);
        for (ri, tr) in tr_nodes.iter().enumerate() {
            let h = tr
                .attribute("h")
                .and_then(|v| v.parse::<i64>().ok())
                .map(emu_to_pt)
                .unwrap_or(24.0);
            row_heights.push(h);
            let mut r_inv = Vec::new();
            let mut r_res = Vec::new();
            for (ci, tc) in tr
                .children()
                .filter(|n| n.tag_name().name() == "tc")
                .enumerate()
            {
                let mut txt_paras = Vec::new();
                let mut cell_align: Option<TextAlign> = None;
                let mut explicit_fg: Option<HexColor> = None;
                let mut explicit_bold: Option<bool> = None;
                let mut explicit_italic: Option<bool> = None;
                let mut explicit_sz: Option<f32> = None;
                for p in tc.descendants().filter(|n| n.tag_name().name() == "p") {
                    if cell_align.is_none()
                        && let Some(ppr) = p.children().find(|n| n.tag_name().name() == "pPr")
                    {
                        cell_align = match ppr.attribute("algn") {
                            Some("ctr") => Some(TextAlign::Center),
                            Some("r") => Some(TextAlign::Right),
                            Some("l") => Some(TextAlign::Left),
                            _ if ppr.attribute("rtl") == Some("1") => Some(TextAlign::Right),
                            _ => None,
                        };
                    }
                    let mut p_txt = String::new();
                    for child in p.children().filter(|n| n.is_element()) {
                        match child.tag_name().name() {
                            "br" => p_txt.push('\n'),
                            "r" | "fld" => {
                                if let Some(t) = child
                                    .children()
                                    .find(|n| n.tag_name().name() == "t")
                                    .and_then(|n| n.text())
                                {
                                    p_txt.push_str(t);
                                }
                                if let Some(rpr) =
                                    child.children().find(|n| n.tag_name().name() == "rPr")
                                {
                                    if explicit_sz.is_none()
                                        && let Some(sz) =
                                            rpr.attribute("sz").and_then(|v| v.parse::<f32>().ok())
                                    {
                                        explicit_sz = Some(sz / 100.0);
                                    }
                                    if explicit_bold.is_none()
                                        && let Some(b) = rpr.attribute("b")
                                    {
                                        explicit_bold = Some(matches!(b, "1" | "true"));
                                    }
                                    if explicit_italic.is_none()
                                        && let Some(i) = rpr.attribute("i")
                                    {
                                        explicit_italic = Some(matches!(i, "1" | "true"));
                                    }
                                    if explicit_fg.is_none()
                                        && let Some(Fill::Solid(c)) = parse_fill(rpr, ctx.theme_ctx)
                                    {
                                        explicit_fg = Some(c);
                                    }
                                }
                            }
                            "oMath" | "oMathPara" | "m" => {
                                p_txt.push_str(&extract_omml_text(child));
                            }
                            _ => {}
                        }
                    }
                    txt_paras.push(p_txt);
                }
                let txt = txt_paras.join("\n");
                let cs = tc
                    .attribute("gridSpan")
                    .and_then(|v| v.parse::<u16>().ok())
                    .unwrap_or(1);
                let rs = tc
                    .attribute("rowSpan")
                    .and_then(|v| v.parse::<u16>().ok())
                    .unwrap_or(1);
                let hm = tc.attribute("hMerge") == Some("1");
                let vm = tc.attribute("vMerge") == Some("1");
                let tc_pr = tc.children().find(|n| n.tag_name().name() == "tcPr");
                let explicit_no_fill =
                    tc_pr.is_some_and(|tp| tp.children().any(|n| n.tag_name().name() == "noFill"));
                let explicit_fill = tc_pr
                    .and_then(|tp| parse_fill(tp, ctx.theme_ctx))
                    .map(|f| HexColor(f.representative_rgba().to_hex()));
                let valign = tc_pr
                    .and_then(|tp| tp.attribute("anchor"))
                    .map(|a| match a {
                        "ctr" => VerticalAlign::Middle,
                        "b" => VerticalAlign::Bottom,
                        _ => VerticalAlign::Top,
                    })
                    .unwrap_or(VerticalAlign::Top);

                let styled = resolved_table_style.as_deref().map(|st| {
                    resolve_cell_style(
                        st,
                        tbl_flags,
                        ri,
                        ci,
                        rs.max(1) as usize,
                        cs.max(1) as usize,
                        num_rows.max(1),
                        num_cols.max(1),
                    )
                });
                let fill = if explicit_no_fill {
                    None
                } else {
                    explicit_fill.or_else(|| styled.as_ref().and_then(|s| s.fill.clone()))
                };

                let mut borders = styled.as_ref().map(|s| s.borders.clone());
                if let Some(tp) = tc_pr {
                    let has_cell_bdr = tp
                        .children()
                        .any(|n| matches!(n.tag_name().name(), "lnL" | "lnR" | "lnT" | "lnB"));
                    if has_cell_bdr {
                        let cb = borders.get_or_insert_with(CellBorders::default);
                        for (tag, slot) in [
                            ("lnL", &mut cb.left),
                            ("lnR", &mut cb.right),
                            ("lnT", &mut cb.top),
                            ("lnB", &mut cb.bottom),
                        ] {
                            if let Some(ln) = tp.children().find(|n| n.tag_name().name() == tag) {
                                if ln.children().any(|n| n.tag_name().name() == "noFill") {
                                    *slot = None;
                                } else if let Some(st) = parse_stroke(ln, ctx.theme_ctx) {
                                    *slot = Some(st);
                                }
                            }
                        }
                    }
                }

                let eff_fg =
                    explicit_fg.or_else(|| styled.as_ref().and_then(|s| s.text_color.clone()));
                let eff_bold = explicit_bold.or_else(|| styled.as_ref().and_then(|s| s.bold));
                let eff_italic = explicit_italic.or_else(|| styled.as_ref().and_then(|s| s.italic));
                let text_style = if eff_fg.is_some()
                    || eff_bold.is_some()
                    || eff_italic.is_some()
                    || explicit_sz.is_some()
                {
                    Some(TextStyleOverride {
                        size_pt: explicit_sz,
                        weight: eff_bold.map(|b| {
                            if b {
                                FontWeight::Bold
                            } else {
                                FontWeight::Regular
                            }
                        }),
                        italic: eff_italic,
                        color: eff_fg,
                        ..Default::default()
                    })
                } else {
                    None
                };

                r_inv.push(txt.clone());
                r_res.push(ResolvedTableCell {
                    text: txt,
                    col_span: cs,
                    row_span: rs,
                    h_merge: hm,
                    v_merge: vm,
                    fill,
                    text_style,
                    align: cell_align,
                    valign: Some(valign),
                    borders,
                });
            }
            rows_inv.push(r_inv);
            rows_res.push(r_res);
        }
        ctx.tables_inv.push(TableInventory {
            id,
            name: node_id.clone(),
            rows: rows_inv.len(),
            cols: col_widths.len(),
            data: rows_inv,
        });
        let order = *ctx.tree_order;
        *ctx.tree_order += 1;
        let unique_id = ensure_unique_node_id(&node_id, id, order, ctx.nodes);
        ctx.nodes.push(ResolvedNode {
            id: unique_id,
            parent_id: None,
            ancestors: Vec::new(),
            tree_order: order,
            z_index: order as i32,
            is_absolute: true,
            has_fixed_height: true,
            rect,
            visual_rect: rect,
            content_rect: rect,
            style: BoxStyle::default(),
            constraints: NodeConstraints::default(),
            content: ResolvedContent::Table {
                col_widths_pt: col_widths.clone(),
                row_heights_pt: row_heights,
                col_aligns: vec![TextAlign::Left; col_widths.len()],
                headers: Vec::new(),
                rows: rows_res,
                header_fill: HexColor::from("#E2E8F0"),
                zebra_fill: None,
                border_color: HexColor::from("#CBD5E1"),
                header_style: ctx.theme.typography.table_header.clone(),
                cell_style: ctx.theme.typography.table_cell.clone(),
                cell_padding: Edges::hv(6.0, 4.0),
                grid_lines: crate::ir::TableGridMode::All,
                resolved_latin: ctx.theme.latin_font.clone(),
                resolved_ea: ctx.theme.ea_font.clone(),
            },
            text_slots: Vec::new(),
            source_shape_id: Some(id),
            source_part: Some(ctx.slide_part.clone()),
        });
    } else if let Some(chart_el) = gf.descendants().find(|n| n.tag_name().name() == "chart")
        && let Some(rid) = attr_ns_id(chart_el)
        && let Some(rel) = ctx.srel_map.get(rid)
        && !rel.external
        && let Ok(chart_part) = resolve_opc_target(&ctx.slide_part, &rel.target)
        && let Ok(cxml) = read_zip_xml(ctx.archive, &chart_part, ctx.budget)
        && let Ok(cdoc) = parse_doc(&cxml, &chart_part)
    {
        let (title, kind, data) = parse_chart_doc(&cdoc, ctx.theme_ctx);
        ctx.charts_inv.push(ChartInventory {
            id,
            name: node_id.clone(),
            part: chart_part.clone(),
            title: title.clone(),
            kind: format!("{kind:?}").to_lowercase(),
            categories: data.categories.clone(),
            series: data.series.clone(),
        });
        let order = *ctx.tree_order;
        *ctx.tree_order += 1;
        let unique_id = ensure_unique_node_id(&node_id, id, order, ctx.nodes);
        ctx.nodes.push(ResolvedNode {
            id: unique_id,
            parent_id: None,
            ancestors: Vec::new(),
            tree_order: order,
            z_index: order as i32,
            is_absolute: true,
            has_fixed_height: true,
            rect,
            visual_rect: rect,
            content_rect: rect,
            style: BoxStyle::default(),
            constraints: NodeConstraints::default(),
            content: ResolvedContent::ChartSlot {
                title,
                chart_kind: kind,
                data_ref: chart_part,
                data: Some(data),
                caption: None,
                preview_svg: None,
            },
            text_slots: Vec::new(),
            source_shape_id: Some(id),
            source_part: Some(ctx.slide_part.clone()),
        });
    } else if ctx.diagram_depth < 2
        && let Some(rel_ids) = gf.descendants().find(|n| n.tag_name().name() == "relIds")
    {
        // SmartArt diagram: locate the cached `ppt/diagrams/drawing*.xml` via `data*.xml`'s
        // `<dsp:dataModelExt relId="..."/>` (falling back to the slide's `diagramDrawing` rel),
        // and walk its `<dsp:spTree>` in graphicFrame-local coordinates.
        let dm_part = attr_local(rel_ids, "dm")
            .and_then(|rid| ctx.srel_map.get(rid))
            .filter(|r| !r.external)
            .and_then(|r| resolve_opc_target(&ctx.slide_part, &r.target).ok());
        let dm_xml = dm_part
            .as_deref()
            .and_then(|p| read_zip_xml(ctx.archive, p, ctx.budget).ok());
        let dm_doc = dm_xml
            .as_deref()
            .zip(dm_part.as_deref())
            .and_then(|(xml, p)| parse_doc(xml, p).ok());

        let drawing_rid = dm_doc.as_ref().and_then(|d| {
            d.descendants()
                .find(|n| n.tag_name().name() == "dataModelExt")
                .and_then(|n| n.attribute("relId"))
                .map(str::to_string)
        });
        let drawing_part = drawing_rid
            .as_deref()
            .and_then(|rid| ctx.srel_map.get(rid))
            .or_else(|| {
                ctx.srel_map
                    .values()
                    .find(|r| !r.external && r.rel_type.ends_with("/diagramDrawing"))
            })
            .filter(|r| !r.external)
            .and_then(|r| resolve_opc_target(&ctx.slide_part, &r.target).ok());

        let mut rendered_drawing = false;
        if let Some(dp) = drawing_part
            && let Ok(dxml) = read_zip_xml(ctx.archive, &dp, ctx.budget)
            && let Ok(ddoc) = parse_doc(&dxml, &dp)
            && let Some(dsp_tree) = ddoc.descendants().find(|n| n.tag_name().name() == "spTree")
        {
            let drels_path = rels_path_for_part(&dp);
            let drels: HashMap<String, ParsedRel> =
                if let Ok(rxml) = read_zip_xml(ctx.archive, &drels_path, ctx.budget) {
                    parse_rels(&rxml, &drels_path)
                        .unwrap_or_default()
                        .into_iter()
                        .map(|r| (r.id.clone(), r))
                        .collect()
                } else {
                    HashMap::new()
                };
            let diagram_tf = gtf.compose(ox, oy, ex, ey, 0.0, 0.0, ex, ey, gf_rot, gf_fh, gf_fv);
            let before_count = ctx.nodes.len();
            let mut sub_ctx = SlideParseCtx {
                slide_id: ctx.slide_id.clone(),
                slide_part: dp,
                canvas: ctx.canvas,
                theme: ctx.theme,
                theme_ctx: ctx.theme_ctx,
                table_styles: ctx.table_styles,
                srel_map: &drels,
                archive: ctx.archive,
                budget: ctx.budget,
                assets: ctx.assets,
                measurer: ctx.measurer.as_deref_mut(),
                fonts_referenced: ctx.fonts_referenced,
                nodes: ctx.nodes,
                shapes_inv: ctx.shapes_inv,
                tables_inv: ctx.tables_inv,
                charts_inv: ctx.charts_inv,
                images_inv: ctx.images_inv,
                tree_order: ctx.tree_order,
                diagram_depth: ctx.diagram_depth + 1,
            };
            walk_shape_container(dsp_tree, diagram_tf, &mut sub_ctx);
            rendered_drawing = ctx.nodes.len() > before_count;
        }

        // Graceful degradation when `drawing*.xml` is missing: extract `<dgm:pt>` text from `data*.xml`.
        if !rendered_drawing && let Some(ddoc) = dm_doc.as_ref() {
            let mut items: Vec<String> = Vec::new();
            for pt in ddoc
                .descendants()
                .filter(|n| n.tag_name().name() == "pt" && n.attribute("type") != Some("pres"))
            {
                let txt: String = pt
                    .descendants()
                    .filter(|n| n.tag_name().name() == "t")
                    .filter_map(|n| n.text())
                    .collect();
                let trimmed = txt.trim();
                if !trimmed.is_empty() && !items.iter().any(|existing| existing == trimmed) {
                    items.push(trimmed.to_string());
                }
            }
            if !items.is_empty() {
                let joined = items.join(" · ");
                ctx.shapes_inv.push(ShapeInventory {
                    id,
                    name: node_id.clone(),
                    placeholder: Some("smartArt".to_string()),
                    x_pt: round2(rect.x),
                    y_pt: round2(rect.y),
                    width_pt: round2(rect.width),
                    height_pt: round2(rect.height),
                    font_size_pt: Some(13.0),
                    color: Some(ctx.theme.text_primary.as_str().to_string()),
                    text: joined.clone(),
                    paragraphs: items,
                });
                let order = *ctx.tree_order;
                *ctx.tree_order += 1;
                let unique_id = ensure_unique_node_id(&node_id, id, order, ctx.nodes);
                let pad = Edges::uniform(10.0);
                ctx.nodes.push(ResolvedNode {
                    id: unique_id,
                    parent_id: None,
                    ancestors: Vec::new(),
                    tree_order: order,
                    z_index: order as i32,
                    is_absolute: true,
                    has_fixed_height: true,
                    rect,
                    visual_rect: rect,
                    content_rect: pad.inset_rect(rect),
                    style: BoxStyle {
                        fill: Some(Fill::Solid(HexColor::from("#F8FAFC"))),
                        stroke: Some(Stroke {
                            color: ctx.theme.accent.clone(),
                            width_pt: 1.0,
                            dashed: true,
                        }),
                        radius_pt: 6.0,
                        padding: pad,
                        ..BoxStyle::default()
                    },
                    constraints: NodeConstraints::default(),
                    content: ResolvedContent::Text {
                        role: TextRole::Body,
                        text: joined,
                        runs: Vec::new(),
                        style: TextStyle {
                            size_pt: 13.0,
                            align: TextAlign::Center,
                            valign: VerticalAlign::Middle,
                            ..TextStyle::default()
                        },
                        resolved_latin: ctx.theme.latin_font.clone(),
                        resolved_ea: ctx.theme.ea_font.clone(),
                    },
                    text_slots: Vec::new(),
                    source_shape_id: Some(id),
                    source_part: Some(ctx.slide_part.clone()),
                });
            }
        }
    }
}

fn parse_cxn<R: Read + Seek>(
    cxn: XmlNode<'_, '_>,
    gtf: GroupTransform,
    ctx: &mut SlideParseCtx<'_, '_, R>,
) {
    let (id, name, _, _) = read_nv_pr(cxn, "nvCxnSpPr");
    let Some(sp_pr) = cxn.children().find(|n| n.tag_name().name() == "spPr") else {
        return;
    };
    let Some(xfrm) = sp_pr.children().find(|n| n.tag_name().name() == "xfrm") else {
        return;
    };
    let (ox, oy) = read_off(xfrm);
    let (ex, ey) = read_ext(xfrm);
    let (c_rot, c_fh, c_fv) = read_xfrm_orient(xfrm);
    let (rect, rotation_deg, flip_h, flip_v) = gtf.map_shape(ox, oy, ex, ey, c_rot, c_fh, c_fv);
    let ln_el = sp_pr.children().find(|n| n.tag_name().name() == "ln");
    let stroke = ln_el
        .and_then(|ln| parse_stroke(ln, ctx.theme_ctx))
        .or_else(|| {
            cxn.children()
                .find(|n| n.tag_name().name() == "style")
                .and_then(|st| st.children().find(|n| n.tag_name().name() == "lnRef"))
                .filter(|lr| lr.attribute("idx").is_some_and(|v| v != "0"))
                .and_then(|lr| parse_color_node(lr, ctx.theme_ctx))
                .map(|c| Stroke {
                    color: c,
                    width_pt: 1.0,
                    dashed: false,
                })
        });
    let has_arrow = |tag: &str| {
        ln_el
            .and_then(|ln| ln.children().find(|n| n.tag_name().name() == tag))
            .and_then(|end| end.attribute("type"))
            .is_some_and(|t| t != "none")
    };
    let has_head = has_arrow("headEnd");
    let has_tail = has_arrow("tailEnd");
    let custom_path =
        parse_custom_geom(sp_pr, ex, ey).or_else(|| build_connector_path(rect, has_head, has_tail));
    let arrow_fill = if has_head || has_tail {
        stroke.as_ref().map(|s| Fill::Solid(s.color.clone()))
    } else {
        None
    };
    let shape = if rect.width >= rect.height {
        DecorShape::LineH
    } else {
        DecorShape::LineV
    };
    let order = *ctx.tree_order;
    *ctx.tree_order += 1;
    let unique_id = ensure_unique_node_id(&name, id, order, ctx.nodes);
    ctx.nodes.push(ResolvedNode {
        id: unique_id,
        parent_id: None,
        ancestors: Vec::new(),
        tree_order: order,
        z_index: order as i32,
        is_absolute: true,
        has_fixed_height: true,
        rect,
        visual_rect: rect,
        content_rect: rect,
        style: BoxStyle {
            fill: arrow_fill,
            stroke,
            rotation_deg,
            flip_h,
            flip_v,
            custom_path,
            ..Default::default()
        },
        constraints: NodeConstraints {
            allow_overlap: true,
            ..Default::default()
        },
        content: ResolvedContent::Decor {
            role: DecorRole::Divider,
            shape,
            label: None,
            style: None,
            resolved_latin: None,
            resolved_ea: None,
            svg_key: None,
        },
        text_slots: Vec::new(),
        source_shape_id: Some(id),
        source_part: Some(ctx.slide_part.clone()),
    });
}

fn parse_chart_doc(doc: &Document<'_>, theme: &ThemeContext) -> (String, ChartKind, ChartData) {
    let title: String = doc
        .descendants()
        .find(|n| n.tag_name().name() == "chart")
        .and_then(|c| c.children().find(|n| n.tag_name().name() == "title"))
        .map(|t| {
            t.descendants()
                .filter(|n| matches!(n.tag_name().name(), "t" | "v"))
                .filter_map(|n| n.text())
                .collect::<String>()
        })
        .unwrap_or_default();
    let bar_el = doc
        .descendants()
        .find(|n| matches!(n.tag_name().name(), "barChart" | "bar3DChart"));
    let has_bar = bar_el.is_some();
    let is_hbar = bar_el
        .and_then(|b| b.children().find(|n| n.tag_name().name() == "barDir"))
        .and_then(|n| n.attribute("val"))
        == Some("bar");
    let has_line = doc
        .descendants()
        .any(|n| matches!(n.tag_name().name(), "lineChart" | "line3DChart"));
    let kind = if has_bar && has_line {
        ChartKind::Combo
    } else if has_line {
        ChartKind::Line
    } else if doc
        .descendants()
        .any(|n| matches!(n.tag_name().name(), "areaChart" | "area3DChart"))
    {
        ChartKind::Area
    } else if doc
        .descendants()
        .any(|n| matches!(n.tag_name().name(), "pieChart" | "pie3DChart"))
    {
        ChartKind::Pie
    } else if doc
        .descendants()
        .any(|n| n.tag_name().name() == "doughnutChart")
    {
        ChartKind::Doughnut
    } else if doc
        .descendants()
        .any(|n| n.tag_name().name() == "scatterChart")
    {
        ChartKind::Scatter
    } else if is_hbar {
        ChartKind::HorizontalBar
    } else {
        ChartKind::Bar
    };
    let stacked = doc
        .descendants()
        .find(|n| n.tag_name().name() == "grouping")
        .and_then(|n| n.attribute("val"))
        .is_some_and(|v| v == "stacked" || v == "percentStacked");
    let show_values = doc
        .descendants()
        .filter(|n| n.tag_name().name() == "dLbls")
        .any(|dl| {
            dl.children()
                .find(|n| n.tag_name().name() == "showVal")
                .and_then(|n| n.attribute("val"))
                .is_some_and(|v| v == "1" || v == "true")
        });
    let y_axis_label = doc
        .descendants()
        .filter(|n| n.tag_name().name() == "valAx")
        .find_map(|ax| ax.children().find(|n| n.tag_name().name() == "title"))
        .map(|t| {
            t.descendants()
                .filter(|n| matches!(n.tag_name().name(), "t" | "v"))
                .filter_map(|n| n.text())
                .collect::<String>()
        })
        .filter(|s| !s.trim().is_empty());
    let mut categories = Vec::new();
    let mut series = Vec::new();
    for ser in doc.descendants().filter(|n| n.tag_name().name() == "ser") {
        let name = ser
            .children()
            .find(|n| n.tag_name().name() == "tx")
            .and_then(|tx| tx.descendants().find(|n| n.tag_name().name() == "v"))
            .and_then(|v| v.text())
            .unwrap_or("Series")
            .to_string();
        if categories.is_empty()
            && let Some(cat) = ser.children().find(|n| n.tag_name().name() == "cat")
        {
            categories = read_indexed_strings(cat);
        }
        let values = ser
            .children()
            .find(|n| matches!(n.tag_name().name(), "val" | "yVal"))
            .map(read_indexed_numbers)
            .unwrap_or_default();
        let color = ser
            .children()
            .find(|n| n.tag_name().name() == "spPr")
            .and_then(|sp| {
                parse_fill(sp, theme)
                    .map(|f| HexColor(f.representative_rgba().to_hex()))
                    .or_else(|| {
                        sp.children()
                            .find(|n| n.tag_name().name() == "ln")
                            .and_then(|ln| parse_stroke(ln, theme))
                            .map(|st| st.color)
                    })
            })
            .or_else(|| {
                ser.children()
                    .find(|n| n.tag_name().name() == "marker")
                    .and_then(|m| m.children().find(|n| n.tag_name().name() == "spPr"))
                    .and_then(|sp| parse_fill(sp, theme))
                    .map(|f| HexColor(f.representative_rgba().to_hex()))
            });
        series.push(ChartSeries {
            name,
            values,
            color,
            ..Default::default()
        });
    }
    (
        title,
        kind,
        ChartData {
            categories,
            series,
            show_legend: doc.descendants().any(|n| n.tag_name().name() == "legend"),
            show_values,
            stacked,
            y_axis_label,
            ..Default::default()
        },
    )
}

fn read_indexed_strings(node: XmlNode<'_, '_>) -> Vec<String> {
    let mut map: BTreeMap<usize, String> = BTreeMap::new();
    for pt in node.descendants().filter(|n| n.tag_name().name() == "pt") {
        if let Some(idx) = pt.attribute("idx").and_then(|v| v.parse::<usize>().ok())
            && let Some(v) = pt
                .children()
                .find(|n| n.tag_name().name() == "v")
                .and_then(|n| n.text())
        {
            map.insert(idx, v.to_string());
        }
    }
    map.into_values().collect()
}

fn read_indexed_numbers(node: XmlNode<'_, '_>) -> Vec<f64> {
    let mut map: BTreeMap<usize, f64> = BTreeMap::new();
    for pt in node.descendants().filter(|n| n.tag_name().name() == "pt") {
        if let Some(idx) = pt.attribute("idx").and_then(|v| v.parse::<usize>().ok())
            && let Some(v) = pt
                .children()
                .find(|n| n.tag_name().name() == "v")
                .and_then(|n| n.text())
                .and_then(|t| t.trim().parse::<f64>().ok())
        {
            map.insert(idx, if v.is_finite() { v } else { 0.0 });
        }
    }
    map.into_values().collect()
}

fn parse_theme(doc: &Document<'_>, ctx: &mut ThemeContext) {
    if let Some(cs) = doc
        .descendants()
        .find(|n| n.tag_name().name() == "clrScheme")
    {
        for child in cs.children().filter(|n| n.is_element()) {
            let key = child.tag_name().name().to_string();
            if let Some(srgb) = child.children().find(|n| n.tag_name().name() == "srgbClr")
                && let Some(v) = srgb.attribute("val")
            {
                ctx.colors.insert(key, HexColor(format!("#{v}")));
            } else if let Some(sys) = child.children().find(|n| n.tag_name().name() == "sysClr")
                && let Some(v) = sys.attribute("lastClr").or_else(|| sys.attribute("val"))
                && v.len() == 6
            {
                ctx.colors.insert(key, HexColor(format!("#{v}")));
            }
        }
    }
    if let Some(maj) = doc
        .descendants()
        .find(|n| n.tag_name().name() == "majorFont")
    {
        if let Some(v) = maj
            .children()
            .find(|n| n.tag_name().name() == "latin")
            .and_then(|n| n.attribute("typeface"))
        {
            ctx.major_latin = v.to_string();
        }
        if let Some(v) = maj
            .children()
            .find(|n| n.tag_name().name() == "ea")
            .and_then(|n| n.attribute("typeface"))
        {
            ctx.major_ea = v.to_string();
        }
    }
    if let Some(min) = doc
        .descendants()
        .find(|n| n.tag_name().name() == "minorFont")
    {
        if let Some(v) = min
            .children()
            .find(|n| n.tag_name().name() == "latin")
            .and_then(|n| n.attribute("typeface"))
        {
            ctx.minor_latin = v.to_string();
        }
        if let Some(v) = min
            .children()
            .find(|n| n.tag_name().name() == "ea")
            .and_then(|n| n.attribute("typeface"))
        {
            ctx.minor_ea = v.to_string();
        }
    }
}

pub(crate) fn parse_fill(parent: XmlNode<'_, '_>, theme: &ThemeContext) -> Option<Fill> {
    if parent.children().any(|n| n.tag_name().name() == "noFill") {
        return None;
    }
    if let Some(sf) = parent
        .children()
        .find(|n| n.tag_name().name() == "solidFill")
    {
        return parse_color_node(sf, theme).map(Fill::Solid);
    }
    if let Some(gf) = parent
        .children()
        .find(|n| n.tag_name().name() == "gradFill")
    {
        let mut stops = Vec::new();
        if let Some(lst) = gf.children().find(|n| n.tag_name().name() == "gsLst") {
            for gs in lst.children().filter(|n| n.tag_name().name() == "gs") {
                let pos = gs
                    .attribute("pos")
                    .and_then(|v| v.parse::<f32>().ok())
                    .map(|p| (p / 100_000.0).clamp(0.0, 1.0))
                    .unwrap_or(0.0);
                if let Some(c) = parse_color_node(gs, theme) {
                    stops.push(GradientStop { pos, color: c });
                }
            }
        }
        let angle = gf
            .children()
            .find(|n| n.tag_name().name() == "lin")
            .and_then(|l| l.attribute("ang"))
            .and_then(|v| v.parse::<f32>().ok())
            .map(|a| a / 60_000.0)
            .unwrap_or(135.0);
        if stops.len() >= 2 {
            return Some(Fill::Gradient(LinearGradient {
                gradient: GradientSpec {
                    angle_deg: angle,
                    stops,
                },
            }));
        }
    }
    None
}

pub(crate) fn parse_color_node(parent: XmlNode<'_, '_>, theme: &ThemeContext) -> Option<HexColor> {
    let (base, el) = if let Some(sr) = parent.children().find(|n| n.tag_name().name() == "srgbClr")
    {
        let v = sr.attribute("val")?;
        (HexColor(format!("#{v}")), sr)
    } else if let Some(sc) = parent
        .children()
        .find(|n| n.tag_name().name() == "schemeClr")
    {
        let v = sc.attribute("val")?;
        (theme.resolve_scheme(v)?, sc)
    } else if let Some(pc) = parent.children().find(|n| n.tag_name().name() == "prstClr") {
        let v = pc.attribute("val")?;
        (HexColor::from(preset_color_hex(v)?), pc)
    } else {
        let sr = parent
            .children()
            .find(|n| n.tag_name().name() == "scrgbClr")?;
        let parse_pct = |k: &str| {
            sr.attribute(k)
                .and_then(|v| v.parse::<f32>().ok())
                .map(|v| ((v / 100_000.0).clamp(0.0, 1.0) * 255.0).round() as u8)
                .unwrap_or(0)
        };
        let hex = format!(
            "#{:02X}{:02X}{:02X}",
            parse_pct("r"),
            parse_pct("g"),
            parse_pct("b")
        );
        (HexColor(hex), sr)
    };
    let mut rgba = base.parse_rgba().ok()?;
    let mut r = rgba.r as f32 / 255.0;
    let mut g = rgba.g as f32 / 255.0;
    let mut b = rgba.b as f32 / 255.0;
    let mut alpha_f = rgba.a as f32 / 255.0;
    let mut lum_mod: Option<f32> = None;
    let mut lum_off: Option<f32> = None;
    let mut sat_mod: Option<f32> = None;
    let mut sat_off: Option<f32> = None;
    for child in el.children().filter(|n| n.is_element()) {
        let Some(v) = child.attribute("val").and_then(|s| s.parse::<f32>().ok()) else {
            continue;
        };
        let frac = v / 100_000.0;
        match child.tag_name().name() {
            "alpha" => alpha_f = frac.clamp(0.0, 1.0),
            "alphaMod" => alpha_f = (alpha_f * frac).clamp(0.0, 1.0),
            "alphaOff" => alpha_f = (alpha_f + frac).clamp(0.0, 1.0),
            "tint" => {
                let t = frac.clamp(0.0, 1.0);
                r = (r * t + (1.0 - t)).clamp(0.0, 1.0);
                g = (g * t + (1.0 - t)).clamp(0.0, 1.0);
                b = (b * t + (1.0 - t)).clamp(0.0, 1.0);
            }
            "shade" => {
                let s = frac.clamp(0.0, 1.0);
                r = (r * s).clamp(0.0, 1.0);
                g = (g * s).clamp(0.0, 1.0);
                b = (b * s).clamp(0.0, 1.0);
            }
            "lumMod" => lum_mod = Some(frac),
            "lumOff" => lum_off = Some(frac),
            "satMod" => sat_mod = Some(frac),
            "satOff" => sat_off = Some(frac),
            _ => {}
        }
    }
    if lum_mod.is_some() || lum_off.is_some() || sat_mod.is_some() || sat_off.is_some() {
        let (h, mut s, mut l) = rgb_to_hsl(r, g, b);
        if let Some(sm) = sat_mod {
            s *= sm;
        }
        if let Some(so) = sat_off {
            s += so;
        }
        if let Some(lm) = lum_mod {
            l *= lm;
        }
        if let Some(lo) = lum_off {
            l += lo;
        }
        let (nr, ng, nb) = hsl_to_rgb(h, s.clamp(0.0, 1.0), l.clamp(0.0, 1.0));
        r = nr;
        g = ng;
        b = nb;
    }
    rgba.r = (r * 255.0).round().clamp(0.0, 255.0) as u8;
    rgba.g = (g * 255.0).round().clamp(0.0, 255.0) as u8;
    rgba.b = (b * 255.0).round().clamp(0.0, 255.0) as u8;
    rgba.a = (alpha_f * 255.0).round().clamp(0.0, 255.0) as u8;
    Some(HexColor(rgba.to_hex()))
}

fn preset_color_hex(name: &str) -> Option<&'static str> {
    match name {
        "black" => Some("#000000"),
        "white" => Some("#FFFFFF"),
        "red" => Some("#FF0000"),
        "green" => Some("#008000"),
        "lime" => Some("#00FF00"),
        "blue" => Some("#0000FF"),
        "yellow" => Some("#FFFF00"),
        "cyan" | "aqua" => Some("#00FFFF"),
        "magenta" | "fuchsia" => Some("#FF00FF"),
        "gray" | "grey" => Some("#808080"),
        "dkGray" | "dkGrey" | "darkGray" => Some("#A9A9A9"),
        "ltGray" | "ltGrey" | "lightGray" => Some("#D3D3D3"),
        "silver" => Some("#C0C0C0"),
        "maroon" => Some("#800000"),
        "olive" => Some("#808000"),
        "purple" => Some("#800080"),
        "teal" => Some("#008080"),
        "navy" => Some("#000080"),
        "orange" => Some("#FFA500"),
        "dkBlue" | "darkBlue" => Some("#00008B"),
        "dkRed" | "darkRed" => Some("#8B0000"),
        "dkGreen" | "darkGreen" => Some("#006400"),
        _ => None,
    }
}

/// Extract legible linear text from an OMML `<m:oMath>` / `<m:oMathPara>` tree.
fn extract_omml_text(node: XmlNode<'_, '_>) -> String {
    match node.tag_name().name() {
        "t" => node.text().unwrap_or("").to_string(),
        "f" => {
            let num = node
                .children()
                .find(|n| n.tag_name().name() == "num")
                .map(extract_omml_text)
                .unwrap_or_default();
            let den = node
                .children()
                .find(|n| n.tag_name().name() == "den")
                .map(extract_omml_text)
                .unwrap_or_default();
            format!("({num}/{den})")
        }
        "sSup" => {
            let e = node
                .children()
                .find(|n| n.tag_name().name() == "e")
                .map(extract_omml_text)
                .unwrap_or_default();
            let sup = node
                .children()
                .find(|n| n.tag_name().name() == "sup")
                .map(extract_omml_text)
                .unwrap_or_default();
            format!("{e}^{sup}")
        }
        "sSub" => {
            let e = node
                .children()
                .find(|n| n.tag_name().name() == "e")
                .map(extract_omml_text)
                .unwrap_or_default();
            let sub = node
                .children()
                .find(|n| n.tag_name().name() == "sub")
                .map(extract_omml_text)
                .unwrap_or_default();
            format!("{e}_{sub}")
        }
        "sSubSup" => {
            let e = node
                .children()
                .find(|n| n.tag_name().name() == "e")
                .map(extract_omml_text)
                .unwrap_or_default();
            let sub = node
                .children()
                .find(|n| n.tag_name().name() == "sub")
                .map(extract_omml_text)
                .unwrap_or_default();
            let sup = node
                .children()
                .find(|n| n.tag_name().name() == "sup")
                .map(extract_omml_text)
                .unwrap_or_default();
            format!("{e}_{sub}^{sup}")
        }
        "rad" => {
            let deg = node
                .children()
                .find(|n| n.tag_name().name() == "deg")
                .map(extract_omml_text)
                .unwrap_or_default();
            let e = node
                .children()
                .find(|n| n.tag_name().name() == "e")
                .map(extract_omml_text)
                .unwrap_or_default();
            if deg.trim().is_empty() {
                format!("√({e})")
            } else {
                format!("{deg}√({e})")
            }
        }
        "nary" => {
            let chr = node
                .children()
                .find(|n| n.tag_name().name() == "naryPr")
                .and_then(|pr| pr.children().find(|n| n.tag_name().name() == "chr"))
                .and_then(|c| c.attribute("val"))
                .unwrap_or("∫");
            let sub = node
                .children()
                .find(|n| n.tag_name().name() == "sub")
                .map(extract_omml_text)
                .unwrap_or_default();
            let sup = node
                .children()
                .find(|n| n.tag_name().name() == "sup")
                .map(extract_omml_text)
                .unwrap_or_default();
            let e = node
                .children()
                .find(|n| n.tag_name().name() == "e")
                .map(extract_omml_text)
                .unwrap_or_default();
            let mut out = chr.to_string();
            if !sub.is_empty() {
                out.push('_');
                out.push_str(&sub);
            }
            if !sup.is_empty() {
                out.push('^');
                out.push_str(&sup);
            }
            out.push(' ');
            out.push_str(&e);
            out
        }
        "d" => {
            let pr = node.children().find(|n| n.tag_name().name() == "dPr");
            let beg = pr
                .and_then(|p| p.children().find(|n| n.tag_name().name() == "begChr"))
                .and_then(|c| c.attribute("val"))
                .unwrap_or("(");
            let end = pr
                .and_then(|p| p.children().find(|n| n.tag_name().name() == "endChr"))
                .and_then(|c| c.attribute("val"))
                .unwrap_or(")");
            let inner: String = node
                .children()
                .filter(|n| n.tag_name().name() == "e")
                .map(extract_omml_text)
                .collect::<Vec<_>>()
                .join(", ");
            format!("{beg}{inner}{end}")
        }
        "rPr" | "ctrlPr" | "fPr" | "radPr" | "naryPr" | "dPr" | "sSupPr" | "sSubPr"
        | "sSubSupPr" => String::new(),
        _ => node
            .children()
            .filter(|n| n.is_element())
            .map(extract_omml_text)
            .collect(),
    }
}

fn rgb_to_hsl(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) * 0.5;
    let d = max - min;
    if d < 1e-6 {
        return (0.0, 0.0, l);
    }
    let s = if l > 0.5 {
        d / (2.0 - max - min)
    } else {
        d / (max + min)
    };
    let h = if (max - r).abs() < 1e-6 {
        ((g - b) / d + if g < b { 6.0 } else { 0.0 }) / 6.0
    } else if (max - g).abs() < 1e-6 {
        ((b - r) / d + 2.0) / 6.0
    } else {
        ((r - g) / d + 4.0) / 6.0
    };
    (h, s, l)
}

fn hsl_to_rgb(h: f32, s: f32, l: f32) -> (f32, f32, f32) {
    if s < 1e-6 {
        return (l, l, l);
    }
    let q = if l < 0.5 {
        l * (1.0 + s)
    } else {
        l + s - l * s
    };
    let p = 2.0 * l - q;
    let hue = |mut t: f32| {
        if t < 0.0 {
            t += 1.0;
        }
        if t > 1.0 {
            t -= 1.0;
        }
        if t < 1.0 / 6.0 {
            p + (q - p) * 6.0 * t
        } else if t < 0.5 {
            q
        } else if t < 2.0 / 3.0 {
            p + (q - p) * (2.0 / 3.0 - t) * 6.0
        } else {
            p
        }
    };
    (hue(h + 1.0 / 3.0), hue(h), hue(h - 1.0 / 3.0))
}

pub(crate) fn parse_stroke(ln: XmlNode<'_, '_>, theme: &ThemeContext) -> Option<Stroke> {
    if ln.children().any(|n| n.tag_name().name() == "noFill") {
        return None;
    }
    let Fill::Solid(color) = parse_fill(ln, theme)? else {
        return None;
    };
    let width_pt = ln
        .attribute("w")
        .and_then(|v| v.parse::<i64>().ok())
        .map(emu_to_pt)
        .unwrap_or(1.0);
    let dashed = ln
        .children()
        .find(|n| n.tag_name().name() == "prstDash")
        .and_then(|n| n.attribute("val"))
        .is_some_and(|v| v != "solid");
    Some(Stroke {
        color,
        width_pt,
        dashed,
    })
}

fn read_nv_pr(el: XmlNode<'_, '_>, nv_tag: &str) -> (u32, String, Option<String>, Option<String>) {
    let Some(nv) = el.children().find(|n| n.tag_name().name() == nv_tag) else {
        return (0, String::new(), None, None);
    };
    let (id, name, descr) = nv
        .children()
        .find(|n| n.tag_name().name() == "cNvPr")
        .map(|c| {
            (
                c.attribute("id")
                    .and_then(|v| v.parse::<u32>().ok())
                    .unwrap_or(0),
                c.attribute("name").unwrap_or("").to_string(),
                c.attribute("descr").map(str::to_string),
            )
        })
        .unwrap_or((0, String::new(), None));
    let ph = nv
        .descendants()
        .find(|n| n.tag_name().name() == "ph")
        .map(|p| p.attribute("type").unwrap_or("body").to_string());
    (id, name, descr, ph)
}

fn read_off(xfrm: XmlNode<'_, '_>) -> (f64, f64) {
    xfrm.children()
        .find(|n| n.tag_name().name() == "off")
        .map(read_xy_node)
        .unwrap_or((0.0, 0.0))
}

fn read_ext(xfrm: XmlNode<'_, '_>) -> (f64, f64) {
    xfrm.children()
        .find(|n| n.tag_name().name() == "ext")
        .map(read_cxcy_node)
        .unwrap_or((0.0, 0.0))
}

fn read_xy_node(n: XmlNode<'_, '_>) -> (f64, f64) {
    let x = n
        .attribute("x")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(0);
    let y = n
        .attribute("y")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(0);
    (x as f64 / 12_700.0, y as f64 / 12_700.0)
}

fn read_cxcy_node(n: XmlNode<'_, '_>) -> (f64, f64) {
    let cx = n
        .attribute("cx")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(0);
    let cy = n
        .attribute("cy")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(0);
    (cx as f64 / 12_700.0, cy as f64 / 12_700.0)
}

fn attr_local<'a>(n: XmlNode<'a, '_>, local: &str) -> Option<&'a str> {
    n.attributes()
        .find(|a| a.name() == local)
        .map(|a| a.value())
}

fn attr_ns_id<'a>(n: XmlNode<'a, '_>) -> Option<&'a str> {
    n.attributes()
        .find(|a| a.name() == "id" && a.namespace().is_some())
        .map(|a| a.value())
}

fn extract_notes_text(doc: &Document<'_>) -> String {
    let mut lines = Vec::new();
    for sp in doc.descendants().filter(|n| n.tag_name().name() == "sp") {
        let is_body = sp
            .descendants()
            .find(|n| n.tag_name().name() == "ph")
            .is_none_or(|p| p.attribute("type").unwrap_or("body") == "body");
        if !is_body {
            continue;
        }
        for p in sp.descendants().filter(|n| n.tag_name().name() == "p") {
            let txt: String = p
                .descendants()
                .filter(|n| n.tag_name().name() == "t")
                .filter_map(|n| n.text())
                .collect();
            if !txt.trim().is_empty() {
                lines.push(txt);
            }
        }
    }
    lines.join("\n")
}

fn ensure_unique_node_id(base: &str, id: u32, order: usize, existing: &[ResolvedNode]) -> String {
    let cand = if base.is_empty() {
        format!("shape-{id}-{order}")
    } else {
        base.to_string()
    };
    if !existing.iter().any(|n| n.id == cand) {
        return cand;
    }
    format!("{cand}#{id}-{order}")
}

fn read_req_xml<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    name: &str,
    budget: &mut ZipBudget,
) -> Result<String, ReadPptxError> {
    match read_zip_xml(archive, name, budget) {
        Ok(s) => Ok(s),
        Err(SecurityError::Zip(zip::result::ZipError::FileNotFound)) => {
            Err(ReadPptxError::MissingPart(name.to_string()))
        }
        Err(e) => Err(ReadPptxError::Security(e)),
    }
}

pub(crate) fn parse_doc<'a>(xml: &'a str, part: &str) -> Result<Document<'a>, ReadPptxError> {
    let opt = ParsingOptions {
        allow_dtd: false,
        nodes_limit: 200_000,
        entity_resolver: None,
    };
    Document::parse_with_options(xml, opt).map_err(|e| ReadPptxError::XmlParse {
        part: part.to_string(),
        reason: e.to_string(),
    })
}

pub(crate) fn parse_rels(xml: &str, part: &str) -> Result<Vec<ParsedRel>, ReadPptxError> {
    let doc = parse_doc(xml, part)?;
    let mut out = Vec::new();
    for n in doc
        .descendants()
        .filter(|n| n.tag_name().name() == "Relationship")
    {
        if let (Some(id), Some(ty), Some(target)) = (
            n.attribute("Id"),
            n.attribute("Type"),
            n.attribute("Target"),
        ) {
            out.push(ParsedRel {
                id: id.to_string(),
                rel_type: ty.to_string(),
                target: target.to_string(),
                external: n.attribute("TargetMode") == Some("External"),
            });
        }
    }
    Ok(out)
}

#[inline]
fn round2(v: f32) -> f32 {
    (v * 100.0).round() / 100.0
}
