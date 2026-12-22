use crate::assets::{
    AssetError, AssetStore, compute_fit_rects, decode_to_pixmap, encode_pixmap_png,
    encode_pixmap_png_quantized,
};
use crate::charts::render_chart_data;
use crate::connectors::{ArrowGraphic, ConnectorSegment, ResolvedConnector, build_arrow_graphic};
use crate::critique::{CritiqueIssue, CritiqueReport, IssueDetail, OverflowAxis, SlideEdge};
use crate::draw_common::{
    BulletMarkerDraw, TableBorderDraw, build_chart_placeholder_plan, build_decor_shape_ops,
    build_rounded_rect_ops, build_table_draw_plan, build_wireframe_chrome, decor_corner_radius,
    is_open_brace, layout_bullet_items, path_ops_to_skia, resolve_decor_line,
    resolve_effective_stroke,
};
use crate::ir::{
    Canvas, CellBorders, CustomPath, CustomSubpath, DecorShape, Fill, HexColor, ImageFit, Rect,
    Rgba, Stroke, SurfacePattern, TextAlign, TextRun, TextStyle, Theme, VerticalAlign,
};
use crate::layout::{ResolvedContent, ResolvedDeck, ResolvedNode, ResolvedSlide};
use crate::measure::CosmicMeasurer;
use crate::security::{MAX_IMAGE_DIM, MAX_IMAGE_PIXELS, write_file_atomic};
use cosmic_text::Color as CosmicColor;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;
use tiny_skia::{
    Color, FillRule, FilterQuality, GradientStop as SkiaStop, LineCap, LineJoin,
    LinearGradient as SkiaLinGrad, Mask, Paint, Path as SkiaPath, PathBuilder, Pixmap, PixmapPaint,
    Point, PremultipliedColorU8, RadialGradient as SkiaRadGrad, Rect as SkiaRect, Shader,
    SpreadMode, Stroke as SkiaStroke, StrokeDash, Transform,
};

