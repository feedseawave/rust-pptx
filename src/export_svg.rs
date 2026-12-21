use crate::assets::{
    AssetFormat, AssetStore, ImageOptimizeOptions, compute_fit_rects, prepare_asset_for_rect,
};
use crate::charts::{ChartCanvas, render_chart_with};
use crate::connectors::{ArrowGraphic, ConnectorSegment, ResolvedConnector, build_arrow_graphic};
use crate::ir::{
    BulletMarker, Canvas, CellBorders, ChartKind, CustomPath, CustomSubpath, DecorShape, Fill,
    HexColor, ImageFit, PathOp, Rect, Rgba, Stroke, SurfacePattern, TableGridMode, TextAlign,
    TextRun, TextStyle, Theme, VerticalAlign,
};
use crate::layout::{ResolvedContent, ResolvedDeck, ResolvedNode, ResolvedSlide};
use crate::measure::CosmicMeasurer;
use crate::security::write_file_atomic;
use std::collections::HashMap;
use std::f32::consts::{FRAC_PI_2, TAU};
use std::fmt::Write as FmtWrite;
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum SvgError {
    #[error("I/O error writing SVG: {0}")]
    Io(#[from] std::io::Error),
}

/// Options controlling native vector SVG generation.
#[derive(Debug, Clone)]
pub struct SvgOptions {
    /// Convert all text glyphs into exact vector `<path>` outlines via `ttf-parser` (zero font-dependency mode).
    /// When `false` (default), emits editable `<text><tspan>` pre-wrapped with `cosmic-text` exact line breaks.
    pub text_to_path: bool,
    /// Embed external PNG/JPEG/WebP/GIF/SVG assets as base64 `data:` URIs for standalone portable SVGs.
    pub embed_images: bool,
    /// Optional target DPI cap (e.g. `220.0`) for downsampling oversized embedded raster images.
    pub max_image_dpi: Option<f32>,
    /// JPEG quality (`1..=100`, default `85`) used when re-encoding opaque photos.
    pub image_quality: u8,
}

impl Default for SvgOptions {
    fn default() -> Self {
        Self {
            text_to_path: false,
            embed_images: true,
            max_image_dpi: None,
            image_quality: 85,
        }
    }
}

/// Export a single resolved slide / figure to a standalone SVG 1.1 XML string.
pub fn export_slide_svg(
    slide: &ResolvedSlide,
    canvas: &Canvas,
    theme: &Theme,
    measurer: &mut CosmicMeasurer,
    assets: &AssetStore,
    opts: &SvgOptions,
) -> String {
    let mut ctx = SvgWriter::new(opts);
    ctx.draw_background(canvas.rect(), &slide.background);
    if let Some(pat) = &slide.pattern {
        let pid = ctx.register_surface_pattern(pat, 1.0);
        let _ = writeln!(
            ctx.body,
            "<rect x=\"0\" y=\"0\" width=\"{}\" height=\"{}\" fill=\"url(#{pid})\"/>",
            fmt(canvas.width_pt),
            fmt(canvas.height_pt),
        );
    }

    // Interleave nodes and connectors stably by z_index (nodes before connectors on equal z_index).
    let mut items: Vec<(i32, u8, usize)> = Vec::with_capacity(slide.nodes.len() + slide.connectors.len());
    for (i, n) in slide.nodes.iter().enumerate() {
        items.push((n.z_index, 0, i));
    }
    for (i, c) in slide.connectors.iter().enumerate() {
        items.push((c.z_index, 1, i));
    }
    items.sort_by_key(|&(z, kind, idx)| (z, kind, idx));

    for (_, kind, idx) in items {
        if kind == 0 {
            ctx.draw_node(&slide.nodes[idx], theme, measurer, assets);
        } else {
            ctx.draw_connector(&slide.connectors[idx], theme, measurer);
        }
    }

    ctx.finish(canvas.width_pt, canvas.height_pt)
}

/// Write a single resolved slide / figure to `path` atomically.
pub fn write_slide_svg(
    slide: &ResolvedSlide,
    canvas: &Canvas,
    theme: &Theme,
    measurer: &mut CosmicMeasurer,
    assets: &AssetStore,
    path: &Path,
    opts: &SvgOptions,
) -> Result<(), SvgError> {
    let svg = export_slide_svg(slide, canvas, theme, measurer, assets, opts);
    write_file_atomic(path, svg.as_bytes())?;
    Ok(())
}

/// Export every slide in `resolved` to `out_dir/slide-01-<id>.svg`.
pub fn export_deck_svgs(
    resolved: &ResolvedDeck,
    measurer: &mut CosmicMeasurer,
    assets: &AssetStore,
    out_dir: &Path,
    opts: &SvgOptions,
) -> Result<Vec<PathBuf>, SvgError> {
    fs::create_dir_all(out_dir)?;
    let mut paths = Vec::with_capacity(resolved.slides.len());
    for slide in &resolved.slides {
        let safe_id = sanitize_svg_id(&slide.id);
        let path = out_dir.join(format!("slide-{:02}-{safe_id}.svg", slide.index + 1));
        write_slide_svg(slide, &resolved.canvas, &resolved.theme, measurer, assets, &path, opts)?;
        paths.push(path);
    }
    Ok(paths)
}

struct SvgWriter<'a> {
    opts: &'a SvgOptions,
    defs: String,
    body: String,
    next_id: usize,
    shadow_cache: HashMap<String, String>,
}

impl<'a> SvgWriter<'a> {
    fn new(opts: &'a SvgOptions) -> Self {
        Self {
            opts,
            defs: String::with_capacity(2048),
            body: String::with_capacity(16384),
            next_id: 1,
            shadow_cache: HashMap::new(),
        }
    }

    fn alloc_id(&mut self, prefix: &str) -> String {
        let id = format!("{prefix}{}", self.next_id);
        self.next_id += 1;
        id
    }

    fn finish(self, width_pt: f32, height_pt: f32) -> String {
        let mut out = String::with_capacity(self.defs.len() + self.body.len() + 256);
        let _ = write!(
            out,
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <svg xmlns=\"http://www.w3.org/2000/svg\" xmlns:xlink=\"http://www.w3.org/1999/xlink\" \
             width=\"{w}pt\" height=\"{h}pt\" viewBox=\"0 0 {w} {h}\">\n",
            w = fmt(width_pt),
            h = fmt(height_pt),
        );
        if !self.defs.is_empty() {
            out.push_str("<defs>\n");
            out.push_str(&self.defs);
            out.push_str("</defs>\n");
        }
        out.push_str(&self.body);
        out.push_str("</svg>\n");
        out
    }

    fn resolve_fill_attr(&mut self, fill: &Fill, rect: Rect, opacity: f32) -> (String, Option<f32>) {
        match fill {
            Fill::Solid(hex) => {
                let c = hex.to_rgba_lossy().with_opacity(opacity);
                rgba_hex_and_opacity(c)
            }
            Fill::Gradient(g) => {
                let id = self.alloc_id("grad");
                let rad = g.gradient.angle_deg.to_radians();
                let dx = rad.cos();
                let dy = rad.sin();
                let (cx, cy) = rect.center();
                let half = (rect.width * dx.abs() + rect.height * dy.abs()) * 0.5;
                let x1 = cx - dx * half;
                let y1 = cy - dy * half;
                let x2 = cx + dx * half;
                let y2 = cy + dy * half;
                let _ = writeln!(
                    self.defs,
                    "  <linearGradient id=\"{id}\" gradientUnits=\"userSpaceOnUse\" x1=\"{}\" y1=\"{}\" x2=\"{}\" y2=\"{}\">",
                    fmt(x1),
                    fmt(y1),
                    fmt(x2),
                    fmt(y2),
                );
                for stop in &g.gradient.stops {
                    let c = stop.color.to_rgba_lossy().with_opacity(opacity);
                    let (hex, op) = rgba_hex_and_opacity(c);
                    let _ = write!(
                        self.defs,
                        "    <stop offset=\"{}%\" stop-color=\"{hex}\"",
                        fmt(stop.pos.clamp(0.0, 1.0) * 100.0)
                    );
                    if let Some(a) = op {
                        let _ = write!(self.defs, " stop-opacity=\"{}\"", fmt(a));
                    }
                    self.defs.push_str("/>\n");
                }
                self.defs.push_str("  </linearGradient>\n");
                (format!("url(#{id})"), None)
            }
            Fill::Radial(r) => {
                let id = self.alloc_id("rgrad");
                let cx = rect.x + rect.width * r.radial.cx;
                let cy = rect.y + rect.height * r.radial.cy;
                let rad = (rect.width.max(rect.height) * r.radial.radius.max(0.01)).max(1.0);
                let _ = writeln!(
                    self.defs,
                    "  <radialGradient id=\"{id}\" gradientUnits=\"userSpaceOnUse\" cx=\"{}\" cy=\"{}\" r=\"{}\">",
                    fmt(cx),
                    fmt(cy),
                    fmt(rad),
                );
                for stop in &r.radial.stops {
                    let c = stop.color.to_rgba_lossy().with_opacity(opacity);
                    let (hex, op) = rgba_hex_and_opacity(c);
                    let _ = write!(
                        self.defs,
                        "    <stop offset=\"{}%\" stop-color=\"{hex}\"",
                        fmt(stop.pos.clamp(0.0, 1.0) * 100.0)
                    );
                    if let Some(a) = op {
                        let _ = write!(self.defs, " stop-opacity=\"{}\"", fmt(a));
                    }
                    self.defs.push_str("/>\n");
                }
                self.defs.push_str("  </radialGradient>\n");
                (format!("url(#{id})"), None)
            }
        }
    }

