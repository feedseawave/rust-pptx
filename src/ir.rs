use crate::security::{
    MAX_CANVAS_PT, MAX_CARDS_COLUMNS, MAX_NODE_DEPTH, MAX_SLIDES, MAX_TABLE_CELLS, MAX_TOTAL_NODES,
    SecurityError, validate_hyperlink_url,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::PathBuf;
use thiserror::Error;

/// PowerPoint / OOXML English Metric Units per typographic point (1 in = 72 pt = 914,400 EMU).
pub const EMU_PER_PT: i64 = 12_700;
/// Standard 16:9 widescreen slide width in points (13.333... in = 12,192,000 EMU).
pub const SLIDE_16_9_WIDTH_PT: f32 = 960.0;
/// Standard 16:9 widescreen slide height in points (7.5 in = 6,858,000 EMU).
pub const SLIDE_16_9_HEIGHT_PT: f32 = 540.0;

/// Current Layout IR schema version (backwards-compatible with 0.1.0 documents).
pub const IR_SCHEMA_VERSION: &str = "1.0.0";

/// Convert typographic points to OOXML EMU (rounded to nearest integer; non-finite clamps to 0).
#[inline]
pub fn pt_to_emu(pt: f32) -> i64 {
    if !pt.is_finite() {
        return 0;
    }
    (pt as f64 * EMU_PER_PT as f64)
        .round()
        .clamp(i64::MIN as f64 / 2.0, i64::MAX as f64 / 2.0) as i64
}

/// Convert OOXML EMU to typographic points.
#[inline]
pub fn emu_to_pt(emu: i64) -> f32 {
    (emu as f64 / EMU_PER_PT as f64) as f32
}

/// Convert typographic points to OOXML hundredths of a point (used by `<a:rPr sz="..."/>` and `<a:spcPts>`).
#[inline]
pub fn pt_to_hundredths(pt: f32) -> i32 {
    if !pt.is_finite() {
        return 0;
    }
    (pt as f64 * 100.0).round().clamp(0.0, 400_000.0) as i32
}

/// Validation errors for a `Deck` Layout IR document.
#[derive(Debug, Error)]
pub enum IrError {
    #[error(
        "canvas dimensions must be finite and in (0, {MAX_CANVAS_PT}], got {width}x{height} pt"
    )]
    InvalidCanvas { width: f32, height: f32 },
    #[error("safe_margin must be finite, non-negative, and leave positive drawable area")]
    InvalidSafeMargin,
    #[error("non-finite numeric value in field '{0}'")]
    NonFiniteValue(String),
    #[error("invalid numeric value in field '{field}': {reason}")]
    InvalidValue { field: String, reason: String },
    #[error("slide count {0} exceeds maximum {MAX_SLIDES}")]
    TooManySlides(usize),
    #[error("total node count exceeds maximum {MAX_TOTAL_NODES}")]
    TooManyNodes,
    #[error("node nesting depth exceeds maximum {MAX_NODE_DEPTH} at '{0}'")]
    NestingTooDeep(String),
    #[error("duplicate slide id '{0}'")]
    DuplicateSlideId(String),
    #[error("duplicate node id '{node_id}' in slide '{slide_id}'")]
    DuplicateNodeId { slide_id: String, node_id: String },
    #[error("duplicate connector id '{connector_id}' in slide '{slide_id}'")]
    DuplicateConnectorId {
        slide_id: String,
        connector_id: String,
    },
    #[error("invalid hex color '{0}' (expected #RRGGBB or #RRGGBBAA)")]
    InvalidColor(String),
    #[error("gradient in '{0}' must contain at least 2 stops with positions in [0, 1]")]
    InvalidGradient(String),
    #[error("node '{0}' has invalid cards column count (must be 1..={MAX_CARDS_COLUMNS})")]
    InvalidCardColumns(String),
    #[error("table '{0}' exceeds maximum cell count ({MAX_TABLE_CELLS})")]
    TableTooLarge(String),
    #[error("deck density target_range must satisfy 0 <= min <= max <= 100, got [{0}, {1}]")]
    InvalidDensityRange(f32, f32),
    #[error(transparent)]
    Security(#[from] SecurityError),
}

fn check_finite(v: f32, field: &str) -> Result<(), IrError> {
    if v.is_finite() {
        Ok(())
    } else {
        Err(IrError::NonFiniteValue(field.to_string()))
    }
}

fn check_finite_f64(v: f64, field: &str) -> Result<(), IrError> {
    if v.is_finite() {
        Ok(())
    } else {
        Err(IrError::NonFiniteValue(field.to_string()))
    }
}

fn check_dim(d: Dim, field: &str) -> Result<(), IrError> {
    match d {
        Dim::Auto => Ok(()),
        Dim::Pt(v) => {
            check_finite(v, field)?;
            if !(0.0..=MAX_CANVAS_PT * 2.0).contains(&v) {
                return Err(IrError::InvalidValue {
                    field: field.to_string(),
                    reason: format!("{v} pt out of range"),
                });
            }
            Ok(())
        }
        Dim::Pct(p) => {
            check_finite(p, field)?;
            if !(0.0..=1000.0).contains(&p) {
                return Err(IrError::InvalidValue {
                    field: field.to_string(),
                    reason: format!("{p}% out of range"),
                });
            }
            Ok(())
        }
    }
}

fn check_edges(e: Edges, field: &str) -> Result<(), IrError> {
    for v in [e.top, e.right, e.bottom, e.left] {
        check_finite(v, field)?;
    }
    Ok(())
}

/// How OOXML `<a:lnSpc>` is emitted.
/// `ExactPt` (default) emits `<a:spcPts>` so PowerPoint matches `cosmic-text` line height verbatim
/// instead of multiplying CJK font metrics (~1.32x em for Microsoft YaHei).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LineSpacingMode {
    #[default]
    ExactPt,
    Proportional,
}

/// Root Layout IR document describing an entire presentation deck.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Deck {
    #[serde(default = "default_schema_version")]
    pub schema_version: String,
    #[serde(default)]
    pub meta: DeckMeta,
    #[serde(default = "Canvas::widescreen_16_9")]
    pub canvas: Canvas,
    #[serde(default)]
    pub theme: Theme,
    #[serde(default)]
    pub constraints: DeckConstraints,
    /// OOXML line spacing emission mode (defaults to `exact_pt` to prevent PowerPoint CJK overflow).
    #[serde(default)]
    pub line_spacing_mode: LineSpacingMode,
    pub slides: Vec<Slide>,
}

fn default_schema_version() -> String {
    IR_SCHEMA_VERSION.to_string()
}

impl Deck {
    /// Validate structural invariants, finite numeric bounds, resource caps, colors, and hyperlink URLs.
    pub fn validate(&self) -> Result<(), IrError> {
        let (w, h) = self.canvas.resolved_dimensions();
        if !w.is_finite()
            || !h.is_finite()
            || w <= 0.0
            || h <= 0.0
            || w > MAX_CANVAS_PT
            || h > MAX_CANVAS_PT
        {
            return Err(IrError::InvalidCanvas {
                width: w,
                height: h,
            });
        }
        check_safe_margin(self.canvas.resolved_safe_margin(), w, h)?;

        let [dmin, dmax] = self.constraints.density_target_range;
        if !dmin.is_finite() || !dmax.is_finite() || dmin < 0.0 || dmax > 100.0 || dmin > dmax {
            return Err(IrError::InvalidDensityRange(dmin, dmax));
        }
        for (v, name) in [
            (self.constraints.min_font_pt, "constraints.min_font_pt"),
            (
                self.constraints.min_caption_font_pt,
                "constraints.min_caption_font_pt",
            ),
            (
                self.constraints.min_title_font_pt,
                "constraints.min_title_font_pt",
            ),
            (
                self.constraints.min_contrast_normal,
                "constraints.min_contrast_normal",
            ),
            (
                self.constraints.min_contrast_large,
                "constraints.min_contrast_large",
            ),
            (
                self.constraints.overflow_tolerance_pt,
                "constraints.overflow_tolerance_pt",
            ),
            (
                self.constraints.overlap_tolerance_pt2,
                "constraints.overlap_tolerance_pt2",
            ),
            (
                self.constraints.clip_tolerance_pt,
                "constraints.clip_tolerance_pt",
            ),
            (
                self.constraints.parity_buffer_pct,
                "constraints.parity_buffer_pct",
            ),
        ] {
            check_finite(v, name)?;
            if v < 0.0 {
                return Err(IrError::InvalidValue {
                    field: name.to_string(),
                    reason: "must be non-negative".to_string(),
                });
            }
        }
        if self.constraints.parity_buffer_pct > 0.25 {
            return Err(IrError::InvalidValue {
                field: "constraints.parity_buffer_pct".to_string(),
                reason: "must be in [0.0, 0.25]".to_string(),
            });
        }

        for color in [
            &self.theme.background,
            &self.theme.surface,
            &self.theme.text_primary,
            &self.theme.text_muted,
            &self.theme.accent,
            &self.theme.border,
        ] {
            color.parse_rgba()?;
        }

        if self.slides.len() > MAX_SLIDES {
            return Err(IrError::TooManySlides(self.slides.len()));
        }

        let mut slide_ids = HashSet::new();
        let mut total_nodes = 0usize;
        for slide in &self.slides {
            if !slide_ids.insert(slide.id.clone()) {
                return Err(IrError::DuplicateSlideId(slide.id.clone()));
            }
            if let Some(bg) = &slide.background {
                bg.validate(&format!("slide '{}'.background", slide.id))?;
            }
            if let Some(pat) = &slide.pattern {
                validate_surface_pattern(pat, &format!("slide '{}'.pattern", slide.id))?;
            }
            if let Some(m) = slide.safe_margin {
                check_safe_margin(m, w, h)?;
            }
            let mut node_ids = HashSet::new();
            for node in &slide.nodes {
                validate_node(node, &slide.id, 1, &mut node_ids, &mut total_nodes)?;
            }
            let mut conn_ids = HashSet::new();
            for conn in &slide.connectors {
                if !conn_ids.insert(conn.id.clone()) {
                    return Err(IrError::DuplicateConnectorId {
                        slide_id: slide.id.clone(),
                        connector_id: conn.id.clone(),
                    });
                }
                let cctx = format!("{}.connector.{}", slide.id, conn.id);
                if conn.from.node.trim().is_empty() || conn.to.node.trim().is_empty() {
                    return Err(IrError::InvalidValue {
                        field: cctx,
                        reason: "connector endpoints must reference non-empty node ids".to_string(),
                    });
                }
                check_finite(conn.width_pt, &format!("{cctx}.width_pt"))?;
                check_finite(conn.corner_radius_pt, &format!("{cctx}.corner_radius_pt"))?;
                check_finite(conn.bend_pt, &format!("{cctx}.bend_pt"))?;
                check_finite(conn.label_pos, &format!("{cctx}.label_pos"))?;
                check_finite(conn.label_offset_pt, &format!("{cctx}.label_offset_pt"))?;
                for (i, &v) in conn
                    .from
                    .offset_pt
                    .iter()
                    .chain(conn.to.offset_pt.iter())
                    .enumerate()
                {
                    check_finite(v, &format!("{cctx}.offset_pt[{i}]"))?;
                }
                if !(0.0..=1.0).contains(&conn.label_pos) {
                    return Err(IrError::InvalidValue {
                        field: format!("{cctx}.label_pos"),
                        reason: "must be in [0.0, 1.0]".to_string(),
                    });
                }
                if let Some(c) = &conn.color {
                    c.parse_rgba()?;
                }
                if let Some(bg) = &conn.label_bg {
                    bg.parse_rgba()?;
                }
                validate_text_override(conn.label_style.as_ref(), &cctx)?;
            }
        }
        Ok(())
    }

