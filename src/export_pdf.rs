use crate::assets::{AssetFormat, AssetStore, compute_fit_rects, decode_to_pixmap};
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
use krilla::Document;
use krilla::color::rgb;
use krilla::geom::{Path as KPath, PathBuilder as KPathBuilder, Point as KPoint, Rect as KRect, Size as KSize, Transform as KTransform};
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
use std::f32::consts::{FRAC_PI_2, TAU};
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
#[derive(Debug, Clone, Default)]
pub struct PdfOptions {
    /// When `false` (default), subsets and embeds TrueType/OpenType fonts (Type0/CIDFontType2 +
    /// ToUnicode CMap) so all CJK and Latin text is Ctrl+F searchable and copyable while passing
    /// IEEE / arXiv font-embedding checks. Set `true` to outline glyphs as vector paths instead.
    pub outlined_text: bool,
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
                self.draw_node(&slide.nodes[idx], theme, measurer, assets);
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
            self.surface
                .push_transform(&KTransform::from_rotate_at(node.style.rotation_deg, cx, cy));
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
            let (x0, y0, x1, y1) = if *shape == DecorShape::LineH {
                let y = node.rect.y + node.rect.height * 0.5;
                (node.rect.x, y, node.rect.right(), y)
            } else {
                let x = node.rect.x + node.rect.width * 0.5;
                (x, node.rect.y, x, node.rect.bottom())
            };
            self.stroke_line_dashed(x0, y0, x1, y1, color, width, dashed);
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