    fn register_surface_pattern(&mut self, pattern: &SurfacePattern, opacity: f32) -> String {
        let id = self.alloc_id("pat");
        match pattern {
            SurfacePattern::DotGrid {
                spacing_pt,
                radius_pt,
                color,
            } => {
                let sp = spacing_pt.clamp(4.0, 200.0);
                let r = radius_pt.clamp(0.3, 12.0);
                let (hex, op) = rgba_hex_and_opacity(color.to_rgba_lossy().with_opacity(opacity));
                let op_attr = op.map(|a| format!(" fill-opacity=\"{}\"", fmt(a))).unwrap_or_default();
                let _ = writeln!(
                    self.defs,
                    "  <pattern id=\"{id}\" width=\"{s}\" height=\"{s}\" patternUnits=\"userSpaceOnUse\">\n    <circle cx=\"{h}\" cy=\"{h}\" r=\"{r}\" fill=\"{hex}\"{op_attr}/>\n  </pattern>",
                    s = fmt(sp),
                    h = fmt(sp * 0.5),
                    r = fmt(r),
                );
            }
            SurfacePattern::LineGrid {
                spacing_pt,
                width_pt,
                color,
            } => {
                let sp = spacing_pt.clamp(4.0, 200.0);
                let w = width_pt.clamp(0.25, 4.0);
                let (hex, op) = rgba_hex_and_opacity(color.to_rgba_lossy().with_opacity(opacity));
                let op_attr = op.map(|a| format!(" stroke-opacity=\"{}\"", fmt(a))).unwrap_or_default();
                let _ = writeln!(
                    self.defs,
                    "  <pattern id=\"{id}\" width=\"{s}\" height=\"{s}\" patternUnits=\"userSpaceOnUse\">\n    <path d=\"M {s} 0 L 0 0 0 {s}\" fill=\"none\" stroke=\"{hex}\" stroke-width=\"{w}\"{op_attr}/>\n  </pattern>",
                    s = fmt(sp),
                    w = fmt(w),
                );
            }
            SurfacePattern::CrossGrid {
                spacing_pt,
                size_pt,
                width_pt,
                color,
            } => {
                let sp = spacing_pt.clamp(6.0, 200.0);
                let half = size_pt.clamp(1.0, sp * 0.45) * 0.5;
                let w = width_pt.clamp(0.25, 4.0);
                let c = sp * 0.5;
                let (hex, op) = rgba_hex_and_opacity(color.to_rgba_lossy().with_opacity(opacity));
                let op_attr = op.map(|a| format!(" stroke-opacity=\"{}\"", fmt(a))).unwrap_or_default();
                let _ = writeln!(
                    self.defs,
                    "  <pattern id=\"{id}\" width=\"{s}\" height=\"{s}\" patternUnits=\"userSpaceOnUse\">\n    <path d=\"M {x0} {c} L {x1} {c} M {c} {y0} L {c} {y1}\" fill=\"none\" stroke=\"{hex}\" stroke-width=\"{w}\"{op_attr}/>\n  </pattern>",
                    s = fmt(sp),
                    c = fmt(c),
                    x0 = fmt(c - half),
                    x1 = fmt(c + half),
                    y0 = fmt(c - half),
                    y1 = fmt(c + half),
                    w = fmt(w),
                );
            }
            SurfacePattern::DiagonalHatch {
                spacing_pt,
                width_pt,
                color,
            } => {
                let sp = spacing_pt.clamp(4.0, 120.0);
                let w = width_pt.clamp(0.25, 4.0);
                let (hex, op) = rgba_hex_and_opacity(color.to_rgba_lossy().with_opacity(opacity));
                let op_attr = op.map(|a| format!(" stroke-opacity=\"{}\"", fmt(a))).unwrap_or_default();
                let _ = writeln!(
                    self.defs,
                    "  <pattern id=\"{id}\" width=\"{s}\" height=\"{s}\" patternUnits=\"userSpaceOnUse\">\n    <path d=\"M -1 1 L 1 -1 M 0 {s} L {s} 0 M {sm} {sp} L {sp} {sm}\" fill=\"none\" stroke=\"{hex}\" stroke-width=\"{w}\"{op_attr}/>\n  </pattern>",
                    s = fmt(sp),
                    sm = fmt(sp - 1.0),
                    sp = fmt(sp + 1.0),
                    w = fmt(w),
                );
            }
        }
        id
    }

    fn write_cell_borders(&mut self, rect: Rect, cb: &CellBorders, opacity: f32) {
        for seg in crate::draw_common::resolve_border_segments(rect, cb, opacity) {
            self.write_line(seg.x0, seg.y0, seg.x1, seg.y1, seg.color, seg.width_pt, seg.dashed);
        }
    }

    fn register_shadow(&mut self, sh: &crate::ir::Shadow, opacity: f32) -> String {
        let c = sh.color.to_rgba_lossy().with_opacity(opacity);
        let key = format!(
            "{:.2}_{:.2}_{:.2}_{:02x}{:02x}{:02x}{:02x}",
            sh.offset_x_pt, sh.offset_y_pt, sh.blur_pt, c.r, c.g, c.b, c.a
        );
        if let Some(existing) = self.shadow_cache.get(&key) {
            return existing.clone();
        }
        let id = self.alloc_id("sh");
        let std_dev = (sh.blur_pt * 0.45).max(0.5);
        let (hex, op) = rgba_hex_and_opacity(c);
        let op_v = op.unwrap_or(1.0);
        let _ = write!(
            self.defs,
            "  <filter id=\"{id}\" x=\"-30%\" y=\"-30%\" width=\"160%\" height=\"160%\">\n\
             \x20   <feGaussianBlur in=\"SourceAlpha\" stdDeviation=\"{sd}\"/>\n\
             \x20   <feOffset dx=\"{dx}\" dy=\"{dy}\" result=\"off\"/>\n\
             \x20   <feFlood flood-color=\"{hex}\" flood-opacity=\"{op}\"/>\n\
             \x20   <feComposite in2=\"off\" operator=\"in\"/>\n\
             \x20   <feMerge><feMergeNode/><feMergeNode in=\"SourceGraphic\"/></feMerge>\n\
             \x20 </filter>\n",
            sd = fmt(std_dev),
            dx = fmt(sh.offset_x_pt),
            dy = fmt(sh.offset_y_pt),
            op = fmt(op_v),
        );
        self.shadow_cache.insert(key, id.clone());
        id
    }

    fn register_clip_path(&mut self, d: &str) -> String {
        let id = self.alloc_id("clip");
        let _ = writeln!(self.defs, "  <clipPath id=\"{id}\"><path d=\"{d}\"/></clipPath>");
        id
    }

    fn register_rect_clip(&mut self, rect: Rect) -> String {
        let id = self.alloc_id("clip");
        let _ = writeln!(
            self.defs,
            "  <clipPath id=\"{id}\"><rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\"/></clipPath>",
            fmt(rect.x),
            fmt(rect.y),
            fmt(rect.width.max(0.0)),
            fmt(rect.height.max(0.0)),
        );
        id
    }

    fn draw_background(&mut self, rect: Rect, fill: &Fill) {
        let (fill_attr, op) = self.resolve_fill_attr(fill, rect, 1.0);
        let _ = write!(
            self.body,
            "<rect x=\"0\" y=\"0\" width=\"{}\" height=\"{}\" fill=\"{fill_attr}\"",
            fmt(rect.width),
            fmt(rect.height),
        );
        if let Some(a) = op {
            let _ = write!(self.body, " fill-opacity=\"{}\"", fmt(a));
        }
        self.body.push_str("/>\n");
    }