    /// Parse either a full multi-slide `Deck` JSON or a compact single-artboard `Figure` JSON.
    pub fn from_json_deck_or_figure(raw: &str) -> Result<Self, serde_json::Error> {
        let val: serde_json::Value = serde_json::from_str(raw)?;
        if val.get("slides").is_some() {
            serde_json::from_value(val)
        } else {
            let fig: Figure = serde_json::from_value(val)?;
            Ok(fig.into_deck())
        }
    }

    pub fn safe_rect_for(&self, slide: &Slide) -> Rect {
        let margin = slide
            .safe_margin
            .unwrap_or_else(|| self.canvas.resolved_safe_margin());
        margin.inset_rect(self.canvas.resolved_rect())
    }

    pub fn background_for(&self, slide: &Slide) -> Fill {
        slide
            .background
            .clone()
            .unwrap_or_else(|| Fill::Solid(self.theme.background.clone()))
    }
}

fn check_safe_margin(m: Edges, w: f32, h: f32) -> Result<(), IrError> {
    for v in [m.top, m.right, m.bottom, m.left] {
        if !v.is_finite() || v < 0.0 {
            return Err(IrError::InvalidSafeMargin);
        }
    }
    let r = m.inset_rect(Rect::from_size(w, h));
    if r.width <= 0.0 || r.height <= 0.0 {
        return Err(IrError::InvalidSafeMargin);
    }
    Ok(())
}

fn validate_runs(runs: &[TextRun], ctx: &str) -> Result<(), IrError> {
    for (i, r) in runs.iter().enumerate() {
        if let Some(c) = &r.color {
            c.parse_rgba()?;
        }
        if let Some(hl) = &r.highlight {
            hl.parse_rgba()?;
        }
        if let Some(sz) = r.size_pt {
            check_finite(sz, &format!("{ctx}.runs[{i}].size_pt"))?;
            if !(1.0..=500.0).contains(&sz) {
                return Err(IrError::InvalidValue {
                    field: format!("{ctx}.runs[{i}].size_pt"),
                    reason: format!("{sz} pt out of [1, 500]"),
                });
            }
        }
        if let Some(url) = &r.link {
            validate_hyperlink_url(url)?;
        }
    }
    Ok(())
}

fn validate_text_override(ts: Option<&TextStyleOverride>, ctx: &str) -> Result<(), IrError> {
    let Some(o) = ts else { return Ok(()) };
    if let Some(c) = &o.color {
        c.parse_rgba()?;
    }
    if let Some(sz) = o.size_pt {
        check_finite(sz, &format!("{ctx}.size_pt"))?;
        if !(1.0..=500.0).contains(&sz) {
            return Err(IrError::InvalidValue {
                field: format!("{ctx}.size_pt"),
                reason: format!("{sz} pt out of [1, 500]"),
            });
        }
    }
    if let Some(lh) = o.line_height {
        check_finite(lh, &format!("{ctx}.line_height"))?;
        if !(0.6..=5.0).contains(&lh) {
            return Err(IrError::InvalidValue {
                field: format!("{ctx}.line_height"),
                reason: format!("{lh} out of [0.6, 5.0]"),
            });
        }
    }
    if let Some(ls) = o.letter_spacing_pt {
        check_finite(ls, &format!("{ctx}.letter_spacing_pt"))?;
        if !(-20.0..=50.0).contains(&ls) {
            return Err(IrError::InvalidValue {
                field: format!("{ctx}.letter_spacing_pt"),
                reason: format!("{ls} pt out of [-20, 50]"),
            });
        }
    }
    Ok(())
}

fn validate_surface_pattern(pat: &SurfacePattern, ctx: &str) -> Result<(), IrError> {
    let (spacing, extra, color) = match pat {
        SurfacePattern::DotGrid {
            spacing_pt,
            radius_pt,
            color,
        } => (*spacing_pt, *radius_pt, color),
        SurfacePattern::LineGrid {
            spacing_pt,
            width_pt,
            color,
        } => (*spacing_pt, *width_pt, color),
        SurfacePattern::CrossGrid {
            spacing_pt,
            size_pt,
            width_pt,
            color,
        } => {
            check_finite(*width_pt, &format!("{ctx}.width_pt"))?;
            (*spacing_pt, *size_pt, color)
        }
        SurfacePattern::DiagonalHatch {
            spacing_pt,
            width_pt,
            color,
        } => (*spacing_pt, *width_pt, color),
    };
    check_finite(spacing, &format!("{ctx}.spacing_pt"))?;
    check_finite(extra, &format!("{ctx}.size"))?;
    if !(2.0..=500.0).contains(&spacing) {
        return Err(IrError::InvalidValue {
            field: format!("{ctx}.spacing_pt"),
            reason: format!("{spacing} pt out of [2, 500]"),
        });
    }
    color.parse_rgba()?;
    Ok(())
}

fn validate_node(
    node: &Node,
    slide_id: &str,
    depth: usize,
    seen: &mut HashSet<String>,
    total_nodes: &mut usize,
) -> Result<(), IrError> {
    if depth > MAX_NODE_DEPTH {
        return Err(IrError::NestingTooDeep(node.id.clone()));
    }
    *total_nodes += 1;
    if *total_nodes > MAX_TOTAL_NODES {
        return Err(IrError::TooManyNodes);
    }
    if !seen.insert(node.id.clone()) {
        return Err(IrError::DuplicateNodeId {
            slide_id: slide_id.to_string(),
            node_id: node.id.clone(),
        });
    }
    let ctx = format!("{slide_id}.{}", node.id);
    check_dim(node.width, &format!("{ctx}.width"))?;
    check_dim(node.height, &format!("{ctx}.height"))?;
    check_finite(node.flex_grow, &format!("{ctx}.flex_grow"))?;
    check_finite(node.flex_shrink, &format!("{ctx}.flex_shrink"))?;
    check_edges(node.margin, &format!("{ctx}.margin"))?;
    check_edges(node.style.padding, &format!("{ctx}.padding"))?;
    check_finite(node.style.radius_pt, &format!("{ctx}.radius_pt"))?;
    check_finite(node.style.opacity, &format!("{ctx}.opacity"))?;
    check_finite(node.style.rotation_deg, &format!("{ctx}.rotation_deg"))?;

    if let Placement::Absolute { x_pt, y_pt, .. } = node.placement {
        check_finite(x_pt, &format!("{ctx}.placement.x_pt"))?;
        check_finite(y_pt, &format!("{ctx}.placement.y_pt"))?;
    }
    if let Some(d) = node.constraints.min_width {
        check_dim(d, &format!("{ctx}.min_width"))?;
    }
    if let Some(d) = node.constraints.max_width {
        check_dim(d, &format!("{ctx}.max_width"))?;
    }
    if let Some(d) = node.constraints.min_height {
        check_dim(d, &format!("{ctx}.min_height"))?;
    }
    if let Some(d) = node.constraints.max_height {
        check_dim(d, &format!("{ctx}.max_height"))?;
    }
    if let Some(mf) = node.constraints.min_font_pt {
        check_finite(mf, &format!("{ctx}.min_font_pt"))?;
    }
    if let Some(mc) = node.constraints.min_contrast {
        check_finite(mc, &format!("{ctx}.min_contrast"))?;
    }
    if let Some(fill) = &node.style.fill {
        fill.validate(&format!("{ctx}.fill"))?;
    }
    if let Some(s) = &node.style.stroke {
        s.color.parse_rgba()?;
        check_finite(s.width_pt, &format!("{ctx}.stroke.width_pt"))?;
    }
    if let Some(b) = &node.style.borders {
        for (side, st_opt) in [
            ("top", &b.top),
            ("right", &b.right),
            ("bottom", &b.bottom),
            ("left", &b.left),
        ] {
            if let Some(st) = st_opt {
                st.color.parse_rgba()?;
                check_finite(st.width_pt, &format!("{ctx}.borders.{side}.width_pt"))?;
            }
        }
    }
    if let Some(pat) = &node.style.pattern {
        validate_surface_pattern(pat, &format!("{ctx}.pattern"))?;
    }
    if let Some(sh) = &node.style.shadow {
        sh.color.parse_rgba()?;
        check_finite(sh.offset_x_pt, &format!("{ctx}.shadow.offset_x_pt"))?;
        check_finite(sh.offset_y_pt, &format!("{ctx}.shadow.offset_y_pt"))?;
        check_finite(sh.blur_pt, &format!("{ctx}.shadow.blur_pt"))?;
    }
    if let Some(cp) = &node.style.custom_path {
        for (si, sub) in cp.subpaths.iter().enumerate() {
            for (oi, op) in sub.ops.iter().enumerate() {
                match *op {
                    PathOp::MoveTo { x, y } | PathOp::LineTo { x, y } => {
                        check_finite(x, &format!("{ctx}.custom_path[{si}][{oi}].x"))?;
                        check_finite(y, &format!("{ctx}.custom_path[{si}][{oi}].y"))?;
                    }
                    PathOp::QuadTo { cx, cy, x, y } => {
                        for (v, f) in [(cx, "cx"), (cy, "cy"), (x, "x"), (y, "y")] {
                            check_finite(v, &format!("{ctx}.custom_path[{si}][{oi}].{f}"))?;
                        }
                    }
                    PathOp::CubicTo {
                        c1x,
                        c1y,
                        c2x,
                        c2y,
                        x,
                        y,
                    } => {
                        for (v, f) in [
                            (c1x, "c1x"),
                            (c1y, "c1y"),
                            (c2x, "c2x"),
                            (c2y, "c2y"),
                            (x, "x"),
                            (y, "y"),
                        ] {
                            check_finite(v, &format!("{ctx}.custom_path[{si}][{oi}].{f}"))?;
                        }
                    }
                    PathOp::Close => {}
                }
            }
        }
    }

    match &node.kind {
        NodeKind::Container { layout, children } => {
            check_finite(layout.gap_pt, &format!("{ctx}.gap_pt"))?;
            if let Some(rg) = layout.row_gap_pt {
                check_finite(rg, &format!("{ctx}.row_gap_pt"))?;
            }
            for child in children {
                validate_node(child, slide_id, depth + 1, seen, total_nodes)?;
            }
        }
        NodeKind::Cards {
            columns,
            gap_pt,
            row_gap_pt,
            card_style,
            children,
        } => {
            if *columns == 0 || *columns > MAX_CARDS_COLUMNS {
                return Err(IrError::InvalidCardColumns(node.id.clone()));
            }
            check_finite(*gap_pt, &format!("{ctx}.gap_pt"))?;
            if let Some(rg) = row_gap_pt {
                check_finite(*rg, &format!("{ctx}.row_gap_pt"))?;
            }
            if let Some(cs) = card_style {
                if let Some(f) = &cs.fill {
                    f.validate(&format!("{ctx}.card_style.fill"))?;
                }
                if let Some(st) = &cs.stroke {
                    st.color.parse_rgba()?;
                }
            }
            for child in children {
                validate_node(child, slide_id, depth + 1, seen, total_nodes)?;
            }
        }
        NodeKind::Title {
            runs, text_style, ..
        }
        | NodeKind::Subtitle {
            runs, text_style, ..
        }
        | NodeKind::Body {
            runs, text_style, ..
        } => {
            validate_text_override(text_style.as_ref(), &ctx)?;
            validate_runs(runs, &ctx)?;
        }
        NodeKind::BulletList {
            items,
            item_gap_pt,
            indent_pt,
            text_style,
            ..
        } => {
            check_finite(*item_gap_pt, &format!("{ctx}.item_gap_pt"))?;
            check_finite(*indent_pt, &format!("{ctx}.indent_pt"))?;
            validate_text_override(text_style.as_ref(), &ctx)?;
            for (i, item) in items.iter().enumerate() {
                if let BulletItem::Rich(rb) = item {
                    if rb.level > 8 {
                        return Err(IrError::InvalidValue {
                            field: format!("{ctx}.items[{i}].level"),
                            reason: "bullet level must be 0..=8".to_string(),
                        });
                    }
                    validate_runs(&rb.runs, &format!("{ctx}.items[{i}]"))?;
                }
            }
        }
        NodeKind::Table {
            headers,
            rows,
            header_fill,
            zebra_fill,
            border_color,
            header_text_style,
            cell_text_style,
            ..
        } => {
            let max_cols = headers
                .len()
                .max(rows.iter().map(Vec::len).max().unwrap_or(0));
            let cell_count = max_cols.saturating_mul(rows.len().saturating_add(1));
            if cell_count > MAX_TABLE_CELLS {
                return Err(IrError::TableTooLarge(node.id.clone()));
            }
            for c in [header_fill, zebra_fill, border_color]
                .into_iter()
                .flatten()
            {
                c.parse_rgba()?;
            }
            validate_text_override(header_text_style.as_ref(), &ctx)?;
            validate_text_override(cell_text_style.as_ref(), &ctx)?;
            for (ri, row) in rows.iter().enumerate() {
                for (ci, cell) in row.iter().enumerate() {
                    if let TableCell::Rich(rc) = cell {
                        if let Some(f) = &rc.fill {
                            f.parse_rgba()?;
                        }
                        if rc.col_span == 0 || rc.row_span == 0 {
                            return Err(IrError::InvalidValue {
                                field: format!("{ctx}.rows[{ri}][{ci}].span"),
                                reason: "col_span and row_span must be >= 1".to_string(),
                            });
                        }
                        validate_text_override(rc.text_style.as_ref(), &ctx)?;
                    }
                }
            }
        }
        NodeKind::ChartSlot { data, .. } => {
            if let Some(d) = data {
                check_finite(d.bar_radius_pt, &format!("{ctx}.data.bar_radius_pt"))?;
                if let Some(ymin) = d.y_min {
                    check_finite_f64(ymin, &format!("{ctx}.data.y_min"))?;
                }
                if let Some(ymax) = d.y_max {
                    check_finite_f64(ymax, &format!("{ctx}.data.y_max"))?;
                }
                for (si, s) in d.series.iter().enumerate() {
                    if let Some(c) = &s.color {
                        c.parse_rgba()?;
                    }
                    for (vi, &v) in s.values.iter().enumerate() {
                        check_finite_f64(v, &format!("{ctx}.data.series[{si}].values[{vi}]"))?;
                    }
                    for (vi, &v) in s.error_low.iter().enumerate() {
                        check_finite_f64(v, &format!("{ctx}.data.series[{si}].error_low[{vi}]"))?;
                    }
                    for (vi, &v) in s.error_high.iter().enumerate() {
                        check_finite_f64(v, &format!("{ctx}.data.series[{si}].error_high[{vi}]"))?;
                    }
                }
                for (ai, ann) in d.annotations.iter().enumerate() {
                    match ann {
                        ChartAnnotation::HorizontalLine { value, color, .. } => {
                            check_finite_f64(
                                *value,
                                &format!("{ctx}.data.annotations[{ai}].value"),
                            )?;
                            if let Some(c) = color {
                                c.parse_rgba()?;
                            }
                        }
                        ChartAnnotation::VerticalBand { color, .. } => {
                            if let Some(c) = color {
                                c.parse_rgba()?;
                            }
                        }
                    }
                }
            }
        }
        NodeKind::Image { src, crop, .. } => {
            if src.trim().is_empty() {
                return Err(IrError::InvalidValue {
                    field: format!("{ctx}.src"),
                    reason: "image src must not be empty".to_string(),
                });
            }
            if let Some(c) = crop {
                for (i, &v) in c.iter().enumerate() {
                    check_finite(v, &format!("{ctx}.crop[{i}]"))?;
                }
            }
        }
        NodeKind::Decor { text_style, .. } => {
            validate_text_override(text_style.as_ref(), &ctx)?;
        }
    }
    Ok(())
}