#[derive(Debug, Error)]
pub enum RenderError {
    #[error("invalid or oversized PNG canvas dimensions {width}x{height}")]
    InvalidPixmapSize { width: u32, height: u32 },
    #[error(transparent)]
    Asset(#[from] AssetError),
    #[error("I/O error writing PNG: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone)]
pub struct RenderOptions {
    /// Scale factor relative to pt (`1.0` = 960x540, `1.5` = 1440x810, `2.0` = 1920x1080).
    pub scale: f32,
    pub draw_safe_margin: bool,
    pub draw_critique_overlay: bool,
    /// Use fast `fdeflate` PNG encoding (`Compression::Fast` + `Filter::Sub`) for snappy previews.
    pub fast_png: bool,
    /// Quantize opaque previews to an 8-bit indexed (`PLTE`, <=256 color) PNG for smallest files.
    pub quantize_png: bool,
}

impl Default for RenderOptions {
    fn default() -> Self {
        Self {
            scale: 1.5,
            draw_safe_margin: false,
            draw_critique_overlay: false,
            fast_png: true,
            quantize_png: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ThumbnailOptions {
    pub cols: usize,
    pub thumb_width_px: u32,
    pub gap_px: u32,
    pub fast_png: bool,
    pub quantize_png: bool,
}

impl Default for ThumbnailOptions {
    fn default() -> Self {
        Self {
            cols: 4,
            thumb_width_px: 360,
            gap_px: 16,
            fast_png: true,
            quantize_png: false,
        }
    }
}

fn encode_png(pm: &Pixmap, fast: bool, quantize: bool) -> Result<Vec<u8>, AssetError> {
    if quantize {
        encode_pixmap_png_quantized(pm, 256)
    } else {
        encode_pixmap_png(pm, fast)
    }
}

/// Convenience wrapper rendering a slide without external image/SVG assets.
pub fn render_slide_png(
    slide: &ResolvedSlide,
    canvas: &Canvas,
    theme: &Theme,
    measurer: &mut CosmicMeasurer,
    slide_issues: Option<&[&CritiqueIssue]>,
    opts: &RenderOptions,
) -> Result<Vec<u8>, RenderError> {
    let assets = AssetStore::new();
    let mut decoded = HashMap::new();
    let pm = render_slide_pixmap(
        slide,
        canvas,
        theme,
        measurer,
        &assets,
        &mut decoded,
        slide_issues,
        opts,
    )?;
    Ok(encode_png(&pm, opts.fast_png, opts.quantize_png)?)
}

/// Render a single slide into a `Pixmap` (shared by `render_slide_png`, `render_deck_pngs`, and `render_thumbnail_grid`).
#[allow(clippy::too_many_arguments)]
pub fn render_slide_pixmap(
    slide: &ResolvedSlide,
    canvas: &Canvas,
    theme: &Theme,
    measurer: &mut CosmicMeasurer,
    assets: &AssetStore,
    decoded_cache: &mut HashMap<(String, u32, u32), Pixmap>,
    slide_issues: Option<&[&CritiqueIssue]>,
    opts: &RenderOptions,
) -> Result<Pixmap, RenderError> {
    let scale = opts.scale.clamp(0.1, 4.0);
    let width = (canvas.width_pt * scale).round().max(1.0) as u32;
    let height = (canvas.height_pt * scale).round().max(1.0) as u32;
    if width > MAX_IMAGE_DIM
        || height > MAX_IMAGE_DIM
        || (width as u64).saturating_mul(height as u64) > MAX_IMAGE_PIXELS
    {
        return Err(RenderError::InvalidPixmapSize { width, height });
    }
    let mut pixmap =
        Pixmap::new(width, height).ok_or(RenderError::InvalidPixmapSize { width, height })?;

    // Slide background (solid, linear, or radial gradient) + optional architectural surface pattern.
    fill_background(&mut pixmap, canvas.rect(), &slide.background, 1.0, scale);
    if let Some(pat) = &slide.pattern {
        draw_surface_pattern(
            &mut pixmap,
            canvas.rect(),
            pat,
            None,
            1.0,
            Transform::identity(),
            scale,
        );
    }

    // Nodes and connectors stably interleaved by (z_index, kind, order).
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
            let eff_theme = if matches!(slide.nodes[idx].content, ResolvedContent::ChartSlot { .. })
            {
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
            draw_node(
                &mut pixmap,
                &slide.nodes[idx],
                eff_theme,
                measurer,
                assets,
                decoded_cache,
                scale,
            );
        } else {
            draw_connector(&mut pixmap, &slide.connectors[idx], theme, measurer, scale);
        }
    }

    if opts.draw_safe_margin {
        draw_rect_outline(
            &mut pixmap,
            slide.safe_rect,
            0.0,
            Rgba {
                r: 14,
                g: 165,
                b: 233,
                a: 160,
            },
            1.0,
            true,
            scale,
        );
    }

    if opts.draw_critique_overlay
        && let Some(issues) = slide_issues
    {
        draw_critique_overlays(&mut pixmap, slide, canvas.rect(), issues, scale);
    }

    Ok(pixmap)
}

/// Render all slides of `resolved` to `out_dir/slide-01-<id>.png`.
/// For multi-slide decks, rasterization runs on the calling thread (sharing one `FontSystem` / `SwashCache`)
/// while PNG encoding and atomic disk writes execute in parallel across bounded `std::thread::scope` workers.
pub fn render_deck_pngs(
    resolved: &ResolvedDeck,
    measurer: &mut CosmicMeasurer,
    assets: &AssetStore,
    report: Option<&CritiqueReport>,
    out_dir: &Path,
    opts: &RenderOptions,
) -> Result<Vec<PathBuf>, RenderError> {
    fs::create_dir_all(out_dir)?;
    let mut decoded_cache = HashMap::new();
    let slide_count = resolved.slides.len();
    let paths: Vec<PathBuf> = resolved
        .slides
        .iter()
        .map(|slide| {
            let safe_id: String = slide
                .id
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            out_dir.join(format!("slide-{:02}-{}.png", slide.index + 1, safe_id))
        })
        .collect();

    let workers = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1)
        .clamp(1, 16)
        .min(slide_count.max(1));

    if workers <= 1 || slide_count <= 1 {
        for (slide, path) in resolved.slides.iter().zip(paths.iter()) {
            let filtered: Vec<&CritiqueIssue> = report
                .map(|r| r.issues.iter().filter(|i| i.slide_id == slide.id).collect())
                .unwrap_or_default();
            let pm = render_slide_pixmap(
                slide,
                &resolved.canvas,
                &resolved.theme,
                measurer,
                assets,
                &mut decoded_cache,
                report.map(|_| filtered.as_slice()),
                opts,
            )?;
            let bytes = encode_png(&pm, opts.fast_png, opts.quantize_png)?;
            write_file_atomic(path, &bytes)?;
        }
        return Ok(paths);
    }

    let (tx, rx) = std::sync::mpsc::sync_channel::<(Pixmap, PathBuf)>(workers * 2);
    let rx = std::sync::Mutex::new(rx);
    let first_err: std::sync::Mutex<Option<RenderError>> = std::sync::Mutex::new(None);
    let fast_png = opts.fast_png;
    let quantize_png = opts.quantize_png;

    let mut prod_err: Option<RenderError> = None;
    std::thread::scope(|s| {
        for _ in 0..workers {
            let rx_ref = &rx;
            let err_ref = &first_err;
            s.spawn(move || {
                loop {
                    let job = match rx_ref.lock() {
                        Ok(guard) => guard.recv().ok(),
                        Err(_) => None,
                    };
                    let Some((pm, path)) = job else { break };
                    if err_ref.lock().is_ok_and(|g| g.is_some()) {
                        continue;
                    }
                    let res = encode_png(&pm, fast_png, quantize_png)
                        .map_err(RenderError::from)
                        .and_then(|bytes| {
                            write_file_atomic(&path, &bytes).map_err(RenderError::from)
                        });
                    if let Err(e) = res
                        && let Ok(mut g) = err_ref.lock()
                        && g.is_none()
                    {
                        *g = Some(e);
                    }
                }
            });
        }

        for (slide, path) in resolved.slides.iter().zip(paths.iter()) {
            if first_err.lock().is_ok_and(|g| g.is_some()) {
                break;
            }
            let filtered: Vec<&CritiqueIssue> = report
                .map(|r| r.issues.iter().filter(|i| i.slide_id == slide.id).collect())
                .unwrap_or_default();
            match render_slide_pixmap(
                slide,
                &resolved.canvas,
                &resolved.theme,
                measurer,
                assets,
                &mut decoded_cache,
                report.map(|_| filtered.as_slice()),
                opts,
            ) {
                Ok(pm) => {
                    if tx.send((pm, path.clone())).is_err() {
                        break;
                    }
                }
                Err(e) => {
                    prod_err = Some(e);
                    break;
                }
            }
        }
        drop(tx);
    });

    if let Some(e) = prod_err {
        return Err(e);
    }
    if let Ok(Some(e)) = first_err.into_inner() {
        return Err(e);
    }
    Ok(paths)
}

/// Render a labeled contact-sheet grid PNG of every slide (replaces `thumbnail.py`).
pub fn render_thumbnail_grid(
    resolved: &ResolvedDeck,
    measurer: &mut CosmicMeasurer,
    assets: &AssetStore,
    opts: &ThumbnailOptions,
) -> Result<Vec<u8>, RenderError> {
    let cols = opts.cols.clamp(1, 12);
    let tw = opts.thumb_width_px.clamp(120, 960);
    let scale = tw as f32 / resolved.canvas.width_pt.max(1.0);
    let th = (resolved.canvas.height_pt * scale).round().max(60.0) as u32;
    let gap = opts.gap_px.clamp(6, 48);
    let label_h = 22u32;
    let count = resolved.slides.len().max(1);
    let rows = count.div_ceil(cols);

    let used_cols = count.min(cols) as u32;
    let total_w = gap + used_cols * (tw + gap);
    let total_h = gap + (rows as u32) * (th + label_h + gap);
    if total_w > MAX_IMAGE_DIM
        || total_h > MAX_IMAGE_DIM
        || (total_w as u64).saturating_mul(total_h as u64) > MAX_IMAGE_PIXELS
    {
        return Err(RenderError::InvalidPixmapSize {
            width: total_w,
            height: total_h,
        });
    }
    let mut sheet = Pixmap::new(total_w, total_h).ok_or(RenderError::InvalidPixmapSize {
        width: total_w,
        height: total_h,
    })?;
    sheet.fill(Color::from_rgba8(226, 232, 240, 255));

    let slide_opts = RenderOptions {
        scale,
        draw_safe_margin: false,
        draw_critique_overlay: false,
        fast_png: opts.fast_png,
        quantize_png: opts.quantize_png,
    };
    let mut decoded_cache = HashMap::new();
    let mut label_style = resolved.theme.typography.caption.clone();
    label_style.size_pt = 11.0;
    let label_fg = Rgba {
        r: 30,
        g: 41,
        b: 59,
        a: 255,
    };

    for (i, slide) in resolved.slides.iter().enumerate() {
        let col = (i % cols) as u32;
        let row = (i / cols) as u32;
        let x = gap + col * (tw + gap);
        let y = gap + row * (th + label_h + gap);

        // Subtle card shadow + border around thumbnail.
        fill_solid_rect(
            &mut sheet,
            Rect::new((x + 2) as f32, (y + 3) as f32, tw as f32, th as f32),
            Rgba {
                r: 15,
                g: 23,
                b: 42,
                a: 36,
            },
            1.0,
        );
        let pm = render_slide_pixmap(
            slide,
            &resolved.canvas,
            &resolved.theme,
            measurer,
            assets,
            &mut decoded_cache,
            None,
            &slide_opts,
        )?;
        sheet.draw_pixmap(
            x as i32,
            y as i32,
            pm.as_ref(),
            &PixmapPaint::default(),
            Transform::identity(),
            None,
        );
        draw_rect_outline(
            &mut sheet,
            Rect::new(x as f32, y as f32, tw as f32, th as f32),
            0.0,
            Rgba {
                r: 148,
                g: 163,
                b: 184,
                a: 255,
            },
            1.0,
            false,
            1.0,
        );
        let caption = match &slide.title {
            Some(t) if !t.is_empty() => format!("{} · {}", i + 1, t),
            _ => format!("Slide {} ({})", i + 1, slide.id),
        };
        draw_text_block(
            &mut sheet,
            &caption,
            &[],
            &label_style,
            &resolved.theme,
            Rect::new(
                x as f32,
                (y + th + 4) as f32,
                tw as f32,
                (label_h - 4) as f32,
            ),
            label_fg,
            measurer,
            1.0,
            true,
        );
    }

    Ok(encode_png(&sheet, opts.fast_png, opts.quantize_png)?)
}

fn fill_background(pixmap: &mut Pixmap, rect: Rect, fill: &Fill, opacity: f32, scale: f32) {
    if let Some(path) = build_rounded_rect(rect, 0.0, scale) {
        let paint = make_fill_paint(fill, rect, opacity, scale);
        pixmap.fill_path(
            &path,
            &paint,
            FillRule::Winding,
            Transform::identity(),
            None,
        );
    }
}

fn draw_node(
    pixmap: &mut Pixmap,
    node: &ResolvedNode,
    theme: &Theme,
    measurer: &mut CosmicMeasurer,
    assets: &AssetStore,
    decoded_cache: &mut HashMap<(String, u32, u32), Pixmap>,
    scale: f32,
) {
    let opacity = node.style.opacity.clamp(0.0, 1.0);
    if opacity <= 0.0 {
        return;
    }

    let (cx, cy) = node.rect.center();
    let rot_tf = if node.style.rotation_deg.abs() > 0.01 {
        Transform::from_rotate_at(node.style.rotation_deg, cx * scale, cy * scale)
    } else {
        Transform::identity()
    };
    let geom_tf = if node.style.flip_h || node.style.flip_v {
        let sx = if node.style.flip_h { -1.0 } else { 1.0 };
        let sy = if node.style.flip_v { -1.0 } else { 1.0 };
        Transform::from_translate(-cx * scale, -cy * scale)
            .post_scale(sx, sy)
            .post_translate(cx * scale, cy * scale)
            .post_concat(rot_tf)
    } else {
        rot_tf
    };

    // Straight decorative lines (when not overridden by a custom vector path).
    if node.style.custom_path.is_none()
        && let ResolvedContent::Decor {
            shape: shape @ (DecorShape::LineH | DecorShape::LineV),
            ..
        } = &node.content
    {
        let line = resolve_decor_line(*shape, node.rect, &node.style, theme, opacity);
        let mut pb = PathBuilder::new();
        pb.move_to(line.x0 * scale, line.y0 * scale);
        pb.line_to(line.x1 * scale, line.y1 * scale);
        if let Some(path) = pb.finish() {
            let paint = make_solid_paint(line.color);
            let stroke = SkiaStroke {
                width: (line.width_pt * scale).max(1.0),
                dash: if line.dashed {
                    StrokeDash::new(vec![5.0 * scale, 4.0 * scale], 0.0)
                } else {
                    None
                },
                ..SkiaStroke::default()
            };
            pixmap.stroke_path(&path, &paint, &stroke, geom_tf, None);
        }
        return;
    }

    let decor_shape = match &node.content {
        ResolvedContent::Decor { shape, .. } => *shape,
        _ => DecorShape::Rect,
    };
    let radius = decor_corner_radius(decor_shape, node.rect, node.style.radius_pt);
    let is_brace = is_open_brace(decor_shape);

    if let Some(cp) = &node.style.custom_path {
        let built: Vec<(SkiaPath, bool, bool)> = cp
            .subpaths
            .iter()
            .filter_map(|sub| {
                build_custom_subpath(node.rect, sub, scale).map(|p| (p, sub.fill, sub.stroke))
            })
            .collect();
        if let Some(sh) = &node.style.shadow {
            let fill_paths: Vec<&SkiaPath> = built
                .iter()
                .filter_map(|(p, do_fill, _)| if *do_fill { Some(p) } else { None })
                .collect();
            draw_gaussian_shadow(pixmap, &fill_paths, sh, opacity, geom_tf, scale);
        }
        if let Some(fill) = &node.style.fill {
            let paint = make_fill_paint(fill, node.rect, opacity, scale);
            for (path, do_fill, _) in &built {
                if *do_fill {
                    pixmap.fill_path(path, &paint, FillRule::Winding, geom_tf, None);
                }
            }
        }
        if let Some(pat) = &node.style.pattern {
            for (path, do_fill, _) in &built {
                if *do_fill {
                    draw_surface_pattern(
                        pixmap,
                        node.rect,
                        pat,
                        Some(path),
                        opacity,
                        geom_tf,
                        scale,
                    );
                }
            }
        }
        if let Some(Stroke {
            color,
            width_pt,
            dashed,
        }) = &node.style.stroke
        {
            let c = color.to_rgba_lossy().with_opacity(opacity);
            let paint = make_solid_paint(c);
            let dash = if *dashed {
                StrokeDash::new(vec![5.0 * scale, 4.0 * scale], 0.0)
            } else {
                None
            };
            let stroke = SkiaStroke {
                width: (*width_pt * scale).max(1.0),
                dash,
                ..SkiaStroke::default()
            };
            for (path, _, do_stroke) in &built {
                if *do_stroke {
                    pixmap.stroke_path(path, &paint, &stroke, geom_tf, None);
                }
            }
        }
    } else {
        let shape_path = build_shape_path(node.rect, decor_shape, radius, scale);

        // True 3-pass separable Gaussian blur drop shadow.
        if !is_brace && let (Some(sh), Some(path)) = (&node.style.shadow, &shape_path) {
            draw_gaussian_shadow(pixmap, &[path], sh, opacity, geom_tf, scale);
        }

        // Box fill, surface pattern & stroke.
        if !is_brace && let (Some(fill), Some(path)) = (&node.style.fill, &shape_path) {
            let paint = make_fill_paint(fill, node.rect, opacity, scale);
            pixmap.fill_path(path, &paint, FillRule::Winding, geom_tf, None);
        }
        if !is_brace && let (Some(pat), Some(path)) = (&node.style.pattern, &shape_path) {
            draw_surface_pattern(pixmap, node.rect, pat, Some(path), opacity, geom_tf, scale);
        }
        let eff_stroke = resolve_effective_stroke(is_brace, &node.style, theme);
        if let (
            Some(Stroke {
                color,
                width_pt,
                dashed,
            }),
            Some(path),
        ) = (&eff_stroke, &shape_path)
        {
            let c = color.to_rgba_lossy().with_opacity(opacity);
            let paint = make_solid_paint(c);
            let dash = if *dashed {
                StrokeDash::new(vec![5.0 * scale, 4.0 * scale], 0.0)
            } else {
                None
            };
            let stroke = SkiaStroke {
                width: (*width_pt * scale).max(1.0),
                line_cap: LineCap::Round,
                line_join: LineJoin::Round,
                dash,
                ..SkiaStroke::default()
            };
            pixmap.stroke_path(path, &paint, &stroke, geom_tf, None);
        }
        if let Some(borders) = &node.style.borders {
            draw_cell_borders_tf(pixmap, node.rect, borders, opacity, geom_tf, scale);
        }
        draw_wireframe_chrome(
            pixmap,
            node.rect,
            decor_shape,
            radius,
            theme,
            opacity,
            geom_tf,
            scale,
        );
    }

    // Foreground content.
    let is_rotated = node.style.rotation_deg.abs() > 0.01;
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
            with_rotated_layer(
                pixmap,
                node.content_rect,
                node.visual_rect,
                rot_tf,
                is_rotated,
                scale,
                |target, rect| {
                    draw_text_block(
                        target,
                        text,
                        runs,
                        style,
                        theme,
                        rect,
                        fg,
                        measurer,
                        scale,
                        node.constraints.clip_overflow,
                    );
                },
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
            with_rotated_layer(
                pixmap,
                node.content_rect,
                node.visual_rect,
                rot_tf,
                is_rotated,
                scale,
                |target, rect| {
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
                                let mut pb = PathBuilder::new();
                                pb.move_to(pts[0].0 * scale, pts[0].1 * scale);
                                pb.line_to(pts[1].0 * scale, pts[1].1 * scale);
                                pb.line_to(pts[2].0 * scale, pts[2].1 * scale);
                                if let Some(path) = pb.finish() {
                                    let paint = make_solid_paint(fg);
                                    let stroke = SkiaStroke {
                                        width: (stroke_width_pt * scale).max(1.2),
                                        line_cap: LineCap::Round,
                                        line_join: LineJoin::Round,
                                        ..SkiaStroke::default()
                                    };
                                    target.stroke_path(
                                        &path,
                                        &paint,
                                        &stroke,
                                        Transform::identity(),
                                        None,
                                    );
                                }
                            }
                            BulletMarkerDraw::Text {
                                text: prefix,
                                rect: marker_rect,
                            } => {
                                let mut m_style = style.clone();
                                m_style.align = TextAlign::Left;
                                draw_text_block(
                                    target,
                                    &prefix,
                                    &[],
                                    &m_style,
                                    theme,
                                    marker_rect,
                                    fg,
                                    measurer,
                                    scale,
                                    node.constraints.clip_overflow,
                                );
                            }
                        }
                        let item = &items[entry.index];
                        let runs = item.runs();
                        if runs.is_empty() {
                            let plain = item.plain_text();
                            draw_text_block(
                                target,
                                &plain,
                                &[],
                                style,
                                theme,
                                entry.text_rect,
                                fg,
                                measurer,
                                scale,
                                node.constraints.clip_overflow,
                            );
                        } else {
                            draw_text_block(
                                target,
                                "",
                                runs,
                                style,
                                theme,
                                entry.text_rect,
                                fg,
                                measurer,
                                scale,
                                node.constraints.clip_overflow,
                            );
                        }
                    }
                },
            );
        }
        ResolvedContent::Table { .. } => {
            let plan = build_table_draw_plan(node.content_rect, &node.content, theme, opacity);
            for cell in plan.cells {
                if let Some(bg) = cell.fill {
                    fill_solid_rect(pixmap, cell.rect, bg, scale);
                }
                if let Some((txt, st, text_rect, fg)) = cell.text {
                    draw_text_block(
                        pixmap,
                        &txt,
                        &[],
                        &st,
                        theme,
                        text_rect,
                        fg,
                        measurer,
                        scale,
                        true,
                    );
                }
            }
            for b in plan.borders {
                match b {
                    TableBorderDraw::Rect {
                        rect,
                        color,
                        width_pt,
                    } => draw_rect_outline(pixmap, rect, 0.0, color, width_pt, false, scale),
                    TableBorderDraw::Line {
                        x0,
                        y0,
                        x1,
                        y1,
                        color,
                        width_pt,
                        dashed,
                    } => {
                        if dashed {
                            let mut pb = PathBuilder::new();
                            pb.move_to(x0 * scale, y0 * scale);
                            pb.line_to(x1 * scale, y1 * scale);
                            if let Some(p) = pb.finish() {
                                let st = SkiaStroke {
                                    width: (width_pt * scale).max(1.0),
                                    dash: StrokeDash::new(vec![5.0 * scale, 4.0 * scale], 0.0),
                                    ..SkiaStroke::default()
                                };
                                pixmap.stroke_path(
                                    &p,
                                    &make_solid_paint(color),
                                    &st,
                                    Transform::identity(),
                                    None,
                                );
                            }
                        } else {
                            draw_line_simple(pixmap, x0, y0, x1, y1, color, width_pt, scale);
                        }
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
            draw_asset_in_rect(
                pixmap,
                asset_key,
                node.content_rect,
                *fit,
                *crop,
                *clip_shape,
                node.style.custom_path.as_ref(),
                radius,
                opacity,
                geom_tf,
                assets,
                decoded_cache,
                scale,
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
                let mut cb = |pm: &mut Pixmap,
                              txt: &str,
                              st: &TextStyle,
                              th: &Theme,
                              r: Rect,
                              fg: Rgba,
                              m: &mut CosmicMeasurer,
                              sc: f32| {
                    draw_text_block(pm, txt, &[], st, th, r, fg, m, sc, true);
                };
                render_chart_data(
                    pixmap,
                    node.content_rect,
                    title,
                    *chart_kind,
                    chart_data,
                    caption.as_deref(),
                    theme,
                    measurer,
                    opacity,
                    scale,
                    &mut cb,
                );
            } else if let Some(svg_key) = preview_svg {
                draw_asset_in_rect(
                    pixmap,
                    svg_key,
                    node.content_rect,
                    ImageFit::Contain,
                    None,
                    DecorShape::Rect,
                    None,
                    radius,
                    opacity,
                    geom_tf,
                    assets,
                    decoded_cache,
                    scale,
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
                    if let Some(p) = build_rounded_rect(bar_rect, 3.0, scale) {
                        pixmap.fill_path(
                            &p,
                            &make_solid_paint(bar_c),
                            FillRule::Winding,
                            Transform::identity(),
                            None,
                        );
                    }
                }
                for (txt, st, tr, fg) in plan.texts {
                    draw_text_block(pixmap, &txt, &[], &st, theme, tr, fg, measurer, scale, true);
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
                draw_asset_in_rect(
                    pixmap,
                    key,
                    node.content_rect,
                    ImageFit::Contain,
                    None,
                    DecorShape::Rect,
                    None,
                    radius,
                    opacity,
                    geom_tf,
                    assets,
                    decoded_cache,
                    scale,
                );
            }
            if let (Some(text), Some(ts)) = (label, style) {
                let fg = ts
                    .color
                    .as_ref()
                    .unwrap_or(&theme.text_primary)
                    .to_rgba_lossy()
                    .with_opacity(opacity);
                with_rotated_layer(
                    pixmap,
                    node.content_rect,
                    node.visual_rect,
                    rot_tf,
                    is_rotated,
                    scale,
                    |target, rect| {
                        draw_text_block(
                            target,
                            text,
                            &[],
                            ts,
                            theme,
                            rect,
                            fg,
                            measurer,
                            scale,
                            node.constraints.clip_overflow,
                        );
                    },
                );
            }
        }
    }
}

fn with_rotated_layer<F: FnOnce(&mut Pixmap, Rect)>(
    pixmap: &mut Pixmap,
    content_rect: Rect,
    visual_rect: Rect,
    rot_tf: Transform,
    rotated: bool,
    scale: f32,
    draw: F,
) {
    if !rotated {
        draw(pixmap, content_rect);
        return;
    }
    let pad = 12.0f32;
    let extra_w = (visual_rect.width - content_rect.width).clamp(0.0, 2000.0);
    let extra_h = (visual_rect.height - content_rect.height).clamp(0.0, 2000.0);
    let lw = content_rect.width.max(1.0) + extra_w + pad * 2.0;
    let lh = content_rect.height.max(1.0) + extra_h + pad * 2.0;
    let pw = (lw * scale).ceil().clamp(1.0, 4096.0) as u32;
    let ph = (lh * scale).ceil().clamp(1.0, 4096.0) as u32;
    if (pw as u64).saturating_mul(ph as u64) > 8_388_608 {
        draw(pixmap, content_rect);
        return;
    }
    let Some(mut tmp) = Pixmap::new(pw, ph) else {
        draw(pixmap, content_rect);
        return;
    };
    draw(
        &mut tmp,
        Rect::new(pad, pad, content_rect.width, content_rect.height),
    );
    let tf = Transform::from_translate(
        (content_rect.x - pad) * scale,
        (content_rect.y - pad) * scale,
    )
    .post_concat(rot_tf);
    let paint = PixmapPaint {
        quality: FilterQuality::Bilinear,
        ..PixmapPaint::default()
    };
    pixmap.draw_pixmap(0, 0, tmp.as_ref(), &paint, tf, None);
}

#[allow(clippy::too_many_arguments)]
fn draw_asset_in_rect(
    pixmap: &mut Pixmap,
    key: &str,
    dst: Rect,
    fit: ImageFit,
    crop: Option<[f32; 4]>,
    clip_shape: DecorShape,
    custom_path: Option<&CustomPath>,
    radius_pt: f32,
    opacity: f32,
    geom_tf: Transform,
    assets: &AssetStore,
    decoded_cache: &mut HashMap<(String, u32, u32), Pixmap>,
    scale: f32,
) {
    if dst.width <= 0.5 || dst.height <= 0.5 {
        return;
    }
    let Some(asset) = assets.get(key) else {
        // Draw light placeholder frame if asset isn't loaded.
        fill_solid_rect(
            pixmap,
            dst,
            Rgba {
                r: 226,
                g: 232,
                b: 240,
                a: 180,
            },
            scale,
        );
        draw_rect_outline(
            pixmap,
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
            scale,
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
    let (req_w, req_h) = match asset.format {
        crate::assets::AssetFormat::Svg => (
            (draw_dst.width * scale / uv.width.max(1e-3))
                .round()
                .clamp(1.0, 4096.0) as u32,
            (draw_dst.height * scale / uv.height.max(1e-3))
                .round()
                .clamp(1.0, 4096.0) as u32,
        ),
        _ => (asset.width_px.max(1), asset.height_px.max(1)),
    };
    let cache_key = match asset.format {
        crate::assets::AssetFormat::Svg => (asset.sha256_hex.clone(), req_w, req_h),
        _ => (asset.sha256_hex.clone(), 0, 0),
    };
    if !decoded_cache.contains_key(&cache_key) {
        let Ok(pm) = decode_to_pixmap(asset, req_w, req_h) else {
            return;
        };
        decoded_cache.insert(cache_key.clone(), pm);
    }
    let Some(src_pm) = decoded_cache.get(&cache_key) else {
        return;
    };

    let sw = src_pm.width() as f32;
    let sh = src_pm.height() as f32;
    let sx = (draw_dst.width * scale) / (uv.width * sw).max(1e-3);
    let sy = (draw_dst.height * scale) / (uv.height * sh).max(1e-3);
    let tx = draw_dst.x * scale - uv.x * sw * sx;
    let ty = draw_dst.y * scale - uv.y * sh * sy;
    let tf = Transform::from_row(sx, 0.0, 0.0, sy, tx, ty).post_concat(geom_tf);

    let need_clip = crop.is_some()
        || fit == ImageFit::Cover
        || radius_pt > 0.25
        || clip_shape != DecorShape::Rect
        || custom_path.is_some();
    let mask = if need_clip {
        if let Some(mut m) = Mask::new(pixmap.width(), pixmap.height()) {
            let mut filled = false;
            if let Some(cp) = custom_path {
                for sub in &cp.subpaths {
                    if sub.fill
                        && let Some(p) = build_custom_subpath(dst, sub, scale)
                    {
                        m.fill_path(&p, FillRule::Winding, true, geom_tf);
                        filled = true;
                    }
                }
            }
            if !filled && let Some(clip_path) = build_shape_path(dst, clip_shape, radius_pt, scale)
            {
                m.fill_path(&clip_path, FillRule::Winding, true, geom_tf);
                filled = true;
            }
            if filled { Some(m) } else { None }
        } else {
            None
        }
    } else {
        None
    };

    let paint = PixmapPaint {
        opacity: opacity.clamp(0.0, 1.0),
        quality: FilterQuality::Bilinear,
        ..PixmapPaint::default()
    };
    pixmap.draw_pixmap(0, 0, src_pm.as_ref(), &paint, tf, mask.as_ref());
}

fn draw_cell_borders_tf(
    pixmap: &mut Pixmap,
    rect: Rect,
    borders: &CellBorders,
    opacity: f32,
    tf: Transform,
    scale: f32,
) {
    for seg in crate::draw_common::resolve_border_segments(rect, borders, opacity) {
        let mut pb = PathBuilder::new();
        pb.move_to(seg.x0 * scale, seg.y0 * scale);
        pb.line_to(seg.x1 * scale, seg.y1 * scale);
        if let Some(path) = pb.finish() {
            let paint = make_solid_paint(seg.color);
            let stroke = SkiaStroke {
                width: (seg.width_pt * scale).max(0.8),
                dash: if seg.dashed {
                    StrokeDash::new(vec![4.0 * scale, 3.0 * scale], 0.0)
                } else {
                    None
                },
                ..SkiaStroke::default()
            };
            pixmap.stroke_path(&path, &paint, &stroke, tf, None);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_line_simple(
    pixmap: &mut Pixmap,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    color: Rgba,
    width_pt: f32,
    scale: f32,
) {
    if color.a == 0 || width_pt <= 0.0 {
        return;
    }
    let mut pb = PathBuilder::new();
    pb.move_to(x0 * scale, y0 * scale);
    pb.line_to(x1 * scale, y1 * scale);
    if let Some(path) = pb.finish() {
        let stroke = SkiaStroke {
            width: (width_pt * scale).max(0.75),
            ..SkiaStroke::default()
        };
        pixmap.stroke_path(
            &path,
            &make_solid_paint(color),
            &stroke,
            Transform::identity(),
            None,
        );
    }
}

fn draw_surface_pattern(
    pixmap: &mut Pixmap,
    rect: Rect,
    pattern: &SurfacePattern,
    clip_path: Option<&SkiaPath>,
    opacity: f32,
    tf: Transform,
    scale: f32,
) {
    if rect.width <= 0.5 || rect.height <= 0.5 || opacity <= 0.0 {
        return;
    }
    let mask = if let Some(cp) = clip_path {
        let Some(mut m) = Mask::new(pixmap.width(), pixmap.height()) else {
            return;
        };
        m.fill_path(cp, FillRule::Winding, true, tf);
        Some(m)
    } else if let Some(rp) = build_rounded_rect(rect, 0.0, scale) {
        let Some(mut m) = Mask::new(pixmap.width(), pixmap.height()) else {
            return;
        };
        m.fill_path(&rp, FillRule::Winding, true, tf);
        Some(m)
    } else {
        None
    };

    match crate::draw_common::build_surface_pattern_primitives(rect, pattern, opacity) {
        crate::draw_common::PatternPrimitives::Empty => {}
        crate::draw_common::PatternPrimitives::Dots {
            points,
            radius_pt,
            color,
        } => {
            let r = (radius_pt * scale).max(0.6);
            let paint = make_solid_paint(color);
            for (x, y) in points {
                if let Some(dot) = PathBuilder::from_circle(x * scale, y * scale, r) {
                    pixmap.fill_path(&dot, &paint, FillRule::Winding, tf, mask.as_ref());
                }
            }
        }
        crate::draw_common::PatternPrimitives::Lines {
            segments,
            width_pt,
            color,
        } => {
            let mut pb = PathBuilder::new();
            for (x0, y0, x1, y1) in segments {
                pb.move_to(x0 * scale, y0 * scale);
                pb.line_to(x1 * scale, y1 * scale);
            }
            if let Some(path) = pb.finish() {
                let stroke = SkiaStroke {
                    width: (width_pt * scale).max(0.6),
                    ..SkiaStroke::default()
                };
                pixmap.stroke_path(&path, &make_solid_paint(color), &stroke, tf, mask.as_ref());
            }
        }
    }
}

/// Pure safe-Rust 3-pass separable box blur approximating a true Gaussian drop shadow in O(W×H).
fn draw_gaussian_shadow(
    pixmap: &mut Pixmap,
    paths: &[&SkiaPath],
    sh: &crate::ir::Shadow,
    opacity: f32,
    geom_tf: Transform,
    scale: f32,
) {
    if paths.is_empty() {
        return;
    }
    let base_c = sh.color.to_rgba_lossy().with_opacity(opacity);
    if base_c.a == 0 {
        return;
    }
    let ox_px = sh.offset_x_pt * scale;
    let oy_px = sh.offset_y_pt * scale;
    let blur_px = (sh.blur_pt * scale).clamp(0.0, 80.0);
    if blur_px < 1.0 {
        let paint = make_solid_paint(base_c);
        let tf = geom_tf.post_translate(ox_px, oy_px);
        for p in paths {
            pixmap.fill_path(p, &paint, FillRule::Winding, tf, None);
        }
        return;
    }

    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for p in paths {
        let b = p.bounds();
        let mut pts = [
            Point::from_xy(b.left(), b.top()),
            Point::from_xy(b.right(), b.top()),
            Point::from_xy(b.left(), b.bottom()),
            Point::from_xy(b.right(), b.bottom()),
        ];
        geom_tf.map_points(&mut pts);
        for pt in pts {
            min_x = min_x.min(pt.x);
            min_y = min_y.min(pt.y);
            max_x = max_x.max(pt.x);
            max_y = max_y.max(pt.y);
        }
    }
    if !min_x.is_finite() || max_x <= min_x || max_y <= min_y {
        return;
    }

    let sigma = blur_px * 0.45;
    let r = ((sigma * 1.15).round() as usize).clamp(1, 28);
    let pad = (r * 3 + 2) as i32;
    let pw = pixmap.width() as i32;
    let ph = pixmap.height() as i32;

    let origin_x = (min_x.floor() as i32 - pad).max(-(ox_px.round() as i32) - pad);
    let origin_y = (min_y.floor() as i32 - pad).max(-(oy_px.round() as i32) - pad);
    let end_x = (max_x.ceil() as i32 + pad).min(pw - ox_px.round() as i32 + pad);
    let end_y = (max_y.ceil() as i32 + pad).min(ph - oy_px.round() as i32 + pad);
    if end_x <= origin_x || end_y <= origin_y {
        return;
    }
    let tw = (end_x - origin_x) as usize;
    let th = (end_y - origin_y) as usize;
    if tw * th > 4_194_304 {
        let paint = make_solid_paint(base_c.with_opacity(0.6));
        let tf = geom_tf.post_translate(ox_px, oy_px);
        for p in paths {
            pixmap.fill_path(p, &paint, FillRule::Winding, tf, None);
        }
        return;
    }
    let Some(mut tmp) = Pixmap::new(tw as u32, th as u32) else {
        return;
    };
    let white = make_solid_paint(Rgba {
        r: 255,
        g: 255,
        b: 255,
        a: 255,
    });
    let local_tf = geom_tf.post_translate(-(origin_x as f32), -(origin_y as f32));
    for p in paths {
        tmp.fill_path(p, &white, FillRule::Winding, local_tf, None);
    }

    let mut a_buf: Vec<u8> = tmp.pixels().iter().map(|px| px.alpha()).collect();
    let mut scratch = vec![0u8; tw * th];
    let win = (2 * r + 1) as u32;
    let half_win = win / 2;

    for _ in 0..3 {
        for y in 0..th {
            let row = y * tw;
            let first = a_buf[row] as u32;
            let mut sum = first * (r as u32 + 1);
            for dx in 1..=r {
                sum += a_buf[row + dx.min(tw - 1)] as u32;
            }
            for x in 0..tw {
                scratch[row + x] = ((sum + half_win) / win).min(255) as u8;
                let add_x = (x + r + 1).min(tw - 1);
                let sub_x = x.saturating_sub(r);
                sum = sum + a_buf[row + add_x] as u32 - a_buf[row + sub_x] as u32;
            }
        }
        for x in 0..tw {
            let first = scratch[x] as u32;
            let mut sum = first * (r as u32 + 1);
            for dy in 1..=r {
                sum += scratch[dy.min(th - 1) * tw + x] as u32;
            }
            for y in 0..th {
                a_buf[y * tw + x] = ((sum + half_win) / win).min(255) as u8;
                let add_y = (y + r + 1).min(th - 1);
                let sub_y = y.saturating_sub(r);
                sum = sum + scratch[add_y * tw + x] as u32 - scratch[sub_y * tw + x] as u32;
            }
        }
    }

    let dst_ox = origin_x + ox_px.round() as i32;
    let dst_oy = origin_y + oy_px.round() as i32;
    let dst_pixels = pixmap.pixels_mut();
    let cr = base_c.r as f32;
    let cg = base_c.g as f32;
    let cb = base_c.b as f32;
    let ca_scale = base_c.a as f32 / (255.0 * 255.0);

    for y in 0..th {
        let dy = dst_oy + y as i32;
        if dy < 0 || dy >= ph {
            continue;
        }
        let src_row = y * tw;
        let dst_row = (dy * pw) as usize;
        for x in 0..tw {
            let a = a_buf[src_row + x];
            if a == 0 {
                continue;
            }
            let dx = dst_ox + x as i32;
            if dx < 0 || dx >= pw {
                continue;
            }
            let sa = a as f32 * ca_scale;
            if sa <= 0.001 {
                continue;
            }
            let inv_sa = 1.0 - sa;
            let idx = dst_row + dx as usize;
            let dst = dst_pixels[idx];
            let out_a = (sa * 255.0 + dst.alpha() as f32 * inv_sa)
                .round()
                .clamp(0.0, 255.0) as u8;
            let out_r = ((cr * sa + dst.red() as f32 * inv_sa)
                .round()
                .clamp(0.0, 255.0) as u8)
                .min(out_a);
            let out_g = ((cg * sa + dst.green() as f32 * inv_sa)
                .round()
                .clamp(0.0, 255.0) as u8)
                .min(out_a);
            let out_b = ((cb * sa + dst.blue() as f32 * inv_sa)
                .round()
                .clamp(0.0, 255.0) as u8)
                .min(out_a);
            if let Some(pm) = PremultipliedColorU8::from_rgba(out_r, out_g, out_b, out_a) {
                dst_pixels[idx] = pm;
            }
        }
    }
}

fn build_custom_subpath(rect: Rect, sub: &CustomSubpath, scale: f32) -> Option<SkiaPath> {
    if rect.width <= 0.0 || rect.height <= 0.0 {
        return None;
    }
    path_ops_to_skia(
        &sub.ops,
        rect.x * scale,
        rect.y * scale,
        rect.width * scale,
        rect.height * scale,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn draw_text_block(
    pixmap: &mut Pixmap,
    text: &str,
    runs: &[TextRun],
    style: &TextStyle,
    theme: &Theme,
    rect: Rect,
    fg: Rgba,
    measurer: &mut CosmicMeasurer,
    scale: f32,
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

    let (mut buffer, _, _) =
        measurer.build_shaped_buffer_runs(active_runs, style, fg, theme, Some(rect.width), scale);

    let mut content_h_px = 0.0f32;
    for run in buffer.layout_runs() {
        content_h_px = content_h_px.max(run.line_top + run.line_height);
    }
    let box_h_px = rect.height * scale;
    let y_offset_px = match style.valign {
        VerticalAlign::Top => 0.0,
        VerticalAlign::Middle => ((box_h_px - content_h_px) * 0.5).max(0.0),
        VerticalAlign::Bottom => (box_h_px - content_h_px).max(0.0),
    };

    let ox_f = rect.x * scale;
    let oy_f = rect.y * scale + y_offset_px;

    // Collect run decorations (highlight, underline, strikethrough) before glyph rasterization.
    let mut highlights: Vec<(Rect, Rgba)> = Vec::new();
    let mut lines: Vec<(f32, f32, f32, f32, Rgba)> = Vec::new();
    for lrun in buffer.layout_runs() {
        for g in lrun.glyphs {
            if let Some(tr) = active_runs.get(g.metadata) {
                if let Some(hl) = &tr.highlight {
                    highlights.push((
                        Rect::new(ox_f + g.x, oy_f + lrun.line_top, g.w, lrun.line_height),
                        hl.to_rgba_lossy(),
                    ));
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
                    let thick = (g.font_size * 0.06).max(1.0);
                    if under {
                        let uy = oy_f + lrun.line_y + g.font_size * 0.12;
                        lines.push((ox_f + g.x, uy, ox_f + g.x + g.w, thick, lc));
                    }
                    if strike {
                        let sy = oy_f + lrun.line_y - g.font_size * 0.3;
                        lines.push((ox_f + g.x, sy, ox_f + g.x + g.w, thick, lc));
                    }
                }
            }
        }
    }
    for (hr, hc) in highlights {
        if let Some(sr) = SkiaRect::from_xywh(hr.x, hr.y, hr.width, hr.height) {
            pixmap.fill_rect(sr, &make_solid_paint(hc), Transform::identity(), None);
        }
    }

    let origin_x = ox_f.round() as i32;
    let origin_y = oy_f.round() as i32;
    let clip_min_x = if clip_to_rect { origin_x } else { 0 };
    let clip_min_y = if clip_to_rect {
        (rect.y * scale).floor() as i32
    } else {
        0
    };
    let clip_max_x = if clip_to_rect {
        ((rect.right() * scale).ceil() as i32).min(pixmap.width() as i32)
    } else {
        pixmap.width() as i32
    };
    let clip_max_y = if clip_to_rect {
        ((rect.bottom() * scale).ceil() as i32).min(pixmap.height() as i32)
    } else {
        pixmap.height() as i32
    };

    let pw = pixmap.width() as i32;
    let ph = pixmap.height() as i32;
    let pixels = pixmap.pixels_mut();
    let base_color = CosmicColor::rgba(fg.r, fg.g, fg.b, fg.a);
    let (font_system, swash_cache) = measurer.font_system_and_cache();

    buffer.draw(
        font_system,
        swash_cache,
        base_color,
        |gx, gy, w, h, color| {
            if color.a() == 0 {
                return;
            }
            let sa = color.a() as f32 / 255.0;
            let sr = color.r() as f32 * sa;
            let sg = color.g() as f32 * sa;
            let sb = color.b() as f32 * sa;
            let inv_sa = 1.0 - sa;

            for dy in 0..(h as i32) {
                let py = origin_y + gy + dy;
                if py < 0 || py >= ph || py < clip_min_y || py >= clip_max_y {
                    continue;
                }
                for dx in 0..(w as i32) {
                    let px = origin_x + gx + dx;
                    if px < 0 || px >= pw || px < clip_min_x || px >= clip_max_x {
                        continue;
                    }
                    let idx = (py * pw + px) as usize;
                    let dst = pixels[idx];
                    let out_a = (color.a() as f32 + dst.alpha() as f32 * inv_sa)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    let out_r = ((sr + dst.red() as f32 * inv_sa).round().clamp(0.0, 255.0) as u8)
                        .min(out_a);
                    let out_g = ((sg + dst.green() as f32 * inv_sa).round().clamp(0.0, 255.0)
                        as u8)
                        .min(out_a);
                    let out_b = ((sb + dst.blue() as f32 * inv_sa).round().clamp(0.0, 255.0) as u8)
                        .min(out_a);
                    if let Some(pm) = PremultipliedColorU8::from_rgba(out_r, out_g, out_b, out_a) {
                        pixels[idx] = pm;
                    }
                }
            }
        },
    );

    for (x0, y, x1, thick, lc) in lines {
        if let Some(sr) = SkiaRect::from_xywh(x0, y, (x1 - x0).max(0.5), thick) {
            pixmap.fill_rect(sr, &make_solid_paint(lc), Transform::identity(), None);
        }
    }
}

fn draw_critique_overlays(
    pixmap: &mut Pixmap,
    slide: &ResolvedSlide,
    canvas_rect: Rect,
    issues: &[&CritiqueIssue],
    scale: f32,
) {
    for issue in issues {
        match &issue.detail {
            IssueDetail::TextOverflow {
                overflow_pt,
                axis,
                is_parity_warning,
                ..
            } => {
                if let Some(nid) = &issue.node_id
                    && let Some(node) = slide.find_node(nid)
                {
                    let (border_c, fill_c) = if *is_parity_warning {
                        (
                            Rgba {
                                r: 217,
                                g: 119,
                                b: 6,
                                a: 210,
                            },
                            Rgba {
                                r: 245,
                                g: 158,
                                b: 11,
                                a: 45,
                            },
                        )
                    } else {
                        (
                            Rgba {
                                r: 220,
                                g: 38,
                                b: 38,
                                a: 230,
                            },
                            Rgba {
                                r: 239,
                                g: 68,
                                b: 68,
                                a: 60,
                            },
                        )
                    };
                    draw_rect_outline(pixmap, node.rect, 0.0, border_c, 1.5, true, scale);
                    let band = match axis {
                        OverflowAxis::Vertical => Rect::new(
                            node.rect.x,
                            node.rect.bottom(),
                            node.rect.width,
                            overflow_pt.max(4.0),
                        ),
                        OverflowAxis::Horizontal => Rect::new(
                            node.rect.right(),
                            node.rect.y,
                            overflow_pt.max(4.0),
                            node.rect.height,
                        ),
                    };
                    fill_solid_rect(pixmap, band, fill_c, scale);
                    draw_rect_outline(pixmap, band, 0.0, border_c, 1.0, false, scale);
                }
            }
            IssueDetail::ElementOverlap { overlap_rect, .. } => {
                fill_solid_rect(
                    pixmap,
                    *overlap_rect,
                    Rgba {
                        r: 249,
                        g: 115,
                        b: 22,
                        a: 90,
                    },
                    scale,
                );
                draw_rect_outline(
                    pixmap,
                    *overlap_rect,
                    0.0,
                    Rgba {
                        r: 234,
                        g: 88,
                        b: 12,
                        a: 230,
                    },
                    1.2,
                    false,
                    scale,
                );
            }
            IssueDetail::ClippedSlide { .. } => {
                if let Some(nid) = &issue.node_id
                    && let Some(node) = slide.find_node(nid)
                {
                    draw_rect_outline(
                        pixmap,
                        node.rect,
                        0.0,
                        Rgba {
                            r: 192,
                            g: 38,
                            b: 211,
                            a: 220,
                        },
                        1.5,
                        true,
                        scale,
                    );
                }
            }
            IssueDetail::FontTooSmall { .. } | IssueDetail::LowContrast { .. } => {
                if let Some(nid) = &issue.node_id
                    && let Some(node) = slide.find_node(nid)
                {
                    draw_rect_outline(
                        pixmap,
                        node.rect,
                        0.0,
                        Rgba {
                            r: 217,
                            g: 119,
                            b: 6,
                            a: 210,
                        },
                        1.2,
                        true,
                        scale,
                    );
                }
            }
            IssueDetail::DensityTooHigh { .. } => {
                draw_rect_outline(
                    pixmap,
                    slide.safe_rect,
                    0.0,
                    HexColor::from("#F59E0B").to_rgba_lossy(),
                    2.0,
                    true,
                    scale,
                );
            }
            IssueDetail::LabelOverlap { overlap_rect, .. } => {
                fill_solid_rect(
                    pixmap,
                    *overlap_rect,
                    Rgba {
                        r: 249,
                        g: 115,
                        b: 22,
                        a: 105,
                    },
                    scale,
                );
                draw_rect_outline(
                    pixmap,
                    *overlap_rect,
                    2.0,
                    Rgba {
                        r: 234,
                        g: 88,
                        b: 12,
                        a: 235,
                    },
                    1.4,
                    false,
                    scale,
                );
            }
            IssueDetail::ArrowCrossing {
                intersection_pt, ..
            } => {
                let [ix, iy] = *intersection_pt;
                let r = 6.0f32;
                let crimson = Rgba {
                    r: 220,
                    g: 38,
                    b: 38,
                    a: 235,
                };
                if let Some(c) = PathBuilder::from_circle(ix * scale, iy * scale, r * scale) {
                    let st = SkiaStroke {
                        width: (1.6 * scale).max(1.0),
                        ..SkiaStroke::default()
                    };
                    pixmap.stroke_path(
                        &c,
                        &make_solid_paint(crimson),
                        &st,
                        Transform::identity(),
                        None,
                    );
                }
                let mut pb = PathBuilder::new();
                pb.move_to((ix - r * 0.7) * scale, (iy - r * 0.7) * scale);
                pb.line_to((ix + r * 0.7) * scale, (iy + r * 0.7) * scale);
                pb.move_to((ix + r * 0.7) * scale, (iy - r * 0.7) * scale);
                pb.line_to((ix - r * 0.7) * scale, (iy + r * 0.7) * scale);
                if let Some(x_path) = pb.finish() {
                    let st = SkiaStroke {
                        width: (1.8 * scale).max(1.0),
                        ..SkiaStroke::default()
                    };
                    pixmap.stroke_path(
                        &x_path,
                        &make_solid_paint(crimson),
                        &st,
                        Transform::identity(),
                        None,
                    );
                }
            }
            IssueDetail::ViewboxCrop { edge, .. } => {
                let magenta = Rgba {
                    r: 192,
                    g: 38,
                    b: 211,
                    a: 230,
                };
                let r = canvas_rect;
                let band = match edge {
                    SlideEdge::Left => Rect::new(r.x, r.y, 4.0, r.height),
                    SlideEdge::Right => Rect::new(r.right() - 4.0, r.y, 4.0, r.height),
                    SlideEdge::Top => Rect::new(r.x, r.y, r.width, 4.0),
                    SlideEdge::Bottom => Rect::new(r.x, r.bottom() - 4.0, r.width, 4.0),
                };
                fill_solid_rect(pixmap, band, magenta, scale);
            }
        }
    }
}

fn draw_connector(
    pixmap: &mut Pixmap,
    conn: &ResolvedConnector,
    theme: &Theme,
    measurer: &mut CosmicMeasurer,
    scale: f32,
) {
    let stroke_c = conn.color.to_rgba_lossy();
    if !conn.segments.is_empty() {
        let mut pb = PathBuilder::new();
        for (i, seg) in conn.segments.iter().enumerate() {
            match *seg {
                ConnectorSegment::Line { x0, y0, x1, y1 } => {
                    if i == 0 {
                        pb.move_to(x0 * scale, y0 * scale);
                    }
                    pb.line_to(x1 * scale, y1 * scale);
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
                        pb.move_to(x0 * scale, y0 * scale);
                    }
                    pb.cubic_to(
                        c1x * scale,
                        c1y * scale,
                        c2x * scale,
                        c2y * scale,
                        x1 * scale,
                        y1 * scale,
                    );
                }
            }
        }
        if let Some(path) = pb.finish() {
            let paint = make_solid_paint(stroke_c);
            let st = SkiaStroke {
                width: (conn.width_pt * scale).max(0.8),
                line_cap: LineCap::Round,
                line_join: LineJoin::Round,
                dash: if conn.dashed {
                    StrokeDash::new(vec![5.0 * scale, 4.0 * scale], 0.0)
                } else {
                    None
                },
                ..SkiaStroke::default()
            };
            pixmap.stroke_path(&path, &paint, &st, Transform::identity(), None);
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
                    let mut pb = PathBuilder::new();
                    for (i, &[x, y]) in pts.iter().enumerate() {
                        if i == 0 {
                            pb.move_to(x * scale, y * scale);
                        } else {
                            pb.line_to(x * scale, y * scale);
                        }
                    }
                    pb.close();
                    if let Some(path) = pb.finish() {
                        pixmap.fill_path(
                            &path,
                            &make_solid_paint(stroke_c),
                            FillRule::Winding,
                            Transform::identity(),
                            None,
                        );
                    }
                }
            }
            ArrowGraphic::Circle { cx, cy, r } => {
                if let Some(path) =
                    PathBuilder::from_circle(cx * scale, cy * scale, (r * scale).max(1.0))
                {
                    pixmap.fill_path(
                        &path,
                        &make_solid_paint(stroke_c),
                        FillRule::Winding,
                        Transform::identity(),
                        None,
                    );
                }
            }
            ArrowGraphic::Line { x0, y0, x1, y1 } => {
                let mut pb = PathBuilder::new();
                pb.move_to(x0 * scale, y0 * scale);
                pb.line_to(x1 * scale, y1 * scale);
                if let Some(path) = pb.finish() {
                    let st = SkiaStroke {
                        width: (conn.width_pt.max(1.2) * scale).max(1.0),
                        line_cap: LineCap::Round,
                        ..SkiaStroke::default()
                    };
                    pixmap.stroke_path(
                        &path,
                        &make_solid_paint(stroke_c),
                        &st,
                        Transform::identity(),
                        None,
                    );
                }
            }
        }
    }

    if let Some(label) = &conn.label {
        if let Some(bg) = &label.bg
            && let Some(pill) = build_rounded_rect(label.rect, 4.0, scale)
        {
            pixmap.fill_path(
                &pill,
                &make_solid_paint(bg.to_rgba_lossy()),
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
        draw_text_block(
            pixmap,
            &label.text,
            &[],
            &label.style,
            theme,
            label.rect,
            label.fg.to_rgba_lossy(),
            measurer,
            scale,
            false,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_wireframe_chrome(
    pixmap: &mut Pixmap,
    rect: Rect,
    shape: DecorShape,
    radius: f32,
    theme: &Theme,
    opacity: f32,
    geom_tf: Transform,
    scale: f32,
) {
    let chrome = build_wireframe_chrome(rect, shape, radius, theme, opacity);
    for (x0, y0, x1, y1, color, width_pt) in chrome.lines {
        let mut pb = PathBuilder::new();
        pb.move_to(x0 * scale, y0 * scale);
        pb.line_to(x1 * scale, y1 * scale);
        if let Some(p) = pb.finish() {
            let st = SkiaStroke {
                width: (width_pt * scale).max(0.8),
                ..SkiaStroke::default()
            };
            pixmap.stroke_path(&p, &make_solid_paint(color), &st, geom_tf, None);
        }
    }
    for (cx, cy, r, color) in chrome.circles {
        if let Some(dot) = PathBuilder::from_circle(cx * scale, cy * scale, r * scale) {
            pixmap.fill_path(
                &dot,
                &make_solid_paint(color),
                FillRule::Winding,
                geom_tf,
                None,
            );
        }
    }
    for (r_rect, r_rad, color) in chrome.rects {
        if let Some(p) = build_rounded_rect(r_rect, r_rad, scale) {
            pixmap.fill_path(
                &p,
                &make_solid_paint(color),
                FillRule::Winding,
                geom_tf,
                None,
            );
        }
    }
}

fn make_solid_paint(c: Rgba) -> Paint<'static> {
    let mut paint = Paint::default();
    paint.set_color(Color::from_rgba8(c.r, c.g, c.b, c.a));
    paint.anti_alias = true;
    paint
}

fn make_fill_paint(fill: &Fill, rect: Rect, opacity: f32, scale: f32) -> Paint<'static> {
    match fill {
        Fill::Solid(c) => make_solid_paint(c.to_rgba_lossy().with_opacity(opacity)),
        Fill::Gradient(g) => {
            let rad = g.gradient.angle_deg.to_radians();
            let dx = rad.cos();
            let dy = rad.sin();
            let (cx, cy) = rect.center();
            let half = (rect.width * dx.abs() + rect.height * dy.abs()) * 0.5;
            let p0 = Point::from_xy((cx - dx * half) * scale, (cy - dy * half) * scale);
            let p1 = Point::from_xy((cx + dx * half) * scale, (cy + dy * half) * scale);
            let stops: Vec<SkiaStop> = g
                .gradient
                .stops
                .iter()
                .map(|s| {
                    let c = s.color.to_rgba_lossy().with_opacity(opacity);
                    SkiaStop::new(s.pos.clamp(0.0, 1.0), Color::from_rgba8(c.r, c.g, c.b, c.a))
                })
                .collect();
            let mut paint = Paint {
                anti_alias: true,
                ..Paint::default()
            };
            if let Some(shader) =
                SkiaLinGrad::new(p0, p1, stops, SpreadMode::Pad, Transform::identity())
            {
                paint.shader = shader;
            } else {
                let c = fill.representative_rgba().with_opacity(opacity);
                paint.shader = Shader::SolidColor(Color::from_rgba8(c.r, c.g, c.b, c.a));
            }
            paint
        }
        Fill::Radial(r) => {
            let cx = (rect.x + rect.width * r.radial.cx) * scale;
            let cy = (rect.y + rect.height * r.radial.cy) * scale;
            let rad_px = (rect.width.max(rect.height) * r.radial.radius.max(0.01) * scale).max(1.0);
            let center = Point::from_xy(cx, cy);
            let stops: Vec<SkiaStop> = r
                .radial
                .stops
                .iter()
                .map(|s| {
                    let c = s.color.to_rgba_lossy().with_opacity(opacity);
                    SkiaStop::new(s.pos.clamp(0.0, 1.0), Color::from_rgba8(c.r, c.g, c.b, c.a))
                })
                .collect();
            let mut paint = Paint {
                anti_alias: true,
                ..Paint::default()
            };
            if let Some(shader) = SkiaRadGrad::new(
                center,
                0.0,
                center,
                rad_px,
                stops,
                SpreadMode::Pad,
                Transform::identity(),
            ) {
                paint.shader = shader;
            } else {
                let c = fill.representative_rgba().with_opacity(opacity);
                paint.shader = Shader::SolidColor(Color::from_rgba8(c.r, c.g, c.b, c.a));
            }
            paint
        }
    }
}

fn fill_solid_rect(pixmap: &mut Pixmap, rect: Rect, color: Rgba, scale: f32) {
    if rect.width <= 0.0 || rect.height <= 0.0 || color.a == 0 {
        return;
    }
    if let Some(sr) = SkiaRect::from_xywh(
        rect.x * scale,
        rect.y * scale,
        rect.width * scale,
        rect.height * scale,
    ) {
        pixmap.fill_rect(sr, &make_solid_paint(color), Transform::identity(), None);
    }
}

fn draw_rect_outline(
    pixmap: &mut Pixmap,
    rect: Rect,
    radius_pt: f32,
    color: Rgba,
    width_pt: f32,
    dashed: bool,
    scale: f32,
) {
    if rect.width <= 0.0 || rect.height <= 0.0 || color.a == 0 || width_pt <= 0.0 {
        return;
    }
    if let Some(path) = build_rounded_rect(rect, radius_pt, scale) {
        let paint = make_solid_paint(color);
        let dash = if dashed {
            StrokeDash::new(vec![5.0 * scale, 4.0 * scale], 0.0)
        } else {
            None
        };
        let stroke = SkiaStroke {
            width: (width_pt * scale).max(1.0),
            dash,
            ..SkiaStroke::default()
        };
        pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}

fn build_shape_path(rect: Rect, shape: DecorShape, radius_pt: f32, scale: f32) -> Option<SkiaPath> {
    let ops = build_decor_shape_ops(rect, shape, radius_pt);
    path_ops_to_skia(&ops, 0.0, 0.0, scale, scale)
}

fn build_rounded_rect(rect: Rect, radius_pt: f32, scale: f32) -> Option<SkiaPath> {
    let ops = build_rounded_rect_ops(rect, radius_pt);
    path_ops_to_skia(&ops, 0.0, 0.0, scale, scale)
}