    fn draw_node(
        &mut self,
        node: &ResolvedNode,
        theme: &Theme,
        measurer: &mut CosmicMeasurer,
        assets: &AssetStore,
    ) {
        let opacity = node.style.opacity.clamp(0.0, 1.0);
        if opacity <= 0.0 {
            return;
        }
        let safe_id = sanitize_svg_id(&node.id);
        let _ = write!(self.body, "<g id=\"node-{safe_id}\"");
        if let Some(tf) = node_transform_attr(node.rect, node.style.rotation_deg, node.style.flip_h, node.style.flip_v) {
            let _ = write!(self.body, " transform=\"{tf}\"");
        }
        self.body.push_str(">\n");

        // Straight decorative lines.
        if node.style.custom_path.is_none()
            && let ResolvedContent::Decor {
                shape: shape @ (DecorShape::LineH | DecorShape::LineV),
                ..
            } = &node.content
        {
            let (color, width, dashed) = if let Some(st) = &node.style.stroke {
                (st.color.to_rgba_lossy().with_opacity(opacity), st.width_pt, st.dashed)
            } else if let Some(fill) = &node.style.fill {
                (
                    fill.representative_rgba().with_opacity(opacity),
                    if *shape == DecorShape::LineH {
                        node.rect.height.max(1.0)
                    } else {
                        node.rect.width.max(1.0)
                    },
                    false,
                )
            } else {
                (theme.border.to_rgba_lossy().with_opacity(opacity), 1.0, false)
            };
            let (x1, y1, x2, y2) = if *shape == DecorShape::LineH {
                let y = node.rect.y + node.rect.height * 0.5;
                (node.rect.x, y, node.rect.right(), y)
            } else {
                let x = node.rect.x + node.rect.width * 0.5;
                (x, node.rect.y, x, node.rect.bottom())
            };
            self.write_line(x1, y1, x2, y2, color, width, dashed);
            self.body.push_str("</g>\n");
            return;
        }

        let decor_shape = match &node.content {
            ResolvedContent::Decor { shape, .. } => *shape,
            _ => DecorShape::Rect,
        };
        let radius = match decor_shape {
            DecorShape::Pill => (node.rect.height * 0.5).max(node.style.radius_pt),
            DecorShape::RoundRect if node.style.radius_pt <= 0.0 => 8.0,
            DecorShape::BrowserFrame if node.style.radius_pt <= 0.0 => 8.0,
            DecorShape::PhoneFrame if node.style.radius_pt <= 0.0 => 22.0,
            _ => node.style.radius_pt,
        };

        let is_open_brace = matches!(
            decor_shape,
            DecorShape::BraceLeft
                | DecorShape::BraceRight
                | DecorShape::BraceTop
                | DecorShape::BraceBottom
        );

        let filter_attr = node.style.shadow.as_ref().map(|sh| {
            let fid = self.register_shadow(sh, opacity);
            format!(" filter=\"url(#{fid})\"")
        });

        // Shape fill, surface pattern, stroke & per-side editorial borders.
        if let Some(cp) = &node.style.custom_path {
            let pat_id = node
                .style
                .pattern
                .as_ref()
                .map(|p| self.register_surface_pattern(p, opacity));
            for sub in &cp.subpaths {
                if let Some(d) = custom_subpath_svg_d(node.rect, sub) {
                    self.write_styled_path(
                        &d,
                        if sub.fill { node.style.fill.as_ref() } else { None },
                        if sub.stroke { node.style.stroke.as_ref() } else { None },
                        node.rect,
                        opacity,
                        filter_attr.as_deref(),
                    );
                    if sub.fill
                        && let Some(pid) = &pat_id
                    {
                        let _ = writeln!(self.body, "  <path d=\"{d}\" fill=\"url(#{pid})\"/>");
                    }
                }
            }
        } else if node.style.fill.is_some()
            || node.style.stroke.is_some()
            || node.style.pattern.is_some()
            || node.style.borders.is_some()
            || is_open_brace
        {
            if let Some(d) = shape_svg_d(node.rect, decor_shape, radius) {
                let effective_stroke = if is_open_brace && node.style.stroke.is_none() {
                    Some(Stroke {
                        color: node
                            .style
                            .fill
                            .as_ref()
                            .map(|f| HexColor(f.representative_rgba().to_hex()))
                            .unwrap_or_else(|| theme.text_muted.clone()),
                        width_pt: 1.5,
                        dashed: false,
                    })
                } else {
                    node.style.stroke.clone()
                };
                if node.style.fill.is_some() || effective_stroke.is_some() {
                    self.write_styled_path(
                        &d,
                        if is_open_brace { None } else { node.style.fill.as_ref() },
                        effective_stroke.as_ref(),
                        node.rect,
                        opacity,
                        filter_attr.as_deref(),
                    );
                }
                if !is_open_brace
                    && let Some(pat) = &node.style.pattern
                {
                    let pid = self.register_surface_pattern(pat, opacity);
                    let _ = writeln!(self.body, "  <path d=\"{d}\" fill=\"url(#{pid})\"/>");
                }
            }
            if let Some(borders) = &node.style.borders {
                self.write_cell_borders(node.rect, borders, opacity);
            }
            // Extra chrome details for BrowserFrame / PhoneFrame wireframes.
            self.draw_wireframe_chrome(node.rect, decor_shape, radius, theme, opacity);
        }

        // Foreground content (note: if flip_h/flip_v was applied on outer <g>, unflip text legibility?
        // Actually matches render_png where text only rotates, never flips!).
        let text_unflip = if node.style.flip_h || node.style.flip_v {
            let (cx, cy) = node.rect.center();
            let sx = if node.style.flip_h { -1.0 } else { 1.0 };
            let sy = if node.style.flip_v { -1.0 } else { 1.0 };
            Some(format!(
                "translate({},{}) scale({},{}) translate({},{})",
                fmt(cx),
                fmt(cy),
                fmt(sx),
                fmt(sy),
                fmt(-cx),
                fmt(-cy)
            ))
        } else {
            None
        };
        if let Some(tf) = &text_unflip {
            let _ = writeln!(self.body, "  <g transform=\"{tf}\">");
        }

        match &node.content {
            ResolvedContent::Container => {}
            ResolvedContent::Text {
                text, runs, style, ..
            } => {
                let fg = style
                    .color
                    .as_ref()
                    .unwrap_or(&theme.text_primary)
                    .to_rgba_lossy()
                    .with_opacity(opacity);
                self.draw_text_block(
                    text,
                    runs,
                    style,
                    theme,
                    node.content_rect,
                    fg,
                    measurer,
                    node.constraints.clip_overflow,
                );
            }
            ResolvedContent::BulletList {
                items,
                marker,
                item_gap_pt,
                indent_pt,
                style,
                item_heights_pt,
                ..
            } => {
                let fg = style
                    .color
                    .as_ref()
                    .unwrap_or(&theme.text_primary)
                    .to_rgba_lossy()
                    .with_opacity(opacity);
                let rect = node.content_rect;
                let base_indent = (*indent_pt).max(0.0);
                let mut y = rect.y;
                let mut counters = [0usize; 9];
                for (i, item) in items.iter().enumerate() {
                    let lvl = (item.level() as usize).min(8);
                    for c in &mut counters[(lvl + 1)..] {
                        *c = 0;
                    }
                    let eff_marker = item.marker_override().unwrap_or(*marker);
                    let pad = if eff_marker == BulletMarker::None {
                        lvl as f32 * base_indent
                    } else {
                        (lvl + 1) as f32 * base_indent
                    };
                    let ih = item_heights_pt
                        .get(i)
                        .copied()
                        .unwrap_or(style.size_pt * style.line_height);
                    let prefix = if eff_marker == BulletMarker::Numbered {
                        let p = format!("{}. ", counters[lvl] + 1);
                        counters[lvl] += 1;
                        p
                    } else if lvl > 0 && eff_marker == BulletMarker::Disc {
                        "◦ ".to_string()
                    } else {
                        eff_marker.prefix(i)
                    };
                    if eff_marker == BulletMarker::Check {
                        let mx = rect.x + lvl as f32 * base_indent;
                        let sz = (style.size_pt * 0.62).clamp(5.0, base_indent.max(5.0) * 0.85);
                        let line_h = style.size_pt * style.line_height.max(1.0);
                        let cy = y + line_h * 0.48;
                        let (hex, op) = rgba_hex_and_opacity(fg);
                        let _ = write!(
                            self.body,
                            "  <path d=\"M {} {} L {} {} L {} {}\" fill=\"none\" stroke=\"{hex}\" stroke-width=\"{}\" stroke-linecap=\"round\" stroke-linejoin=\"round\"",
                            fmt(mx + sz * 0.08),
                            fmt(cy + sz * 0.04),
                            fmt(mx + sz * 0.40),
                            fmt(cy + sz * 0.36),
                            fmt(mx + sz * 0.96),
                            fmt(cy - sz * 0.30),
                            fmt((style.size_pt * 0.13).max(1.2)),
                        );
                        if let Some(a) = op {
                            let _ = write!(self.body, " stroke-opacity=\"{}\"", fmt(a));
                        }
                        self.body.push_str("/>\n");
                    } else if !prefix.is_empty() {
                        let marker_rect = Rect::new(rect.x + lvl as f32 * base_indent, y, base_indent, ih);
                        let mut m_style = style.clone();
                        m_style.align = TextAlign::Left;
                        self.draw_text_block(
                            &prefix,
                            &[],
                            &m_style,
                            theme,
                            marker_rect,
                            fg,
                            measurer,
                            node.constraints.clip_overflow,
                        );
                    }
                    let text_rect = Rect::new(rect.x + pad, y, (rect.width - pad).max(1.0), ih);
                    let runs = item.runs();
                    if runs.is_empty() {
                        let plain = item.plain_text();
                        self.draw_text_block(
                            &plain,
                            &[],
                            style,
                            theme,
                            text_rect,
                            fg,
                            measurer,
                            node.constraints.clip_overflow,
                        );
                    } else {
                        self.draw_text_block(
                            "",
                            runs,
                            style,
                            theme,
                            text_rect,
                            fg,
                            measurer,
                            node.constraints.clip_overflow,
                        );
                    }
                    y += ih + item_gap_pt.max(0.0);
                }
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
                ..
            } => {
                let mut col_xs = Vec::with_capacity(col_widths_pt.len() + 1);
                let mut acc_x = node.content_rect.x;
                for &cw in col_widths_pt {
                    col_xs.push(acc_x);
                    acc_x += cw;
                }
                col_xs.push(acc_x);

                let mut row_ys = Vec::with_capacity(row_heights_pt.len() + 1);
                let mut acc_y = node.content_rect.y;
                for &rh in row_heights_pt {
                    row_ys.push(acc_y);
                    acc_y += rh;
                }
                row_ys.push(acc_y);

                let border = border_color.to_rgba_lossy().with_opacity(opacity);
                let mut row_idx = 0usize;
                if !headers.is_empty() {
                    let y = row_ys.first().copied().unwrap_or(node.content_rect.y);
                    let rh = row_heights_pt.first().copied().unwrap_or(24.0);
                    let h_bg = header_fill.to_rgba_lossy().with_opacity(opacity);
                    let h_fg = header_style
                        .color
                        .as_ref()
                        .unwrap_or(&theme.text_primary)
                        .to_rgba_lossy()
                        .with_opacity(opacity);
                    for (ci, &cw) in col_widths_pt.iter().enumerate() {
                        let cell_rect = Rect::new(col_xs[ci], y, cw, rh);
                        let h_stroke = match grid_lines {
                            TableGridMode::All => Some((border, 0.75, false)),
                            _ => None,
                        };
                        if h_bg.a > 0 || h_stroke.is_some() {
                            self.write_rect(cell_rect, 0.0, if h_bg.a > 0 { Some(h_bg) } else { None }, h_stroke);
                        }
                        if *grid_lines == TableGridMode::Horizontal {
                            self.write_line(
                                cell_rect.x,
                                cell_rect.bottom(),
                                cell_rect.right(),
                                cell_rect.bottom(),
                                border,
                                1.1,
                                false,
                            );
                        }
                        if let Some(txt) = headers.get(ci) {
                            let mut st = header_style.clone();
                            if let Some(&al) = col_aligns.get(ci) {
                                st.align = al;
                            }
                            st.valign = VerticalAlign::Middle;
                            self.draw_text_block(
                                txt,
                                &[],
                                &st,
                                theme,
                                cell_padding.inset_rect(cell_rect),
                                h_fg,
                                measurer,
                                true,
                            );
                        }
                    }
                    row_idx += 1;
                }

                let base_c_fg = cell_style
                    .color
                    .as_ref()
                    .unwrap_or(&theme.text_primary)
                    .to_rgba_lossy()
                    .with_opacity(opacity);
                let mut deferred_borders: Vec<(Rect, Option<&crate::ir::CellBorders>)> = Vec::new();
                for (ri, row) in rows.iter().enumerate() {
                    let gr = row_idx + ri;
                    let y = row_ys.get(gr).copied().unwrap_or(node.content_rect.y);
                    for (ci, cell) in row.iter().enumerate() {
                        if cell.h_merge || cell.v_merge || ci >= col_widths_pt.len() {
                            continue;
                        }
                        let cs = (cell.col_span.max(1) as usize).min(col_widths_pt.len() - ci);
                        let rs = (cell.row_span.max(1) as usize)
                            .min(row_heights_pt.len().saturating_sub(gr).max(1));
                        let x = col_xs[ci];
                        let cw = col_xs.get(ci + cs).copied().unwrap_or(x) - x;
                        let rh = row_ys.get(gr + rs).copied().unwrap_or(y + 22.0) - y;
                        let cell_rect = Rect::new(x, y, cw, rh);

                        if let Some(bg_hex) = cell.fill.as_ref() {
                            self.write_rect(
                                cell_rect,
                                0.0,
                                Some(bg_hex.to_rgba_lossy().with_opacity(opacity)),
                                None,
                            );
                        } else if cell.borders.is_none() {
                            let bg_opt = if ri % 2 == 1 {
                                zebra_fill.as_ref().or(match grid_lines {
                                    TableGridMode::All => Some(&theme.surface),
                                    _ => None,
                                })
                            } else {
                                match grid_lines {
                                    TableGridMode::All => Some(&theme.surface),
                                    _ => None,
                                }
                            };
                            if let Some(bg_hex) = bg_opt {
                                self.write_rect(
                                    cell_rect,
                                    0.0,
                                    Some(bg_hex.to_rgba_lossy().with_opacity(opacity)),
                                    None,
                                );
                            }
                        }
                        deferred_borders.push((cell_rect, cell.borders.as_ref()));

                        if !cell.text.is_empty() {
                            let mut st = TextStyle::merged_over(cell.text_style.as_ref(), cell_style);
                            if let Some(al) = cell.align.or_else(|| col_aligns.get(ci).copied()) {
                                st.align = al;
                            }
                            st.valign = cell.valign.unwrap_or(VerticalAlign::Middle);
                            let fg = cell
                                .text_style
                                .as_ref()
                                .and_then(|o| o.color.as_ref())
                                .map(|c| c.to_rgba_lossy().with_opacity(opacity))
                                .unwrap_or(base_c_fg);
                            self.draw_text_block(
                                &cell.text,
                                &[],
                                &st,
                                theme,
                                cell_padding.inset_rect(cell_rect),
                                fg,
                                measurer,
                                true,
                            );
                        }
                    }
                }
                for (cell_rect, cb_opt) in deferred_borders {
                    if let Some(cb) = cb_opt {
                        self.write_cell_borders(cell_rect, cb, opacity);
                    } else {
                        match grid_lines {
                            TableGridMode::All => {
                                self.write_rect(cell_rect, 0.0, None, Some((border, 0.6, false)));
                            }
                            TableGridMode::Horizontal => {
                                self.write_line(
                                    cell_rect.x,
                                    cell_rect.bottom(),
                                    cell_rect.right(),
                                    cell_rect.bottom(),
                                    border.with_opacity(0.65),
                                    0.55,
                                    false,
                                );
                            }
                            TableGridMode::None => {}
                        }
                    }
                }
            }
            ResolvedContent::Image {
                asset_key,
                fit,
                crop,
                clip_shape,
                ..
            } => {
                self.draw_asset_in_rect(
                    asset_key,
                    node.content_rect,
                    *fit,
                    *crop,
                    *clip_shape,
                    node.style.custom_path.as_ref(),
                    radius,
                    opacity,
                    assets,
                );
            }
            ResolvedContent::ChartSlot {
                title,
                chart_kind,
                data_ref,
                data,
                caption,
                preview_svg,
            } => {
                if let Some(chart_data) = data {
                    render_chart_with(
                        self,
                        node.content_rect,
                        title,
                        *chart_kind,
                        chart_data,
                        caption.as_deref(),
                        theme,
                        measurer,
                        opacity,
                    );
                } else if let Some(svg_key) = preview_svg {
                    self.draw_asset_in_rect(
                        svg_key,
                        node.content_rect,
                        ImageFit::Contain,
                        None,
                        DecorShape::Rect,
                        None,
                        radius,
                        opacity,
                        assets,
                    );
                } else {
                    self.draw_chart_placeholder(
                        node.content_rect,
                        title,
                        *chart_kind,
                        data_ref,
                        caption.as_deref(),
                        theme,
                        measurer,
                        opacity,
                    );
                }
            }
            ResolvedContent::Decor {
                label,
                style,
                svg_key,
                ..
            } => {
                if let Some(key) = svg_key {
                    self.draw_asset_in_rect(
                        key,
                        node.content_rect,
                        ImageFit::Contain,
                        None,
                        DecorShape::Rect,
                        None,
                        radius,
                        opacity,
                        assets,
                    );
                }
                if let (Some(text), Some(ts)) = (label, style) {
                    let fg = ts
                        .color
                        .as_ref()
                        .unwrap_or(&theme.text_primary)
                        .to_rgba_lossy()
                        .with_opacity(opacity);
                    self.draw_text_block(
                        text,
                        &[],
                        ts,
                        theme,
                        node.content_rect,
                        fg,
                        measurer,
                        node.constraints.clip_overflow,
                    );
                }
            }
        }

        if text_unflip.is_some() {
            self.body.push_str("  </g>\n");
        }
        self.body.push_str("</g>\n");
    }