/// Presentation-level metadata.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DeckMeta {
    #[serde(default = "default_title")]
    pub title: String,
    #[serde(default)]
    pub author: Option<String>,
    /// BCP-47 locale tag guiding font fallback and OOXML text language (e.g. `zh-CN`, `en-US`).
    #[serde(default = "default_locale")]
    pub locale: String,
    #[serde(default)]
    pub theme_name: Option<String>,
}

fn default_title() -> String {
    "Untitled Presentation".to_string()
}

fn default_locale() -> String {
    "zh-CN".to_string()
}

impl Default for DeckMeta {
    fn default() -> Self {
        Self {
            title: default_title(),
            author: None,
            locale: default_locale(),
            theme_name: None,
        }
    }
}

/// Named artboard / publication canvas presets (typographic points, 1 in = 72 pt).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CanvasPreset {
    Widescreen16x9,
    Standard4x3,
    /// IEEE two-column journal single-column figure (`3.5 in` wide).
    IeeeSingle,
    /// IEEE two-column journal full-width figure (`7.16 in` wide).
    IeeeDouble,
    /// NeurIPS / ICML text-width figure (`5.5 in` wide).
    Neurips,
    /// Nature double-column figure (`183 mm ≈ 518.7 pt` wide).
    NatureDouble,
    /// Vertical A4 poster (`210 x 297 mm ≈ 595 x 842 pt`).
    PosterA4,
    /// Social / OpenGraph landscape card (`1200 x 630` @ 0.75 pt/px).
    Social1200x630,
    /// Vertical portrait card (`1080 x 1350` @ 0.75 pt/px).
    Portrait1080x1350,
    /// Mobile UI wireframe (`390 x 844 pt`).
    WireframeMobile,
    /// Desktop UI wireframe (`1280 x 800 pt`).
    WireframeDesktop,
    /// General comparison / technical card (`800 x 480 pt`).
    Card,
}

impl CanvasPreset {
    pub fn dimensions(self) -> (f32, f32) {
        match self {
            CanvasPreset::Widescreen16x9 => (SLIDE_16_9_WIDTH_PT, SLIDE_16_9_HEIGHT_PT),
            CanvasPreset::Standard4x3 => (720.0, 540.0),
            CanvasPreset::IeeeSingle => (252.0, 220.0),
            CanvasPreset::IeeeDouble => (516.0, 300.0),
            CanvasPreset::Neurips => (397.0, 260.0),
            CanvasPreset::NatureDouble => (518.0, 320.0),
            CanvasPreset::PosterA4 => (595.0, 842.0),
            CanvasPreset::Social1200x630 => (900.0, 472.5),
            CanvasPreset::Portrait1080x1350 => (810.0, 1012.5),
            CanvasPreset::WireframeMobile => (390.0, 844.0),
            CanvasPreset::WireframeDesktop => (1280.0, 800.0),
            CanvasPreset::Card => (800.0, 480.0),
        }
    }

    pub fn default_safe_margin(self) -> Edges {
        match self {
            CanvasPreset::IeeeSingle => Edges::uniform(10.0),
            CanvasPreset::IeeeDouble | CanvasPreset::Neurips | CanvasPreset::NatureDouble => {
                Edges::uniform(14.0)
            }
            CanvasPreset::WireframeMobile => Edges::uniform(16.0),
            CanvasPreset::Card | CanvasPreset::Social1200x630 => Edges::uniform(24.0),
            CanvasPreset::PosterA4 | CanvasPreset::Portrait1080x1350 => Edges::uniform(32.0),
            CanvasPreset::WireframeDesktop => Edges::uniform(28.0),
            CanvasPreset::Widescreen16x9 | CanvasPreset::Standard4x3 => default_safe_margin(),
        }
    }
}

/// Slide / artboard canvas geometry in typographic points (defaults to 16:9 widescreen: 960 x 540 pt).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
pub struct Canvas {
    #[serde(default = "default_canvas_w")]
    pub width_pt: f32,
    #[serde(default = "default_canvas_h")]
    pub height_pt: f32,
    #[serde(default = "default_aspect")]
    pub aspect_ratio: AspectRatio,
    #[serde(default = "default_safe_margin")]
    pub safe_margin: Edges,
    /// Optional named publication/poster/wireframe preset (supplies dimensions when left at default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<CanvasPreset>,
    /// When true, layout automatically grows/shrinks artboard height to tightly wrap content + safe margin.
    #[serde(default, skip_serializing_if = "is_false")]
    pub auto_height: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum AspectRatio {
    #[serde(rename = "16:9")]
    Widescreen16x9,
    #[serde(rename = "4:3")]
    Standard4x3,
    #[serde(rename = "16:10")]
    Widescreen16x10,
    #[serde(rename = "custom")]
    Custom,
}

fn default_canvas_w() -> f32 {
    SLIDE_16_9_WIDTH_PT
}
fn default_canvas_h() -> f32 {
    SLIDE_16_9_HEIGHT_PT
}
fn default_aspect() -> AspectRatio {
    AspectRatio::Widescreen16x9
}
fn default_safe_margin() -> Edges {
    Edges {
        top: 36.0,
        right: 48.0,
        bottom: 36.0,
        left: 48.0,
    }
}

impl Default for Canvas {
    fn default() -> Self {
        Self::widescreen_16_9()
    }
}

impl Canvas {
    pub fn widescreen_16_9() -> Self {
        Self {
            width_pt: SLIDE_16_9_WIDTH_PT,
            height_pt: SLIDE_16_9_HEIGHT_PT,
            aspect_ratio: AspectRatio::Widescreen16x9,
            safe_margin: default_safe_margin(),
            preset: None,
            auto_height: false,
        }
    }

    pub fn from_preset(preset: CanvasPreset) -> Self {
        let (w, h) = preset.dimensions();
        let mut c = Self::from_dimensions(w, h);
        c.safe_margin = preset.default_safe_margin();
        c.preset = Some(preset);
        c
    }

    pub fn card_default() -> Self {
        Self::from_preset(CanvasPreset::Card)
    }

    pub fn from_dimensions(width_pt: f32, height_pt: f32) -> Self {
        let ratio = width_pt / height_pt.max(1.0);
        let aspect_ratio = if (ratio - 16.0 / 9.0).abs() < 0.02 {
            AspectRatio::Widescreen16x9
        } else if (ratio - 4.0 / 3.0).abs() < 0.02 {
            AspectRatio::Standard4x3
        } else if (ratio - 1.6).abs() < 0.02 {
            AspectRatio::Widescreen16x10
        } else {
            AspectRatio::Custom
        };
        Self {
            width_pt,
            height_pt,
            aspect_ratio,
            safe_margin: default_safe_margin(),
            preset: None,
            auto_height: false,
        }
    }

    /// Resolve effective `(width_pt, height_pt)`, substituting `preset` defaults if dimensions were omitted.
    pub fn resolved_dimensions(&self) -> (f32, f32) {
        if let Some(p) = self.preset
            && p != CanvasPreset::Widescreen16x9
        {
            let (pw, ph) = p.dimensions();
            let w = if (self.width_pt - SLIDE_16_9_WIDTH_PT).abs() < 0.01 {
                pw
            } else {
                self.width_pt
            };
            let h = if (self.height_pt - SLIDE_16_9_HEIGHT_PT).abs() < 0.01 {
                ph
            } else {
                self.height_pt
            };
            return (w, h);
        }
        (self.width_pt, self.height_pt)
    }

