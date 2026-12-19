use crate::assets::{
    AssetError, AssetStore, compute_fit_rects, decode_to_pixmap, encode_pixmap_png,
    encode_pixmap_png_quantized,
};
use crate::charts::render_chart_data;
use crate::connectors::{ArrowGraphic, ConnectorSegment, ResolvedConnector, build_arrow_graphic};
use crate::critique::{CritiqueIssue, CritiqueReport, IssueDetail, OverflowAxis, SlideEdge};
use crate::ir::{
    BulletMarker, Canvas, CellBorders, ChartKind, CustomPath, CustomSubpath, DecorShape, Fill,
    HexColor, ImageFit, PathOp, Rect, Rgba, Stroke, SurfacePattern, TableGridMode, TextAlign,
    TextRun, TextStyle, Theme, VerticalAlign,
};
use crate::layout::{ResolvedContent, ResolvedDeck, ResolvedNode, ResolvedSlide};
use crate::measure::CosmicMeasurer;
use crate::security::{MAX_IMAGE_DIM, MAX_IMAGE_PIXELS, write_file_atomic};
use cosmic_text::Color as CosmicColor;
use std::collections::HashMap;
use std::f32::consts::{FRAC_PI_2, TAU};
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
            draw_node(
                &mut pixmap,
                &slide.nodes[idx],
                theme,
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
            Rgba { r: 14, g: 165, b: 233, a: 160 },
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
                        .and_then(|bytes| write_file_atomic(&path, &bytes).map_err(RenderError::from));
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
    let label_fg = Rgba { r: 30, g: 41, b: 59, a: 255 };

    for (i, slide) in resolved.slides.iter().enumerate() {
        let col = (i % cols) as u32;
        let row = (i / cols) as u32;
        let x = gap + col * (tw + gap);
        let y = gap + row * (th + label_h + gap);

        // Subtle card shadow + border around thumbnail.
        fill_solid_rect(
            &mut sheet,
            Rect::new((x + 2) as f32, (y + 3) as f32, tw as f32, th as f32),
            Rgba { r: 15, g: 23, b: 42, a: 36 },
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
            Rgba { r: 148, g: 163, b: 184, a: 255 },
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
            Rect::new(x as f32, (y + th + 4) as f32, tw as f32, (label_h - 4) as f32),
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
        pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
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
        let (color, width, dashed) = if let Some(st) = &node.style.stroke {
            (
                st.color.to_rgba_lossy().with_opacity(opacity),
                st.width_pt,
                st.dashed,
            )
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
        let mut pb = PathBuilder::new();
        if *shape == DecorShape::LineH {
            let y = (node.rect.y + node.rect.height * 0.5) * scale;
            pb.move_to(node.rect.x * scale, y);
            pb.line_to(node.rect.right() * scale, y);
        } else {
            let x = (node.rect.x + node.rect.width * 0.5) * scale;
            pb.move_to(x, node.rect.y * scale);
            pb.line_to(x, node.rect.bottom() * scale);
        }
        if let Some(path) = pb.finish() {
            let paint = make_solid_paint(color);
            let stroke = SkiaStroke {
                width: (width * scale).max(1.0),
                dash: if dashed {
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

    if let Some(cp) = &node.style.custom_path {
        let built: Vec<(SkiaPath, bool, bool)> = cp
            .subpaths
            .iter()
            .filter_map(|sub| build_custom_subpath(node.rect, sub, scale).map(|p| (p, sub.fill, sub.stroke)))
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
                    draw_surface_pattern(pixmap, node.rect, pat, Some(path), opacity, geom_tf, scale);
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
        if !is_open_brace
            && let (Some(sh), Some(path)) = (&node.style.shadow, &shape_path)
        {
            draw_gaussian_shadow(pixmap, &[path], sh, opacity, geom_tf, scale);
        }

        // Box fill, surface pattern & stroke.
        if !is_open_brace
            && let (Some(fill), Some(path)) = (&node.style.fill, &shape_path)
        {
            let paint = make_fill_paint(fill, node.rect, opacity, scale);
            pixmap.fill_path(path, &paint, FillRule::Winding, geom_tf, None);
        }
        if !is_open_brace
            && let (Some(pat), Some(path)) = (&node.style.pattern, &shape_path)
        {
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
        draw_wireframe_chrome(pixmap, node.rect, decor_shape, radius, theme, opacity, geom_tf, scale);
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
                            // Draw a crisp vector checkmark so minimal-font builds never emit a tofu box for U+2713.
                            let mx = rect.x + lvl as f32 * base_indent;
                            let sz = (style.size_pt * 0.62).clamp(5.0, base_indent.max(5.0) * 0.85);
                            let line_h = style.size_pt * style.line_height.max(1.0);
                            let cy = y + line_h * 0.48;
                            let mut pb = PathBuilder::new();
                            pb.move_to((mx + sz * 0.08) * scale, (cy + sz * 0.04) * scale);
                            pb.line_to((mx + sz * 0.40) * scale, (cy + sz * 0.36) * scale);
                            pb.line_to((mx + sz * 0.96) * scale, (cy - sz * 0.30) * scale);
                            if let Some(path) = pb.finish() {
                                let mut paint = Paint::default();
                                paint.set_color(Color::from_rgba8(fg.r, fg.g, fg.b, fg.a));
                                paint.anti_alias = true;
                                let stroke = SkiaStroke {
                                    width: (style.size_pt * 0.13 * scale).max(1.2),
                                    line_cap: LineCap::Round,
                                    line_join: LineJoin::Round,
                                    ..SkiaStroke::default()
                                };
                                target.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
                            }
                        } else if !prefix.is_empty() {
                            let marker_rect = Rect::new(
                                rect.x + lvl as f32 * base_indent,
                                y,
                                base_indent,
                                ih,
                            );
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
                        let text_rect = Rect::new(
                            rect.x + pad,
                            y,
                            (rect.width - pad).max(1.0),
                            ih,
                        );
                        let runs = item.runs();
                        if runs.is_empty() {
                            let plain = item.plain_text();
                            draw_text_block(
                                target,
                                &plain,
                                &[],
                                style,
                                theme,
                                text_rect,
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
                                text_rect,
                                fg,
                                measurer,
                                scale,
                                node.constraints.clip_overflow,
                            );
                        }
                        y += ih + item_gap_pt.max(0.0);
                    }
                },
            );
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
                    let x = col_xs[ci];
                    let cell_rect = Rect::new(x, y, cw, rh);
                    fill_solid_rect(pixmap, cell_rect, h_bg, scale);
                    match grid_lines {
                        TableGridMode::All => {
                            draw_rect_outline(pixmap, cell_rect, 0.0, border, 0.75, false, scale);
                        }
                        TableGridMode::Horizontal => {
                            draw_line_simple(
                                pixmap,
                                cell_rect.x,
                                cell_rect.bottom(),
                                cell_rect.right(),
                                cell_rect.bottom(),
                                border,
                                1.1,
                                scale,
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
                        draw_text_block(
                            pixmap,
                            txt,
                            &[],
                            &st,
                            theme,
                            cell_padding.inset_rect(cell_rect),
                            h_fg,
                            measurer,
                            scale,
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
                    let rs = (cell.row_span.max(1) as usize).min(row_heights_pt.len().saturating_sub(gr).max(1));
                    let x = col_xs[ci];
                    let cw = col_xs.get(ci + cs).copied().unwrap_or(x) - x;
                    let rh = row_ys.get(gr + rs).copied().unwrap_or(y + 22.0) - y;
                    let cell_rect = Rect::new(x, y, cw, rh);

                    if let Some(bg_hex) = cell.fill.as_ref() {
                        fill_solid_rect(pixmap, cell_rect, bg_hex.to_rgba_lossy().with_opacity(opacity), scale);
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
                            fill_solid_rect(
                                pixmap,
                                cell_rect,
                                bg_hex.to_rgba_lossy().with_opacity(opacity),
                                scale,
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
                        draw_text_block(
                            pixmap,
                            &cell.text,
                            &[],
                            &st,
                            theme,
                            cell_padding.inset_rect(cell_rect),
                            fg,
                            measurer,
                            scale,
                            true,
                        );
                    }
                }
            }
            for (cell_rect, cb_opt) in deferred_borders {
                if let Some(cb) = cb_opt {
                    draw_cell_borders_tf(pixmap, cell_rect, cb, opacity, Transform::identity(), scale);
                } else {
                    match grid_lines {
                        TableGridMode::All => {
                            draw_rect_outline(pixmap, cell_rect, 0.0, border, 0.6, false, scale);
                        }
                        TableGridMode::Horizontal => {
                            draw_line_simple(
                                pixmap,
                                cell_rect.x,
                                cell_rect.bottom(),
                                cell_rect.right(),
                                cell_rect.bottom(),
                                border.with_opacity(0.65),
                                0.55,
                                scale,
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
                draw_chart_placeholder(
                    pixmap,
                    node.content_rect,
                    title,
                    *chart_kind,
                    data_ref,
                    caption.as_deref(),
                    theme,
                    measurer,
                    opacity,
                    scale,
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
    let tf = Transform::from_translate((content_rect.x - pad) * scale, (content_rect.y - pad) * scale)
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
        fill_solid_rect(pixmap, dst, Rgba { r: 226, g: 232, b: 240, a: 180 }, scale);
        draw_rect_outline(pixmap, dst, 0.0, Rgba { r: 148, g: 163, b: 184, a: 220 }, 1.0, true, scale);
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
            (draw_dst.width * scale / uv.width.max(1e-3)).round().clamp(1.0, 4096.0) as u32,
            (draw_dst.height * scale / uv.height.max(1e-3)).round().clamp(1.0, 4096.0) as u32,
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
            if !filled
                && let Some(clip_path) = build_shape_path(dst, clip_shape, radius_pt, scale)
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
    let x0 = rect.x * scale;
    let y0 = rect.y * scale;
    let x1 = rect.right() * scale;
    let y1 = rect.bottom() * scale;
    let sides = [
        (x0, y0, x1, y0, borders.top.as_ref()),
        (x1, y0, x1, y1, borders.right.as_ref()),
        (x0, y1, x1, y1, borders.bottom.as_ref()),
        (x0, y0, x0, y1, borders.left.as_ref()),
    ];
    for (ax, ay, bx, by, st_opt) in sides {
        let Some(st) = st_opt else { continue };
        if st.width_pt <= 0.0 {
            continue;
        }
        let c = st.color.to_rgba_lossy().with_opacity(opacity);
        if c.a == 0 {
            continue;
        }
        let mut pb = PathBuilder::new();
        pb.move_to(ax, ay);
        pb.line_to(bx, by);
        if let Some(path) = pb.finish() {
            let paint = make_solid_paint(c);
            let stroke = SkiaStroke {
                width: (st.width_pt * scale).max(0.8),
                dash: if st.dashed {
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
        pixmap.stroke_path(&path, &make_solid_paint(color), &stroke, Transform::identity(), None);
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

    match pattern {
        SurfacePattern::DotGrid {
            spacing_pt,
            radius_pt,
            color,
        } => {
            let sp = spacing_pt.clamp(4.0, 200.0);
            let r = (radius_pt.clamp(0.3, 12.0) * scale).max(0.6);
            let c = color.to_rgba_lossy().with_opacity(opacity);
            if c.a == 0 {
                return;
            }
            let paint = make_solid_paint(c);
            let mut y = rect.y + sp * 0.5;
            while y < rect.bottom() {
                let mut x = rect.x + sp * 0.5;
                while x < rect.right() {
                    if let Some(dot) = PathBuilder::from_circle(x * scale, y * scale, r) {
                        pixmap.fill_path(&dot, &paint, FillRule::Winding, tf, mask.as_ref());
                    }
                    x += sp;
                }
                y += sp;
            }
        }
        SurfacePattern::LineGrid {
            spacing_pt,
            width_pt,
            color,
        } => {
            let sp = spacing_pt.clamp(4.0, 200.0);
            let c = color.to_rgba_lossy().with_opacity(opacity);
            if c.a == 0 {
                return;
            }
            let mut pb = PathBuilder::new();
            let mut x = rect.x + sp;
            while x < rect.right() {
                pb.move_to(x * scale, rect.y * scale);
                pb.line_to(x * scale, rect.bottom() * scale);
                x += sp;
            }
            let mut y = rect.y + sp;
            while y < rect.bottom() {
                pb.move_to(rect.x * scale, y * scale);
                pb.line_to(rect.right() * scale, y * scale);
                y += sp;
            }
            if let Some(path) = pb.finish() {
                let stroke = SkiaStroke {
                    width: (width_pt.clamp(0.25, 4.0) * scale).max(0.6),
                    ..SkiaStroke::default()
                };
                pixmap.stroke_path(&path, &make_solid_paint(c), &stroke, tf, mask.as_ref());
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
            if c.a == 0 {
                return;
            }
            let mut pb = PathBuilder::new();
            let mut y = rect.y + sp * 0.5;
            while y < rect.bottom() {
                let mut x = rect.x + sp * 0.5;
                while x < rect.right() {
                    pb.move_to((x - half) * scale, y * scale);
                    pb.line_to((x + half) * scale, y * scale);
                    pb.move_to(x * scale, (y - half) * scale);
                    pb.line_to(x * scale, (y + half) * scale);
                    x += sp;
                }
                y += sp;
            }
            if let Some(path) = pb.finish() {
                let stroke = SkiaStroke {
                    width: (width_pt.clamp(0.25, 4.0) * scale).max(0.65),
                    ..SkiaStroke::default()
                };
                pixmap.stroke_path(&path, &make_solid_paint(c), &stroke, tf, mask.as_ref());
            }
        }
        SurfacePattern::DiagonalHatch {
            spacing_pt,
            width_pt,
            color,
        } => {
            let sp = spacing_pt.clamp(4.0, 120.0);
            let c = color.to_rgba_lossy().with_opacity(opacity);
            if c.a == 0 {
                return;
            }
            let mut pb = PathBuilder::new();
            let span = rect.width + rect.height;
            let mut d = 0.0f32;
            while d < span {
                let x0 = rect.x + d;
                let y0 = rect.y;
                let x1 = rect.x;
                let y1 = rect.y + d;
                pb.move_to(x0 * scale, y0 * scale);
                pb.line_to(x1 * scale, y1 * scale);
                d += sp;
            }
            if let Some(path) = pb.finish() {
                let stroke = SkiaStroke {
                    width: (width_pt.clamp(0.25, 4.0) * scale).max(0.6),
                    ..SkiaStroke::default()
                };
                pixmap.stroke_path(&path, &make_solid_paint(c), &stroke, tf, mask.as_ref());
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
    let white = make_solid_paint(Rgba { r: 255, g: 255, b: 255, a: 255 });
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
            let out_r = ((cr * sa + dst.red() as f32 * inv_sa).round().clamp(0.0, 255.0) as u8).min(out_a);
            let out_g = ((cg * sa + dst.green() as f32 * inv_sa).round().clamp(0.0, 255.0) as u8).min(out_a);
            let out_b = ((cb * sa + dst.blue() as f32 * inv_sa).round().clamp(0.0, 255.0) as u8).min(out_a);
            if let Some(pm) = PremultipliedColorU8::from_rgba(out_r, out_g, out_b, out_a) {
                dst_pixels[idx] = pm;
            }
        }
    }
}

fn build_custom_subpath(rect: Rect, sub: &CustomSubpath, scale: f32) -> Option<SkiaPath> {
    if rect.width <= 0.0 || rect.height <= 0.0 || sub.ops.is_empty() {
        return None;
    }
    let rx = rect.x * scale;
    let ry = rect.y * scale;
    let rw = rect.width * scale;
    let rh = rect.height * scale;
    let mut pb = PathBuilder::new();
    for op in &sub.ops {
        match *op {
            PathOp::MoveTo { x, y } => pb.move_to(rx + x * rw, ry + y * rh),
            PathOp::LineTo { x, y } => pb.line_to(rx + x * rw, ry + y * rh),
            PathOp::QuadTo { cx, cy, x, y } => {
                pb.quad_to(rx + cx * rw, ry + cy * rh, rx + x * rw, ry + y * rh)
            }
            PathOp::CubicTo {
                c1x,
                c1y,
                c2x,
                c2y,
                x,
                y,
            } => pb.cubic_to(
                rx + c1x * rw,
                ry + c1y * rh,
                rx + c2x * rw,
                ry + c2y * rh,
                rx + x * rw,
                ry + y * rh,
            ),
            PathOp::Close => pb.close(),
        }
    }
    pb.finish()
}

#[allow(clippy::too_many_arguments)]
fn draw_chart_placeholder(
    pixmap: &mut Pixmap,
    content_rect: Rect,
    title: &str,
    chart_kind: ChartKind,
    data_ref: &str,
    caption: Option<&str>,
    theme: &Theme,
    measurer: &mut CosmicMeasurer,
    opacity: f32,
    scale: f32,
) {
    let title_fg = theme.text_primary.to_rgba_lossy().with_opacity(opacity);
    let muted_fg = theme.text_muted.to_rgba_lossy().with_opacity(opacity);
    draw_text_block(
        pixmap,
        title,
        &[],
        &theme.typography.card_title,
        theme,
        Rect::new(content_rect.x, content_rect.y, content_rect.width, 22.0),
        title_fg,
        measurer,
        scale,
        true,
    );
    let meta = format!("[{chart_kind:?} · {data_ref}]");
    draw_text_block(
        pixmap,
        &meta,
        &[],
        &theme.typography.caption,
        theme,
        Rect::new(content_rect.x, content_rect.y + 22.0, content_rect.width, 16.0),
        muted_fg,
        measurer,
        scale,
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
        if let Some(p) = build_rounded_rect(Rect::new(bx, by, bw, bh), 3.0, scale) {
            pixmap.fill_path(&p, &make_solid_paint(c), FillRule::Winding, Transform::identity(), None);
        }
    }
    if let Some(cap) = caption {
        draw_text_block(
            pixmap,
            cap,
            &[],
            &theme.typography.caption,
            theme,
            Rect::new(content_rect.x, plot_bottom + 4.0, content_rect.width, 14.0),
            muted_fg,
            measurer,
            scale,
            true,
        );
    }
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
                        .map(|c| Rgba { r: c.r(), g: c.g(), b: c.b(), a: c.a() })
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
    let clip_min_y = if clip_to_rect { (rect.y * scale).floor() as i32 } else { 0 };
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

    buffer.draw(font_system, swash_cache, base_color, |gx, gy, w, h, color| {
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
                let out_r = ((sr + dst.red() as f32 * inv_sa).round().clamp(0.0, 255.0) as u8).min(out_a);
                let out_g = ((sg + dst.green() as f32 * inv_sa).round().clamp(0.0, 255.0) as u8).min(out_a);
                let out_b = ((sb + dst.blue() as f32 * inv_sa).round().clamp(0.0, 255.0) as u8).min(out_a);
                if let Some(pm) = PremultipliedColorU8::from_rgba(out_r, out_g, out_b, out_a) {
                    pixels[idx] = pm;
                }
            }
        }
    });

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
                            Rgba { r: 217, g: 119, b: 6, a: 210 },
                            Rgba { r: 245, g: 158, b: 11, a: 45 },
                        )
                    } else {
                        (
                            Rgba { r: 220, g: 38, b: 38, a: 230 },
                            Rgba { r: 239, g: 68, b: 68, a: 60 },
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
                    Rgba { r: 249, g: 115, b: 22, a: 90 },
                    scale,
                );
                draw_rect_outline(
                    pixmap,
                    *overlap_rect,
                    0.0,
                    Rgba { r: 234, g: 88, b: 12, a: 230 },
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
                        Rgba { r: 192, g: 38, b: 211, a: 220 },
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
                        Rgba { r: 217, g: 119, b: 6, a: 210 },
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
                    Rgba { r: 249, g: 115, b: 22, a: 105 },
                    scale,
                );
                draw_rect_outline(
                    pixmap,
                    *overlap_rect,
                    2.0,
                    Rgba { r: 234, g: 88, b: 12, a: 235 },
                    1.4,
                    false,
                    scale,
                );
            }
            IssueDetail::ArrowCrossing { intersection_pt, .. } => {
                let [ix, iy] = *intersection_pt;
                let r = 6.0f32;
                let crimson = Rgba { r: 220, g: 38, b: 38, a: 235 };
                if let Some(c) = PathBuilder::from_circle(ix * scale, iy * scale, r * scale) {
                    let st = SkiaStroke {
                        width: (1.6 * scale).max(1.0),
                        ..SkiaStroke::default()
                    };
                    pixmap.stroke_path(&c, &make_solid_paint(crimson), &st, Transform::identity(), None);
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
                    pixmap.stroke_path(&x_path, &make_solid_paint(crimson), &st, Transform::identity(), None);
                }
            }
            IssueDetail::ViewboxCrop { edge, .. } => {
                let magenta = Rgba { r: 192, g: 38, b: 211, a: 230 };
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
                if let Some(path) = PathBuilder::from_circle(cx * scale, cy * scale, (r * scale).max(1.0)) {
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
                    pixmap.stroke_path(&path, &make_solid_paint(stroke_c), &st, Transform::identity(), None);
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
    let border_c = theme.border.to_rgba_lossy().with_opacity(opacity);
    match shape {
        DecorShape::BrowserFrame => {
            let bar_h = 24.0f32.min(rect.height * 0.25);
            if bar_h >= 12.0 {
                let mut pb = PathBuilder::new();
                pb.move_to(rect.x * scale, (rect.y + bar_h) * scale);
                pb.line_to(rect.right() * scale, (rect.y + bar_h) * scale);
                if let Some(p) = pb.finish() {
                    let st = SkiaStroke {
                        width: (0.85 * scale).max(0.8),
                        ..SkiaStroke::default()
                    };
                    pixmap.stroke_path(&p, &make_solid_paint(border_c), &st, geom_tf, None);
                }
                let cy = rect.y + bar_h * 0.5;
                let r = (bar_h * 0.18).clamp(2.2, 4.0);
                let colors = [
                    Rgba { r: 239, g: 68, b: 68, a: 220 }.with_opacity(opacity),
                    Rgba { r: 245, g: 158, b: 11, a: 220 }.with_opacity(opacity),
                    Rgba { r: 34, g: 197, b: 94, a: 220 }.with_opacity(opacity),
                ];
                for (i, c) in colors.into_iter().enumerate() {
                    let cx = rect.x + 12.0 + i as f32 * (r * 3.1);
                    if cx + r < rect.right()
                        && let Some(dot) = PathBuilder::from_circle(cx * scale, cy * scale, r * scale)
                    {
                        pixmap.fill_path(&dot, &make_solid_paint(c), FillRule::Winding, geom_tf, None);
                    }
                }
                let pill_w = (rect.width * 0.42).clamp(36.0, 220.0);
                let pill_h = (bar_h * 0.52).max(8.0);
                let px = rect.x + (rect.width - pill_w) * 0.5;
                let py = rect.y + (bar_h - pill_h) * 0.5;
                if px > rect.x + 48.0
                    && let Some(p) = build_rounded_rect(Rect::new(px, py, pill_w, pill_h), pill_h * 0.5, scale)
                {
                    let pill_c = Rgba { r: 148, g: 163, b: 184, a: 45 }.with_opacity(opacity);
                    pixmap.fill_path(&p, &make_solid_paint(pill_c), FillRule::Winding, geom_tf, None);
                }
            }
        }
        DecorShape::PhoneFrame if rect.height > 80.0 => {
            let nw = (rect.width * 0.28).clamp(26.0, 84.0);
            let nh = (rect.height * 0.018).clamp(5.0, 12.0);
            let nx = rect.x + (rect.width - nw) * 0.5;
            let ny = rect.y + (radius * 0.45).max(8.0);
            if let Some(p) = build_rounded_rect(Rect::new(nx, ny, nw, nh), nh * 0.5, scale) {
                let pill_c = Rgba { r: 15, g: 23, b: 42, a: 180 }.with_opacity(opacity);
                pixmap.fill_path(&p, &make_solid_paint(pill_c), FillRule::Winding, geom_tf, None);
            }
            let hw = (rect.width * 0.34).clamp(32.0, 110.0);
            let hh = 3.2f32;
            let hx = rect.x + (rect.width - hw) * 0.5;
            let hy = rect.bottom() - 10.0;
            if let Some(p) = build_rounded_rect(Rect::new(hx, hy, hw, hh), hh * 0.5, scale) {
                let home_c = Rgba { r: 148, g: 163, b: 184, a: 170 }.with_opacity(opacity);
                pixmap.fill_path(&p, &make_solid_paint(home_c), FillRule::Winding, geom_tf, None);
            }
        }
        _ => {}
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
            if let Some(shader) = SkiaLinGrad::new(p0, p1, stops, SpreadMode::Pad, Transform::identity()) {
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
    let x = rect.x * scale;
    let y = rect.y * scale;
    let w = rect.width * scale;
    let h = rect.height * scale;
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    match shape {
        DecorShape::Ellipse => SkiaRect::from_xywh(x, y, w, h).and_then(PathBuilder::from_oval),
        DecorShape::BadgeCircle => {
            let r = w.min(h) * 0.5;
            PathBuilder::from_circle(x + w * 0.5, y + h * 0.5, r)
        }
        DecorShape::BraceLeft => {
            let xm = x + w * 0.5;
            let ym = y + h * 0.5;
            let mut pb = PathBuilder::new();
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
            let mut pb = PathBuilder::new();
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
            let mut pb = PathBuilder::new();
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
            let mut pb = PathBuilder::new();
            pb.move_to(x, y);
            pb.cubic_to(x, ym, x + w * 0.15, ym, x + w * 0.35, ym);
            pb.cubic_to(xm - w * 0.05, ym, xm, ym, xm, y + h);
            pb.cubic_to(xm, ym, xm + w * 0.05, ym, x + w * 0.65, ym);
            pb.cubic_to(x + w * 0.85, ym, x + w, ym, x + w, y);
            pb.finish()
        }
        DecorShape::Triangle => {
            let mut pb = PathBuilder::new();
            pb.move_to(x + w * 0.5, y);
            pb.line_to(x + w, y + h);
            pb.line_to(x, y + h);
            pb.close();
            pb.finish()
        }
        DecorShape::Diamond => {
            let mut pb = PathBuilder::new();
            pb.move_to(x + w * 0.5, y);
            pb.line_to(x + w, y + h * 0.5);
            pb.line_to(x + w * 0.5, y + h);
            pb.line_to(x, y + h * 0.5);
            pb.close();
            pb.finish()
        }
        DecorShape::RightArrow => {
            let head = (w * 0.35).min(h * 0.8);
            let mut pb = PathBuilder::new();
            pb.move_to(x, y + h * 0.25);
            pb.line_to(x + w - head, y + h * 0.25);
            pb.line_to(x + w - head, y);
            pb.line_to(x + w, y + h * 0.5);
            pb.line_to(x + w - head, y + h);
            pb.line_to(x + w - head, y + h * 0.75);
            pb.line_to(x, y + h * 0.75);
            pb.close();
            pb.finish()
        }
        DecorShape::LeftArrow => {
            let head = (w * 0.35).min(h * 0.8);
            let mut pb = PathBuilder::new();
            pb.move_to(x + w, y + h * 0.25);
            pb.line_to(x + head, y + h * 0.25);
            pb.line_to(x + head, y);
            pb.line_to(x, y + h * 0.5);
            pb.line_to(x + head, y + h);
            pb.line_to(x + head, y + h * 0.75);
            pb.line_to(x + w, y + h * 0.75);
            pb.close();
            pb.finish()
        }
        DecorShape::UpArrow => {
            let head = (h * 0.35).min(w * 0.8);
            let mut pb = PathBuilder::new();
            pb.move_to(x + w * 0.5, y);
            pb.line_to(x + w, y + head);
            pb.line_to(x + w * 0.75, y + head);
            pb.line_to(x + w * 0.75, y + h);
            pb.line_to(x + w * 0.25, y + h);
            pb.line_to(x + w * 0.25, y + head);
            pb.line_to(x, y + head);
            pb.close();
            pb.finish()
        }
        DecorShape::DownArrow => {
            let head = (h * 0.35).min(w * 0.8);
            let mut pb = PathBuilder::new();
            pb.move_to(x + w * 0.25, y);
            pb.line_to(x + w * 0.75, y);
            pb.line_to(x + w * 0.75, y + h - head);
            pb.line_to(x + w, y + h - head);
            pb.line_to(x + w * 0.5, y + h);
            pb.line_to(x, y + h - head);
            pb.line_to(x + w * 0.25, y + h - head);
            pb.close();
            pb.finish()
        }
        DecorShape::Parallelogram => {
            let skew = (w * 0.22).min(h * 0.5);
            let mut pb = PathBuilder::new();
            pb.move_to(x + skew, y);
            pb.line_to(x + w, y);
            pb.line_to(x + w - skew, y + h);
            pb.line_to(x, y + h);
            pb.close();
            pb.finish()
        }
        DecorShape::Trapezoid => {
            let inset = (w * 0.2).min(h * 0.45);
            let mut pb = PathBuilder::new();
            pb.move_to(x + inset, y);
            pb.line_to(x + w - inset, y);
            pb.line_to(x + w, y + h);
            pb.line_to(x, y + h);
            pb.close();
            pb.finish()
        }
        DecorShape::Pentagon => {
            let notch = (w * 0.25).min(h * 0.55);
            let mut pb = PathBuilder::new();
            pb.move_to(x, y);
            pb.line_to(x + w - notch, y);
            pb.line_to(x + w, y + h * 0.5);
            pb.line_to(x + w - notch, y + h);
            pb.line_to(x, y + h);
            pb.close();
            pb.finish()
        }
        DecorShape::Hexagon => {
            let dx = (w * 0.22).min(h * 0.5);
            let mut pb = PathBuilder::new();
            pb.move_to(x + dx, y);
            pb.line_to(x + w - dx, y);
            pb.line_to(x + w, y + h * 0.5);
            pb.line_to(x + w - dx, y + h);
            pb.line_to(x + dx, y + h);
            pb.line_to(x, y + h * 0.5);
            pb.close();
            pb.finish()
        }
        DecorShape::Octagon => {
            let d = (w.min(h) * 0.28).max(1.0);
            let mut pb = PathBuilder::new();
            pb.move_to(x + d, y);
            pb.line_to(x + w - d, y);
            pb.line_to(x + w, y + d);
            pb.line_to(x + w, y + h - d);
            pb.line_to(x + w - d, y + h);
            pb.line_to(x + d, y + h);
            pb.line_to(x, y + h - d);
            pb.line_to(x, y + d);
            pb.close();
            pb.finish()
        }
        DecorShape::Plus => {
            let t = w.min(h) * 0.28;
            let x1 = x + (w - t) * 0.5;
            let x2 = x1 + t;
            let y1 = y + (h - t) * 0.5;
            let y2 = y1 + t;
            let mut pb = PathBuilder::new();
            pb.move_to(x1, y);
            pb.line_to(x2, y);
            pb.line_to(x2, y1);
            pb.line_to(x + w, y1);
            pb.line_to(x + w, y2);
            pb.line_to(x2, y2);
            pb.line_to(x2, y + h);
            pb.line_to(x1, y + h);
            pb.line_to(x1, y2);
            pb.line_to(x, y2);
            pb.line_to(x, y1);
            pb.line_to(x1, y1);
            pb.close();
            pb.finish()
        }
        DecorShape::Chevron => {
            let notch = (w * 0.22).min(h * 0.55);
            let mut pb = PathBuilder::new();
            pb.move_to(x, y);
            pb.line_to(x + w - notch, y);
            pb.line_to(x + w, y + h * 0.5);
            pb.line_to(x + w - notch, y + h);
            pb.line_to(x, y + h);
            pb.line_to(x + notch, y + h * 0.5);
            pb.close();
            pb.finish()
        }
        DecorShape::Star5 => {
            let cx = x + w * 0.5;
            let cy = y + h * 0.5;
            let rx = w * 0.5;
            let ry = h * 0.5;
            let mut pb = PathBuilder::new();
            for i in 0..10 {
                let a = -FRAC_PI_2 + i as f32 * (TAU / 10.0);
                let m = if i % 2 == 0 { 1.0 } else { 0.4 };
                let px = cx + rx * m * a.cos();
                let py = cy + ry * m * a.sin();
                if i == 0 {
                    pb.move_to(px, py);
                } else {
                    pb.line_to(px, py);
                }
            }
            pb.close();
            pb.finish()
        }
        DecorShape::Callout => {
            let bh = h * 0.8;
            let mut pb = PathBuilder::new();
            pb.move_to(x, y);
            pb.line_to(x + w, y);
            pb.line_to(x + w, y + bh);
            pb.line_to(x + w * 0.35, y + bh);
            pb.line_to(x + w * 0.18, y + h);
            pb.line_to(x + w * 0.2, y + bh);
            pb.line_to(x, y + bh);
            pb.close();
            pb.finish()
        }
        _ => build_rounded_rect(rect, radius_pt, scale),
    }
}

fn build_rounded_rect(rect: Rect, radius_pt: f32, scale: f32) -> Option<SkiaPath> {
    let x = rect.x * scale;
    let y = rect.y * scale;
    let w = rect.width * scale;
    let h = rect.height * scale;
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let r = (radius_pt * scale).clamp(0.0, (w * 0.5).min(h * 0.5));
    if r <= 0.25 {
        return SkiaRect::from_xywh(x, y, w, h).map(PathBuilder::from_rect);
    }
    let k = r * 0.552_284_8;
    let mut pb = PathBuilder::new();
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