    fn draw_wireframe_chrome(
        &mut self,
        rect: Rect,
        shape: DecorShape,
        radius: f32,
        theme: &Theme,
        opacity: f32,
    ) {
        let border_c = theme.border.to_rgba_lossy().with_opacity(opacity);
        match shape {
            DecorShape::BrowserFrame => {
                let bar_h = 24.0f32.min(rect.height * 0.25);
                if bar_h >= 12.0 {
                    // Subtle chrome bar divider.
                    self.write_line(
                        rect.x,
                        rect.y + bar_h,
                        rect.right(),
                        rect.y + bar_h,
                        border_c,
                        0.85,
                        false,
                    );
                    // Three macOS-style traffic light dots.
                    let cy = rect.y + bar_h * 0.5;
                    let r = (bar_h * 0.18).clamp(2.2, 4.0);
                    let colors = [
                        Rgba { r: 239, g: 68, b: 68, a: 220 }.with_opacity(opacity),
                        Rgba { r: 245, g: 158, b: 11, a: 220 }.with_opacity(opacity),
                        Rgba { r: 34, g: 197, b: 94, a: 220 }.with_opacity(opacity),
                    ];
                    for (i, c) in colors.into_iter().enumerate() {
                        let cx = rect.x + 12.0 + i as f32 * (r * 3.1);
                        if cx + r < rect.right() {
                            self.write_circle(cx, cy, r, c);
                        }
                    }
                    // Subtle URL address pill in center.
                    let pill_w = (rect.width * 0.42).clamp(36.0, 220.0);
                    let pill_h = (bar_h * 0.52).max(8.0);
                    let px = rect.x + (rect.width - pill_w) * 0.5;
                    let py = rect.y + (bar_h - pill_h) * 0.5;
                    if px > rect.x + 48.0 {
                        let pill_c = Rgba { r: 148, g: 163, b: 184, a: 45 }.with_opacity(opacity);
                        self.write_rect(
                            Rect::new(px, py, pill_w, pill_h),
                            pill_h * 0.5,
                            Some(pill_c),
                            None,
                        );
                    }
                }
            }
            DecorShape::PhoneFrame => {
                // Top dynamic-island / speaker notch pill.
                let nw = (rect.width * 0.28).clamp(26.0, 84.0);
                let nh = (rect.height * 0.018).clamp(5.0, 12.0);
                let nx = rect.x + (rect.width - nw) * 0.5;
                let ny = rect.y + (radius * 0.45).max(8.0);
                if rect.height > 80.0 {
                    let pill_c = Rgba { r: 15, g: 23, b: 42, a: 180 }.with_opacity(opacity);
                    self.write_rect(Rect::new(nx, ny, nw, nh), nh * 0.5, Some(pill_c), None);
                    // Bottom home indicator bar.
                    let hw = (rect.width * 0.34).clamp(32.0, 110.0);
                    let hh = 3.2f32;
                    let hx = rect.x + (rect.width - hw) * 0.5;
                    let hy = rect.bottom() - 10.0;
                    let home_c = Rgba { r: 148, g: 163, b: 184, a: 170 }.with_opacity(opacity);
                    self.write_rect(Rect::new(hx, hy, hw, hh), hh * 0.5, Some(home_c), None);
                }
            }
            _ => {}
        }
    }

    fn draw_connector(
        &mut self,
        conn: &ResolvedConnector,
        theme: &Theme,
        measurer: &mut CosmicMeasurer,
    ) {
        let safe_id = sanitize_svg_id(&conn.id);
        let _ = writeln!(self.body, "<g id=\"connector-{safe_id}\">");

        let stroke_c = conn.color.to_rgba_lossy();
        let (hex, op) = rgba_hex_and_opacity(stroke_c);

        if !conn.segments.is_empty() {
            let mut d = String::with_capacity(conn.segments.len() * 32);
            for (i, seg) in conn.segments.iter().enumerate() {
                match *seg {
                    ConnectorSegment::Line { x0, y0, x1, y1 } => {
                        if i == 0 {
                            let _ = write!(d, "M {} {} ", fmt(x0), fmt(y0));
                        }
                        let _ = write!(d, "L {} {} ", fmt(x1), fmt(y1));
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
                            let _ = write!(d, "M {} {} ", fmt(x0), fmt(y0));
                        }
                        let _ = write!(
                            d,
                            "C {} {}, {} {}, {} {} ",
                            fmt(c1x),
                            fmt(c1y),
                            fmt(c2x),
                            fmt(c2y),
                            fmt(x1),
                            fmt(y1),
                        );
                    }
                }
            }
            let _ = write!(
                self.body,
                "  <path d=\"{}\" fill=\"none\" stroke=\"{hex}\" stroke-width=\"{}\" stroke-linecap=\"round\" stroke-linejoin=\"round\"",
                d.trim_end(),
                fmt(conn.width_pt.max(0.5)),
            );
            if let Some(a) = op {
                let _ = write!(self.body, " stroke-opacity=\"{}\"", fmt(a));
            }
            if conn.dashed {
                self.body.push_str(" stroke-dasharray=\"5 4\"");
            }
            self.body.push_str("/>\n");
        }

        // Arrowheads at start and end.
        for g in [
            build_arrow_graphic(
                conn.start_pt,
                [-conn.start_tangent[0], -conn.start_tangent[1]],
                conn.start_arrow,
                conn.width_pt,
            ),
            build_arrow_graphic(conn.end_pt, conn.end_tangent, conn.end_arrow, conn.width_pt),
        ]
        .into_iter()
        .flatten()
        {
            match g {
                ArrowGraphic::Polygon(pts) => {
                    let pts_str: String = pts
                        .iter()
                        .map(|[x, y]| format!("{},{}", fmt(*x), fmt(*y)))
                        .collect::<Vec<_>>()
                        .join(" ");
                    let _ = write!(self.body, "  <polygon points=\"{pts_str}\" fill=\"{hex}\"");
                    if let Some(a) = op {
                        let _ = write!(self.body, " fill-opacity=\"{}\"", fmt(a));
                    }
                    self.body.push_str("/>\n");
                }
                ArrowGraphic::Circle { cx, cy, r } => {
                    self.write_circle(cx, cy, r, stroke_c);
                }
                ArrowGraphic::Line { x0, y0, x1, y1 } => {
                    self.write_line(x0, y0, x1, y1, stroke_c, conn.width_pt.max(1.2), false);
                }
            }
        }

        // Optional inline label with halo pill.
        if let Some(label) = &conn.label {
            if let Some(bg) = &label.bg {
                self.write_rect(label.rect, 4.0, Some(bg.to_rgba_lossy()), None);
            }
            self.draw_text_block(
                &label.text,
                &[],
                &label.style,
                theme,
                label.rect,
                label.fg.to_rgba_lossy(),
                measurer,
                false,
            );
        }