    /// Resolve effective safe margin, substituting `preset` defaults when left at 16:9 defaults.
    pub fn resolved_safe_margin(&self) -> Edges {
        if let Some(p) = self.preset
            && p != CanvasPreset::Widescreen16x9
            && self.safe_margin == default_safe_margin()
        {
            return p.default_safe_margin();
        }
        self.safe_margin
    }

    /// Return a materialized `Canvas` with `preset` defaults baked into `width_pt`, `height_pt`, and `safe_margin`.
    pub fn materialized(&self) -> Self {
        let (w, h) = self.resolved_dimensions();
        let mut out = Self::from_dimensions(w, h);
        out.safe_margin = self.resolved_safe_margin();
        out.preset = self.preset;
        out.auto_height = self.auto_height;
        out
    }

    pub fn resolved_rect(&self) -> Rect {
        let (w, h) = self.resolved_dimensions();
        Rect::from_size(w, h)
    }

    pub fn rect(&self) -> Rect {
        Rect::from_size(self.width_pt, self.height_pt)
    }

    pub fn safe_rect(&self) -> Rect {
        self.safe_margin.inset_rect(self.rect())
    }
}

/// Curated editorial & publication design-system presets (non-generic alternatives to default UI palettes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ThemePreset {
    /// Archival white paper, Nature Publishing Group colorblind-safe ink palette, serif captions.
    NatureAcademic,
    /// Warm museum archival stock, stark black ink, Swiss International Red accent, razor hairlines.
    SwissEditorial,
    /// Deep carbon obsidian canvas, translucent hairline borders, crisp monospace telemetry.
    LinearObsidian,
    /// Architectural drafting paper, CAD charcoal ink, precision magenta redline callouts.
    BlueprintSpec,
    /// Warm sandstone magazine paper, espresso ink, vermilion & forest editorial accents.
    WarmMonocle,
}

/// Deck-level visual theme tokens and typography defaults.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Theme {
    /// Optional curated visual preset applied when individual color/font tokens are left at default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<ThemePreset>,
    #[serde(default = "default_bg")]
    pub background: HexColor,
    #[serde(default = "default_surface")]
    pub surface: HexColor,
    #[serde(default = "default_text_primary")]
    pub text_primary: HexColor,
    #[serde(default = "default_text_muted")]
    pub text_muted: HexColor,
    #[serde(default = "default_accent")]
    pub accent: HexColor,
    #[serde(default = "default_border")]
    pub border: HexColor,
    /// Primary Latin font family name (written to OOXML `<a:latin>`).
    #[serde(default = "default_latin_font")]
    pub latin_font: String,
    /// Primary East Asian font family name (written to OOXML `<a:ea>`).
    #[serde(default = "default_ea_font")]
    pub ea_font: String,
    #[serde(default)]
    pub fonts: FontPolicy,
    #[serde(default)]
    pub typography: TypographyDefaults,
}

fn default_bg() -> HexColor {
    HexColor::from("#F8FAFC")
}
fn default_surface() -> HexColor {
    HexColor::from("#FFFFFF")
}
fn default_text_primary() -> HexColor {
    HexColor::from("#0F172A")
}
fn default_text_muted() -> HexColor {
    HexColor::from("#475569")
}
fn default_accent() -> HexColor {
    HexColor::from("#2563EB")
}
fn default_border() -> HexColor {
    HexColor::from("#CBD5E1")
}
fn default_latin_font() -> String {
    "Inter".to_string()
}
fn default_ea_font() -> String {
    "Noto Sans SC".to_string()
}

impl Default for Theme {
    fn default() -> Self {
        Self {
            preset: None,
            background: default_bg(),
            surface: default_surface(),
            text_primary: default_text_primary(),
            text_muted: default_text_muted(),
            accent: default_accent(),
            border: default_border(),
            latin_font: default_latin_font(),
            ea_font: default_ea_font(),
            fonts: FontPolicy::default(),
            typography: TypographyDefaults::default(),
        }
    }
}

impl Theme {
    pub fn from_preset(preset: ThemePreset) -> Self {
        let mut t = Self {
            preset: Some(preset),
            ..Self::default()
        };
        match preset {
            ThemePreset::NatureAcademic => {
                t.background = HexColor::from("#FFFFFF");
                t.surface = HexColor::from("#FAF9F6");
                t.text_primary = HexColor::from("#18181B");
                t.text_muted = HexColor::from("#52525B");
                t.accent = HexColor::from("#C83E2B");
                t.border = HexColor::from("#D4D4D8");
                t.latin_font = "Bahnschrift".to_string();
                t.ea_font = "Noto Sans SC".to_string();
            }
            ThemePreset::SwissEditorial => {
                t.background = HexColor::from("#F4F0E6");
                t.surface = HexColor::from("#FAF8F2");
                t.text_primary = HexColor::from("#111111");
                t.text_muted = HexColor::from("#4A4740");
                t.accent = HexColor::from("#D9381E");
                t.border = HexColor::from("#111111");
                t.latin_font = "Bahnschrift".to_string();
                t.ea_font = "Noto Serif SC".to_string();
            }
            ThemePreset::LinearObsidian => {
                t.background = HexColor::from("#090A0E");
                t.surface = HexColor::from("#11131A");
                t.text_primary = HexColor::from("#F4F4F6");
                t.text_muted = HexColor::from("#9499A8");
                t.accent = HexColor::from("#818CF8");
                t.border = HexColor::from("#262936");
                t.latin_font = "Segoe UI".to_string();
                t.ea_font = "Noto Sans SC".to_string();
            }
            ThemePreset::BlueprintSpec => {
                t.background = HexColor::from("#F8FAFC");
                t.surface = HexColor::from("#FFFFFF");
                t.text_primary = HexColor::from("#141C2B");
                t.text_muted = HexColor::from("#526075");
                t.accent = HexColor::from("#E11D48");
                t.border = HexColor::from("#CBD5E1");
                t.latin_font = "Cascadia Mono".to_string();
                t.ea_font = "Noto Sans SC".to_string();
            }
            ThemePreset::WarmMonocle => {
                t.background = HexColor::from("#FAF7F0");
                t.surface = HexColor::from("#FFFFFF");
                t.text_primary = HexColor::from("#1C1917");
                t.text_muted = HexColor::from("#57534E");
                t.accent = HexColor::from("#C83E2B");
                t.border = HexColor::from("#D6CFC2");
                t.latin_font = "Georgia".to_string();
                t.ea_font = "Noto Serif SC".to_string();
            }
        }
        t
    }

    /// Apply `preset` defaults to any token still holding the generic default value.
    pub fn materialized(&self) -> Self {
        let Some(p) = self.preset else {
            return self.clone();
        };
        let base = Self::from_preset(p);
        let def = Self::default();
        let mut out = self.clone();
        if out.background == def.background {
            out.background = base.background;
        }
        if out.surface == def.surface {
            out.surface = base.surface;
        }
        if out.text_primary == def.text_primary {
            out.text_primary = base.text_primary;
        }
        if out.text_muted == def.text_muted {
            out.text_muted = base.text_muted;
        }
        if out.accent == def.accent {
            out.accent = base.accent;
        }
        if out.border == def.border {
            out.border = base.border;
        }
        if out.latin_font == def.latin_font {
            out.latin_font = base.latin_font;
        }
        if out.ea_font == def.ea_font {
            out.ea_font = base.ea_font;
        }
        out
    }
}

/// Declarative font search and fallback policy recorded in the IR.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct FontPolicy {
    #[serde(default)]
    pub dirs: Vec<PathBuf>,
    #[serde(default)]
    pub latin_fallbacks: Vec<String>,
    #[serde(default)]
    pub cjk_fallbacks: Vec<String>,
}

/// Default text styles for each semantic text role.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TypographyDefaults {
    #[serde(default = "TypographyDefaults::default_title")]
    pub title: TextStyle,
    #[serde(default = "TypographyDefaults::default_subtitle")]
    pub subtitle: TextStyle,
    #[serde(default = "TypographyDefaults::default_card_title")]
    pub card_title: TextStyle,
    #[serde(default = "TypographyDefaults::default_body")]
    pub body: TextStyle,
    #[serde(default = "TypographyDefaults::default_caption")]
    pub caption: TextStyle,
    #[serde(default = "TypographyDefaults::default_table_header")]
    pub table_header: TextStyle,
    #[serde(default = "TypographyDefaults::default_table_cell")]
    pub table_cell: TextStyle,
}

impl TypographyDefaults {
    fn default_title() -> TextStyle {
        TextStyle {
            size_pt: 28.0,
            weight: FontWeight::Bold,
            line_height: 1.2,
            ..TextStyle::default()
        }
    }
    fn default_subtitle() -> TextStyle {
        TextStyle {
            size_pt: 15.0,
            weight: FontWeight::Regular,
            line_height: 1.35,
            color: Some(default_text_muted()),
            ..TextStyle::default()
        }
    }
    fn default_card_title() -> TextStyle {
        TextStyle {
            size_pt: 16.0,
            weight: FontWeight::Bold,
            line_height: 1.25,
            ..TextStyle::default()
        }
    }
    fn default_body() -> TextStyle {
        TextStyle {
            size_pt: 13.5,
            weight: FontWeight::Regular,
            line_height: 1.4,
            ..TextStyle::default()
        }
    }
    fn default_caption() -> TextStyle {
        TextStyle {
            size_pt: 11.0,
            weight: FontWeight::Regular,
            line_height: 1.3,
            color: Some(default_text_muted()),
            ..TextStyle::default()
        }
    }
    fn default_table_header() -> TextStyle {
        TextStyle {
            size_pt: 12.5,
            weight: FontWeight::Bold,
            line_height: 1.25,
            ..TextStyle::default()
        }
    }
    fn default_table_cell() -> TextStyle {
        TextStyle {
            size_pt: 12.0,
            weight: FontWeight::Regular,
            line_height: 1.3,
            ..TextStyle::default()
        }
    }
}

impl Default for TypographyDefaults {
    fn default() -> Self {
        Self {
            title: Self::default_title(),
            subtitle: Self::default_subtitle(),
            card_title: Self::default_card_title(),
            body: Self::default_body(),
            caption: Self::default_caption(),
            table_header: Self::default_table_header(),
            table_cell: Self::default_table_cell(),
        }
    }
}

/// Named constraint presets for different slide/figure densities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DensityPreset {
    /// Standard projected presentation (12pt body, 10pt caption, 20pt title, <=72% foreground coverage).
    Presentation,
    /// Consulting one-pager / dense executive dashboard (8.5pt body, 7.5pt caption, 16pt title, <=90% coverage).
    ExecutiveDense,
    /// Multi-panel scientific paper figure (7.5pt body, 6.5pt caption, 10pt title, <=95% coverage).
    AcademicFigure,
}

