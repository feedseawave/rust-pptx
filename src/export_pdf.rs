use crate::assets::{
    AssetFormat, AssetStore, ImageOptimizeOptions, compute_fit_rects, decode_to_pixmap,
    prepare_asset_for_rect,
};
use crate::charts::{ChartCanvas, render_chart_with};
use crate::connectors::{ArrowGraphic, ConnectorSegment, ResolvedConnector, build_arrow_graphic};
use crate::draw_common::{
    BulletMarkerDraw, TableBorderDraw, build_chart_placeholder_plan, build_decor_shape_ops,
    build_ellipse_ops, build_rounded_rect_ops, build_table_draw_plan, build_wireframe_chrome,
    decor_corner_radius, is_open_brace, layout_bullet_items, resolve_decor_line,
    resolve_effective_stroke,
};
use crate::ir::{
    Canvas, CellBorders, CustomPath, CustomSubpath, DecorShape, Fill, ImageFit, PathOp, Rect, Rgba,
    Stroke, SurfacePattern, TextAlign, TextRun, TextStyle, Theme, VerticalAlign,
};
use crate::layout::{ResolvedContent, ResolvedDeck, ResolvedNode, ResolvedSlide};
use crate::measure::CosmicMeasurer;
use crate::security::write_file_atomic;
use krilla::Document;
use krilla::color::rgb;
use krilla::geom::{
    Path as KPath, PathBuilder as KPathBuilder, Point as KPoint, Size as KSize,
    Transform as KTransform,
};
use krilla::image::Image as KImage;
use krilla::metadata::Metadata;
use krilla::num::NormalizedF32;
use krilla::page::PageSettings;
use krilla::paint::{
    Fill as KFill, FillRule as KFillRule, LineCap as KLineCap, LineJoin as KLineJoin,
    LinearGradient as KLinGrad, Paint as KPaint, RadialGradient as KRadGrad,
    SpreadMethod as KSpread, Stop as KStop, Stroke as KStroke, StrokeDash as KStrokeDash,
};
use krilla::surface::Surface;
use krilla::text::{Font as KFont, GlyphId as KGlyphId, KrillaGlyph};
use std::collections::HashMap;
use std::path::Path;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum PdfError {
    #[error("invalid PDF page dimensions {width}x{height} pt")]
    InvalidPageSize { width: f32, height: f32 },
    #[error("PDF generation failed: {0}")]
    Serialize(String),
    #[error("I/O error writing PDF: {0}")]
    Io(#[from] std::io::Error),
}

/// Options controlling native pure-Rust vector PDF generation.
#[derive(Debug, Clone)]
pub struct PdfOptions {
    /// When `false` (default), subsets and embeds TrueType/OpenType fonts (Type0/CIDFontType2 +
    /// ToUnicode CMap) so all CJK and Latin text is Ctrl+F searchable and copyable while passing
    /// IEEE / arXiv font-embedding checks. Set `true` to outline glyphs as vector paths instead.
    pub outlined_text: bool,
    /// Optional target DPI cap (e.g. `220.0`) for downsampling oversized raster images.
    pub max_image_dpi: Option<f32>,
    /// JPEG quality (`1..=100`, default `85`) used when re-encoding opaque photos.
    pub image_quality: u8,
}

impl Default for PdfOptions {
    fn default() -> Self {
        Self {
            outlined_text: false,
            max_image_dpi: None,
            image_quality: 85,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PdfExportReport {
    pub pages: usize,
    pub bytes: usize,
    pub fonts_embedded: usize,
}

/// Export an entire resolved deck to a multi-page native vector PDF in memory.
pub fn export_deck_pdf_bytes(
    resolved: &ResolvedDeck,
    measurer: &mut CosmicMeasurer,
    assets: &AssetStore,
    opts: &PdfOptions,
) -> Result<(Vec<u8>, PdfExportReport), PdfError> {
    let mut doc = Document::new();
    let mut meta = Metadata::new().creator("rust-pptx".to_string());
    if !resolved.title.is_empty() {
        meta = meta.title(resolved.title.clone());
    }
    doc.set_metadata(meta);

    let mut font_cache: HashMap<fontdb::ID, Option<KFont>> = HashMap::new();
    let mut image_cache: HashMap<(String, u32, u32), Option<KImage>> = HashMap::new();

    let page_settings = PageSettings::from_wh(resolved.canvas.width_pt, resolved.canvas.height_pt)
        .ok_or(PdfError::InvalidPageSize {
            width: resolved.canvas.width_pt,
            height: resolved.canvas.height_pt,
        })?;

    for slide in &resolved.slides {
        let mut page = doc.start_page_with(page_settings.clone());
        {
            let mut surface = page.surface();
            let mut drawer = PdfPageDrawer {
                surface: &mut surface,
                font_cache: &mut font_cache,
                image_cache: &mut image_cache,
                outlined_text: opts.outlined_text,
                image_opt: ImageOptimizeOptions {
                    max_dpi: opts.max_image_dpi,
                    jpeg_quality: opts.image_quality,
                },
            };
            drawer.draw_slide(slide, &resolved.canvas, &resolved.theme, measurer, assets);
            surface.finish();
        }
        page.finish();
    }

    let fonts_embedded = font_cache.values().filter(|v| v.is_some()).count();
    let pdf_bytes = doc
        .finish()
        .map_err(|e| PdfError::Serialize(format!("{e:?}")))?;
    let report = PdfExportReport {
        pages: resolved.slides.len(),
        bytes: pdf_bytes.len(),
        fonts_embedded,
    };
    Ok((pdf_bytes, report))
}

/// Export an entire resolved deck to a native vector PDF file atomically.
pub fn export_deck_pdf(
    resolved: &ResolvedDeck,
    measurer: &mut CosmicMeasurer,
    assets: &AssetStore,
    out_path: &Path,
    opts: &PdfOptions,
) -> Result<PdfExportReport, PdfError> {
    let (bytes, report) = export_deck_pdf_bytes(resolved, measurer, assets, opts)?;
    write_file_atomic(out_path, &bytes)?;
    Ok(report)
}

/// Export a single resolved slide / figure to a 1-page native vector PDF in memory.
pub fn export_slide_pdf_bytes(
    slide: &ResolvedSlide,
    canvas: &Canvas,
    theme: &Theme,
    title: &str,
    measurer: &mut CosmicMeasurer,
    assets: &AssetStore,
    opts: &PdfOptions,
) -> Result<(Vec<u8>, PdfExportReport), PdfError> {
    let mut doc = Document::new();
    let mut meta = Metadata::new().creator("rust-pptx".to_string());
    if !title.is_empty() {
        meta = meta.title(title.to_string());
    }
    doc.set_metadata(meta);

    let mut font_cache: HashMap<fontdb::ID, Option<KFont>> = HashMap::new();
    let mut image_cache: HashMap<(String, u32, u32), Option<KImage>> = HashMap::new();

    let page_settings = PageSettings::from_wh(canvas.width_pt, canvas.height_pt).ok_or(
        PdfError::InvalidPageSize {
            width: canvas.width_pt,
            height: canvas.height_pt,
        },
    )?;
    let mut page = doc.start_page_with(page_settings);
    {
        let mut surface = page.surface();
        let mut drawer = PdfPageDrawer {
            surface: &mut surface,
            font_cache: &mut font_cache,
            image_cache: &mut image_cache,
            outlined_text: opts.outlined_text,
            image_opt: ImageOptimizeOptions {
                max_dpi: opts.max_image_dpi,
                jpeg_quality: opts.image_quality,
            },
        };
        drawer.draw_slide(slide, canvas, theme, measurer, assets);
        surface.finish();
    }
    page.finish();

    let fonts_embedded = font_cache.values().filter(|v| v.is_some()).count();
    let pdf_bytes = doc
        .finish()
        .map_err(|e| PdfError::Serialize(format!("{e:?}")))?;
    let report = PdfExportReport {
        pages: 1,
        bytes: pdf_bytes.len(),
        fonts_embedded,
    };
    Ok((pdf_bytes, report))
}

/// Export a single resolved slide / figure to a 1-page native vector PDF file atomically.
#[allow(clippy::too_many_arguments)]
pub fn export_slide_pdf(
    slide: &ResolvedSlide,
    canvas: &Canvas,
    theme: &Theme,
    title: &str,
    measurer: &mut CosmicMeasurer,
    assets: &AssetStore,
    out_path: &Path,
    opts: &PdfOptions,
) -> Result<PdfExportReport, PdfError> {
    let (bytes, report) =
        export_slide_pdf_bytes(slide, canvas, theme, title, measurer, assets, opts)?;
    write_file_atomic(out_path, &bytes)?;
    Ok(report)
}

struct PdfPageDrawer<'s, 'a> {
    surface: &'s mut Surface<'a>,
    font_cache: &'s mut HashMap<fontdb::ID, Option<KFont>>,
    image_cache: &'s mut HashMap<(String, u32, u32), Option<KImage>>,
    outlined_text: bool,
    image_opt: ImageOptimizeOptions,
}

impl PdfPageDrawer<'_, '_> {
    fn draw_slide(
        &mut self,
        slide: &ResolvedSlide,
        canvas: &Canvas,
        theme: &Theme,
        measurer: &mut CosmicMeasurer,
        assets: &AssetStore,
    ) {
        if let Some(bg_path) = build_rounded_rect(canvas.rect(), 0.0) {
            self.fill_path_with_fill(&bg_path, &slide.background, canvas.rect(), 1.0);
            if let Some(pat) = &slide.pattern {
                self.draw_surface_pattern(canvas.rect(), pat, Some(&bg_path), 1.0);
            }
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
                let eff_theme =
                    if matches!(slide.nodes[idx].content, ResolvedContent::ChartSlot { .. }) {
                        chart_th = crate::charts::chart_theme_for_node(
                            theme,
                            Some(&slide.background),
                            &slide.nodes,
                            idx,
                        );
                        &chart_th
                    } else {
                        theme
                    };
                self.draw_node(&slide.nodes[idx], eff_theme, measurer, assets);
            } else {
                self.draw_connector(&slide.connectors[idx], theme, measurer);
            }
        }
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

        let (cx, cy) = node.rect.center();
        let has_rot = node.style.rotation_deg.abs() > 0.01;
        let has_flip = node.style.flip_h || node.style.flip_v;

        let mut outer_pushes = 0usize;
        if has_rot {
            self.surface.push_transform(&KTransform::from_rotate_at(
                node.style.rotation_deg,
                cx,
                cy,
            ));
            outer_pushes += 1;
        }

        // Apply flip only to geometric shapes/images, not text (matching PNG & SVG parity).
        let flip_tf = if has_flip {
            let sx = if node.style.flip_h { -1.0 } else { 1.0 };
            let sy = if node.style.flip_v { -1.0 } else { 1.0 };
            Some(KTransform::from_row(
                sx,
                0.0,
                0.0,
                sy,
                cx * (1.0 - sx),
                cy * (1.0 - sy),
            ))
        } else {
            None
        };

        // Straight decorative lines.
        if node.style.custom_path.is_none()
            && let ResolvedContent::Decor {
                shape: shape @ (DecorShape::LineH | DecorShape::LineV),
                ..
            } = &node.content
        {
            if let Some(ftf) = &flip_tf {
                self.surface.push_transform(ftf);
            }
            let line = resolve_decor_line(*shape, node.rect, &node.style, theme, opacity);
            self.stroke_line_dashed(
                line.x0,
                line.y0,
                line.x1,
                line.y1,
                line.color,
                line.width_pt,
                line.dashed,
            );
            if flip_tf.is_some() {
                self.surface.pop();
            }
            for _ in 0..outer_pushes {
                self.surface.pop();
            }
            return;
        }

        let decor_shape = match &node.content {
            ResolvedContent::Decor { shape, .. } => *shape,
            _ => DecorShape::Rect,
        };
        let radius = decor_corner_radius(decor_shape, node.rect, node.style.radius_pt);
        let is_brace = is_open_brace(decor_shape);

        // Shape pass (under optional flip transform).
        if let Some(ftf) = &flip_tf {
            self.surface.push_transform(ftf);
        }
        if let Some(cp) = &node.style.custom_path {
            let built: Vec<(KPath, bool, bool)> = cp
                .subpaths
                .iter()
                .filter_map(|sub| {
                    build_custom_subpath(node.rect, sub).map(|p| (p, sub.fill, sub.stroke))
                })
                .collect();
            if let Some(sh) = &node.style.shadow {
                let base_c = sh.color.to_rgba_lossy().with_opacity(opacity);
                let steps = if sh.blur_pt > 1.5 { 6 } else { 1 };
                for s in 0..steps {
                    let frac = (s as f32 + 0.5) / steps as f32;
                    let spread = sh.blur_pt * 0.42 * frac;
                    let gauss = (-2.2 * frac * frac).exp();
                    let layer_a = (gauss / steps as f32 * 1.9).clamp(0.02, 0.95);
                    let c = base_c.with_opacity(layer_a);
                    let sx = if node.rect.width > 1.0 {
                        (node.rect.width + spread * 2.0) / node.rect.width
                    } else {
                        1.0
                    };
                    let sy = if node.rect.height > 1.0 {
                        (node.rect.height + spread * 2.0) / node.rect.height
                    } else {
                        1.0
                    };
                    let cx = node.rect.x + node.rect.width * 0.5;
                    let cy = node.rect.y + node.rect.height * 0.5;
                    let tx = sh.offset_x_pt + cx * (1.0 - sx);
                    let ty = sh.offset_y_pt + sh.blur_pt * 0.12 * frac + cy * (1.0 - sy);
                    self.surface
                        .push_transform(&KTransform::from_row(sx, 0.0, 0.0, sy, tx, ty));
                    for (path, do_fill, _) in &built {
                        if *do_fill {
                            self.fill_path_solid(path, c);
                        }
                    }
                    self.surface.pop();
                }
            }
            if let Some(fill) = &node.style.fill {
                for (path, do_fill, _) in &built {
                    if *do_fill {
                        self.fill_path_with_fill(path, fill, node.rect, opacity);
                    }
                }
            }
            if let Some(pat) = &node.style.pattern {
                for (path, do_fill, _) in &built {
                    if *do_fill {
                        self.draw_surface_pattern(node.rect, pat, Some(path), opacity);
                    }
                }
            }
            if let Some(st) = &node.style.stroke {
                for (path, _, do_stroke) in &built {
                    if *do_stroke {
                        self.stroke_path_with_stroke(path, st, opacity);
                    }
                }
            }
        } else if node.style.fill.is_some()
            || node.style.stroke.is_some()
            || node.style.pattern.is_some()
            || node.style.borders.is_some()
            || is_brace
        {
            if let Some(path) = build_shape_path(node.rect, decor_shape, radius) {
                if !is_brace && let Some(sh) = &node.style.shadow {
                    let base_c = sh.color.to_rgba_lossy().with_opacity(opacity);
                    let steps = if sh.blur_pt > 1.5 { 6 } else { 1 };
                    for s in 0..steps {
                        let frac = (s as f32 + 0.5) / steps as f32;
                        let spread = sh.blur_pt * 0.42 * frac;
                        let gauss = (-2.2 * frac * frac).exp();
                        let layer_a = (gauss / steps as f32 * 1.9).clamp(0.02, 0.95);
                        let c = base_c.with_opacity(layer_a);
                        let expanded = Rect::new(
                            node.rect.x + sh.offset_x_pt - spread,
                            node.rect.y + sh.offset_y_pt + sh.blur_pt * 0.12 * frac - spread,
                            node.rect.width + spread * 2.0,
                            node.rect.height + spread * 2.0,
                        );
                        if let Some(sp) =
                            build_shape_path(expanded, decor_shape, radius + spread * 0.4)
                        {
                            self.fill_path_solid(&sp, c);
                        }
                    }
                }
                if !is_brace && let Some(fill) = &node.style.fill {
                    self.fill_path_with_fill(&path, fill, node.rect, opacity);
                }
                if !is_brace && let Some(pat) = &node.style.pattern {
                    self.draw_surface_pattern(node.rect, pat, Some(&path), opacity);
                }
                let eff_stroke = resolve_effective_stroke(is_brace, &node.style, theme);
                if let Some(st) = &eff_stroke {
                    self.stroke_path_with_stroke(&path, st, opacity);
                }
            }
            if let Some(borders) = &node.style.borders {
                self.draw_cell_borders(node.rect, borders, opacity);
            }
            self.draw_wireframe_chrome(node.rect, decor_shape, radius, theme, opacity);
        }
        if flip_tf.is_some() {
            self.surface.pop();
        }

        // Content pass.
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
                for entry in layout_bullet_items(
                    rect,
                    items,
                    item_heights_pt,
                    *marker,
                    *indent_pt,
                    *item_gap_pt,
                    style,
                ) {
                    match entry.marker {
                        BulletMarkerDraw::None => {}
                        BulletMarkerDraw::Check {
                            pts,
                            stroke_width_pt,
                        } => {
                            let mut pb = KPathBuilder::new();
                            pb.move_to(pts[0].0, pts[0].1);
                            pb.line_to(pts[1].0, pts[1].1);
                            pb.line_to(pts[2].0, pts[2].1);
                            if let Some(p) = pb.finish() {
                                self.stroke_path_solid(&p, fg, stroke_width_pt.max(1.2), false);
                            }
                        }
                        BulletMarkerDraw::Text {
                            text: prefix,
                            rect: marker_rect,
                        } => {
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
                    }
                    let item = &items[entry.index];
                    let runs = item.runs();
                    if runs.is_empty() {
                        let plain = item.plain_text();
                        self.draw_text_block(
                            &plain,
                            &[],
                            style,
                            theme,
                            entry.text_rect,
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
                            entry.text_rect,
                            fg,
                            measurer,
                            node.constraints.clip_overflow,
                        );
                    }
                }
            }
            ResolvedContent::Table { .. } => {
                let plan = build_table_draw_plan(node.content_rect, &node.content, theme, opacity);
                for cell in plan.cells {
                    if let Some(bg) = cell.fill {
                        self.fill_solid_rect(cell.rect, 0.0, bg);
                    }
                    if let Some((txt, st, text_rect, fg)) = cell.text {
                        self.draw_text_block(&txt, &[], &st, theme, text_rect, fg, measurer, true);
                    }
                }
                for b in plan.borders {
                    match b {
                        TableBorderDraw::Rect {
                            rect,
                            color,
                            width_pt,
                        } => self.stroke_rect(rect, 0.0, color, width_pt, false),
                        TableBorderDraw::Line {
                            x0,
                            y0,
                            x1,
                            y1,
                            color,
                            width_pt,
                            dashed,
                        } => self.stroke_line_dashed(x0, y0, x1, y1, color, width_pt, dashed),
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
                if let Some(ftf) = &flip_tf {
                    self.surface.push_transform(ftf);
                }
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
                if flip_tf.is_some() {
                    self.surface.pop();
                }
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
                    let plan = build_chart_placeholder_plan(
                        node.content_rect,
                        title,
                        *chart_kind,
                        data_ref,
                        caption.as_deref(),
                        theme,
                        opacity,
                    );
                    for (bar_rect, bar_c) in plan.bars {
                        self.fill_solid_rect(bar_rect, 3.0, bar_c);
                    }
                    for (txt, st, tr, fg) in plan.texts {
                        self.draw_text_block(&txt, &[], &st, theme, tr, fg, measurer, true);
                    }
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

        for _ in 0..outer_pushes {
            self.surface.pop();
        }
    }

    fn draw_wireframe_chrome(
        &mut self,
        rect: Rect,
        shape: DecorShape,
        radius: f32,
        theme: &Theme,
        opacity: f32,
    ) {
        let chrome = build_wireframe_chrome(rect, shape, radius, theme, opacity);
        for (x0, y0, x1, y1, color, width_pt) in chrome.lines {
            self.stroke_line_dashed(x0, y0, x1, y1, color, width_pt, false);
        }
        for (cx, cy, r, color) in chrome.circles {
            self.fill_circle_solid(cx, cy, r, color);
        }
        for (r_rect, r_rad, color) in chrome.rects {
            self.fill_solid_rect(r_rect, r_rad, color);
        }
    }

    fn draw_connector(
        &mut self,
        conn: &ResolvedConnector,
        theme: &Theme,
        measurer: &mut CosmicMeasurer,
    ) {
        let stroke_c = conn.color.to_rgba_lossy();
        if !conn.segments.is_empty() {
            let mut pb = KPathBuilder::new();
            for (i, seg) in conn.segments.iter().enumerate() {
                match *seg {
                    ConnectorSegment::Line { x0, y0, x1, y1 } => {
                        if i == 0 {
                            pb.move_to(x0, y0);
                        }
                        pb.line_to(x1, y1);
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
                            pb.move_to(x0, y0);
                        }
                        pb.cubic_to(c1x, c1y, c2x, c2y, x1, y1);
                    }
                }
            }
            if let Some(path) = pb.finish() {
                self.stroke_path_solid(&path, stroke_c, conn.width_pt.max(0.5), conn.dashed);
            }
        }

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
                    if pts.len() >= 3 {
                        let mut pb = KPathBuilder::new();
                        for (i, &[x, y]) in pts.iter().enumerate() {
                            if i == 0 {
                                pb.move_to(x, y);
                            } else {
                                pb.line_to(x, y);
                            }
                        }
                        pb.close();
                        if let Some(p) = pb.finish() {
                            self.fill_path_solid(&p, stroke_c);
                        }
                    }
                }
                ArrowGraphic::Circle { cx, cy, r } => {
                    self.fill_circle_solid(cx, cy, r, stroke_c);
                }
                ArrowGraphic::Line { x0, y0, x1, y1 } => {
                    self.stroke_line_dashed(
                        x0,
                        y0,
                        x1,
                        y1,
                        stroke_c,
                        conn.width_pt.max(1.2),
                        false,
                    );
                }
            }
        }

        if let Some(label) = &conn.label {
            if let Some(bg) = &label.bg {
                self.fill_solid_rect(label.rect, 4.0, bg.to_rgba_lossy());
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
            self.fill_solid_rect(
                dst,
                0.0,
                Rgba {
                    r: 226,
                    g: 232,
                    b: 240,
                    a: 180,
                },
            );
            self.stroke_rect(
                dst,
                0.0,
                Rgba {
                    r: 148,
                    g: 163,
                    b: 184,
                    a: 220,
                },
                1.0,
                true,
            );
            return;
        };

        let (uv, draw_dst) = if let Some([l, t, r, b]) = crop {
            let uw = (1.0 - l - r).max(1e-4);
            let vh = (1.0 - t - b).max(1e-4);
            (Rect::new(l, t, uw, vh), dst)
        } else {
            compute_fit_rects(asset.width_px.max(1), asset.height_px.max(1), dst, fit)
        };

        let img_w = draw_dst.width / uv.width.max(1e-4);
        let img_h = draw_dst.height / uv.height.max(1e-4);
        let img_x = draw_dst.x - uv.x * img_w;
        let img_y = draw_dst.y - uv.y * img_h;
        let Some(ksize) = KSize::from_wh(img_w.max(0.5), img_h.max(0.5)) else {
            return;
        };

        let (cache_w, cache_h) = match asset.format {
            AssetFormat::Svg => (
                (img_w * 3.0).round().clamp(16.0, 2048.0) as u32,
                (img_h * 3.0).round().clamp(16.0, 2048.0) as u32,
            ),
            _ if self.image_opt.max_dpi.is_some() => {
                let dpi = self.image_opt.max_dpi.unwrap_or(220.0).max(36.0);
                (
                    ((img_w / 72.0) * dpi).ceil().clamp(16.0, 16384.0) as u32,
                    ((img_h / 72.0) * dpi).ceil().clamp(16.0, 16384.0) as u32,
                )
            }
            _ => (0, 0),
        };
        let cache_key = (asset.sha256_hex.clone(), cache_w, cache_h);
        if !self.image_cache.contains_key(&cache_key) {
            let loaded = match asset.format {
                AssetFormat::Svg => pixmap_to_kimage(asset, cache_w, cache_h),
                _ => match prepare_asset_for_rect(asset, draw_dst, Some(uv), self.image_opt) {
                    Ok(prep) => match prep.ext {
                        "jpg" => KImage::from_jpeg(prep.bytes.into(), true).ok(),
                        _ => KImage::from_png(prep.bytes.into(), true).ok(),
                    }
                    .or_else(|| {
                        pixmap_to_kimage(asset, asset.width_px.max(1), asset.height_px.max(1))
                    }),
                    Err(_) => {
                        pixmap_to_kimage(asset, asset.width_px.max(1), asset.height_px.max(1))
                    }
                },
            };
            self.image_cache.insert(cache_key.clone(), loaded);
        }
        let Some(kimage) = self.image_cache.get(&cache_key).and_then(|o| o.clone()) else {
            return;
        };

        let need_clip = crop.is_some()
            || fit == ImageFit::Cover
            || radius_pt > 0.25
            || clip_shape != DecorShape::Rect
            || custom_path.is_some();
        let mut pushes = 0usize;
        if need_clip {
            let clip_path = custom_path
                .and_then(|cp| {
                    cp.subpaths
                        .iter()
                        .find(|sub| sub.fill)
                        .and_then(|sub| build_custom_subpath(dst, sub))
                })
                .or_else(|| build_shape_path(dst, clip_shape, radius_pt));
            if let Some(cp) = clip_path {
                self.surface.push_clip_path(&cp, &KFillRule::NonZero);
                pushes += 1;
            }
        }
        if opacity < 0.999 {
            let op = NormalizedF32::new(opacity.clamp(0.0, 1.0)).unwrap_or(NormalizedF32::ONE);
            self.surface.push_opacity(op);
            pushes += 1;
        }
        self.surface
            .push_transform(&KTransform::from_translate(img_x, img_y));
        pushes += 1;
        self.surface.draw_image(kimage, ksize);

        for _ in 0..pushes {
            self.surface.pop();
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

        let mut clipped = false;
        if clip_to_rect && let Some(clip_p) = build_rounded_rect(rect, 0.0) {
            self.surface.push_clip_path(&clip_p, &KFillRule::NonZero);
            clipped = true;
        }

        // Highlights & underline/strikethrough.
        let mut lines: Vec<(f32, f32, f32, f32, Rgba)> = Vec::new();
        for lrun in buffer.layout_runs() {
            for g in lrun.glyphs {
                if let Some(tr) = active_runs.get(g.metadata) {
                    if let Some(hl) = &tr.highlight {
                        self.fill_solid_rect(
                            Rect::new(ox + g.x, oy + lrun.line_top, g.w, lrun.line_height),
                            0.0,
                            hl.to_rgba_lossy(),
                        );
                    }
                    let under = tr.underline.unwrap_or(style.underline) || tr.link.is_some();
                    let strike = tr.strikethrough.unwrap_or(style.strikethrough);
                    if under || strike {
                        let lc = g
                            .color_opt
                            .map(|c| Rgba {
                                r: c.r(),
                                g: c.g(),
                                b: c.b(),
                                a: c.a(),
                            })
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

        // Emit shaped glyph runs using krilla's pure-Rust subsetter (Type0/CID + ToUnicode CMap).
        for lrun in buffer.layout_runs() {
            if lrun.glyphs.is_empty() {
                continue;
            }
            let baseline_y = oy + lrun.line_y;
            let text_len = lrun.text.len();

            let mut i = 0usize;
            while i < lrun.glyphs.len() {
                let g0 = &lrun.glyphs[i];
                let font_id0 = g0.font_id;
                let size0 = g0.font_size.max(0.5);
                let color0 = g0
                    .color_opt
                    .map(|c| Rgba {
                        r: c.r(),
                        g: c.g(),
                        b: c.b(),
                        a: c.a(),
                    })
                    .unwrap_or(fg);

                let mut j = i + 1;
                while j < lrun.glyphs.len() {
                    let gj = &lrun.glyphs[j];
                    let cj = gj
                        .color_opt
                        .map(|c| Rgba {
                            r: c.r(),
                            g: c.g(),
                            b: c.b(),
                            a: c.a(),
                        })
                        .unwrap_or(fg);
                    if gj.font_id == font_id0 && (gj.font_size - size0).abs() < 0.01 && cj == color0
                    {
                        j += 1;
                    } else {
                        break;
                    }
                }

                if color0.a > 0 {
                    let kfont_opt = self.font_cache.entry(font_id0).or_insert_with(|| {
                        let mut loaded: Option<KFont> = None;
                        font_system
                            .db()
                            .with_face_data(font_id0, |bytes, face_index| {
                                loaded = KFont::new(bytes.to_vec().into(), face_index);
                            });
                        loaded
                    });

                    if let Some(kfont) = kfont_opt.clone() {
                        let start_x = ox + g0.x;
                        let mut kglyphs = Vec::with_capacity(j - i);
                        for k in i..j {
                            let gk = &lrun.glyphs[k];
                            let x_adv = if k + 1 < j {
                                (lrun.glyphs[k + 1].x - gk.x).max(0.0)
                            } else {
                                gk.w
                            };
                            let range = if gk.start <= gk.end
                                && gk.end <= text_len
                                && lrun.text.is_char_boundary(gk.start)
                                && lrun.text.is_char_boundary(gk.end)
                            {
                                gk.start..gk.end
                            } else {
                                0..0
                            };
                            kglyphs.push(KrillaGlyph::new(
                                KGlyphId::new(gk.glyph_id as u32),
                                x_adv / size0,
                                gk.x_offset / size0,
                                gk.y_offset / size0,
                                0.0,
                                range,
                                None,
                            ));
                        }
                        self.surface.set_stroke(None);
                        self.surface.set_fill(Some(make_solid_fill(color0)));
                        self.surface.draw_glyphs(
                            KPoint::from_xy(start_x, baseline_y),
                            &kglyphs,
                            kfont,
                            lrun.text,
                            size0,
                            self.outlined_text,
                        );
                    }
                }
                i = j;
            }
        }

        for (x0, y, x1, thick, lc) in lines {
            self.fill_solid_rect(Rect::new(x0, y, (x1 - x0).max(0.5), thick), 0.0, lc);
        }

        if clipped {
            self.surface.pop();
        }
    }

    fn fill_path_solid(&mut self, path: &KPath, color: Rgba) {
        if color.a == 0 {
            return;
        }
        self.surface.set_stroke(None);
        self.surface.set_fill(Some(make_solid_fill(color)));
        self.surface.draw_path(path);
    }

    fn fill_path_with_fill(&mut self, path: &KPath, fill: &Fill, rect: Rect, opacity: f32) {
        self.surface.set_stroke(None);
        match fill {
            Fill::Solid(hex) => {
                let c = hex.to_rgba_lossy().with_opacity(opacity);
                if c.a == 0 {
                    return;
                }
                self.surface.set_fill(Some(make_solid_fill(c)));
                self.surface.draw_path(path);
            }
            Fill::Gradient(g) => {
                let rad = g.gradient.angle_deg.to_radians();
                let dx = rad.cos();
                let dy = rad.sin();
                let (cx, cy) = rect.center();
                let half = (rect.width * dx.abs() + rect.height * dy.abs()) * 0.5;
                let stops: Vec<KStop> = g
                    .gradient
                    .stops
                    .iter()
                    .map(|s| {
                        let c = s.color.to_rgba_lossy().with_opacity(opacity);
                        KStop {
                            offset: NormalizedF32::new(s.pos.clamp(0.0, 1.0))
                                .unwrap_or(NormalizedF32::ZERO),
                            color: rgb::Color::new(c.r, c.g, c.b).into(),
                            opacity: NormalizedF32::new(c.a as f32 / 255.0)
                                .unwrap_or(NormalizedF32::ONE),
                        }
                    })
                    .collect();
                if stops.len() >= 2 {
                    let grad = KLinGrad {
                        x1: cx - dx * half,
                        y1: cy - dy * half,
                        x2: cx + dx * half,
                        y2: cy + dy * half,
                        transform: KTransform::identity(),
                        spread_method: KSpread::Pad,
                        stops,
                        anti_alias: true,
                    };
                    self.surface.set_fill(Some(KFill {
                        paint: KPaint::from(grad),
                        opacity: NormalizedF32::ONE,
                        rule: KFillRule::NonZero,
                    }));
                    self.surface.draw_path(path);
                } else {
                    self.fill_path_solid(path, fill.representative_rgba().with_opacity(opacity));
                }
            }
            Fill::Radial(r) => {
                let cx = rect.x + rect.width * r.radial.cx;
                let cy = rect.y + rect.height * r.radial.cy;
                let cr = (rect.width.max(rect.height) * r.radial.radius.max(0.01)).max(1.0);
                let stops: Vec<KStop> = r
                    .radial
                    .stops
                    .iter()
                    .map(|s| {
                        let c = s.color.to_rgba_lossy().with_opacity(opacity);
                        KStop {
                            offset: NormalizedF32::new(s.pos.clamp(0.0, 1.0))
                                .unwrap_or(NormalizedF32::ZERO),
                            color: rgb::Color::new(c.r, c.g, c.b).into(),
                            opacity: NormalizedF32::new(c.a as f32 / 255.0)
                                .unwrap_or(NormalizedF32::ONE),
                        }
                    })
                    .collect();
                if stops.len() >= 2 {
                    let grad = KRadGrad {
                        fx: cx,
                        fy: cy,
                        fr: 0.0,
                        cx,
                        cy,
                        cr,
                        transform: KTransform::identity(),
                        spread_method: KSpread::Pad,
                        stops,
                        anti_alias: true,
                    };
                    self.surface.set_fill(Some(KFill {
                        paint: KPaint::from(grad),
                        opacity: NormalizedF32::ONE,
                        rule: KFillRule::NonZero,
                    }));
                    self.surface.draw_path(path);
                } else {
                    self.fill_path_solid(path, fill.representative_rgba().with_opacity(opacity));
                }
            }
        }
    }

    fn draw_cell_borders(&mut self, rect: Rect, cb: &CellBorders, opacity: f32) {
        for seg in crate::draw_common::resolve_border_segments(rect, cb, opacity) {
            self.stroke_line_dashed(
                seg.x0,
                seg.y0,
                seg.x1,
                seg.y1,
                seg.color,
                seg.width_pt,
                seg.dashed,
            );
        }
    }

    fn draw_surface_pattern(
        &mut self,
        rect: Rect,
        pattern: &SurfacePattern,
        clip_path: Option<&KPath>,
        opacity: f32,
    ) {
        if rect.width <= 0.5 || rect.height <= 0.5 || opacity <= 0.0 {
            return;
        }
        let mut clipped = false;
        if let Some(cp) = clip_path {
            self.surface.push_clip_path(cp, &KFillRule::NonZero);
            clipped = true;
        }
        match crate::draw_common::build_surface_pattern_primitives(rect, pattern, opacity) {
            crate::draw_common::PatternPrimitives::Empty => {}
            crate::draw_common::PatternPrimitives::Dots {
                points,
                radius_pt,
                color,
            } => {
                for (x, y) in points {
                    self.fill_circle_solid(x, y, radius_pt, color);
                }
            }
            crate::draw_common::PatternPrimitives::Lines {
                segments,
                width_pt,
                color,
            } => {
                let mut pb = KPathBuilder::new();
                for (x0, y0, x1, y1) in segments {
                    pb.move_to(x0, y0);
                    pb.line_to(x1, y1);
                }
                if let Some(p) = pb.finish() {
                    self.stroke_path_solid(&p, color, width_pt, false);
                }
            }
        }
        if clipped {
            self.surface.pop();
        }
    }

    fn stroke_path_with_stroke(&mut self, path: &KPath, st: &Stroke, opacity: f32) {
        let c = st.color.to_rgba_lossy().with_opacity(opacity);
        self.stroke_path_solid(path, c, st.width_pt, st.dashed);
    }

    fn stroke_path_solid(&mut self, path: &KPath, color: Rgba, width: f32, dashed: bool) {
        if color.a == 0 || width <= 0.0 {
            return;
        }
        self.surface.set_fill(None);
        self.surface.set_stroke(Some(KStroke {
            paint: rgb::Color::new(color.r, color.g, color.b).into(),
            width: width.max(0.4),
            miter_limit: 4.0,
            line_cap: KLineCap::Round,
            line_join: KLineJoin::Round,
            opacity: NormalizedF32::new(color.a as f32 / 255.0).unwrap_or(NormalizedF32::ONE),
            dash: if dashed {
                Some(KStrokeDash {
                    array: vec![5.0, 4.0],
                    offset: 0.0,
                })
            } else {
                None
            },
        }));
        self.surface.draw_path(path);
    }

    fn fill_solid_rect(&mut self, rect: Rect, radius_pt: f32, color: Rgba) {
        if rect.width <= 0.0 || rect.height <= 0.0 || color.a == 0 {
            return;
        }
        if let Some(p) = build_rounded_rect(rect, radius_pt) {
            self.fill_path_solid(&p, color);
        }
    }

    fn stroke_rect(&mut self, rect: Rect, radius_pt: f32, color: Rgba, width: f32, dashed: bool) {
        if rect.width <= 0.0 || rect.height <= 0.0 || color.a == 0 || width <= 0.0 {
            return;
        }
        if let Some(p) = build_rounded_rect(rect, radius_pt) {
            self.stroke_path_solid(&p, color, width, dashed);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn stroke_line_dashed(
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
        let mut pb = KPathBuilder::new();
        pb.move_to(x0, y0);
        pb.line_to(x1, y1);
        if let Some(p) = pb.finish() {
            self.stroke_path_solid(&p, color, width, dashed);
        }
    }

    fn fill_circle_solid(&mut self, cx: f32, cy: f32, r: f32, color: Rgba) {
        if r <= 0.0 || color.a == 0 {
            return;
        }
        if let Some(p) = build_ellipse(cx, cy, r, r) {
            self.fill_path_solid(&p, color);
        }
    }
}

impl ChartCanvas for PdfPageDrawer<'_, '_> {
    fn fill_rect(&mut self, rect: Rect, color: Rgba) {
        self.fill_solid_rect(rect, 0.0, color);
    }

    fn fill_rounded_rect(&mut self, rect: Rect, radius_pt: f32, color: Rgba) {
        self.fill_solid_rect(rect, radius_pt, color);
    }

    fn stroke_line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, color: Rgba, width: f32) {
        self.stroke_line_dashed(x0, y0, x1, y1, color, width, false);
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
        self.stroke_line_dashed(x0, y0, x1, y1, color, width, dashed);
    }

    fn fill_polygon(&mut self, pts: &[(f32, f32)], color: Rgba) {
        if pts.len() < 3 || color.a == 0 {
            return;
        }
        let mut pb = KPathBuilder::new();
        for (i, &(x, y)) in pts.iter().enumerate() {
            if i == 0 {
                pb.move_to(x, y);
            } else {
                pb.line_to(x, y);
            }
        }
        pb.close();
        if let Some(p) = pb.finish() {
            self.fill_path_solid(&p, color);
        }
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
        let mut pb = KPathBuilder::new();
        for (i, &(x, y)) in pts.iter().enumerate() {
            if i == 0 {
                pb.move_to(x, y);
            } else {
                pb.line_to(x, y);
            }
        }
        pb.close();
        if let Some(p) = pb.finish() {
            let grad = KLinGrad {
                x1: 0.0,
                y1: top_y,
                x2: 0.0,
                y2: bottom_y,
                transform: KTransform::identity(),
                spread_method: KSpread::Pad,
                stops: vec![
                    KStop {
                        offset: NormalizedF32::ZERO,
                        color: rgb::Color::new(top_color.r, top_color.g, top_color.b).into(),
                        opacity: NormalizedF32::new(top_color.a as f32 / 255.0)
                            .unwrap_or(NormalizedF32::ONE),
                    },
                    KStop {
                        offset: NormalizedF32::ONE,
                        color: rgb::Color::new(bottom_color.r, bottom_color.g, bottom_color.b)
                            .into(),
                        opacity: NormalizedF32::new(bottom_color.a as f32 / 255.0)
                            .unwrap_or(NormalizedF32::ZERO),
                    },
                ],
                anti_alias: true,
            };
            self.surface.set_stroke(None);
            self.surface.set_fill(Some(KFill {
                paint: KPaint::from(grad),
                opacity: NormalizedF32::ONE,
                rule: KFillRule::NonZero,
            }));
            self.surface.draw_path(&p);
        }
    }

    fn stroke_polyline(&mut self, pts: &[(f32, f32)], color: Rgba, width: f32) {
        if pts.len() < 2 || color.a == 0 {
            return;
        }
        let mut pb = KPathBuilder::new();
        for (i, &(x, y)) in pts.iter().enumerate() {
            if i == 0 {
                pb.move_to(x, y);
            } else {
                pb.line_to(x, y);
            }
        }
        if let Some(p) = pb.finish() {
            self.stroke_path_solid(&p, color, width, false);
        }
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
        let mut pb = KPathBuilder::new();
        pb.move_to(start.0, start.1);
        for &(c1x, c1y, c2x, c2y, x1, y1) in segments {
            pb.cubic_to(c1x, c1y, c2x, c2y, x1, y1);
        }
        if let Some(p) = pb.finish() {
            self.stroke_path_solid(&p, color, width, dashed);
        }
    }

    fn fill_circle(&mut self, cx: f32, cy: f32, r: f32, color: Rgba) {
        self.fill_circle_solid(cx, cy, r, color);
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

fn make_solid_fill(c: Rgba) -> KFill {
    KFill {
        paint: rgb::Color::new(c.r, c.g, c.b).into(),
        opacity: NormalizedF32::new(c.a as f32 / 255.0).unwrap_or(NormalizedF32::ONE),
        rule: KFillRule::NonZero,
    }
}

fn pixmap_to_kimage(asset: &crate::assets::AssetData, w: u32, h: u32) -> Option<KImage> {
    let pm = decode_to_pixmap(asset, w, h).ok()?;
    let pw = pm.width();
    let ph = pm.height();
    let mut rgba = Vec::with_capacity((pw as usize) * (ph as usize) * 4);
    for px in pm.pixels() {
        let a = px.alpha();
        if a == 0 {
            rgba.extend_from_slice(&[0, 0, 0, 0]);
        } else if a == 255 {
            rgba.extend_from_slice(&[px.red(), px.green(), px.blue(), 255]);
        } else {
            let af = a as f32 / 255.0;
            let r = (px.red() as f32 / af).round().clamp(0.0, 255.0) as u8;
            let g = (px.green() as f32 / af).round().clamp(0.0, 255.0) as u8;
            let b = (px.blue() as f32 / af).round().clamp(0.0, 255.0) as u8;
            rgba.extend_from_slice(&[r, g, b, a]);
        }
    }
    Some(KImage::from_rgba8(rgba, pw, ph))
}

fn path_ops_to_krilla(ops: &[PathOp], ox: f32, oy: f32, sx: f32, sy: f32) -> Option<KPath> {
    if ops.is_empty() {
        return None;
    }
    let mut pb = KPathBuilder::new();
    for op in ops {
        match *op {
            PathOp::MoveTo { x, y } => pb.move_to(ox + x * sx, oy + y * sy),
            PathOp::LineTo { x, y } => pb.line_to(ox + x * sx, oy + y * sy),
            PathOp::QuadTo { cx, cy, x, y } => {
                pb.quad_to(ox + cx * sx, oy + cy * sy, ox + x * sx, oy + y * sy)
            }
            PathOp::CubicTo {
                c1x,
                c1y,
                c2x,
                c2y,
                x,
                y,
            } => pb.cubic_to(
                ox + c1x * sx,
                oy + c1y * sy,
                ox + c2x * sx,
                oy + c2y * sy,
                ox + x * sx,
                oy + y * sy,
            ),
            PathOp::Close => pb.close(),
        }
    }
    pb.finish()
}

fn build_custom_subpath(rect: Rect, sub: &CustomSubpath) -> Option<KPath> {
    if rect.width <= 0.0 || rect.height <= 0.0 {
        return None;
    }
    path_ops_to_krilla(&sub.ops, rect.x, rect.y, rect.width, rect.height)
}

fn build_ellipse(cx: f32, cy: f32, rx: f32, ry: f32) -> Option<KPath> {
    let ops = build_ellipse_ops(cx, cy, rx, ry);
    path_ops_to_krilla(&ops, 0.0, 0.0, 1.0, 1.0)
}

fn build_rounded_rect(rect: Rect, radius_pt: f32) -> Option<KPath> {
    let ops = build_rounded_rect_ops(rect, radius_pt);
    path_ops_to_krilla(&ops, 0.0, 0.0, 1.0, 1.0)
}

fn build_shape_path(rect: Rect, shape: DecorShape, radius_pt: f32) -> Option<KPath> {
    let ops = build_decor_shape_ops(rect, shape, radius_pt);
    path_ops_to_krilla(&ops, 0.0, 0.0, 1.0, 1.0)
}