        self.body.push_str("</g>\n");
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_asset_in_rect(
        &mut self,
        key: &str,
        dst: Rect,
        fit: ImageFit,
        crop: Option<[f32; 4]>,
        clip_shape: DecorShape,
        custom_path: Option<&CustomPath>,
        radius_pt: f32,
        opacity: f32,
        assets: &AssetStore,
    ) {
        if dst.width <= 0.5 || dst.height <= 0.5 {
            return;
        }
        let Some(asset) = assets.get(key) else {
            self.write_rect(
                dst,
                0.0,
                Some(Rgba { r: 226, g: 232, b: 240, a: 180 }),
                Some((Rgba { r: 148, g: 163, b: 184, a: 220 }, 1.0, true)),
            );
            return;
        };
        if !self.opts.embed_images {
            return;
        }

        let (uv, draw_dst) = if let Some([l, t, r, b]) = crop {
            let uw = (1.0 - l - r).max(1e-4);
            let vh = (1.0 - t - b).max(1e-4);
            (Rect::new(l, t, uw, vh), dst)
        } else {
            compute_fit_rects(asset.width_px.max(1), asset.height_px.max(1), dst, fit)
        };

        // Map cropped sub-rect `uv` so the full image is positioned at `(img_x, img_y, img_w, img_h)`.
        let img_w = draw_dst.width / uv.width.max(1e-4);
        let img_h = draw_dst.height / uv.height.max(1e-4);
        let img_x = draw_dst.x - uv.x * img_w;
        let img_y = draw_dst.y - uv.y * img_h;

        let need_clip = crop.is_some()
            || fit == ImageFit::Cover
            || radius_pt > 0.25
            || clip_shape != DecorShape::Rect
            || custom_path.is_some();
        let clip_id = if need_clip {
            let clip_d = custom_path
                .and_then(|cp| {
                    let mut combined = String::new();
                    for sub in &cp.subpaths {
                        if sub.fill
                            && let Some(sd) = custom_subpath_svg_d(dst, sub)
                        {
                            if !combined.is_empty() {
                                combined.push(' ');
                            }
                            combined.push_str(&sd);
                        }
                    }
                    if combined.is_empty() { None } else { Some(combined) }
                })
                .or_else(|| shape_svg_d(dst, clip_shape, radius_pt));
            clip_d.map(|d| self.register_clip_path(&d))
        } else {
            None
        };

        let (mime, raw_owned);
        let bytes_ref: &[u8] = if asset.format == AssetFormat::Svg {
            mime = "image/svg+xml";
            &asset.raw_bytes
        } else {
            let opt = ImageOptimizeOptions {
                max_dpi: self.opts.max_image_dpi,
                jpeg_quality: self.opts.image_quality,
            };
            if let Ok(prep) = prepare_asset_for_rect(asset, draw_dst, Some(uv), opt) {
                mime = prep.content_type;
                raw_owned = prep.bytes;
                &raw_owned
            } else {
                mime = asset.format.content_type();
                &asset.raw_bytes
            }
        };
        let b64 = encode_base64(bytes_ref);
        let _ = write!(
            self.body,
            "  <image x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" preserveAspectRatio=\"none\" href=\"data:{mime};base64,{b64}\"",
            fmt(img_x),
            fmt(img_y),
            fmt(img_w),
            fmt(img_h),
        );
        if opacity < 0.999 {
            let _ = write!(self.body, " opacity=\"{}\"", fmt(opacity));
        }
        if let Some(cid) = clip_id {
            let _ = write!(self.body, " clip-path=\"url(#{cid})\"");
        }
        self.body.push_str("/>\n");
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_chart_placeholder(
        &mut self,
        content_rect: Rect,
        title: &str,
        chart_kind: ChartKind,
        data_ref: &str,
        caption: Option<&str>,
        theme: &Theme,
        measurer: &mut CosmicMeasurer,
        opacity: f32,
    ) {
        let title_fg = theme.text_primary.to_rgba_lossy().with_opacity(opacity);
        let muted_fg = theme.text_muted.to_rgba_lossy().with_opacity(opacity);
        self.draw_text_block(
            title,
            &[],
            &theme.typography.card_title,
            theme,
            Rect::new(content_rect.x, content_rect.y, content_rect.width, 22.0),
            title_fg,
            measurer,
            true,
        );
        let meta = format!("[{chart_kind:?} · {data_ref}]");
        self.draw_text_block(
            &meta,
            &[],
            &theme.typography.caption,
            theme,
            Rect::new(content_rect.x, content_rect.y + 22.0, content_rect.width, 16.0),
            muted_fg,
            measurer,
            true,
        );
        let plot_top = content_rect.y + 44.0;
        let plot_bottom = content_rect.bottom() - if caption.is_some() { 18.0 } else { 4.0 };
        let plot_h = (plot_bottom - plot_top).max(12.0);
        let plot_w = content_rect.width.max(20.0);
        let accent = theme.accent.to_rgba_lossy().with_opacity(opacity * 0.45);
        let accent_hi = theme.accent.to_rgba_lossy().with_opacity(opacity * 0.78);
        let bars = [0.38f32, 0.64, 0.52, 0.86, 0.71, 0.92];
        let gap = 8.0f32;
        let bw = ((plot_w - gap * (bars.len() - 1) as f32) / bars.len() as f32).max(6.0);
        for (i, frac) in bars.iter().enumerate() {
            let bh = plot_h * *frac;
            let bx = content_rect.x + i as f32 * (bw + gap);
            let by = plot_bottom - bh;
            let c = if i % 2 == 1 { accent_hi } else { accent };
            self.write_rect(Rect::new(bx, by, bw, bh), 3.0, Some(c), None);
        }
        if let Some(cap) = caption {
            self.draw_text_block(
                cap,
                &[],
                &theme.typography.caption,
                theme,
                Rect::new(content_rect.x, plot_bottom + 4.0, content_rect.width, 14.0),
                muted_fg,
                measurer,
                true,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_text_block(
        &mut self,
        text: &str,
        runs: &[TextRun],
        style: &TextStyle,
        theme: &Theme,
        rect: Rect,
        fg: Rgba,
        measurer: &mut CosmicMeasurer,
        clip_to_rect: bool,
    ) {
        if rect.width <= 0.5 {
            return;
        }
        let single_run;
        let active_runs: &[TextRun] = if !runs.is_empty() {
            if runs.iter().all(|r| r.text.is_empty()) {
                return;
            }
            runs
        } else if !text.is_empty() {
            single_run = [TextRun {
                text: text.to_string(),
                underline: Some(style.underline),
                strikethrough: Some(style.strikethrough),
                ..Default::default()
            }];
            &single_run
        } else {
            return;
        };

        let (buffer, _, _) =
            measurer.build_shaped_buffer_runs(active_runs, style, fg, theme, Some(rect.width), 1.0);

        let mut content_h = 0.0f32;
        for run in buffer.layout_runs() {
            content_h = content_h.max(run.line_top + run.line_height);
        }
        let y_off = match style.valign {
            VerticalAlign::Top => 0.0,
            VerticalAlign::Middle => ((rect.height - content_h) * 0.5).max(0.0),
            VerticalAlign::Bottom => (rect.height - content_h).max(0.0),
        };
        let ox = rect.x;
        let oy = rect.y + y_off;

        let clip_id = if clip_to_rect {
            Some(self.register_rect_clip(rect))
        } else {
            None
        };
        if let Some(cid) = &clip_id {
            let _ = writeln!(self.body, "  <g clip-path=\"url(#{cid})\">");
        }

        // Highlights & underline/strikethrough collection.
        let mut lines: Vec<(f32, f32, f32, f32, Rgba)> = Vec::new();
        for lrun in buffer.layout_runs() {
            for g in lrun.glyphs {
                if let Some(tr) = active_runs.get(g.metadata) {
                    if let Some(hl) = &tr.highlight {
                        self.write_rect(
                            Rect::new(ox + g.x, oy + lrun.line_top, g.w, lrun.line_height),
                            0.0,
                            Some(hl.to_rgba_lossy()),
                            None,
                        );
                    }
                    let under = tr.underline.unwrap_or(style.underline) || tr.link.is_some();
                    let strike = tr.strikethrough.unwrap_or(style.strikethrough);
                    if under || strike {
                        let lc = g
                            .color_opt
                            .map(|c| Rgba { r: c.r(), g: c.g(), b: c.b(), a: c.a() })
                            .unwrap_or(fg);
                        let thick = (g.font_size * 0.06).max(0.75);
                        if under {
                            let uy = oy + lrun.line_y + g.font_size * 0.12;
                            lines.push((ox + g.x, uy, ox + g.x + g.w, thick, lc));
                        }
                        if strike {
                            let sy = oy + lrun.line_y - g.font_size * 0.3;
                            lines.push((ox + g.x, sy, ox + g.x + g.w, thick, lc));
                        }
                    }
                }
            }
        }

        let (font_system, _) = measurer.font_system_and_cache();

        if self.opts.text_to_path {
            // Exact vector glyph outlines via `ttf-parser` (zero external font dependencies).
            let mut by_color: Vec<(Rgba, String)> = Vec::new();
            for lrun in buffer.layout_runs() {
                for g in lrun.glyphs {
                    let gc = g
                        .color_opt
                        .map(|c| Rgba { r: c.r(), g: c.g(), b: c.b(), a: c.a() })
                        .unwrap_or(fg);
                    if gc.a == 0 {
                        continue;
                    }
                    let gx = ox + g.x + g.x_offset;
                    let gy = oy + lrun.line_y - g.y_offset;
                    let mut path_buf = String::new();
                    font_system.db().with_face_data(g.font_id, |bytes, face_index| {
                        if let Ok(face) = ttf_parser::Face::parse(bytes, face_index) {
                            let upem = face.units_per_em().max(1) as f32;
                            let s = g.font_size / upem;
                            let mut builder = SvgGlyphOutliner {
                                d: &mut path_buf,
                                gx,
                                gy,
                                scale: s,
                            };
                            let _ = face.outline_glyph(ttf_parser::GlyphId(g.glyph_id), &mut builder);
                        }
                    });
                    if !path_buf.is_empty() {
                        if let Some((_, existing)) = by_color.last_mut().filter(|(c, _)| *c == gc) {
                            existing.push(' ');
                            existing.push_str(&path_buf);
                        } else {
                            by_color.push((gc, path_buf));
                        }
                    }
                }
            }
            for (c, d) in by_color {
                let (hex, op) = rgba_hex_and_opacity(c);
                let _ = write!(self.body, "  <path d=\"{d}\" fill=\"{hex}\"");
                if let Some(a) = op {
                    let _ = write!(self.body, " fill-opacity=\"{}\"", fmt(a));
                }
                self.body.push_str("/>\n");
            }
        } else {
            // Editable `<text><tspan>` preserving exact `cosmic-text` line breaks & per-run font families.
            for lrun in buffer.layout_runs() {
                if lrun.glyphs.is_empty() {
                    continue;
                }
                let baseline_y = oy + lrun.line_y;
                let _ = write!(self.body, "  <text xml:space=\"preserve\" y=\"{}\">", fmt(baseline_y));

                let mut i = 0usize;
                while i < lrun.glyphs.len() {
                    let g0 = &lrun.glyphs[i];
                    let color0 = g0
                        .color_opt
                        .map(|c| Rgba { r: c.r(), g: c.g(), b: c.b(), a: c.a() })
                        .unwrap_or(fg);
                    let font_id0 = g0.font_id;
                    let size0 = g0.font_size;
                    let meta0 = g0.metadata;
                    let start_x = ox + g0.x;

                    let mut byte_start = g0.start;
                    let mut byte_end = g0.end;
                    let mut j = i + 1;
                    while j < lrun.glyphs.len() {
                        let gj = &lrun.glyphs[j];
                        let cj = gj
                            .color_opt
                            .map(|c| Rgba { r: c.r(), g: c.g(), b: c.b(), a: c.a() })
                            .unwrap_or(fg);
                        if gj.font_id == font_id0
                            && (gj.font_size - size0).abs() < 0.05
                            && cj == color0
                            && gj.metadata == meta0
                            && gj.start >= byte_end
                        {
                            byte_end = byte_end.max(gj.end);
                            j += 1;
                        } else {
                            break;
                        }
                    }

                    // Clamp safely to char boundaries.
                    let text_len = lrun.text.len();
                    byte_start = byte_start.min(text_len);
                    byte_end = byte_end.min(text_len);
                    if byte_start < byte_end
                        && lrun.text.is_char_boundary(byte_start)
                        && lrun.text.is_char_boundary(byte_end)
                    {
                        let slice = &lrun.text[byte_start..byte_end];
                        let (family, weight, italic) = font_system
                            .db()
                            .face(font_id0)
                            .map(|fi| {
                                let fam = fi
                                    .families
                                    .first()
                                    .map(|(n, _)| n.as_str())
                                    .unwrap_or("sans-serif");
                                let it = !matches!(fi.style, fontdb::Style::Normal);
                                (fam, fi.weight.0, it)
                            })
                            .unwrap_or(("sans-serif", style.weight.to_u16(), style.italic));
                        let (hex, op) = rgba_hex_and_opacity(color0);
                        let link = active_runs.get(meta0).and_then(|tr| tr.link.as_deref());
                        let valid_link = link.filter(|u| {
                            u.starts_with("https://")
                                || u.starts_with("http://")
                                || u.starts_with("mailto:")
                        });
                        if let Some(href) = valid_link {
                            let _ = write!(self.body, "<a href=\"{}\">", escape_xml_attr(href));
                        }
                        let _ = write!(
                            self.body,
                            "<tspan x=\"{}\" font-family=\"{}, sans-serif\" font-size=\"{}\" font-weight=\"{weight}\" fill=\"{hex}\"",
                            fmt(start_x),
                            escape_xml_attr(family),
                            fmt(size0),
                        );
                        if italic {
                            self.body.push_str(" font-style=\"italic\"");
                        }
                        if style.letter_spacing_pt.abs() > 0.01 {
                            let _ = write!(self.body, " letter-spacing=\"{}\"", fmt(style.letter_spacing_pt));
                        }
                        if let Some(a) = op {
                            let _ = write!(self.body, " fill-opacity=\"{}\"", fmt(a));
                        }
                        self.body.push('>');
                        self.body.push_str(&escape_xml_text(slice));
                        self.body.push_str("</tspan>");
                        if valid_link.is_some() {
                            self.body.push_str("</a>");
                        }
                    }
                    i = j;
                }
                self.body.push_str("</text>\n");
            }
        }

        for (x0, y, x1, thick, lc) in lines {
            self.write_rect(Rect::new(x0, y, (x1 - x0).max(0.5), thick), 0.0, Some(lc), None);
        }

        if clip_id.is_some() {
            self.body.push_str("  </g>\n");
        }
    }

    fn write_styled_path(
        &mut self,
        d: &str,
        fill: Option<&Fill>,
        stroke: Option<&Stroke>,
        rect: Rect,
        opacity: f32,
        filter_attr: Option<&str>,
    ) {
        let fill_part = if let Some(f) = fill {
            let (fa, op) = self.resolve_fill_attr(f, rect, opacity);
            match op {
                Some(a) => format!(" fill=\"{fa}\" fill-opacity=\"{}\"", fmt(a)),
                None => format!(" fill=\"{fa}\""),
            }
        } else {
            " fill=\"none\"".to_string()
        };
        let stroke_part = if let Some(st) = stroke {
            let c = st.color.to_rgba_lossy().with_opacity(opacity);
            let (hex, op) = rgba_hex_and_opacity(c);
            let mut s = format!(" stroke=\"{hex}\" stroke-width=\"{}\"", fmt(st.width_pt.max(0.4)));
            if let Some(a) = op {
                let _ = write!(s, " stroke-opacity=\"{}\"", fmt(a));
            }
            if st.dashed {
                s.push_str(" stroke-dasharray=\"5 4\"");
            }
            s.push_str(" stroke-linecap=\"round\" stroke-linejoin=\"round\"");
            s
        } else {
            String::new()
        };
        let flt = filter_attr.unwrap_or("");
        let _ = writeln!(self.body, "  <path d=\"{d}\"{fill_part}{stroke_part}{flt}/>");
    }

    fn write_rect(
        &mut self,
        rect: Rect,
        radius_pt: f32,
        fill: Option<Rgba>,
        stroke: Option<(Rgba, f32, bool)>,
    ) {
        if rect.width <= 0.0 || rect.height <= 0.0 {
            return;
        }
        let _ = write!(
            self.body,
            "  <rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\"",
            fmt(rect.x),
            fmt(rect.y),
            fmt(rect.width),
            fmt(rect.height),
        );
        let r = radius_pt.clamp(0.0, (rect.width * 0.5).min(rect.height * 0.5));
        if r > 0.25 {
            let _ = write!(self.body, " rx=\"{}\" ry=\"{}\"", fmt(r), fmt(r));
        }
        if let Some(c) = fill {
            let (hex, op) = rgba_hex_and_opacity(c);
            let _ = write!(self.body, " fill=\"{hex}\"");
            if let Some(a) = op {
                let _ = write!(self.body, " fill-opacity=\"{}\"", fmt(a));
            }
        } else {
            self.body.push_str(" fill=\"none\"");
        }
        if let Some((sc, sw, dashed)) = stroke {
            let (hex, op) = rgba_hex_and_opacity(sc);
            let _ = write!(self.body, " stroke=\"{hex}\" stroke-width=\"{}\"", fmt(sw));
            if let Some(a) = op {
                let _ = write!(self.body, " stroke-opacity=\"{}\"", fmt(a));
            }
            if dashed {
                self.body.push_str(" stroke-dasharray=\"5 4\"");
            }
        }
        self.body.push_str("/>\n");
    }

    #[allow(clippy::too_many_arguments)]
    fn write_line(
        &mut self,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        color: Rgba,
        width: f32,
        dashed: bool,
    ) {
        if color.a == 0 || width <= 0.0 {
            return;
        }
        let (hex, op) = rgba_hex_and_opacity(color);
        let _ = write!(
            self.body,
            "  <line x1=\"{}\" y1=\"{}\" x2=\"{}\" y2=\"{}\" stroke=\"{hex}\" stroke-width=\"{}\" stroke-linecap=\"round\"",
            fmt(x0),
            fmt(y0),
            fmt(x1),
            fmt(y1),
            fmt(width.max(0.5)),
        );
        if let Some(a) = op {
            let _ = write!(self.body, " stroke-opacity=\"{}\"", fmt(a));
        }
        if dashed {
            self.body.push_str(" stroke-dasharray=\"5 4\"");
        }
        self.body.push_str("/>\n");
    }

    fn write_circle(&mut self, cx: f32, cy: f32, r: f32, color: Rgba) {
        if color.a == 0 || r <= 0.0 {
            return;
        }
        let (hex, op) = rgba_hex_and_opacity(color);
        let _ = write!(
            self.body,
            "  <circle cx=\"{}\" cy=\"{}\" r=\"{}\" fill=\"{hex}\"",
            fmt(cx),
            fmt(cy),
            fmt(r),
        );
        if let Some(a) = op {
            let _ = write!(self.body, " fill-opacity=\"{}\"", fmt(a));
        }
        self.body.push_str("/>\n");
    }
}

impl ChartCanvas for SvgWriter<'_> {
    fn fill_rect(&mut self, rect: Rect, color: Rgba) {
        self.write_rect(rect, 0.0, Some(color), None);
    }

    fn fill_rounded_rect(&mut self, rect: Rect, radius_pt: f32, color: Rgba) {
        self.write_rect(rect, radius_pt, Some(color), None);
    }

    fn stroke_line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, color: Rgba, width: f32) {
        self.write_line(x0, y0, x1, y1, color, width, false);
    }

    fn stroke_line_styled(
        &mut self,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        color: Rgba,
        width: f32,
        dashed: bool,
    ) {
        self.write_line(x0, y0, x1, y1, color, width, dashed);
    }

    fn fill_polygon(&mut self, pts: &[(f32, f32)], color: Rgba) {
        if pts.len() < 3 || color.a == 0 {
            return;
        }
        let (hex, op) = rgba_hex_and_opacity(color);
        let pts_str: String = pts
            .iter()
            .map(|&(x, y)| format!("{},{}", fmt(x), fmt(y)))
            .collect::<Vec<_>>()
            .join(" ");
        let _ = write!(self.body, "  <polygon points=\"{pts_str}\" fill=\"{hex}\"");
        if let Some(a) = op {
            let _ = write!(self.body, " fill-opacity=\"{}\"", fmt(a));
        }
        self.body.push_str("/>\n");
    }

    fn fill_vertical_gradient_polygon(
        &mut self,
        pts: &[(f32, f32)],
        top_y: f32,
        bottom_y: f32,
        top_color: Rgba,
        bottom_color: Rgba,
    ) {
        if pts.len() < 3 || (top_color.a == 0 && bottom_color.a == 0) {
            return;
        }
        let id = self.alloc_id("agrad");
        let (th, top_op) = rgba_hex_and_opacity(top_color);
        let (bh, bot_op) = rgba_hex_and_opacity(bottom_color);
        let _ = writeln!(
            self.defs,
            "  <linearGradient id=\"{id}\" gradientUnits=\"userSpaceOnUse\" x1=\"0\" y1=\"{}\" x2=\"0\" y2=\"{}\">",
            fmt(top_y),
            fmt(bottom_y),
        );
        let _ = write!(self.defs, "    <stop offset=\"0%\" stop-color=\"{th}\"");
        if let Some(a) = top_op {
            let _ = write!(self.defs, " stop-opacity=\"{}\"", fmt(a));
        }
        self.defs.push_str("/>\n");
        let _ = write!(self.defs, "    <stop offset=\"100%\" stop-color=\"{bh}\"");
        if let Some(a) = bot_op {
            let _ = write!(self.defs, " stop-opacity=\"{}\"", fmt(a));
        }
        self.defs.push_str("/>\n  </linearGradient>\n");
        let pts_str: String = pts
            .iter()
            .map(|&(x, y)| format!("{},{}", fmt(x), fmt(y)))
            .collect::<Vec<_>>()
            .join(" ");
        let _ = writeln!(self.body, "  <polygon points=\"{pts_str}\" fill=\"url(#{id})\"/>");
    }

    fn stroke_polyline(&mut self, pts: &[(f32, f32)], color: Rgba, width: f32) {
        if pts.len() < 2 || color.a == 0 {
            return;
        }
        let (hex, op) = rgba_hex_and_opacity(color);
        let pts_str: String = pts
            .iter()
            .map(|&(x, y)| format!("{},{}", fmt(x), fmt(y)))
            .collect::<Vec<_>>()
            .join(" ");
        let _ = write!(
            self.body,
            "  <polyline points=\"{pts_str}\" fill=\"none\" stroke=\"{hex}\" stroke-width=\"{}\" stroke-linecap=\"round\" stroke-linejoin=\"round\"",
            fmt(width.max(0.5)),
        );
        if let Some(a) = op {
            let _ = write!(self.body, " stroke-opacity=\"{}\"", fmt(a));
        }
        self.body.push_str("/>\n");
    }

    fn stroke_cubic_path(
        &mut self,
        start: (f32, f32),
        segments: &[(f32, f32, f32, f32, f32, f32)],
        color: Rgba,
        width: f32,
        dashed: bool,
    ) {
        if segments.is_empty() || color.a == 0 {
            return;
        }
        let mut d = format!("M {} {}", fmt(start.0), fmt(start.1));
        for &(c1x, c1y, c2x, c2y, x1, y1) in segments {
            let _ = write!(
                d,
                " C {} {}, {} {}, {} {}",
                fmt(c1x),
                fmt(c1y),
                fmt(c2x),
                fmt(c2y),
                fmt(x1),
                fmt(y1),
            );
        }
        let (hex, op) = rgba_hex_and_opacity(color);
        let _ = write!(
            self.body,
            "  <path d=\"{d}\" fill=\"none\" stroke=\"{hex}\" stroke-width=\"{}\" stroke-linecap=\"round\" stroke-linejoin=\"round\"",
            fmt(width.max(0.5)),
        );
        if let Some(a) = op {
            let _ = write!(self.body, " stroke-opacity=\"{}\"", fmt(a));
        }
        if dashed {
            self.body.push_str(" stroke-dasharray=\"5 4\"");
        }
        self.body.push_str("/>\n");
    }

    fn fill_circle(&mut self, cx: f32, cy: f32, r: f32, color: Rgba) {
        self.write_circle(cx, cy, r, color);
    }

    fn draw_text(
        &mut self,
        text: &str,
        style: &TextStyle,
        theme: &Theme,
        rect: Rect,
        color: Rgba,
        measurer: &mut CosmicMeasurer,
    ) {
        self.draw_text_block(text, &[], style, theme, rect, color, measurer, true);
    }
}

struct SvgGlyphOutliner<'a> {
    d: &'a mut String,
    gx: f32,
    gy: f32,
    scale: f32,
}

impl ttf_parser::OutlineBuilder for SvgGlyphOutliner<'_> {
    fn move_to(&mut self, x: f32, y: f32) {
        let _ = write!(
            self.d,
            "M{} {} ",
            fmt(self.gx + x * self.scale),
            fmt(self.gy - y * self.scale),
        );
    }