/// Global layout quality thresholds enforced by `--critique` and respected by `patch`.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct DeckConstraints {
    /// Optional named preset (`presentation`, `executive_dense`, `academic_figure`).
    /// Any numeric threshold specified alongside `preset` overrides the preset's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<DensityPreset>,
    #[serde(default = "default_min_font")]
    pub min_font_pt: f32,
    #[serde(default = "default_min_caption_font")]
    pub min_caption_font_pt: f32,
    #[serde(default = "default_min_title_font")]
    pub min_title_font_pt: f32,
    #[serde(default = "default_contrast_normal")]
    pub min_contrast_normal: f32,
    #[serde(default = "default_contrast_large")]
    pub min_contrast_large: f32,
    #[serde(default = "default_density_range")]
    pub density_target_range: [f32; 2],
    #[serde(default = "default_overflow_tol")]
    pub overflow_tolerance_pt: f32,
    #[serde(default = "default_overlap_tol")]
    pub overlap_tolerance_pt2: f32,
    #[serde(default = "default_clip_tol")]
    pub clip_tolerance_pt: f32,
    #[serde(default = "default_true")]
    pub check_safe_margin: bool,
    /// Conservative wrap-width reduction ratio (e.g. `0.03` = 3%) used to emit a `TEXT_OVERFLOW`
    /// warning on borderline lines that may wrap differently in PowerPoint/WPS/Keynote.
    #[serde(default = "default_parity_buffer")]
    pub parity_buffer_pct: f32,
}

impl DeckConstraints {
    /// Construct constraint thresholds from a named `DensityPreset`.
    pub fn from_preset(preset: DensityPreset) -> Self {
        match preset {
            DensityPreset::Presentation => Self {
                preset: Some(preset),
                ..Self::default()
            },
            DensityPreset::ExecutiveDense => Self {
                preset: Some(preset),
                min_font_pt: 8.5,
                min_caption_font_pt: 7.5,
                min_title_font_pt: 16.0,
                density_target_range: [25.0, 90.0],
                ..Self::default()
            },
            DensityPreset::AcademicFigure => Self {
                preset: Some(preset),
                min_font_pt: 7.5,
                min_caption_font_pt: 6.5,
                min_title_font_pt: 10.0,
                density_target_range: [15.0, 95.0],
                ..Self::default()
            },
        }
    }
}

impl<'de> Deserialize<'de> for DeckConstraints {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct RawDeckConstraints {
            #[serde(default)]
            preset: Option<DensityPreset>,
            #[serde(default)]
            min_font_pt: Option<f32>,
            #[serde(default)]
            min_caption_font_pt: Option<f32>,
            #[serde(default)]
            min_title_font_pt: Option<f32>,
            #[serde(default)]
            min_contrast_normal: Option<f32>,
            #[serde(default)]
            min_contrast_large: Option<f32>,
            #[serde(default)]
            density_target_range: Option<[f32; 2]>,
            #[serde(default)]
            overflow_tolerance_pt: Option<f32>,
            #[serde(default)]
            overlap_tolerance_pt2: Option<f32>,
            #[serde(default)]
            clip_tolerance_pt: Option<f32>,
            #[serde(default)]
            check_safe_margin: Option<bool>,
            #[serde(default)]
            parity_buffer_pct: Option<f32>,
        }
        let raw = RawDeckConstraints::deserialize(deserializer)?;
        let mut c = raw
            .preset
            .map(DeckConstraints::from_preset)
            .unwrap_or_default();
        if let Some(v) = raw.min_font_pt {
            c.min_font_pt = v;
        }
        if let Some(v) = raw.min_caption_font_pt {
            c.min_caption_font_pt = v;
        }
        if let Some(v) = raw.min_title_font_pt {
            c.min_title_font_pt = v;
        }
        if let Some(v) = raw.min_contrast_normal {
            c.min_contrast_normal = v;
        }
        if let Some(v) = raw.min_contrast_large {
            c.min_contrast_large = v;
        }
        if let Some(v) = raw.density_target_range {
            c.density_target_range = v;
        }
        if let Some(v) = raw.overflow_tolerance_pt {
            c.overflow_tolerance_pt = v;
        }
        if let Some(v) = raw.overlap_tolerance_pt2 {
            c.overlap_tolerance_pt2 = v;
        }
        if let Some(v) = raw.clip_tolerance_pt {
            c.clip_tolerance_pt = v;
        }
        if let Some(v) = raw.check_safe_margin {
            c.check_safe_margin = v;
        }
        if let Some(v) = raw.parity_buffer_pct {
            c.parity_buffer_pct = v;
        }
        Ok(c)
    }
}

/// Shared default minimum body/bullet font size (pt) used across `DeckConstraints`, `fix`, `critique`, and `render`.
pub const DEFAULT_MIN_FONT_PT: f32 = 12.0;
/// Shared default minimum caption/footnote/badge font size (pt).
pub const DEFAULT_MIN_CAPTION_FONT_PT: f32 = 10.0;

fn default_min_font() -> f32 {
    DEFAULT_MIN_FONT_PT
}
fn default_min_caption_font() -> f32 {
    DEFAULT_MIN_CAPTION_FONT_PT
}
fn default_min_title_font() -> f32 {
    20.0
}
fn default_contrast_normal() -> f32 {
    4.5
}
fn default_contrast_large() -> f32 {
    3.0
}
fn default_density_range() -> [f32; 2] {
    [25.0, 72.0]
}
fn default_overflow_tol() -> f32 {
    0.5
}
fn default_overlap_tol() -> f32 {
    1.0
}
fn default_clip_tol() -> f32 {
    0.5
}
fn default_parity_buffer() -> f32 {
    0.03
}
fn default_true() -> bool {
    true
}
fn default_one() -> f32 {
    1.0
}
fn default_span_one() -> u16 {
    1
}

impl Default for DeckConstraints {
    fn default() -> Self {
        Self {
            preset: None,
            min_font_pt: default_min_font(),
            min_caption_font_pt: default_min_caption_font(),
            min_title_font_pt: default_min_title_font(),
            min_contrast_normal: default_contrast_normal(),
            min_contrast_large: default_contrast_large(),
            density_target_range: default_density_range(),
            overflow_tolerance_pt: default_overflow_tol(),
            overlap_tolerance_pt2: default_overlap_tol(),
            clip_tolerance_pt: default_clip_tol(),
            check_safe_margin: true,
            parity_buffer_pct: default_parity_buffer(),
        }
    }
}

/// Optional slide transition emitted as OOXML `<p:transition>` (ignored in static PNG previews).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TransitionKind {
    None,
    Fade,
    Push,
    Wipe,
    Cut,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SlideTransition {
    pub kind: TransitionKind,
    #[serde(default = "default_transition_ms")]
    pub duration_ms: u32,
}

fn default_transition_ms() -> u32 {
    500
}

/// Anchor side on a semantic node for attaching connectors or callout leader lines.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AnchorSide {
    #[default]
    Auto,
    Top,
    Bottom,
    Left,
    Right,
    Center,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ConnectorEndpoint {
    pub node: String,
    #[serde(default)]
    pub anchor: AnchorSide,
    /// Optional offset from the chosen anchor point `[dx_pt, dy_pt]`.
    #[serde(default)]
    pub offset_pt: [f32; 2],
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConnectorRouting {
    #[default]
    Straight,
    Elbow,
    Curved,
    Bracket,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ArrowHead {
    #[default]
    None,
    Arrow,
    Stealth,
    Dot,
    Diamond,
    Bar,
}

fn default_end_arrow() -> ArrowHead {
    ArrowHead::Arrow
}
fn default_connector_width() -> f32 {
    1.5
}
fn default_half() -> f32 {
    0.5
}

/// Semantic anchor-to-anchor connector, callout leader line, or dimension bracket.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Connector {
    pub id: String,
    pub from: ConnectorEndpoint,
    pub to: ConnectorEndpoint,
    #[serde(default)]
    pub routing: ConnectorRouting,
    #[serde(default)]
    pub start_arrow: ArrowHead,
    #[serde(default = "default_end_arrow")]
    pub end_arrow: ArrowHead,
    #[serde(default)]
    pub color: Option<HexColor>,
    #[serde(default = "default_connector_width")]
    pub width_pt: f32,
    #[serde(default)]
    pub dashed: bool,
    #[serde(default)]
    pub corner_radius_pt: f32,
    /// Perpendicular curve bulge / orthogonal rail detour offset in pt.
    #[serde(default)]
    pub bend_pt: f32,
    #[serde(default)]
    pub label: Option<String>,
    /// Position along path in `0.0..=1.0` (default `0.5`).
    #[serde(default = "default_half")]
    pub label_pos: f32,
    /// Perpendicular offset of label center from path in pt.
    #[serde(default)]
    pub label_offset_pt: f32,
    /// Optional halo pill fill behind edge label (prevents stroke-through-text clutter).
    #[serde(default)]
    pub label_bg: Option<HexColor>,
    #[serde(default)]
    pub label_style: Option<TextStyleOverride>,
    #[serde(default)]
    pub z_index: i32,
}

/// Compact single-artboard document for 2D vector figures, comparison cards, posters, and UI wireframes.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Figure {
    #[serde(default = "default_schema_version")]
    pub schema_version: String,
    #[serde(default = "default_figure_id")]
    pub id: String,
    #[serde(default = "default_title")]
    pub title: String,
    #[serde(default = "default_locale")]
    pub locale: String,
    #[serde(default = "Canvas::card_default")]
    pub canvas: Canvas,
    #[serde(default)]
    pub theme: Theme,
    #[serde(default)]
    pub constraints: DeckConstraints,
    #[serde(default)]
    pub background: Option<Fill>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<SurfacePattern>,
    #[serde(default)]
    pub layout: ContainerLayout,
    #[serde(default)]
    pub nodes: Vec<Node>,
    #[serde(default)]
    pub connectors: Vec<Connector>,
}

fn default_figure_id() -> String {
    "figure-1".to_string()
}

impl Figure {
    pub fn into_deck(self) -> Deck {
        Deck {
            schema_version: self.schema_version,
            meta: DeckMeta {
                title: self.title.clone(),
                author: None,
                locale: self.locale,
                theme_name: None,
            },
            canvas: self.canvas.materialized(),
            theme: self.theme.materialized(),
            constraints: self.constraints,
            line_spacing_mode: LineSpacingMode::ExactPt,
            slides: vec![Slide {
                id: self.id,
                title: if self.title.is_empty() {
                    None
                } else {
                    Some(self.title)
                },
                background: self.background,
                pattern: self.pattern,
                safe_margin: None,
                layout_name: None,
                layout: self.layout,
                nodes: self.nodes,
                connectors: self.connectors,
                notes: None,
                footer: None,
                show_slide_number: false,
                transition: None,
                hidden: false,
            }],
        }
    }
}

/// A single slide or vector artboard within a `Deck`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct Slide {
    pub id: String,
    #[serde(default)]
    pub title: Option<String>,
    /// Solid hex color, linear gradient, or radial gradient background (overrides `theme.background`).
    #[serde(default)]
    pub background: Option<Fill>,
    /// Optional procedural architectural/editorial surface texture overlaid on the slide background.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<SurfacePattern>,
    #[serde(default)]
    pub safe_margin: Option<Edges>,
    /// Optional template slide layout reference (part path or layout display name).
    #[serde(default)]
    pub layout_name: Option<String>,
    #[serde(default)]
    pub layout: ContainerLayout,
    #[serde(default)]
    pub nodes: Vec<Node>,
    /// Semantic anchor-to-anchor connectors, callout leader lines, and brackets.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub connectors: Vec<Connector>,
    #[serde(default)]
    pub notes: Option<String>,
    /// Optional footer text drawn near the bottom-left (supports `{{slide}}` and `{{total}}`).
    #[serde(default)]
    pub footer: Option<String>,
    /// Emit `{{slide}} / {{total}}` indicator near the bottom-right when true.
    #[serde(default)]
    pub show_slide_number: bool,
    #[serde(default)]
    pub transition: Option<SlideTransition>,
    #[serde(default)]
    pub hidden: bool,
}