        // Shape pass (under optional flip transform).
        if let Some(ftf) = &flip_tf {
            self.surface.push_transform(ftf);
        }
        if let Some(cp) = &node.style.custom_path {
            let built: Vec<(KPath, bool, bool)> = cp
                .subpaths
                .iter()
                .filter_map(|sub| build_custom_subpath(node.rect, sub).map(|p| (p, sub.fill, sub.stroke)))
                .collect();
            if let Some(sh) = &node.style.shadow {
                let base_c = sh.color.to_rgba_lossy().with_opacity(opacity);
                let steps = if sh.blur_pt > 2.0 { 3 } else { 1 };
                for s in 0..steps {
                    let frac = (s as f32 + 1.0) / steps as f32;
                    let ox = sh.offset_x_pt;
                    let oy = sh.offset_y_pt + sh.blur_pt * 0.35 * frac;
                    let c = base_c.with_opacity((1.0 - frac * 0.55) / steps as f32 * 1.4);
                    self.surface.push_transform(&KTransform::from_translate(ox, oy));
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
            || is_open_brace
        {
            if let Some(path) = build_shape_path(node.rect, decor_shape, radius) {
                if !is_open_brace
                    && let Some(sh) = &node.style.shadow
                {
                    let base_c = sh.color.to_rgba_lossy().with_opacity(opacity);
                    let steps = if sh.blur_pt > 2.0 { 4 } else { 1 };
                    for s in 0..steps {
                        let frac = (s as f32 + 1.0) / steps as f32;
                        let ox = sh.offset_x_pt;
                        let oy = sh.offset_y_pt + sh.blur_pt * 0.35 * frac;
                        let c = base_c.with_opacity((1.0 - frac * 0.65) / steps as f32 * 1.35);
                        self.surface.push_transform(&KTransform::from_translate(ox, oy));
                        self.fill_path_solid(&path, c);
                        self.surface.pop();
                    }
                }
                if !is_open_brace
                    && let Some(fill) = &node.style.fill
                {
                    self.fill_path_with_fill(&path, fill, node.rect, opacity);
                }
                if !is_open_brace
                    && let Some(pat) = &node.style.pattern
                {
                    self.draw_surface_pattern(node.rect, pat, Some(&path), opacity);
                }
                let eff_stroke = if is_open_brace && node.style.stroke.is_none() {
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
                        let mut pb = KPathBuilder::new();
                        pb.move_to(mx + sz * 0.08, cy + sz * 0.04);
                        pb.line_to(mx + sz * 0.40, cy + sz * 0.36);
                        pb.line_to(mx + sz * 0.96, cy - sz * 0.30);
                        if let Some(p) = pb.finish() {
                            self.stroke_path_solid(&p, fg, (style.size_pt * 0.13).max(1.2), false);
                        }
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
                        self.fill_solid_rect(cell_rect, 0.0, h_bg);
                        match grid_lines {
                            TableGridMode::All => {
                                self.stroke_rect(cell_rect, 0.0, border, 0.75, false);
                            }
                            TableGridMode::Horizontal => {
                                self.stroke_line_dashed(
                                    cell_rect.x,
                                    cell_rect.bottom(),
                                    cell_rect.right(),
                                    cell_rect.bottom(),
                                    border,
                                    1.1,
                                    false,
                                );
                            }
                            TableGridMode::None => {}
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
                            self.fill_solid_rect(
                                cell_rect,
                                0.0,
                                bg_hex.to_rgba_lossy().with_opacity(opacity),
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
                                self.fill_solid_rect(
                                    cell_rect,
                                    0.0,
                                    bg_hex.to_rgba_lossy().with_opacity(opacity),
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
                        self.draw_cell_borders(cell_rect, cb, opacity);
                    } else {
                        match grid_lines {
                            TableGridMode::All => {
                                self.stroke_rect(cell_rect, 0.0, border, 0.6, false);
                            }
                            TableGridMode::Horizontal => {
                                self.stroke_line_dashed(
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
        let border_c = theme.border.to_rgba_lossy().with_opacity(opacity);
        match shape {
            DecorShape::BrowserFrame => {
                let bar_h = 24.0f32.min(rect.height * 0.25);
                if bar_h >= 12.0 {
                    self.stroke_line_dashed(
                        rect.x,
                        rect.y + bar_h,
                        rect.right(),
                        rect.y + bar_h,
                        border_c,
                        0.85,
                        false,
                    );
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
                            self.fill_circle_solid(cx, cy, r, c);
                        }
                    }
                    let pill_w = (rect.width * 0.42).clamp(36.0, 220.0);
                    let pill_h = (bar_h * 0.52).max(8.0);
                    let px = rect.x + (rect.width - pill_w) * 0.5;
                    let py = rect.y + (bar_h - pill_h) * 0.5;
                    if px > rect.x + 48.0 {
                        let pill_c = Rgba { r: 148, g: 163, b: 184, a: 45 }.with_opacity(opacity);
                        self.fill_solid_rect(Rect::new(px, py, pill_w, pill_h), pill_h * 0.5, pill_c);
                    }
                }
            }
            DecorShape::PhoneFrame => {
                let nw = (rect.width * 0.28).clamp(26.0, 84.0);
                let nh = (rect.height * 0.018).clamp(5.0, 12.0);
                let nx = rect.x + (rect.width - nw) * 0.5;
                let ny = rect.y + (radius * 0.45).max(8.0);
                if rect.height > 80.0 {
                    let pill_c = Rgba { r: 15, g: 23, b: 42, a: 180 }.with_opacity(opacity);
                    self.fill_solid_rect(Rect::new(nx, ny, nw, nh), nh * 0.5, pill_c);
                    let hw = (rect.width * 0.34).clamp(32.0, 110.0);
                    let hh = 3.2f32;
                    let hx = rect.x + (rect.width - hw) * 0.5;
                    let hy = rect.bottom() - 10.0;
                    let home_c = Rgba { r: 148, g: 163, b: 184, a: 170 }.with_opacity(opacity);
                    self.fill_solid_rect(Rect::new(hx, hy, hw, hh), hh * 0.5, home_c);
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
                    self.stroke_line_dashed(x0, y0, x1, y1, stroke_c, conn.width_pt.max(1.2), false);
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
            self.fill_solid_rect(dst, 0.0, Rgba { r: 226, g: 232, b: 240, a: 180 });
            self.stroke_rect(dst, 0.0, Rgba { r: 148, g: 163, b: 184, a: 220 }, 1.0, true);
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
            _ => (0, 0),
        };
        let cache_key = (asset.sha256_hex.clone(), cache_w, cache_h);
        if !self.image_cache.contains_key(&cache_key) {
            let loaded = match asset.format {
                AssetFormat::Png => KImage::from_png(asset.raw_bytes.clone().into(), true)
                    .ok()
                    .or_else(|| pixmap_to_kimage(asset, asset.width_px.max(1), asset.height_px.max(1))),
                AssetFormat::Jpeg => KImage::from_jpeg(asset.raw_bytes.clone().into(), true)
                    .ok()
                    .or_else(|| pixmap_to_kimage(asset, asset.width_px.max(1), asset.height_px.max(1))),
                AssetFormat::Svg => pixmap_to_kimage(asset, cache_w, cache_h),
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
            self.fill_solid_rect(Rect::new(bx, by, bw, bh), 3.0, c);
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
                    .map(|c| Rgba { r: c.r(), g: c.g(), b: c.b(), a: c.a() })
                    .unwrap_or(fg);

                let mut j = i + 1;
                while j < lrun.glyphs.len() {
                    let gj = &lrun.glyphs[j];
                    let cj = gj
                        .color_opt
                        .map(|c| Rgba { r: c.r(), g: c.g(), b: c.b(), a: c.a() })
                        .unwrap_or(fg);
                    if gj.font_id == font_id0
                        && (gj.font_size - size0).abs() < 0.01
                        && cj == color0
                    {
                        j += 1;
                    } else {
                        break;
                    }
                }

                if color0.a > 0 {
                    let kfont_opt = self.font_cache.entry(font_id0).or_insert_with(|| {
                        let mut loaded: Option<KFont> = None;
                        font_system.db().with_face_data(font_id0, |bytes, face_index| {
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
        let sides = [
            (rect.x, rect.y, rect.right(), rect.y, cb.top.as_ref()),
            (rect.right(), rect.y, rect.right(), rect.bottom(), cb.right.as_ref()),
            (rect.x, rect.bottom(), rect.right(), rect.bottom(), cb.bottom.as_ref()),
            (rect.x, rect.y, rect.x, rect.bottom(), cb.left.as_ref()),
        ];
        for (ax, ay, bx, by, st_opt) in sides {
            if let Some(st) = st_opt
                && st.width_pt > 0.0
            {
                self.stroke_line_dashed(
                    ax,
                    ay,
                    bx,
                    by,
                    st.color.to_rgba_lossy().with_opacity(opacity),
                    st.width_pt,
                    st.dashed,
                );
            }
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
        match pattern {
            SurfacePattern::DotGrid {
                spacing_pt,
                radius_pt,
                color,
            } => {
                let sp = spacing_pt.clamp(4.0, 200.0);
                let r = radius_pt.clamp(0.3, 12.0);
                let c = color.to_rgba_lossy().with_opacity(opacity);
                if c.a > 0 {
                    let mut y = rect.y + sp * 0.5;
                    while y < rect.bottom() {
                        let mut x = rect.x + sp * 0.5;
                        while x < rect.right() {
                            self.fill_circle_solid(x, y, r, c);
                            x += sp;
                        }
                        y += sp;
                    }
                }
            }
            SurfacePattern::LineGrid {
                spacing_pt,
                width_pt,
                color,
            } => {
                let sp = spacing_pt.clamp(4.0, 200.0);
                let c = color.to_rgba_lossy().with_opacity(opacity);
                if c.a > 0 {
                    let mut pb = KPathBuilder::new();
                    let mut x = rect.x + sp;
                    while x < rect.right() {
                        pb.move_to(x, rect.y);
                        pb.line_to(x, rect.bottom());
                        x += sp;
                    }
                    let mut y = rect.y + sp;
                    while y < rect.bottom() {
                        pb.move_to(rect.x, y);
                        pb.line_to(rect.right(), y);
                        y += sp;
                    }
                    if let Some(p) = pb.finish() {
                        self.stroke_path_solid(&p, c, width_pt.clamp(0.25, 4.0), false);
                    }
                }
            }
            SurfacePattern::CrossGrid {
                spacing_pt,
                size_pt,
                width_pt,
                color,
            } => {
                let sp = spacing_pt.clamp(6.0, 200.0);
                let half = size_pt.clamp(1.0, sp * 0.45) * 0.5;
                let c = color.to_rgba_lossy().with_opacity(opacity);
                if c.a > 0 {
                    let mut pb = KPathBuilder::new();
                    let mut y = rect.y + sp * 0.5;
                    while y < rect.bottom() {
                        let mut x = rect.x + sp * 0.5;
                        while x < rect.right() {
                            pb.move_to(x - half, y);
                            pb.line_to(x + half, y);
                            pb.move_to(x, y - half);
                            pb.line_to(x, y + half);
                            x += sp;
                        }
                        y += sp;
                    }
                    if let Some(p) = pb.finish() {
                        self.stroke_path_solid(&p, c, width_pt.clamp(0.25, 4.0), false);
                    }
                }
            }
            SurfacePattern::DiagonalHatch {
                spacing_pt,
                width_pt,
                color,
            } => {
                let sp = spacing_pt.clamp(4.0, 120.0);
                let c = color.to_rgba_lossy().with_opacity(opacity);
                if c.a > 0 {
                    let mut pb = KPathBuilder::new();
                    let span = rect.width + rect.height;
                    let mut d = 0.0f32;
                    while d < span {
                        pb.move_to(rect.x + d, rect.y);
                        pb.line_to(rect.x, rect.y + d);
                        d += sp;
                    }
                    if let Some(p) = pb.finish() {
                        self.stroke_path_solid(&p, c, width_pt.clamp(0.25, 4.0), false);
                    }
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
                        color: rgb::Color::new(bottom_color.r, bottom_color.g, bottom_color.b).into(),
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

fn build_custom_subpath(rect: Rect, sub: &CustomSubpath) -> Option<KPath> {
    if rect.width <= 0.0 || rect.height <= 0.0 || sub.ops.is_empty() {
        return None;
    }
    let mut pb = KPathBuilder::new();
    for op in &sub.ops {
        match *op {
            PathOp::MoveTo { x, y } => pb.move_to(rect.x + x * rect.width, rect.y + y * rect.height),
            PathOp::LineTo { x, y } => pb.line_to(rect.x + x * rect.width, rect.y + y * rect.height),
            PathOp::QuadTo { cx, cy, x, y } => pb.quad_to(
                rect.x + cx * rect.width,
                rect.y + cy * rect.height,
                rect.x + x * rect.width,
                rect.y + y * rect.height,
            ),
            PathOp::CubicTo {
                c1x,
                c1y,
                c2x,
                c2y,
                x,
                y,
            } => pb.cubic_to(
                rect.x + c1x * rect.width,
                rect.y + c1y * rect.height,
                rect.x + c2x * rect.width,
                rect.y + c2y * rect.height,
                rect.x + x * rect.width,
                rect.y + y * rect.height,
            ),
            PathOp::Close => pb.close(),
        }
    }
    pb.finish()
}

fn build_ellipse(cx: f32, cy: f32, rx: f32, ry: f32) -> Option<KPath> {
    if rx <= 0.0 || ry <= 0.0 {
        return None;
    }
    let kx = rx * 0.552_284_8;
    let ky = ry * 0.552_284_8;
    let mut pb = KPathBuilder::new();
    pb.move_to(cx, cy - ry);
    pb.cubic_to(cx + kx, cy - ry, cx + rx, cy - ky, cx + rx, cy);
    pb.cubic_to(cx + rx, cy + ky, cx + kx, cy + ry, cx, cy + ry);
    pb.cubic_to(cx - kx, cy + ry, cx - rx, cy + ky, cx - rx, cy);
    pb.cubic_to(cx - rx, cy - ky, cx - kx, cy - ry, cx, cy - ry);
    pb.close();
    pb.finish()
}

fn build_rounded_rect(rect: Rect, radius_pt: f32) -> Option<KPath> {
    let x = rect.x;
    let y = rect.y;
    let w = rect.width;
    let h = rect.height;
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let r = radius_pt.clamp(0.0, (w * 0.5).min(h * 0.5));
    let mut pb = KPathBuilder::new();
    if r <= 0.25 {
        if let Some(kr) = KRect::from_xywh(x, y, w, h) {
            pb.push_rect(kr);
        }
        return pb.finish();
    }
    let k = r * 0.552_284_8;
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

fn build_shape_path(rect: Rect, shape: DecorShape, radius_pt: f32) -> Option<KPath> {
    let x = rect.x;
    let y = rect.y;
    let w = rect.width;
    let h = rect.height;
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let poly = |pts: &[(f32, f32)]| -> Option<KPath> {
        let mut pb = KPathBuilder::new();
        for (i, &(px, py)) in pts.iter().enumerate() {
            if i == 0 {
                pb.move_to(px, py);
            } else {
                pb.line_to(px, py);
            }
        }
        pb.close();
        pb.finish()
    };
    match shape {
        DecorShape::Ellipse => build_ellipse(x + w * 0.5, y + h * 0.5, w * 0.5, h * 0.5),
        DecorShape::BadgeCircle => {
            let r = w.min(h) * 0.5;
            build_ellipse(x + w * 0.5, y + h * 0.5, r, r)
        }
        DecorShape::BraceLeft => {
            let xm = x + w * 0.5;
            let ym = y + h * 0.5;
            let mut pb = KPathBuilder::new();
            pb.move_to(x + w, y);
            pb.cubic_to(xm, y, xm, y + h * 0.15, xm, y + h * 0.35);
            pb.cubic_to(xm, ym - h * 0.05, xm, ym, x, ym);
            pb.cubic_to(xm, ym, xm, ym + h * 0.05, xm, y + h * 0.65);
            pb.cubic_to(xm, y + h * 0.85, xm, y + h, x + w, y + h);
            pb.finish()
        }
        DecorShape::BraceRight => {
            let xm = x + w * 0.5;
            let ym = y + h * 0.5;
            let mut pb = KPathBuilder::new();
            pb.move_to(x, y);
            pb.cubic_to(xm, y, xm, y + h * 0.15, xm, y + h * 0.35);
            pb.cubic_to(xm, ym - h * 0.05, xm, ym, x + w, ym);
            pb.cubic_to(xm, ym, xm, ym + h * 0.05, xm, y + h * 0.65);
            pb.cubic_to(xm, y + h * 0.85, xm, y + h, x, y + h);
            pb.finish()
        }
        DecorShape::BraceTop => {
            let xm = x + w * 0.5;
            let ym = y + h * 0.5;
            let mut pb = KPathBuilder::new();
            pb.move_to(x, y + h);
            pb.cubic_to(x, ym, x + w * 0.15, ym, x + w * 0.35, ym);
            pb.cubic_to(xm - w * 0.05, ym, xm, ym, xm, y);
            pb.cubic_to(xm, ym, xm + w * 0.05, ym, x + w * 0.65, ym);
            pb.cubic_to(x + w * 0.85, ym, x + w, ym, x + w, y + h);
            pb.finish()
        }
        DecorShape::BraceBottom => {
            let xm = x + w * 0.5;
            let ym = y + h * 0.5;
            let mut pb = KPathBuilder::new();
            pb.move_to(x, y);
            pb.cubic_to(x, ym, x + w * 0.15, ym, x + w * 0.35, ym);
            pb.cubic_to(xm - w * 0.05, ym, xm, ym, xm, y + h);
            pb.cubic_to(xm, ym, xm + w * 0.05, ym, x + w * 0.65, ym);
            pb.cubic_to(x + w * 0.85, ym, x + w, ym, x + w, y);
            pb.finish()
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
        _ => build_rounded_rect(rect, radius_pt),
    }
}