    fn line_to(&mut self, x: f32, y: f32) {
        let _ = write!(
            self.d,
            "L{} {} ",
            fmt(self.gx + x * self.scale),
            fmt(self.gy - y * self.scale),
        );
    }

    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        let _ = write!(
            self.d,
            "Q{} {} {} {} ",
            fmt(self.gx + x1 * self.scale),
            fmt(self.gy - y1 * self.scale),
            fmt(self.gx + x * self.scale),
            fmt(self.gy - y * self.scale),
        );
    }

    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        let _ = write!(
            self.d,
            "C{} {} {} {} {} {} ",
            fmt(self.gx + x1 * self.scale),
            fmt(self.gy - y1 * self.scale),
            fmt(self.gx + x2 * self.scale),
            fmt(self.gy - y2 * self.scale),
            fmt(self.gx + x * self.scale),
            fmt(self.gy - y * self.scale),
        );
    }

    fn close(&mut self) {
        self.d.push_str("Z ");
    }
}

fn node_transform_attr(rect: Rect, rot_deg: f32, flip_h: bool, flip_v: bool) -> Option<String> {
    if rot_deg.abs() <= 0.01 && !flip_h && !flip_v {
        return None;
    }
    let (cx, cy) = rect.center();
    let mut parts = Vec::new();
    if rot_deg.abs() > 0.01 {
        parts.push(format!("rotate({} {} {})", fmt(rot_deg), fmt(cx), fmt(cy)));
    }
    if flip_h || flip_v {
        let sx = if flip_h { -1.0 } else { 1.0 };
        let sy = if flip_v { -1.0 } else { 1.0 };
        parts.push(format!(
            "translate({} {}) scale({} {}) translate({} {})",
            fmt(cx),
            fmt(cy),
            fmt(sx),
            fmt(sy),
            fmt(-cx),
            fmt(-cy)
        ));
    }
    Some(parts.join(" "))
}