/// Semantic slide node with shared box sizing, stacking order (`z_index`), and constraints.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Node {
    pub id: String,
    /// Explicit paint & OOXML `<p:spTree>` stacking order (higher renders on top).
    #[serde(default)]
    pub z_index: i32,
    #[serde(default)]
    pub placement: Placement,
    #[serde(default)]
    pub width: Dim,
    #[serde(default)]
    pub height: Dim,
    #[serde(default)]
    pub flex_grow: f32,
    #[serde(default = "default_one")]
    pub flex_shrink: f32,
    #[serde(default)]
    pub margin: Edges,
    #[serde(default)]
    pub style: BoxStyle,
    #[serde(default)]
    pub constraints: NodeConstraints,
    pub kind: NodeKind,
}

impl Node {
    pub fn find_mut(&mut self, target_id: &str) -> Option<&mut Node> {
        if self.id == target_id {
            return Some(self);
        }
        match &mut self.kind {
            NodeKind::Container { children, .. } | NodeKind::Cards { children, .. } => {
                for child in children {
                    if let Some(found) = child.find_mut(target_id) {
                        return Some(found);
                    }
                }
                None
            }
            _ => None,
        }
    }

    pub fn find(&self, target_id: &str) -> Option<&Node> {
        if self.id == target_id {
            return Some(self);
        }
        match &self.kind {
            NodeKind::Container { children, .. } | NodeKind::Cards { children, .. } => {
                children.iter().find_map(|c| c.find(target_id))
            }
            _ => None,
        }
    }

    pub fn is_background_decor(&self) -> bool {
        matches!(
            self.kind,
            NodeKind::Decor {
                role: DecorRole::Background,
                ..
            }
        )
    }
}

/// Inline styled text span within a rich-text node or bullet item.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TextRun {
    pub text: String,
    #[serde(default)]
    pub bold: Option<bool>,
    #[serde(default)]
    pub italic: Option<bool>,
    #[serde(default)]
    pub underline: Option<bool>,
    #[serde(default)]
    pub strikethrough: Option<bool>,
    #[serde(default)]
    pub color: Option<HexColor>,
    #[serde(default)]
    pub highlight: Option<HexColor>,
    #[serde(default)]
    pub size_pt: Option<f32>,
    #[serde(default)]
    pub font_family: Option<String>,
    #[serde(default)]
    pub ea_font_family: Option<String>,
    /// Safe hyperlink (`https://`, `http://`, `mailto:`, or `#slide-id`).
    #[serde(default)]
    pub link: Option<String>,
}

/// Plain string (v0.1 compatible) or rich multi-level bullet item.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum BulletItem {
    Text(String),
    Rich(RichBulletItem),
}

impl BulletItem {
    pub fn plain_text(&self) -> String {
        match self {
            BulletItem::Text(s) => s.clone(),
            BulletItem::Rich(r) => {
                if r.runs.is_empty() {
                    r.text.clone()
                } else {
                    r.runs.iter().map(|run| run.text.as_str()).collect()
                }
            }
        }
    }

    pub fn level(&self) -> u8 {
        match self {
            BulletItem::Text(_) => 0,
            BulletItem::Rich(r) => r.level.min(8),
        }
    }

    pub fn runs(&self) -> &[TextRun] {
        match self {
            BulletItem::Text(_) => &[],
            BulletItem::Rich(r) => &r.runs,
        }
    }

    pub fn marker_override(&self) -> Option<BulletMarker> {
        match self {
            BulletItem::Text(_) => None,
            BulletItem::Rich(r) => r.marker,
        }
    }
}

impl From<String> for BulletItem {
    fn from(s: String) -> Self {
        BulletItem::Text(s)
    }
}