fn custom_subpath_svg_d(rect: Rect, sub: &CustomSubpath) -> Option<String> {
    if rect.width <= 0.0 || rect.height <= 0.0 || sub.ops.is_empty() {
        return None;
    }
    let mut d = String::with_capacity(sub.ops.len() * 24);
    for op in &sub.ops {
        match *op {
            PathOp::MoveTo { x, y } => {
                let _ = write!(d, "M {} {} ", fmt(rect.x + x * rect.width), fmt(rect.y + y * rect.height));
            }
            PathOp::LineTo { x, y } => {
                let _ = write!(d, "L {} {} ", fmt(rect.x + x * rect.width), fmt(rect.y + y * rect.height));
            }
            PathOp::QuadTo { cx, cy, x, y } => {
                let _ = write!(
                    d,
                    "Q {} {}, {} {} ",
                    fmt(rect.x + cx * rect.width),
                    fmt(rect.y + cy * rect.height),
                    fmt(rect.x + x * rect.width),
                    fmt(rect.y + y * rect.height),
                );
            }
            PathOp::CubicTo {
                c1x,
                c1y,
                c2x,
                c2y,
                x,
                y,
            } => {
                let _ = write!(
                    d,
                    "C {} {}, {} {}, {} {} ",
                    fmt(rect.x + c1x * rect.width),
                    fmt(rect.y + c1y * rect.height),
                    fmt(rect.x + c2x * rect.width),
                    fmt(rect.y + c2y * rect.height),
                    fmt(rect.x + x * rect.width),
                    fmt(rect.y + y * rect.height),
                );
            }
            PathOp::Close => d.push_str("Z "),
        }
    }
    Some(d.trim_end().to_string())
}

/// Convert any `DecorShape` into an SVG path `d` attribute (shared exact geometry with PNG/PDF).
pub(crate) fn shape_svg_d(rect: Rect, shape: DecorShape, radius_pt: f32) -> Option<String> {
    let x = rect.x;
    let y = rect.y;
    let w = rect.width;
    let h = rect.height;
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let poly = |pts: &[(f32, f32)]| -> String {
        let mut s = String::new();
        for (i, &(px, py)) in pts.iter().enumerate() {
            let cmd = if i == 0 { 'M' } else { 'L' };
            let _ = write!(s, "{cmd} {} {} ", fmt(px), fmt(py));
        }
        s.push('Z');
        s
    };

    let d = match shape {
        DecorShape::Ellipse => {
            let cx = x + w * 0.5;
            let cy = y + h * 0.5;
            let rx = w * 0.5;
            let ry = h * 0.5;
            let kx = rx * 0.552_284_8;
            let ky = ry * 0.552_284_8;
            format!(
                "M {} {} C {} {}, {} {}, {} {} C {} {}, {} {}, {} {} C {} {}, {} {}, {} {} C {} {}, {} {}, {} {} Z",
                fmt(cx), fmt(y),
                fmt(cx + kx), fmt(y), fmt(x + w), fmt(cy - ky), fmt(x + w), fmt(cy),
                fmt(x + w), fmt(cy + ky), fmt(cx + kx), fmt(y + h), fmt(cx), fmt(y + h),
                fmt(cx - kx), fmt(y + h), fmt(x), fmt(cy + ky), fmt(x), fmt(cy),
                fmt(x), fmt(cy - ky), fmt(cx - kx), fmt(y), fmt(cx), fmt(y),
            )
        }
        DecorShape::BadgeCircle => {
            let cx = x + w * 0.5;
            let cy = y + h * 0.5;
            let r = w.min(h) * 0.5;
            let k = r * 0.552_284_8;
            format!(
                "M {} {} C {} {}, {} {}, {} {} C {} {}, {} {}, {} {} C {} {}, {} {}, {} {} C {} {}, {} {}, {} {} Z",
                fmt(cx), fmt(cy - r),
                fmt(cx + k), fmt(cy - r), fmt(cx + r), fmt(cy - k), fmt(cx + r), fmt(cy),
                fmt(cx + r), fmt(cy + k), fmt(cx + k), fmt(cy + r), fmt(cx), fmt(cy + r),
                fmt(cx - k), fmt(cy + r), fmt(cx - r), fmt(cy + k), fmt(cx - r), fmt(cy),
                fmt(cx - r), fmt(cy - k), fmt(cx - k), fmt(cy - r), fmt(cx), fmt(cy - r),
            )
        }
        DecorShape::BraceLeft => {
            let xm = x + w * 0.5;
            let ym = y + h * 0.5;
            format!(
                "M {} {} C {} {}, {} {}, {} {} C {} {}, {} {}, {} {} C {} {}, {} {}, {} {} C {} {}, {} {}, {} {}",
                fmt(x + w), fmt(y),
                fmt(xm), fmt(y), fmt(xm), fmt(y + h * 0.15), fmt(xm), fmt(y + h * 0.35),
                fmt(xm), fmt(ym - h * 0.05), fmt(xm), fmt(ym), fmt(x), fmt(ym),
                fmt(xm), fmt(ym), fmt(xm), fmt(ym + h * 0.05), fmt(xm), fmt(y + h * 0.65),
                fmt(xm), fmt(y + h * 0.85), fmt(xm), fmt(y + h), fmt(x + w), fmt(y + h),
            )
        }
        DecorShape::BraceRight => {
            let xm = x + w * 0.5;
            let ym = y + h * 0.5;
            format!(
                "M {} {} C {} {}, {} {}, {} {} C {} {}, {} {}, {} {} C {} {}, {} {}, {} {} C {} {}, {} {}, {} {}",
                fmt(x), fmt(y),
                fmt(xm), fmt(y), fmt(xm), fmt(y + h * 0.15), fmt(xm), fmt(y + h * 0.35),
                fmt(xm), fmt(ym - h * 0.05), fmt(xm), fmt(ym), fmt(x + w), fmt(ym),
                fmt(xm), fmt(ym), fmt(xm), fmt(ym + h * 0.05), fmt(xm), fmt(y + h * 0.65),
                fmt(xm), fmt(y + h * 0.85), fmt(xm), fmt(y + h), fmt(x), fmt(y + h),
            )
        }
        DecorShape::BraceTop => {
            let xm = x + w * 0.5;
            let ym = y + h * 0.5;
            format!(
                "M {} {} C {} {}, {} {}, {} {} C {} {}, {} {}, {} {} C {} {}, {} {}, {} {} C {} {}, {} {}, {} {}",
                fmt(x), fmt(y + h),
                fmt(x), fmt(ym), fmt(x + w * 0.15), fmt(ym), fmt(x + w * 0.35), fmt(ym),
                fmt(xm - w * 0.05), fmt(ym), fmt(xm), fmt(ym), fmt(xm), fmt(y),
                fmt(xm), fmt(ym), fmt(xm + w * 0.05), fmt(ym), fmt(x + w * 0.65), fmt(ym),
                fmt(x + w * 0.85), fmt(ym), fmt(x + w), fmt(ym), fmt(x + w), fmt(y + h),
            )
        }
        DecorShape::BraceBottom => {
            let xm = x + w * 0.5;
            let ym = y + h * 0.5;
            format!(
                "M {} {} C {} {}, {} {}, {} {} C {} {}, {} {}, {} {} C {} {}, {} {}, {} {} C {} {}, {} {}, {} {}",
                fmt(x), fmt(y),
                fmt(x), fmt(ym), fmt(x + w * 0.15), fmt(ym), fmt(x + w * 0.35), fmt(ym),
                fmt(xm - w * 0.05), fmt(ym), fmt(xm), fmt(ym), fmt(xm), fmt(y + h),
                fmt(xm), fmt(ym), fmt(xm + w * 0.05), fmt(ym), fmt(x + w * 0.65), fmt(ym),
                fmt(x + w * 0.85), fmt(ym), fmt(x + w), fmt(ym), fmt(x + w), fmt(y),
            )
        }
        DecorShape::Triangle => poly(&[(x + w * 0.5, y), (x + w, y + h), (x, y + h)]),
        DecorShape::Diamond => poly(&[
            (x + w * 0.5, y),
            (x + w, y + h * 0.5),
            (x + w * 0.5, y + h),
            (x, y + h * 0.5),
        ]),
        DecorShape::RightArrow => {
            let head = (w * 0.35).min(h * 0.8);
            poly(&[
                (x, y + h * 0.25),
                (x + w - head, y + h * 0.25),
                (x + w - head, y),
                (x + w, y + h * 0.5),
                (x + w - head, y + h),
                (x + w - head, y + h * 0.75),
                (x, y + h * 0.75),
            ])
        }
        DecorShape::LeftArrow => {
            let head = (w * 0.35).min(h * 0.8);
            poly(&[
                (x + w, y + h * 0.25),
                (x + head, y + h * 0.25),
                (x + head, y),
                (x, y + h * 0.5),
                (x + head, y + h),
                (x + head, y + h * 0.75),
                (x + w, y + h * 0.75),
            ])
        }
        DecorShape::UpArrow => {
            let head = (h * 0.35).min(w * 0.8);
            poly(&[
                (x + w * 0.5, y),
                (x + w, y + head),
                (x + w * 0.75, y + head),
                (x + w * 0.75, y + h),
                (x + w * 0.25, y + h),
                (x + w * 0.25, y + head),
                (x, y + head),
            ])
        }
        DecorShape::DownArrow => {
            let head = (h * 0.35).min(w * 0.8);
            poly(&[
                (x + w * 0.25, y),
                (x + w * 0.75, y),
                (x + w * 0.75, y + h - head),
                (x + w, y + h - head),
                (x + w * 0.5, y + h),
                (x, y + h - head),
                (x + w * 0.25, y + h - head),
            ])
        }
        DecorShape::Parallelogram => {
            let skew = (w * 0.22).min(h * 0.5);
            poly(&[(x + skew, y), (x + w, y), (x + w - skew, y + h), (x, y + h)])
        }
        DecorShape::Trapezoid => {
            let inset = (w * 0.2).min(h * 0.45);
            poly(&[(x + inset, y), (x + w - inset, y), (x + w, y + h), (x, y + h)])
        }
        DecorShape::Pentagon => {
            let notch = (w * 0.25).min(h * 0.55);
            poly(&[
                (x, y),
                (x + w - notch, y),
                (x + w, y + h * 0.5),
                (x + w - notch, y + h),
                (x, y + h),
            ])
        }
        DecorShape::Hexagon => {
            let dx = (w * 0.22).min(h * 0.5);
            poly(&[
                (x + dx, y),
                (x + w - dx, y),
                (x + w, y + h * 0.5),
                (x + w - dx, y + h),
                (x + dx, y + h),
                (x, y + h * 0.5),
            ])
        }
        DecorShape::Octagon => {
            let d = (w.min(h) * 0.28).max(1.0);
            poly(&[
                (x + d, y),
                (x + w - d, y),
                (x + w, y + d),
                (x + w, y + h - d),
                (x + w - d, y + h),
                (x + d, y + h),
                (x, y + h - d),
                (x, y + d),
            ])
        }
        DecorShape::Plus => {
            let t = w.min(h) * 0.28;
            let x1 = x + (w - t) * 0.5;
            let x2 = x1 + t;
            let y1 = y + (h - t) * 0.5;
            let y2 = y1 + t;
            poly(&[
                (x1, y),
                (x2, y),
                (x2, y1),
                (x + w, y1),
                (x + w, y2),
                (x2, y2),
                (x2, y + h),
                (x1, y + h),
                (x1, y2),
                (x, y2),
                (x, y1),
                (x1, y1),
            ])
        }
        DecorShape::Chevron => {
            let notch = (w * 0.22).min(h * 0.55);
            poly(&[
                (x, y),
                (x + w - notch, y),
                (x + w, y + h * 0.5),
                (x + w - notch, y + h),
                (x, y + h),
                (x + notch, y + h * 0.5),
            ])
        }
        DecorShape::Star5 => {
            let cx = x + w * 0.5;
            let cy = y + h * 0.5;
            let rx = w * 0.5;
            let ry = h * 0.5;
            let mut pts = Vec::with_capacity(10);
            for i in 0..10 {
                let a = -FRAC_PI_2 + i as f32 * (TAU / 10.0);
                let m = if i % 2 == 0 { 1.0 } else { 0.4 };
                pts.push((cx + rx * m * a.cos(), cy + ry * m * a.sin()));
            }
            poly(&pts)
        }
        DecorShape::Callout => {
            let bh = h * 0.8;
            poly(&[
                (x, y),
                (x + w, y),
                (x + w, y + bh),
                (x + w * 0.35, y + bh),
                (x + w * 0.18, y + h),
                (x + w * 0.2, y + bh),
                (x, y + bh),
            ])
        }
        _ => rounded_rect_svg_d(rect, radius_pt),
    };
    Some(d)
}

fn rounded_rect_svg_d(rect: Rect, radius_pt: f32) -> String {
    let x = rect.x;
    let y = rect.y;
    let w = rect.width;
    let h = rect.height;
    let r = radius_pt.clamp(0.0, (w * 0.5).min(h * 0.5));
    if r <= 0.25 {
        return format!(
            "M {} {} L {} {} L {} {} L {} {} Z",
            fmt(x), fmt(y), fmt(x + w), fmt(y), fmt(x + w), fmt(y + h), fmt(x), fmt(y + h),
        );
    }
    let k = r * 0.552_284_8;
    format!(
        "M {} {} L {} {} C {} {}, {} {}, {} {} L {} {} C {} {}, {} {}, {} {} L {} {} C {} {}, {} {}, {} {} L {} {} C {} {}, {} {}, {} {} Z",
        fmt(x + r), fmt(y),
        fmt(x + w - r), fmt(y),
        fmt(x + w - r + k), fmt(y), fmt(x + w), fmt(y + r - k), fmt(x + w), fmt(y + r),
        fmt(x + w), fmt(y + h - r),
        fmt(x + w), fmt(y + h - r + k), fmt(x + w - r + k), fmt(y + h), fmt(x + w - r), fmt(y + h),
        fmt(x + r), fmt(y + h),
        fmt(x + r - k), fmt(y + h), fmt(x), fmt(y + h - r + k), fmt(x), fmt(y + h - r),
        fmt(x), fmt(y + r),
        fmt(x), fmt(y + r - k), fmt(x + r - k), fmt(y), fmt(x + r), fmt(y),
    )
}

fn rgba_hex_and_opacity(c: Rgba) -> (String, Option<f32>) {
    let hex = format!("#{:02X}{:02X}{:02X}", c.r, c.g, c.b);
    let op = if c.a < 255 {
        Some(c.a as f32 / 255.0)
    } else {
        None
    };
    (hex, op)
}

fn fmt(v: f32) -> String {
    if !v.is_finite() {
        return "0".to_string();
    }
    let r = (v * 100.0).round() / 100.0;
    if (r - r.round()).abs() < 1e-4 {
        format!("{}", r.round() as i64)
    } else {
        let s = format!("{r:.2}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

fn sanitize_svg_id(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn escape_xml_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\t' | '\n' | '\r' => out.push(' '),
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out
}

fn escape_xml_attr(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let (chunks, rem) = input.as_chunks::<3>();
    for chunk in chunks {
        let n = ((chunk[0] as u32) << 16) | ((chunk[1] as u32) << 8) | (chunk[2] as u32);
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        out.push(TABLE[(n & 0x3F) as usize] as char);
    }
    if rem.len() == 1 {
        let n = (rem[0] as u32) << 16;
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push('=');
        out.push('=');
    } else if rem.len() == 2 {
        let n = ((rem[0] as u32) << 16) | ((rem[1] as u32) << 8);
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        out.push('=');
    }
    out
}