impl From<&str> for BulletItem {
    fn from(s: &str) -> Self {
        BulletItem::Text(s.to_string())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RichBulletItem {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub runs: Vec<TextRun>,
    /// Indentation level `0..=8` (maps to OOXML `<a:pPr lvl="..."/>`).
    #[serde(default)]
    pub level: u8,
    #[serde(default)]
    pub marker: Option<BulletMarker>,
}

/// Plain string (v0.1 compatible) or rich merged/styled table cell.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum TableCell {
    Text(String),
    Rich(RichTableCell),
}

impl TableCell {
    pub fn text(&self) -> &str {
        match self {
            TableCell::Text(s) => s.as_str(),
            TableCell::Rich(r) => r.text.as_str(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct RichTableCell {
    #[serde(default)]
    pub text: String,
    #[serde(default = "default_span_one")]
    pub col_span: u16,
    #[serde(default = "default_span_one")]
    pub row_span: u16,
    #[serde(default)]
    pub fill: Option<HexColor>,
    #[serde(default)]
    pub text_style: Option<TextStyleOverride>,
    #[serde(default)]
    pub align: Option<TextAlign>,
    #[serde(default)]
    pub valign: Option<VerticalAlign>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ImageFit {
    #[default]
    Contain,
    Cover,
    Stretch,
}

/// Editorial reference line or highlighted region band drawn over a cartesian chart.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ChartAnnotation {
    /// Horizontal threshold / baseline reference rule (e.g. `"Chinchilla frontier"` or `"SLA 20 ms"`).
    HorizontalLine {
        value: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        color: Option<HexColor>,
        #[serde(default = "default_true")]
        dashed: bool,
    },
    /// Vertical shaded regime band across category indices `start_index..=end_index` (0-based).
    VerticalBand {
        start_index: f32,
        end_index: f32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        color: Option<HexColor>,
    },
}

/// Inline chart data enabling publication-grade vector rendering (PNG/SVG/PDF) and native OOXML `<c:chartSpace>`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct ChartData {
    #[serde(default)]
    pub categories: Vec<String>,
    pub series: Vec<ChartSeries>,
    #[serde(default = "default_true")]
    pub show_legend: bool,
    #[serde(default)]
    pub show_values: bool,
    #[serde(default)]
    pub stacked: bool,
    #[serde(default)]
    pub y_axis_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x_axis_label: Option<String>,
    /// Use Fritsch-Carlson monotone cubic Hermite splines for Line / Area / Combo line series.
    #[serde(default, skip_serializing_if = "is_false")]
    pub smooth: bool,
    /// Rounded cap radius in pt for vertical/horizontal bars.
    #[serde(default)]
    pub bar_radius_pt: f32,
    /// Render a vertical top-to-transparent gradient wash under Area (or smooth Line) curves.
    #[serde(default, skip_serializing_if = "is_false")]
    pub area_gradient: bool,
    /// Place series names directly at the right tail of each curve (Tufte/FT style) instead of a detached legend.
    #[serde(default, skip_serializing_if = "is_false")]
    pub direct_labels: bool,
    /// Use clean half-open Tufte/Nature axes with short tick marks and minimal gridlines.
    #[serde(default, skip_serializing_if = "is_false")]
    pub minimal_axes: bool,
    /// Explicit toggle for point markers on Line/Area curves (`None` defaults to `true` unless `smooth`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_markers: Option<bool>,
    /// Optional explicit Y-axis lower bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y_min: Option<f64>,
    /// Optional explicit Y-axis upper bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y_max: Option<f64>,
    /// Optional reference lines and shaded regime bands.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub annotations: Vec<ChartAnnotation>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct ChartSeries {
    pub name: String,
    pub values: Vec<f64>,
    #[serde(default)]
    pub color: Option<HexColor>,
    /// Optional lower uncertainty values (absolute Y values for shaded confidence band / lower whisker).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub error_low: Vec<f64>,
    /// Optional upper uncertainty values (absolute Y values for shaded confidence band / upper whisker).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub error_high: Vec<f64>,
    /// Draw line series as dashed stroke (e.g. baseline / forecast curve).
    #[serde(default, skip_serializing_if = "is_false")]
    pub dashed: bool,
}

/// High-level semantic node variants layered above Taffy Flex/Grid.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NodeKind {
    Container {
        #[serde(default)]
        layout: ContainerLayout,
        #[serde(default)]
        children: Vec<Node>,
    },
    Title {
        #[serde(default)]
        text: String,
        #[serde(default)]
        runs: Vec<TextRun>,
        #[serde(default)]
        text_style: Option<TextStyleOverride>,
    },
    Subtitle {
        #[serde(default)]
        text: String,
        #[serde(default)]
        runs: Vec<TextRun>,
        #[serde(default)]
        text_style: Option<TextStyleOverride>,
    },
    Body {
        #[serde(default)]
        text: String,
        #[serde(default)]
        runs: Vec<TextRun>,
        #[serde(default)]
        role: TextRole,
        #[serde(default)]
        text_style: Option<TextStyleOverride>,
    },
    Cards {
        #[serde(default = "default_cards_columns")]
        columns: u16,
        #[serde(default = "default_gap")]
        gap_pt: f32,
        #[serde(default)]
        row_gap_pt: Option<f32>,
        #[serde(default)]
        card_style: Option<BoxStyle>,
        #[serde(default)]
        children: Vec<Node>,
    },
    BulletList {
        items: Vec<BulletItem>,
        #[serde(default)]
        marker: BulletMarker,
        #[serde(default = "default_bullet_gap")]
        item_gap_pt: f32,
        #[serde(default = "default_bullet_indent")]
        indent_pt: f32,
        #[serde(default)]
        text_style: Option<TextStyleOverride>,
    },
    Table {
        #[serde(default)]
        columns: Vec<TableColumn>,
        #[serde(default)]
        headers: Vec<String>,
        #[serde(default)]
        rows: Vec<Vec<TableCell>>,
        #[serde(default)]
        header_fill: Option<HexColor>,
        #[serde(default)]
        header_text_style: Option<TextStyleOverride>,
        #[serde(default)]
        cell_text_style: Option<TextStyleOverride>,
        #[serde(default)]
        zebra_fill: Option<HexColor>,
        #[serde(default)]
        border_color: Option<HexColor>,
        #[serde(default)]
        cell_padding: Option<Edges>,
        /// Gridline chrome mode: `all` (default spreadsheet grid), `horizontal` (FT/Economist/Linear hairline rules), or `none`.
        #[serde(default)]
        grid_lines: TableGridMode,
    },
    /// Raster (PNG/JPEG) or vector (SVG) image embedded as native `<p:pic>` (SHA-256 deduplicated).
    Image {
        /// Local file path (relative to deck directory; bounded by `--asset-root` when provided).
        src: String,
        #[serde(default)]
        fit: ImageFit,
        #[serde(default)]
        alt: Option<String>,
        /// Optional asymmetric crop fractions `[left, top, right, bottom]` (OOXML `<a:srcRect>`, negative expands).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        crop: Option<[f32; 4]>,
    },
    /// Chart container: emits native editable `<c:chartSpace>` when `data` is provided, else placeholder.
    ChartSlot {
        title: String,
        #[serde(default)]
        chart_kind: ChartKind,
        #[serde(default)]
        data_ref: String,
        #[serde(default)]
        data: Option<ChartData>,
        #[serde(default)]
        caption: Option<String>,
        #[serde(default)]
        preview_svg: Option<String>,
    },
    /// Decorative shape, badge, divider, or SVG graphic.
    Decor {
        #[serde(default)]
        role: DecorRole,
        #[serde(default)]
        shape: DecorShape,
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        text_style: Option<TextStyleOverride>,
        #[serde(default)]
        svg_path: Option<String>,
    },
}

fn default_cards_columns() -> u16 {
    3
}
fn default_gap() -> f32 {
    16.0
}
fn default_bullet_gap() -> f32 {
    6.0
}
fn default_bullet_indent() -> f32 {
    14.0
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ContainerLayout {
    #[serde(default)]
    pub mode: LayoutMode,
    #[serde(default = "default_gap")]
    pub gap_pt: f32,
    #[serde(default)]
    pub row_gap_pt: Option<f32>,
    #[serde(default)]
    pub align_items: AlignItems,
    #[serde(default)]
    pub justify_content: JustifyContent,
    #[serde(default)]
    pub columns: Vec<TrackSize>,
}

impl Default for ContainerLayout {
    fn default() -> Self {
        Self {
            mode: LayoutMode::Column,
            gap_pt: default_gap(),
            row_gap_pt: None,
            align_items: AlignItems::Stretch,
            justify_content: JustifyContent::Start,
            columns: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LayoutMode {
    #[default]
    Column,
    Row,
    Grid,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TrackSize {
    Fr(f32),
    Pt(f32),
    Auto,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AlignItems {
    Start,
    Center,
    End,
    #[default]
    Stretch,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum JustifyContent {
    #[default]
    Start,
    Center,
    End,
    SpaceBetween,
    SpaceEvenly,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum Placement {
    #[default]
    Flow,
    Absolute {
        #[serde(default)]
        anchor: Anchor,
        x_pt: f32,
        y_pt: f32,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Anchor {
    #[default]
    Slide,
    SafeArea,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Dim {
    #[default]
    Auto,
    Pt(f32),
    Pct(f32),
}

/// Per-node layout, readability, and auto-patch constraints.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct NodeConstraints {
    #[serde(default)]
    pub min_width: Option<Dim>,
    #[serde(default)]
    pub max_width: Option<Dim>,
    #[serde(default)]
    pub min_height: Option<Dim>,
    #[serde(default)]
    pub max_height: Option<Dim>,
    #[serde(default)]
    pub min_font_pt: Option<f32>,
    #[serde(default)]
    pub max_lines: Option<u32>,
    #[serde(default)]
    pub min_contrast: Option<f32>,
    #[serde(default)]
    pub allow_overflow: bool,
    #[serde(default)]
    pub allow_overlap: bool,
    #[serde(default)]
    pub bleed: bool,
    #[serde(default)]
    pub allow_clip: bool,
    #[serde(default)]
    pub lock_size: bool,
    #[serde(default)]
    pub lock_position: bool,
    #[serde(default)]
    pub lock_text: bool,
    /// When false (default, matching PowerPoint), unclipped overflowing text expands `visual_rect`
    /// so collisions with neighboring shapes are flagged as `ELEMENT_OVERLAP`.
    #[serde(default)]
    pub clip_overflow: bool,
}

/// Solid color (v0.1 compatible `"#RRGGBB"`) or linear gradient fill.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TableGridMode {
    #[default]
    All,
    Horizontal,
    None,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum Fill {
    Solid(HexColor),
    Gradient(LinearGradient),
    Radial(RadialGradient),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct LinearGradient {
    pub gradient: GradientSpec,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RadialGradient {
    pub radial: RadialGradientSpec,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RadialGradientSpec {
    /// Center X fraction in `0.0..=1.0` (default `0.5`).
    #[serde(default = "default_half_f32")]
    pub cx: f32,
    /// Center Y fraction in `0.0..=1.0` (default `0.5`).
    #[serde(default = "default_half_f32")]
    pub cy: f32,
    /// Radius fraction relative to `max(width, height)` (default `0.65`).
    #[serde(default = "default_radial_r")]
    pub radius: f32,
    pub stops: Vec<GradientStop>,
}

fn default_half_f32() -> f32 {
    0.5
}
fn default_radial_r() -> f32 {
    0.65
}

/// Procedural architectural / editorial surface pattern overlaid on a canvas or box.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SurfacePattern {
    DotGrid {
        #[serde(default = "default_pat_spacing")]
        spacing_pt: f32,
        #[serde(default = "default_dot_r")]
        radius_pt: f32,
        color: HexColor,
    },
    LineGrid {
        #[serde(default = "default_pat_spacing")]
        spacing_pt: f32,
        #[serde(default = "default_hairline")]
        width_pt: f32,
        color: HexColor,
    },
    CrossGrid {
        #[serde(default = "default_cross_spacing")]
        spacing_pt: f32,
        #[serde(default = "default_cross_size")]
        size_pt: f32,
        #[serde(default = "default_hairline")]
        width_pt: f32,
        color: HexColor,
    },
    DiagonalHatch {
        #[serde(default = "default_hatch_spacing")]
        spacing_pt: f32,
        #[serde(default = "default_hairline")]
        width_pt: f32,
        color: HexColor,
    },
}

fn default_pat_spacing() -> f32 {
    16.0
}
fn default_cross_spacing() -> f32 {
    24.0
}
fn default_hatch_spacing() -> f32 {
    8.0
}
fn default_dot_r() -> f32 {
    0.85
}
fn default_cross_size() -> f32 {
    3.0
}
fn default_hairline() -> f32 {
    0.5
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct GradientSpec {
    #[serde(default = "default_grad_angle")]
    pub angle_deg: f32,
    pub stops: Vec<GradientStop>,
}

fn representative_stop_rgba(stops: &[GradientStop]) -> Rgba {
    if stops.is_empty() {
        Rgba {
            r: 255,
            g: 255,
            b: 255,
            a: 255,
        }
    } else {
        stops[stops.len() / 2].color.to_rgba_lossy()
    }
}

fn default_grad_angle() -> f32 {
    135.0
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct GradientStop {
    pub pos: f32,
    pub color: HexColor,
}

impl From<HexColor> for Fill {
    fn from(c: HexColor) -> Self {
        Fill::Solid(c)
    }
}

impl From<&str> for Fill {
    fn from(s: &str) -> Self {
        Fill::Solid(HexColor::from(s))
    }
}

impl Fill {
    pub fn validate(&self, ctx: &str) -> Result<(), IrError> {
        match self {
            Fill::Solid(c) => {
                c.parse_rgba()?;
                Ok(())
            }
            Fill::Gradient(g) => {
                check_finite(g.gradient.angle_deg, &format!("{ctx}.angle_deg"))?;
                if g.gradient.stops.len() < 2 {
                    return Err(IrError::InvalidGradient(ctx.to_string()));
                }
                for s in &g.gradient.stops {
                    if !s.pos.is_finite() || !(0.0..=1.0).contains(&s.pos) {
                        return Err(IrError::InvalidGradient(ctx.to_string()));
                    }
                    s.color.parse_rgba()?;
                }
                Ok(())
            }
            Fill::Radial(r) => {
                check_finite(r.radial.cx, &format!("{ctx}.cx"))?;
                check_finite(r.radial.cy, &format!("{ctx}.cy"))?;
                check_finite(r.radial.radius, &format!("{ctx}.radius"))?;
                if r.radial.radius <= 0.0 || r.radial.stops.len() < 2 {
                    return Err(IrError::InvalidGradient(ctx.to_string()));
                }
                for s in &r.radial.stops {
                    if !s.pos.is_finite() || !(0.0..=1.0).contains(&s.pos) {
                        return Err(IrError::InvalidGradient(ctx.to_string()));
                    }
                    s.color.parse_rgba()?;
                }
                Ok(())
            }
        }
    }

    pub fn as_solid(&self) -> Option<&HexColor> {
        match self {
            Fill::Solid(c) => Some(c),
            Fill::Gradient(_) | Fill::Radial(_) => None,
        }
    }

    pub fn representative_rgba(&self) -> Rgba {
        match self {
            Fill::Solid(c) => c.to_rgba_lossy(),
            Fill::Gradient(g) => representative_stop_rgba(&g.gradient.stops),
            Fill::Radial(r) => representative_stop_rgba(&r.radial.stops),
        }
    }

    /// Return all candidate colors (1 for solid, all stops for gradient) for worst-case contrast checks.
    pub fn sample_colors(&self) -> Vec<Rgba> {
        match self {
            Fill::Solid(c) => vec![c.to_rgba_lossy()],
            Fill::Gradient(g) => g
                .gradient
                .stops
                .iter()
                .map(|s| s.color.to_rgba_lossy())
                .collect(),
            Fill::Radial(r) => r
                .radial
                .stops
                .iter()
                .map(|s| s.color.to_rgba_lossy())
                .collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Shadow {
    #[serde(default)]
    pub offset_x_pt: f32,
    #[serde(default = "default_shadow_y")]
    pub offset_y_pt: f32,
    #[serde(default = "default_shadow_blur")]
    pub blur_pt: f32,
    #[serde(default = "default_shadow_color")]
    pub color: HexColor,
}

fn default_shadow_y() -> f32 {
    3.0
}
fn default_shadow_blur() -> f32 {
    8.0
}
fn default_shadow_color() -> HexColor {
    HexColor::from("#0F172A22")
}

/// Normalized custom vector path (`<a:custGeom>`), coordinates relative to shape box (`0..1` = box bounds).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CustomPath {
    pub subpaths: Vec<CustomSubpath>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CustomSubpath {
    #[serde(default = "default_true")]
    pub fill: bool,
    #[serde(default = "default_true")]
    pub stroke: bool,
    pub ops: Vec<PathOp>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum PathOp {
    MoveTo {
        x: f32,
        y: f32,
    },
    LineTo {
        x: f32,
        y: f32,
    },
    QuadTo {
        cx: f32,
        cy: f32,
        x: f32,
        y: f32,
    },
    CubicTo {
        c1x: f32,
        c1y: f32,
        c2x: f32,
        c2y: f32,
        x: f32,
        y: f32,
    },
    Close,
}

/// Optional per-side borders for a resolved table cell (`tableStyles.xml` / `<a:tcPr>`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct CellBorders {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top: Option<Stroke>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right: Option<Stroke>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bottom: Option<Stroke>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left: Option<Stroke>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct BoxStyle {
    #[serde(default)]
    pub fill: Option<Fill>,
    #[serde(default)]
    pub stroke: Option<Stroke>,
    #[serde(default)]
    pub radius_pt: f32,
    #[serde(default)]
    pub padding: Edges,
    #[serde(default = "default_one")]
    pub opacity: f32,
    #[serde(default)]
    pub shadow: Option<Shadow>,
    /// Clockwise rotation in degrees around the node center.
    #[serde(default)]
    pub rotation_deg: f32,
    /// Horizontal mirror flip around node center (applies to geometry/images, not text glyphs).
    #[serde(default, skip_serializing_if = "is_false")]
    pub flip_h: bool,
    /// Vertical mirror flip around node center (applies to geometry/images, not text glyphs).
    #[serde(default, skip_serializing_if = "is_false")]
    pub flip_v: bool,
    /// Optional normalized custom vector path (`<a:custGeom>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_path: Option<CustomPath>,
    /// Optional per-side borders (editorial top rules, left accent stripes, hairline dividers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub borders: Option<CellBorders>,
    /// Optional procedural surface pattern clipped to this box's shape.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<SurfacePattern>,
}

impl Default for BoxStyle {
    fn default() -> Self {
        Self {
            fill: None,
            stroke: None,
            radius_pt: 0.0,
            padding: Edges::default(),
            opacity: 1.0,
            shadow: None,
            rotation_deg: 0.0,
            flip_h: false,
            flip_v: false,
            custom_path: None,
            borders: None,
            pattern: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Stroke {
    pub color: HexColor,
    #[serde(default = "default_one")]
    pub width_pt: f32,
    #[serde(default)]
    pub dashed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TextStyle {
    #[serde(default)]
    pub font_family: Option<String>,
    #[serde(default)]
    pub ea_font_family: Option<String>,
    #[serde(default = "default_body_size")]
    pub size_pt: f32,
    #[serde(default)]
    pub weight: FontWeight,
    #[serde(default)]
    pub italic: bool,
    #[serde(default)]
    pub underline: bool,
    #[serde(default)]
    pub strikethrough: bool,
    #[serde(default = "default_line_height")]
    pub line_height: f32,
    #[serde(default)]
    pub color: Option<HexColor>,
    #[serde(default)]
    pub align: TextAlign,
    #[serde(default)]
    pub valign: VerticalAlign,
    #[serde(default)]
    pub wrap: TextWrap,
    /// Additional inter-character tracking in pt (negative for tight display headlines, positive for uppercase kickers).
    #[serde(default)]
    pub letter_spacing_pt: f32,
}

fn default_body_size() -> f32 {
    14.0
}
fn default_line_height() -> f32 {
    1.35
}

impl Default for TextStyle {
    fn default() -> Self {
        Self {
            font_family: None,
            ea_font_family: None,
            size_pt: default_body_size(),
            weight: FontWeight::Regular,
            italic: false,
            underline: false,
            strikethrough: false,
            line_height: default_line_height(),
            color: None,
            align: TextAlign::Left,
            valign: VerticalAlign::Top,
            wrap: TextWrap::Word,
            letter_spacing_pt: 0.0,
        }
    }
}

/// Sparse per-node typography overrides merged onto `Theme.typography` defaults.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct TextStyleOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font_family: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ea_font_family: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_pt: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weight: Option<FontWeight>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub italic: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub underline: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strikethrough: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_height: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<HexColor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub align: Option<TextAlign>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valign: Option<VerticalAlign>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wrap: Option<TextWrap>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub letter_spacing_pt: Option<f32>,
}

impl TextStyle {
    pub fn merged_over(override_style: Option<&TextStyleOverride>, base: &TextStyle) -> TextStyle {
        match override_style {
            Some(o) => TextStyle {
                font_family: o.font_family.clone().or_else(|| base.font_family.clone()),
                ea_font_family: o
                    .ea_font_family
                    .clone()
                    .or_else(|| base.ea_font_family.clone()),
                size_pt: o.size_pt.unwrap_or(base.size_pt),
                weight: o.weight.unwrap_or(base.weight),
                italic: o.italic.unwrap_or(base.italic),
                underline: o.underline.unwrap_or(base.underline),
                strikethrough: o.strikethrough.unwrap_or(base.strikethrough),
                line_height: o.line_height.unwrap_or(base.line_height),
                color: o.color.clone().or_else(|| base.color.clone()),
                align: o.align.unwrap_or(base.align),
                valign: o.valign.unwrap_or(base.valign),
                wrap: o.wrap.unwrap_or(base.wrap),
                letter_spacing_pt: o.letter_spacing_pt.unwrap_or(base.letter_spacing_pt),
            },
            None => base.clone(),
        }
    }

    pub fn is_wcag_large(&self) -> bool {
        self.size_pt >= 18.0 || (self.size_pt >= 14.0 && self.weight.is_bold())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FontWeight {
    Light,
    #[default]
    Regular,
    Medium,
    SemiBold,
    Bold,
    Black,
}

impl FontWeight {
    pub fn to_u16(self) -> u16 {
        match self {
            FontWeight::Light => 300,
            FontWeight::Regular => 400,
            FontWeight::Medium => 500,
            FontWeight::SemiBold => 600,
            FontWeight::Bold => 700,
            FontWeight::Black => 900,
        }
    }

    pub fn is_bold(self) -> bool {
        matches!(
            self,
            FontWeight::SemiBold | FontWeight::Bold | FontWeight::Black
        )
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TextAlign {
    #[default]
    Left,
    Center,
    Right,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum VerticalAlign {
    #[default]
    Top,
    Middle,
    Bottom,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TextWrap {
    #[default]
    Word,
    None,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TextRole {
    Title,
    Subtitle,
    #[default]
    Body,
    CardTitle,
    Caption,
    Footnote,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BulletMarker {
    #[default]
    Disc,
    Dash,
    Numbered,
    Check,
    None,
}

impl BulletMarker {
    pub fn prefix(self, index: usize) -> String {
        match self {
            BulletMarker::Disc => "• ".to_string(),
            BulletMarker::Dash => "– ".to_string(),
            BulletMarker::Numbered => format!("{}. ", index + 1),
            BulletMarker::Check => "✓ ".to_string(),
            BulletMarker::None => String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TableColumn {
    #[serde(default = "default_table_track")]
    pub width: TrackSize,
    #[serde(default)]
    pub align: TextAlign,
}

fn default_table_track() -> TrackSize {
    TrackSize::Fr(1.0)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ChartKind {
    #[default]
    Bar,
    HorizontalBar,
    Line,
    Area,
    Pie,
    Doughnut,
    Scatter,
    Combo,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DecorRole {
    Background,
    #[default]
    Accent,
    Divider,
    Badge,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DecorShape {
    #[default]
    Rect,
    RoundRect,
    Pill,
    Ellipse,
    Triangle,
    Diamond,
    RightArrow,
    LeftArrow,
    UpArrow,
    DownArrow,
    Chevron,
    Parallelogram,
    Trapezoid,
    Pentagon,
    Hexagon,
    Octagon,
    Plus,
    Star5,
    Callout,
    BraceLeft,
    BraceRight,
    BraceTop,
    BraceBottom,
    BrowserFrame,
    PhoneFrame,
    BadgeCircle,
    LineH,
    LineV,
    Svg,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Edges {
    #[serde(default)]
    pub top: f32,
    #[serde(default)]
    pub right: f32,
    #[serde(default)]
    pub bottom: f32,
    #[serde(default)]
    pub left: f32,
}

impl Edges {
    pub const fn uniform(v: f32) -> Self {
        Self {
            top: v,
            right: v,
            bottom: v,
            left: v,
        }
    }

    pub const fn hv(h: f32, v: f32) -> Self {
        Self {
            top: v,
            right: h,
            bottom: v,
            left: h,
        }
    }

    pub fn horizontal(&self) -> f32 {
        self.left + self.right
    }

    pub fn vertical(&self) -> f32 {
        self.top + self.bottom
    }

    pub fn inset_rect(&self, r: Rect) -> Rect {
        Rect {
            x: r.x + self.left,
            y: r.y + self.top,
            width: (r.width - self.horizontal()).max(0.0),
            height: (r.height - self.vertical()).max(0.0),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub const fn from_size(width: f32, height: f32) -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            width,
            height,
        }
    }

    #[inline]
    pub fn right(&self) -> f32 {
        self.x + self.width
    }

    #[inline]
    pub fn bottom(&self) -> f32 {
        self.y + self.height
    }

    #[inline]
    pub fn area(&self) -> f32 {
        self.width.max(0.0) * self.height.max(0.0)
    }

    #[inline]
    pub fn center(&self) -> (f32, f32) {
        (self.x + self.width * 0.5, self.y + self.height * 0.5)
    }

    #[inline]
    pub fn contains_point(&self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.right() && py >= self.y && py <= self.bottom()
    }

    pub fn intersect(&self, other: &Rect) -> Option<Rect> {
        let x1 = self.x.max(other.x);
        let y1 = self.y.max(other.y);
        let x2 = self.right().min(other.right());
        let y2 = self.bottom().min(other.bottom());
        if x2 > x1 && y2 > y1 {
            Some(Rect::new(x1, y1, x2 - x1, y2 - y1))
        } else {
            None
        }
    }

    pub fn union(&self, other: &Rect) -> Rect {
        let x1 = self.x.min(other.x);
        let y1 = self.y.min(other.y);
        let x2 = self.right().max(other.right());
        let y2 = self.bottom().max(other.bottom());
        Rect::new(x1, y1, (x2 - x1).max(0.0), (y2 - y1).max(0.0))
    }
}

/// Hex-encoded sRGB(A) color (`#RRGGBB` or `#RRGGBBAA`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
pub struct HexColor(pub String);

impl From<&str> for HexColor {
    fn from(s: &str) -> Self {
        Self(s.to_string())
    }
}

impl HexColor {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn parse_rgba(&self) -> Result<Rgba, IrError> {
        let hex = self
            .0
            .strip_prefix('#')
            .ok_or_else(|| IrError::InvalidColor(self.0.clone()))?;
        let parse_byte =
            |s: &str| u8::from_str_radix(s, 16).map_err(|_| IrError::InvalidColor(self.0.clone()));
        if !hex.is_ascii() {
            return Err(IrError::InvalidColor(self.0.clone()));
        }
        match hex.len() {
            6 => Ok(Rgba {
                r: parse_byte(&hex[0..2])?,
                g: parse_byte(&hex[2..4])?,
                b: parse_byte(&hex[4..6])?,
                a: 255,
            }),
            8 => Ok(Rgba {
                r: parse_byte(&hex[0..2])?,
                g: parse_byte(&hex[2..4])?,
                b: parse_byte(&hex[4..6])?,
                a: parse_byte(&hex[6..8])?,
            }),
            _ => Err(IrError::InvalidColor(self.0.clone())),
        }
    }

    pub fn to_rgba_lossy(&self) -> Rgba {
        self.parse_rgba().unwrap_or(Rgba {
            r: 0,
            g: 0,
            b: 0,
            a: 255,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba {
    pub fn with_opacity(mut self, opacity: f32) -> Self {
        let a = (self.a as f32 * opacity.clamp(0.0, 1.0)).round() as u8;
        self.a = a;
        self
    }

    pub fn composite_over(self, dst: Rgba) -> Rgba {
        let sa = self.a as f32 / 255.0;
        let da = dst.a as f32 / 255.0;
        let out_a = sa + da * (1.0 - sa);
        if out_a <= 0.0 {
            return Rgba {
                r: 0,
                g: 0,
                b: 0,
                a: 0,
            };
        }
        let blend = |sc: u8, dc: u8| -> u8 {
            let v = ((sc as f32) * sa + (dc as f32) * da * (1.0 - sa)) / out_a;
            v.round().clamp(0.0, 255.0) as u8
        };
        Rgba {
            r: blend(self.r, dst.r),
            g: blend(self.g, dst.g),
            b: blend(self.b, dst.b),
            a: (out_a * 255.0).round().clamp(0.0, 255.0) as u8,
        }
    }

    pub fn relative_luminance(self) -> f32 {
        fn linearize(c: u8) -> f32 {
            let s = c as f32 / 255.0;
            if s <= 0.03928 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        }
        0.2126 * linearize(self.r) + 0.7152 * linearize(self.g) + 0.0722 * linearize(self.b)
    }

    pub fn contrast_ratio(self, other: Rgba) -> f32 {
        let l1 = self.relative_luminance();
        let l2 = other.relative_luminance();
        let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
        (hi + 0.05) / (lo + 0.05)
    }

    pub fn to_hex(self) -> String {
        if self.a == 255 {
            format!("#{:02X}{:02X}{:02X}", self.r, self.g, self.b)
        } else {
            format!("#{:02X}{:02X}{:02X}{:02X}", self.r, self.g, self.b, self.a)
        }
    }

    pub fn to_ooxml_srgb(self) -> (String, Option<u32>) {
        let rgb = format!("{:02X}{:02X}{:02X}", self.r, self.g, self.b);
        let alpha = if self.a == 255 {
            None
        } else {
            Some(((self.a as f32 / 255.0) * 100_000.0).round() as u32)
        };
        (rgb, alpha)
    }
}
