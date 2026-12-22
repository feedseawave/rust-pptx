use crate::draw_common::{build_rounded_rect_ops, path_ops_to_skia};
use crate::ir::{
    ChartAnnotation, ChartData, ChartKind, Fill, HexColor, Rect, Rgba, TextAlign, TextStyle, Theme,
    VerticalAlign,
};
use crate::layout::ResolvedNode;
use crate::measure::CosmicMeasurer;
use crate::security::sanitize_xml_text;
use quick_xml::Writer;
use quick_xml::events::{BytesDecl, BytesEnd, BytesStart, BytesText, Event};
use std::collections::HashMap;
use std::f32::consts::{FRAC_PI_2, TAU};
use std::io::{self, Cursor, Write};
use tiny_skia::{
    Color, FillRule, GradientStop as SkiaStop, LineCap, LineJoin, LinearGradient as SkiaLinGrad,
    Paint, PathBuilder, Pixmap, Point, Rect as SkiaRect, SpreadMode, Stroke as SkiaStroke,
    StrokeDash, Transform,
};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

const NS_C: &str = "http://schemas.openxmlformats.org/drawingml/2006/chart";
const NS_A: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";
const NS_R: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

// Curated colorblind-safe Nature Publishing Group / Okabe-Ito inspired publication ink palette.
const CHART_PALETTE: &[&str] = &[
    "#1B4965", "#C83E2B", "#2A9D8F", "#D49A2A", "#6C5CE7", "#5FA8D3", "#E76F51", "#64748B",
];

pub fn series_color(index: usize, explicit: Option<&HexColor>, theme: &Theme) -> Rgba {
    if let Some(c) = explicit {
        return c.to_rgba_lossy();
    }
    if index == 0 {
        return theme.accent.to_rgba_lossy();
    }
    HexColor::from(CHART_PALETTE[index % CHART_PALETTE.len()]).to_rgba_lossy()
}

/// Derive an accessible effective [`Theme`] for a chart node sitting at `nodes[idx]` over `slide_bg`
/// so dark cards/slides inside light-theme decks (and light cards inside dark-theme decks) render
/// crisp high-contrast chart titles, axes, gridlines, and legends across PPTX, PNG, SVG, and PDF.
pub fn chart_theme_for_node(
    base: &Theme,
    slide_bg: Option<&Fill>,
    nodes: &[ResolvedNode],
    idx: usize,
) -> Theme {
    let node = &nodes[idx];
    let (cx, cy) = node.content_rect.center();
    let mut bg = slide_bg
        .map(Fill::representative_rgba)
        .unwrap_or_else(|| base.background.to_rgba_lossy());
    for (i, other) in nodes.iter().enumerate() {
        if i != idx && (other.z_index, other.tree_order) > (node.z_index, node.tree_order) {
            continue;
        }
        if (i == idx || other.rect.contains_point(cx, cy))
            && let Some(ref f) = other.style.fill
        {
            let c = f.representative_rgba().with_opacity(other.style.opacity);
            if c.a > 0 {
                bg = c.composite_over(bg);
            }
        }
    }
    if base.text_primary.to_rgba_lossy().contrast_ratio(bg) >= 3.0 {
        return base.clone();
    }
    let mut eff = base.clone();
    if bg.relative_luminance() < 0.25 {
        eff.text_primary = HexColor::from("#F8FAFC");
        eff.text_muted = HexColor::from("#94A3B8");
        eff.border = HexColor::from("#334155");
        eff.surface = HexColor::from("#111827");
    } else {
        eff.text_primary = HexColor::from("#0F172A");
        eff.text_muted = HexColor::from("#475569");
        eff.border = HexColor::from("#CBD5E1");
        eff.surface = HexColor::from("#FFFFFF");
    }
    eff
}

/// Callback signature passed from `render_png` so charts reuse its exact `cosmic-text` text painter.
pub type TextDrawFn<'a> =
    &'a mut dyn FnMut(&mut Pixmap, &str, &TextStyle, &Theme, Rect, Rgba, &mut CosmicMeasurer, f32);

/// Backend-agnostic 2D vector drawing surface shared by PNG (`tiny-skia`), SVG, and PDF (`krilla`) charts.
pub(crate) trait ChartCanvas {
    fn fill_rect(&mut self, rect: Rect, color: Rgba);
    fn fill_rounded_rect(&mut self, rect: Rect, radius_pt: f32, color: Rgba);
    fn stroke_line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, color: Rgba, width: f32);
    #[allow(clippy::too_many_arguments)]
    fn stroke_line_styled(
        &mut self,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        color: Rgba,
        width: f32,
        dashed: bool,
    );
    fn fill_polygon(&mut self, pts: &[(f32, f32)], color: Rgba);
    fn fill_vertical_gradient_polygon(
        &mut self,
        pts: &[(f32, f32)],
        top_y: f32,
        bottom_y: f32,
        top_color: Rgba,
        bottom_color: Rgba,
    );
    fn stroke_polyline(&mut self, pts: &[(f32, f32)], color: Rgba, width: f32);
    fn stroke_cubic_path(
        &mut self,
        start: (f32, f32),
        cubics: &[(f32, f32, f32, f32, f32, f32)],
        color: Rgba,
        width: f32,
        dashed: bool,
    );
    fn fill_circle(&mut self, cx: f32, cy: f32, r: f32, color: Rgba);
    fn draw_text(
        &mut self,
        text: &str,
        style: &TextStyle,
        theme: &Theme,
        rect: Rect,
        color: Rgba,
        measurer: &mut CosmicMeasurer,
    );
}

struct PixmapChartCanvas<'a> {
    pixmap: &'a mut Pixmap,
    scale: f32,
    draw_text: TextDrawFn<'a>,
}

impl ChartCanvas for PixmapChartCanvas<'_> {
    fn fill_rect(&mut self, rect: Rect, color: Rgba) {
        fill_rect(self.pixmap, rect, color, self.scale);
    }

    fn fill_rounded_rect(&mut self, rect: Rect, radius_pt: f32, color: Rgba) {
        if radius_pt <= 0.25 {
            fill_rect(self.pixmap, rect, color, self.scale);
            return;
        }
        if color.a == 0 {
            return;
        }
        let ops = build_rounded_rect_ops(rect, radius_pt);
        if let Some(path) = path_ops_to_skia(&ops, 0.0, 0.0, self.scale, self.scale) {
            let mut paint = Paint::default();
            paint.set_color(Color::from_rgba8(color.r, color.g, color.b, color.a));
            paint.anti_alias = true;
            self.pixmap.fill_path(
                &path,
                &paint,
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
    }

    fn stroke_line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, color: Rgba, width: f32) {
        draw_line(self.pixmap, x0, y0, x1, y1, color, width, self.scale);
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
        if !dashed {
            draw_line(self.pixmap, x0, y0, x1, y1, color, width, self.scale);
            return;
        }
        let mut pb = PathBuilder::new();
        pb.move_to(x0 * self.scale, y0 * self.scale);
        pb.line_to(x1 * self.scale, y1 * self.scale);
        if let Some(path) = pb.finish() {
            let mut paint = Paint::default();
            paint.set_color(Color::from_rgba8(color.r, color.g, color.b, color.a));
            paint.anti_alias = true;
            let st = SkiaStroke {
                width: (width * self.scale).max(0.75),
                line_cap: LineCap::Round,
                dash: StrokeDash::new(vec![4.0 * self.scale, 3.0 * self.scale], 0.0),
                ..SkiaStroke::default()
            };
            self.pixmap
                .stroke_path(&path, &paint, &st, Transform::identity(), None);
        }
    }

    fn fill_polygon(&mut self, pts: &[(f32, f32)], color: Rgba) {
        if pts.len() < 3 || color.a == 0 {
            return;
        }
        let mut pb = PathBuilder::new();
        for (i, &(x, y)) in pts.iter().enumerate() {
            if i == 0 {
                pb.move_to(x * self.scale, y * self.scale);
            } else {
                pb.line_to(x * self.scale, y * self.scale);
            }
        }
        pb.close();
        if let Some(path) = pb.finish() {
            let mut paint = Paint::default();
            paint.set_color(Color::from_rgba8(color.r, color.g, color.b, color.a));
            paint.anti_alias = true;
            self.pixmap.fill_path(
                &path,
                &paint,
                FillRule::Winding,
                Transform::identity(),
                None,
            );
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
        if pts.len() < 3 {
            return;
        }
        let mut pb = PathBuilder::new();
        for (i, &(x, y)) in pts.iter().enumerate() {
            if i == 0 {
                pb.move_to(x * self.scale, y * self.scale);
            } else {
                pb.line_to(x * self.scale, y * self.scale);
            }
        }
        pb.close();
        if let Some(path) = pb.finish() {
            let mut paint = Paint {
                anti_alias: true,
                ..Paint::default()
            };
            let stops = vec![
                SkiaStop::new(
                    0.0,
                    Color::from_rgba8(top_color.r, top_color.g, top_color.b, top_color.a),
                ),
                SkiaStop::new(
                    1.0,
                    Color::from_rgba8(
                        bottom_color.r,
                        bottom_color.g,
                        bottom_color.b,
                        bottom_color.a,
                    ),
                ),
            ];
            if let Some(shader) = SkiaLinGrad::new(
                Point::from_xy(0.0, top_y * self.scale),
                Point::from_xy(0.0, bottom_y * self.scale),
                stops,
                SpreadMode::Pad,
                Transform::identity(),
            ) {
                paint.shader = shader;
            } else {
                paint.set_color(Color::from_rgba8(
                    top_color.r,
                    top_color.g,
                    top_color.b,
                    top_color.a,
                ));
            }
            self.pixmap.fill_path(
                &path,
                &paint,
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
    }

    fn stroke_polyline(&mut self, pts: &[(f32, f32)], color: Rgba, width: f32) {
        if pts.len() < 2 || color.a == 0 {
            return;
        }
        let mut pb = PathBuilder::new();
        for (i, &(x, y)) in pts.iter().enumerate() {
            if i == 0 {
                pb.move_to(x * self.scale, y * self.scale);
            } else {
                pb.line_to(x * self.scale, y * self.scale);
            }
        }
        if let Some(path) = pb.finish() {
            let mut paint = Paint::default();
            paint.set_color(Color::from_rgba8(color.r, color.g, color.b, color.a));
            paint.anti_alias = true;
            let st = SkiaStroke {
                width: (width * self.scale).max(1.0),
                line_cap: LineCap::Round,
                line_join: LineJoin::Round,
                ..SkiaStroke::default()
            };
            self.pixmap
                .stroke_path(&path, &paint, &st, Transform::identity(), None);
        }
    }

    fn stroke_cubic_path(
        &mut self,
        start: (f32, f32),
        cubics: &[(f32, f32, f32, f32, f32, f32)],
        color: Rgba,
        width: f32,
        dashed: bool,
    ) {
        if cubics.is_empty() || color.a == 0 {
            return;
        }
        let s = self.scale;
        let mut pb = PathBuilder::new();
        pb.move_to(start.0 * s, start.1 * s);
        for &(c1x, c1y, c2x, c2y, x, y) in cubics {
            pb.cubic_to(c1x * s, c1y * s, c2x * s, c2y * s, x * s, y * s);
        }
        if let Some(path) = pb.finish() {
            let mut paint = Paint::default();
            paint.set_color(Color::from_rgba8(color.r, color.g, color.b, color.a));
            paint.anti_alias = true;
            let st = SkiaStroke {
                width: (width * s).max(1.0),
                line_cap: LineCap::Round,
                line_join: LineJoin::Round,
                dash: if dashed {
                    StrokeDash::new(vec![4.5 * s, 3.0 * s], 0.0)
                } else {
                    None
                },
                ..SkiaStroke::default()
            };
            self.pixmap
                .stroke_path(&path, &paint, &st, Transform::identity(), None);
        }
    }

    fn fill_circle(&mut self, cx: f32, cy: f32, r: f32, color: Rgba) {
        fill_circle(self.pixmap, cx, cy, r, color, self.scale);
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
        (self.draw_text)(
            self.pixmap,
            text,
            style,
            theme,
            rect,
            color,
            measurer,
            self.scale,
        );
    }
}

/// Render a data-backed chart (Bar, Line, Area, Pie, Doughnut, Scatter, Combo) into `pixmap`.
#[allow(clippy::too_many_arguments)]
pub fn render_chart_data(
    pixmap: &mut Pixmap,
    rect: Rect,
    title: &str,
    kind: ChartKind,
    data: &ChartData,
    caption: Option<&str>,
    theme: &Theme,
    measurer: &mut CosmicMeasurer,
    opacity: f32,
    scale: f32,
    draw_text: TextDrawFn<'_>,
) {
    let mut canvas = PixmapChartCanvas {
        pixmap,
        scale,
        draw_text,
    };
    render_chart_with(
        &mut canvas,
        rect,
        title,
        kind,
        data,
        caption,
        theme,
        measurer,
        opacity,
    );
}

/// Backend-agnostic vector chart renderer (shared by PNG, SVG, and PDF exporters).
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_chart_with<B: ChartCanvas>(
    canvas: &mut B,
    rect: Rect,
    title: &str,
    kind: ChartKind,
    data: &ChartData,
    caption: Option<&str>,
    theme: &Theme,
    measurer: &mut CosmicMeasurer,
    opacity: f32,
) {
    if rect.width < 24.0 || rect.height < 24.0 || data.series.is_empty() {
        return;
    }
    let fg = theme.text_primary.to_rgba_lossy().with_opacity(opacity);
    let muted = theme.text_muted.to_rgba_lossy().with_opacity(opacity);
    // Auto-adapt grid & axis opacity to light AND dark themes cleanly.
    let grid_c = muted.with_opacity(if data.minimal_axes { 0.14 } else { 0.22 });
    let axis_c = if data.minimal_axes {
        fg.with_opacity(0.65)
    } else {
        theme.border.to_rgba_lossy().with_opacity(opacity)
    };

    let mut top = rect.y;
    if !title.is_empty() {
        let mut ts = theme.typography.card_title.clone();
        let max_title_pt = (rect.width / 26.0).clamp(8.8, 11.8);
        ts.size_pt = ts.size_pt.min(max_title_pt);
        let m = crate::measure::TextMeasurer::measure_text(
            measurer, title, &ts, theme, None, false, None,
        );
        if m.max_line_width_pt > rect.width && m.max_line_width_pt > 1.0 {
            let ratio = (rect.width / m.max_line_width_pt) * 0.96;
            ts.size_pt = (ts.size_pt * ratio).clamp(8.0, max_title_pt);
        }
        let title_h = (ts.size_pt * 1.45).max(15.0);
        canvas.draw_text(
            title,
            &ts,
            theme,
            Rect::new(rect.x, top, rect.width, title_h),
            fg,
            measurer,
        );
        top += title_h + 2.0;
    }

    let mut bottom = rect.bottom();
    if let Some(cap) = caption {
        let mut cs = theme.typography.caption.clone();
        cs.size_pt = 8.5;
        canvas.draw_text(
            cap,
            &cs,
            theme,
            Rect::new(rect.x, bottom - 12.5, rect.width, 12.5),
            muted,
            measurer,
        );
        bottom -= 14.5;
    }

    let is_radial = matches!(kind, ChartKind::Pie | ChartKind::Doughnut);
    let use_direct_labels = data.direct_labels
        && matches!(kind, ChartKind::Line | ChartKind::Area | ChartKind::Combo)
        && rect.width > 160.0;
    let show_legend = data.show_legend
        && !use_direct_labels
        && (data.series.len() > 1 || (is_radial && !data.categories.is_empty()));
    if show_legend && bottom - top > 48.0 {
        let legend_y = bottom - 14.0;
        let items: Vec<(String, Rgba)> = if is_radial {
            data.categories
                .iter()
                .enumerate()
                .map(|(i, cat)| {
                    (
                        cat.clone(),
                        series_color(i, None, theme).with_opacity(opacity),
                    )
                })
                .collect()
        } else {
            data.series
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    (
                        s.name.clone(),
                        series_color(i, s.color.as_ref(), theme).with_opacity(opacity),
                    )
                })
                .collect()
        };
        let slot_w = (rect.width / items.len().max(1) as f32).clamp(48.0, 126.0);
        let total_w = slot_w * items.len() as f32;
        let start_x = rect.x + ((rect.width - total_w) * 0.5).max(0.0);
        let mut ls = theme.typography.caption.clone();
        ls.size_pt = 8.0;
        for (i, (label, col)) in items.into_iter().enumerate() {
            let lx = start_x + i as f32 * slot_w;
            if lx + 16.0 > rect.right() {
                break;
            }
            if matches!(kind, ChartKind::Line | ChartKind::Area) {
                canvas.stroke_line_styled(
                    lx,
                    legend_y + 6.0,
                    lx + 10.0,
                    legend_y + 6.0,
                    col,
                    2.0,
                    data.series.get(i).is_some_and(|s| s.dashed),
                );
            } else {
                canvas.fill_rounded_rect(Rect::new(lx, legend_y + 2.5, 7.5, 7.5), 1.5, col);
            }
            canvas.draw_text(
                &label,
                &ls,
                theme,
                Rect::new(lx + 12.0, legend_y, (slot_w - 14.0).max(8.0), 12.5),
                muted,
                measurer,
            );
        }
        bottom -= 16.0;
    }

    let plot = Rect::new(
        rect.x,
        top + 2.0,
        rect.width,
        (bottom - top - 4.0).max(16.0),
    );
    if is_radial {
        render_radial_with(
            canvas,
            plot,
            kind == ChartKind::Doughnut,
            data,
            theme,
            opacity,
        );
        return;
    }

    if kind == ChartKind::HorizontalBar {
        render_horizontal_bar_with(
            canvas, plot, data, theme, measurer, opacity, fg, muted, grid_c, axis_c,
        );
        return;
    }

    // Optional Tufte top-left Y-axis unit label.
    let mut plot_top_y = plot.y + 4.0;
    if let Some(yl) = &data.y_axis_label
        && !yl.is_empty()
        && plot.height > 70.0
    {
        let mut ys = theme.typography.caption.clone();
        ys.size_pt = 7.5;
        canvas.draw_text(
            yl,
            &ys,
            theme,
            Rect::new(plot.x, plot.y, plot.width, 11.0),
            muted,
            measurer,
        );
        plot_top_y += 12.0;
    }

    let left_pad = if plot.width > 120.0 { 34.0 } else { 18.0 };
    let right_pad = if use_direct_labels {
        let max_len = data
            .series
            .iter()
            .map(|s| s.name.chars().count())
            .max()
            .unwrap_or(6);
        (max_len as f32 * 5.2 + 12.0).clamp(44.0, (plot.width * 0.28).max(44.0))
    } else {
        6.0
    };
    let x_label_h =
        if data.x_axis_label.as_deref().is_some_and(|s| !s.is_empty()) && plot.height > 75.0 {
            12.0
        } else {
            0.0
        };
    let bot_pad = (if !data.categories.is_empty() && plot.height > 50.0 {
        16.0
    } else {
        6.0
    }) + x_label_h;
    let area = Rect::new(
        plot.x + left_pad,
        plot_top_y,
        (plot.width - left_pad - right_pad).max(12.0),
        (plot.bottom() - plot_top_y - bot_pad).max(12.0),
    );

    let (min_v, max_v) = compute_value_bounds(data, kind);
    let span = (max_v - min_v).max(1e-6);
    let y_of = |v: f64| -> f32 {
        let safe_v = if v.is_finite() { v } else { 0.0 };
        let t = ((safe_v - min_v) / span).clamp(0.0, 1.0) as f32;
        area.bottom() - t * area.height
    };

    let n_cats = data
        .categories
        .len()
        .max(
            data.series
                .iter()
                .map(|s| s.values.len())
                .max()
                .unwrap_or(0),
        )
        .max(1);
    let x_center_of = |ci: f32| -> f32 {
        if matches!(kind, ChartKind::Line | ChartKind::Area | ChartKind::Scatter) && n_cats > 1 {
            area.x + area.width * (ci / (n_cats - 1) as f32)
        } else {
            area.x + area.width * ((ci + 0.5) / n_cats as f32)
        }
    };

    // 1. Background vertical regime bands (`ChartAnnotation::VerticalBand`) behind gridlines & series.
    for ann in &data.annotations {
        if let ChartAnnotation::VerticalBand {
            start_index,
            end_index,
            label,
            color,
        } = ann
        {
            let x0 = x_center_of(*start_index).clamp(area.x, area.right());
            let x1 = x_center_of(*end_index).clamp(area.x, area.right());
            let bx = x0.min(x1);
            let bw = (x1 - x0).abs().max(2.0);
            let bc = color
                .as_ref()
                .map(|c| c.to_rgba_lossy())
                .unwrap_or_else(|| theme.accent.to_rgba_lossy().with_opacity(0.09))
                .with_opacity(opacity);
            canvas.fill_rect(Rect::new(bx, area.y, bw, area.height), bc);
            if let Some(lbl) = label
                && !lbl.is_empty()
            {
                let mut bs = theme.typography.caption.clone();
                bs.size_pt = 7.2;
                bs.align = TextAlign::Center;
                canvas.draw_text(
                    lbl,
                    &bs,
                    theme,
                    Rect::new(bx, area.y + 2.0, bw.max(32.0), 10.0),
                    muted,
                    measurer,
                );
            }
        }
    }

    // 2. Horizontal gridlines, Y ticks, and optional Tufte minimal L-axes.
    let ticks = 4usize;
    let mut tick_style = theme.typography.caption.clone();
    tick_style.size_pt = 7.5;
    tick_style.align = TextAlign::Right;
    for t in 0..=ticks {
        let frac = t as f64 / ticks as f64;
        let val = min_v + span * frac;
        let y = y_of(val);
        if t == 0 {
            canvas.stroke_line(
                area.x,
                y,
                area.right(),
                y,
                axis_c,
                if data.minimal_axes { 0.85 } else { 0.7 },
            );
        } else {
            canvas.stroke_line(area.x, y, area.right(), y, grid_c, 0.55);
        }
        if data.minimal_axes {
            canvas.stroke_line(area.x - 3.0, y, area.x, y, axis_c, 0.75);
        }
        if left_pad >= 28.0 {
            canvas.draw_text(
                &format_compact(val),
                &tick_style,
                theme,
                Rect::new(
                    plot.x,
                    y - 5.0,
                    left_pad - if data.minimal_axes { 5.5 } else { 4.0 },
                    10.5,
                ),
                muted,
                measurer,
            );
        }
    }
    if data.minimal_axes {
        // Crisp Tufte/Nature half-open left Y spine.
        canvas.stroke_line(area.x, area.y, area.x, area.bottom(), axis_c, 0.85);
    }

    // 3. X category labels & optional X-axis title.
    if !data.categories.is_empty() && plot.height > 50.0 {
        let mut xs = theme.typography.caption.clone();
        xs.size_pt = 7.5;
        xs.align = TextAlign::Center;
        let step = area.width / n_cats as f32;
        for (i, cat) in data.categories.iter().enumerate() {
            let cx = x_center_of(i as f32);
            if data.minimal_axes {
                canvas.stroke_line(cx, area.bottom(), cx, area.bottom() + 2.8, axis_c, 0.7);
            }
            let lbl_w = step.max(18.0);
            let lx = (cx - lbl_w * 0.5).clamp(area.x - 10.0, area.right() - lbl_w + 10.0);
            canvas.draw_text(
                cat,
                &xs,
                theme,
                Rect::new(lx, area.bottom() + 3.5, lbl_w, 12.0),
                muted,
                measurer,
            );
        }
    }
    if let Some(xl) = &data.x_axis_label
        && !xl.is_empty()
        && x_label_h > 0.0
    {
        let mut xs = theme.typography.caption.clone();
        xs.size_pt = 7.5;
        xs.align = TextAlign::Center;
        canvas.draw_text(
            xl,
            &xs,
            theme,
            Rect::new(area.x, area.bottom() + 16.0, area.width, 11.0),
            muted,
            measurer,
        );
    }

    let mut val_style = theme.typography.caption.clone();
    val_style.size_pt = 7.2;
    val_style.align = TextAlign::Center;
    let mut end_labels: Vec<(f32, String, Rgba)> = Vec::new();

    match kind {
        ChartKind::Bar | ChartKind::Combo => {
            let group_w = area.width / n_cats as f32;
            let inner_w = (group_w * 0.70).max(4.0);
            let group_pad = (group_w - inner_w) * 0.5;
            let bar_count = combo_bar_count(kind, data.series.len());
            let bar_series = &data.series[..bar_count];
            let n_ser = bar_series.len().max(1);
            let base_y = y_of(0.0f64.clamp(min_v, max_v));
            let br = data.bar_radius_pt.max(0.0);

            if data.stacked {
                for ci in 0..n_cats {
                    let mut acc_pos = 0.0f64;
                    let bx = area.x + ci as f32 * group_w + group_pad;
                    for (si, ser) in bar_series.iter().enumerate() {
                        let raw = ser.values.get(ci).copied().unwrap_or(0.0);
                        let v = if raw.is_finite() { raw.max(0.0) } else { 0.0 };
                        let y0 = y_of(acc_pos);
                        let y1 = y_of(acc_pos + v);
                        acc_pos += v;
                        let col = series_color(si, ser.color.as_ref(), theme).with_opacity(opacity);
                        let top_r = if si + 1 == bar_series.len() { br } else { 0.0 };
                        canvas.fill_rounded_rect(
                            Rect::new(bx, y1, inner_w, (y0 - y1).max(0.5)),
                            top_r,
                            col,
                        );
                    }
                }
            } else {
                let gap = if n_ser > 1 { 2.0f32 } else { 0.0 };
                let bw = ((inner_w - gap * (n_ser - 1) as f32) / n_ser as f32).max(2.0);
                for (si, ser) in bar_series.iter().enumerate() {
                    let col = series_color(si, ser.color.as_ref(), theme).with_opacity(opacity);
                    for ci in 0..n_cats {
                        let raw = ser.values.get(ci).copied().unwrap_or(0.0);
                        let v = if raw.is_finite() { raw } else { 0.0 };
                        let yv = y_of(v);
                        let bx = area.x + ci as f32 * group_w + group_pad + si as f32 * (bw + gap);
                        let top_y = yv.min(base_y);
                        let bh = (base_y - yv).abs().max(0.5);
                        canvas.fill_rounded_rect(Rect::new(bx, top_y, bw, bh), br, col);
                        // Optional whisker error bar (`error_low` / `error_high`).
                        if let (Some(&lo), Some(&hi)) =
                            (ser.error_low.get(ci), ser.error_high.get(ci))
                            && lo.is_finite()
                            && hi.is_finite()
                        {
                            let ex = bx + bw * 0.5;
                            let y_lo = y_of(lo);
                            let y_hi = y_of(hi);
                            let cap = (bw * 0.28).clamp(2.0, 4.5);
                            let ec = fg.with_opacity(0.85);
                            canvas.stroke_line(ex, y_lo, ex, y_hi, ec, 0.9);
                            canvas.stroke_line(ex - cap, y_lo, ex + cap, y_lo, ec, 0.9);
                            canvas.stroke_line(ex - cap, y_hi, ex + cap, y_hi, ec, 0.9);
                        }
                        if data.show_values {
                            let label_y = if let Some(&hi) = ser.error_high.get(ci) {
                                y_of(hi).min(top_y) - 11.0
                            } else {
                                top_y - 11.0
                            };
                            canvas.draw_text(
                                &format_compact(v),
                                &val_style,
                                theme,
                                Rect::new(bx - 6.0, label_y.max(plot.y), bw + 12.0, 10.0),
                                fg,
                                measurer,
                            );
                        }
                    }
                }
            }

            // For `Combo` with >= 2 series, overlay remaining series as lines/splines.
            if bar_count < data.series.len() {
                for (offset, ser) in data.series[bar_count..].iter().enumerate() {
                    let si = bar_count + offset;
                    let col = series_color(si, ser.color.as_ref(), theme).with_opacity(opacity);
                    let len = ser.values.len().min(n_cats);
                    let pts: Vec<(f32, f32)> = (0..len)
                        .map(|ci| {
                            let raw = ser.values[ci];
                            let v = if raw.is_finite() { raw } else { 0.0 };
                            (x_center_of(ci as f32), y_of(v))
                        })
                        .collect();
                    if data.smooth && pts.len() >= 3 {
                        let cubics = monotone_cubics(&pts);
                        canvas.stroke_cubic_path(pts[0], &cubics, col, 2.2, ser.dashed);
                    } else if ser.dashed {
                        for win in pts.windows(2) {
                            canvas.stroke_line_styled(
                                win[0].0, win[0].1, win[1].0, win[1].1, col, 2.2, true,
                            );
                        }
                    } else {
                        canvas.stroke_polyline(&pts, col, 2.2);
                    }
                    let draw_dots = data.show_markers.unwrap_or(!data.smooth);
                    if draw_dots {
                        for &(px, py) in &pts {
                            canvas.fill_circle(px, py, 2.8, col);
                        }
                    } else if let Some(&(lx, ly)) = pts.last() {
                        canvas.fill_circle(lx, ly, 3.0, col);
                    }
                    if use_direct_labels && let Some(&(_, ly)) = pts.last() {
                        end_labels.push((ly, ser.name.clone(), col));
                    }
                }
            }
        }
        ChartKind::Line | ChartKind::Area => {
            let base_y = y_of(0.0f64.clamp(min_v, max_v));
            let is_stacked_area = kind == ChartKind::Area && data.stacked;
            let mut prev_acc = vec![0.0f64; n_cats];
            let draw_dots = data.show_markers.unwrap_or(!data.smooth);

            for (si, ser) in data.series.iter().enumerate() {
                if ser.values.is_empty() {
                    continue;
                }
                let col = series_color(si, ser.color.as_ref(), theme).with_opacity(opacity);
                let len = ser.values.len().min(n_cats);
                let top_vals: Vec<f64> = (0..len)
                    .map(|ci| {
                        let raw = ser.values[ci];
                        let v = if raw.is_finite() { raw } else { 0.0 };
                        if is_stacked_area {
                            prev_acc[ci] + v.max(0.0)
                        } else {
                            v
                        }
                    })
                    .collect();
                let pts: Vec<(f32, f32)> = top_vals
                    .iter()
                    .enumerate()
                    .map(|(ci, &tv)| (x_center_of(ci as f32), y_of(tv)))
                    .collect();

                // Shaded confidence interval band (`error_low` .. `error_high`) behind main curve.
                if !is_stacked_area
                    && ser.error_low.len() >= len
                    && ser.error_high.len() >= len
                    && len >= 2
                {
                    let hi_pts: Vec<(f32, f32)> = (0..len)
                        .map(|ci| (x_center_of(ci as f32), y_of(ser.error_high[ci])))
                        .collect();
                    let lo_pts: Vec<(f32, f32)> = (0..len)
                        .map(|ci| (x_center_of(ci as f32), y_of(ser.error_low[ci])))
                        .collect();
                    let hi_curve = if data.smooth && hi_pts.len() >= 3 {
                        sample_cubic_chain(hi_pts[0], &monotone_cubics(&hi_pts), 8)
                    } else {
                        hi_pts
                    };
                    let lo_curve = if data.smooth && lo_pts.len() >= 3 {
                        sample_cubic_chain(lo_pts[0], &monotone_cubics(&lo_pts), 8)
                    } else {
                        lo_pts
                    };
                    let mut band_poly = Vec::with_capacity(hi_curve.len() + lo_curve.len());
                    band_poly.extend_from_slice(&hi_curve);
                    for &p in lo_curve.iter().rev() {
                        band_poly.push(p);
                    }
                    canvas.fill_polygon(&band_poly, col.with_opacity(0.16));
                }

                // Area fill (solid or vertical top-to-transparent gradient wash).
                let want_area = kind == ChartKind::Area || data.area_gradient;
                if want_area && pts.len() >= 2 {
                    let top_curve = if data.smooth && pts.len() >= 3 {
                        sample_cubic_chain(pts[0], &monotone_cubics(&pts), 10)
                    } else {
                        pts.clone()
                    };
                    let mut poly = Vec::with_capacity(top_curve.len() * 2 + 2);
                    if is_stacked_area {
                        let prev_pts: Vec<(f32, f32)> = (0..len)
                            .map(|ci| (x_center_of(ci as f32), y_of(prev_acc[ci])))
                            .collect();
                        let bot_curve = if data.smooth && prev_pts.len() >= 3 {
                            sample_cubic_chain(prev_pts[0], &monotone_cubics(&prev_pts), 10)
                        } else {
                            prev_pts
                        };
                        poly.extend_from_slice(&top_curve);
                        for &p in bot_curve.iter().rev() {
                            poly.push(p);
                        }
                    } else {
                        poly.push((top_curve[0].0, base_y));
                        poly.extend_from_slice(&top_curve);
                        poly.push((top_curve[top_curve.len() - 1].0, base_y));
                    }
                    if data.area_gradient && !is_stacked_area {
                        let min_y = top_curve.iter().map(|p| p.1).fold(area.bottom(), f32::min);
                        canvas.fill_vertical_gradient_polygon(
                            &poly,
                            min_y,
                            base_y,
                            col.with_opacity(0.28),
                            col.with_opacity(0.0),
                        );
                    } else {
                        let fc = col.with_opacity(if is_stacked_area { 0.78 } else { 0.18 });
                        canvas.fill_polygon(&poly, fc);
                    }
                }

                // Curve stroke (monotone cubic spline or straight polyline, solid or dashed).
                if data.smooth && pts.len() >= 3 {
                    let cubics = monotone_cubics(&pts);
                    canvas.stroke_cubic_path(pts[0], &cubics, col, 2.1, ser.dashed);
                } else if ser.dashed {
                    for win in pts.windows(2) {
                        canvas.stroke_line_styled(
                            win[0].0, win[0].1, win[1].0, win[1].1, col, 2.0, true,
                        );
                    }
                } else {
                    canvas.stroke_polyline(&pts, col, 2.1);
                }

                if draw_dots {
                    for &(px, py) in &pts {
                        canvas.fill_circle(px, py, 2.6, col);
                    }
                } else if let Some(&(lx, ly)) = pts.last() {
                    // Clean refined endpoint dot on smooth publication curves.
                    canvas.fill_circle(lx, ly, 2.8, col);
                }

                if use_direct_labels && let Some(&(_, ly)) = pts.last() {
                    end_labels.push((ly, ser.name.clone(), col));
                }
                if is_stacked_area {
                    prev_acc[..len].copy_from_slice(&top_vals);
                }
            }
        }
        ChartKind::Scatter => {
            for (si, ser) in data.series.iter().enumerate() {
                let col = series_color(si, ser.color.as_ref(), theme).with_opacity(opacity);
                for (ci, &v) in ser.values.iter().enumerate() {
                    let px = x_center_of(ci as f32);
                    let py = y_of(v);
                    if let (Some(&lo), Some(&hi)) = (ser.error_low.get(ci), ser.error_high.get(ci))
                        && lo.is_finite()
                        && hi.is_finite()
                    {
                        canvas.stroke_line(px, y_of(lo), px, y_of(hi), col.with_opacity(0.7), 0.9);
                    }
                    canvas.fill_circle(px, py, 3.4, col);
                }
            }
        }
        ChartKind::Pie | ChartKind::Doughnut | ChartKind::HorizontalBar => {}
    }

    // 4. Foreground horizontal threshold annotations (`ChartAnnotation::HorizontalLine`).
    for ann in &data.annotations {
        if let ChartAnnotation::HorizontalLine {
            value,
            label,
            color,
            dashed,
        } = ann
            && value.is_finite()
        {
            let ay = y_of(*value);
            let lc = color
                .as_ref()
                .map(|c| c.to_rgba_lossy())
                .unwrap_or(muted)
                .with_opacity(opacity);
            canvas.stroke_line_styled(area.x, ay, area.right(), ay, lc, 1.0, *dashed);
            if let Some(lbl) = label
                && !lbl.is_empty()
            {
                // Pick the horizontal half (left vs. right) whose data points sit farthest from `ay`
                // so the threshold label never collides with curves, and flip below the line near the top edge.
                let mut left_min_d = f32::INFINITY;
                let mut right_min_d = f32::INFINITY;
                let half_n = n_cats / 2;
                for ser in &data.series {
                    for (ci, &v) in ser.values.iter().enumerate() {
                        if !v.is_finite() {
                            continue;
                        }
                        let d = (y_of(v) - ay).abs();
                        if ci < half_n.max(1) {
                            left_min_d = left_min_d.min(d);
                        } else {
                            right_min_d = right_min_d.min(d);
                        }
                    }
                }
                let place_left = left_min_d >= right_min_d;
                let lbl_y = if ay - area.y < 12.0 {
                    ay + 2.2
                } else {
                    ay - 10.5
                };
                let mut as_t = theme.typography.caption.clone();
                as_t.size_pt = 7.4;
                as_t.weight = crate::ir::FontWeight::SemiBold;
                as_t.align = if place_left {
                    TextAlign::Left
                } else {
                    TextAlign::Right
                };
                canvas.draw_text(
                    lbl,
                    &as_t,
                    theme,
                    Rect::new(area.x + 4.0, lbl_y, area.width - 8.0, 10.5),
                    lc,
                    measurer,
                );
            }
        }
    }

    // 5. Direct end-of-line series labels (Tufte/FT style) with vertical anti-overlap spacing.
    if !end_labels.is_empty() {
        end_labels.sort_by(|a, b| a.0.total_cmp(&b.0));
        let min_gap = 10.5f32;
        let mut placed_y: Vec<f32> = Vec::with_capacity(end_labels.len());
        for (raw_y, _, _) in &end_labels {
            let mut y = raw_y.clamp(area.y + 4.0, area.bottom() - 4.0);
            if let Some(&prev) = placed_y.last()
                && y < prev + min_gap
            {
                y = prev + min_gap;
            }
            placed_y.push(y);
        }
        let mut ds = theme.typography.caption.clone();
        ds.size_pt = 7.6;
        ds.weight = crate::ir::FontWeight::SemiBold;
        ds.align = TextAlign::Left;
        for ((_, name, col), y) in end_labels.into_iter().zip(placed_y) {
            canvas.draw_text(
                &name,
                &ds,
                theme,
                Rect::new(
                    area.right() + 5.0,
                    y - 5.2,
                    (right_pad - 6.0).max(20.0),
                    11.0,
                ),
                col,
                measurer,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_horizontal_bar_with<B: ChartCanvas>(
    canvas: &mut B,
    plot: Rect,
    data: &ChartData,
    theme: &Theme,
    measurer: &mut CosmicMeasurer,
    opacity: f32,
    fg: Rgba,
    muted: Rgba,
    grid_c: Rgba,
    axis_c: Rgba,
) {
    let Some(ser) = data.series.first() else {
        return;
    };
    let n = data.categories.len().max(ser.values.len()).max(1);
    let max_cat_chars = data
        .categories
        .iter()
        .map(|c| c.chars().count())
        .max()
        .unwrap_or(6);
    let label_w = (max_cat_chars as f32 * 5.8 + 10.0).clamp(48.0, plot.width * 0.36);
    let val_pad = if data.show_values { 38.0 } else { 8.0 };
    let area = Rect::new(
        plot.x + label_w,
        plot.y + 4.0,
        (plot.width - label_w - val_pad).max(20.0),
        (plot.height - 16.0).max(16.0),
    );
    let (min_v, max_v) = compute_value_bounds(data, ChartKind::HorizontalBar);
    let span = (max_v - min_v).max(1e-6);
    let x_of = |v: f64| -> f32 {
        let sv = if v.is_finite() { v } else { 0.0 };
        let t = ((sv - min_v) / span).clamp(0.0, 1.0) as f32;
        area.x + t * area.width
    };

    // Subtle vertical gridlines & bottom X ticks.
    let ticks = 4usize;
    let mut ts = theme.typography.caption.clone();
    ts.size_pt = 7.5;
    ts.align = TextAlign::Center;
    for t in 0..=ticks {
        let val = min_v + span * (t as f64 / ticks as f64);
        let x = x_of(val);
        canvas.stroke_line(
            x,
            area.y,
            x,
            area.bottom(),
            if t == 0 { axis_c } else { grid_c },
            if t == 0 { 0.8 } else { 0.55 },
        );
        canvas.draw_text(
            &format_compact(val),
            &ts,
            theme,
            Rect::new(x - 16.0, area.bottom() + 3.0, 32.0, 11.0),
            muted,
            measurer,
        );
    }

    let row_h = area.height / n as f32;
    let bar_h = (row_h * 0.56).clamp(4.0, 22.0);
    let br = data.bar_radius_pt.max(0.0);

    let mut cat_st = theme.typography.caption.clone();
    cat_st.size_pt = 8.2;
    cat_st.align = TextAlign::Right;
    cat_st.valign = VerticalAlign::Middle;

    let mut val_st = theme.typography.caption.clone();
    val_st.size_pt = 8.0;
    val_st.weight = crate::ir::FontWeight::SemiBold;
    val_st.align = TextAlign::Left;
    val_st.valign = VerticalAlign::Middle;

    let base_col = series_color(0, ser.color.as_ref(), theme).with_opacity(opacity);
    for i in 0..n {
        let cy = area.y + (i as f32 + 0.5) * row_h;
        if let Some(cat) = data.categories.get(i) {
            canvas.draw_text(
                cat,
                &cat_st,
                theme,
                Rect::new(plot.x, cy - row_h * 0.5, label_w - 8.0, row_h),
                fg,
                measurer,
            );
        }
        let raw = ser.values.get(i).copied().unwrap_or(0.0);
        let v = if raw.is_finite() { raw } else { 0.0 };
        let x1 = x_of(v);
        let bw = (x1 - area.x).max(1.5);
        // Editorial emphasis: when no explicit series color is set, highlight row 0 in theme accent
        // and keep comparator rows in quiet muted graphite (Economist / Linear style).
        let bar_col = if ser.color.is_some() {
            base_col
        } else if i == 0 {
            theme.accent.to_rgba_lossy().with_opacity(opacity)
        } else {
            muted.with_opacity(0.48)
        };
        canvas.fill_rounded_rect(Rect::new(area.x, cy - bar_h * 0.5, bw, bar_h), br, bar_col);

        if let (Some(&lo), Some(&hi)) = (ser.error_low.get(i), ser.error_high.get(i))
            && lo.is_finite()
            && hi.is_finite()
        {
            let xlo = x_of(lo);
            let xhi = x_of(hi);
            let cap = (bar_h * 0.25).clamp(2.0, 4.0);
            let ec = fg.with_opacity(0.8);
            canvas.stroke_line(xlo, cy, xhi, cy, ec, 0.9);
            canvas.stroke_line(xlo, cy - cap, xlo, cy + cap, ec, 0.9);
            canvas.stroke_line(xhi, cy - cap, xhi, cy + cap, ec, 0.9);
        }

        if data.show_values {
            let lbl_x = ser
                .error_high
                .get(i)
                .map(|&hi| x_of(hi).max(x1))
                .unwrap_or(x1)
                + 5.0;
            canvas.draw_text(
                &format_compact(v),
                &val_st,
                theme,
                Rect::new(
                    lbl_x,
                    cy - row_h * 0.5,
                    (plot.right() - lbl_x).max(20.0),
                    row_h,
                ),
                fg,
                measurer,
            );
        }
    }
}

/// Fritsch-Carlson monotone cubic Hermite spline (C1 continuous, guaranteed overshoot-free).
pub(crate) fn monotone_cubics(pts: &[(f32, f32)]) -> Vec<(f32, f32, f32, f32, f32, f32)> {
    let n = pts.len();
    if n < 2 {
        return Vec::new();
    }
    let mut dx = vec![0.0f32; n - 1];
    let mut sec = vec![0.0f32; n - 1];
    for i in 0..(n - 1) {
        let h = (pts[i + 1].0 - pts[i].0).max(1e-4);
        dx[i] = h;
        sec[i] = (pts[i + 1].1 - pts[i].1) / h;
    }
    let mut m = vec![0.0f32; n];
    m[0] = sec[0];
    m[n - 1] = sec[n - 2];
    for i in 1..(n - 1) {
        if sec[i - 1] * sec[i] <= 0.0 {
            m[i] = 0.0;
        } else {
            let w1 = 2.0 * dx[i] + dx[i - 1];
            let w2 = dx[i] + 2.0 * dx[i - 1];
            m[i] = (w1 + w2) / (w1 / sec[i - 1] + w2 / sec[i]);
        }
    }
    let mut out = Vec::with_capacity(n - 1);
    for i in 0..(n - 1) {
        let h = dx[i];
        let c1x = pts[i].0 + h / 3.0;
        let c1y = pts[i].1 + m[i] * h / 3.0;
        let c2x = pts[i + 1].0 - h / 3.0;
        let c2y = pts[i + 1].1 - m[i + 1] * h / 3.0;
        out.push((c1x, c1y, c2x, c2y, pts[i + 1].0, pts[i + 1].1));
    }
    out
}

pub(crate) fn sample_cubic_chain(
    start: (f32, f32),
    cubics: &[(f32, f32, f32, f32, f32, f32)],
    steps_per_seg: usize,
) -> Vec<(f32, f32)> {
    let mut out = Vec::with_capacity(cubics.len() * steps_per_seg + 1);
    out.push(start);
    let mut p0 = start;
    for &(c1x, c1y, c2x, c2y, x1, y1) in cubics {
        for s in 1..=steps_per_seg {
            let t = s as f32 / steps_per_seg as f32;
            let u = 1.0 - t;
            let x =
                u * u * u * p0.0 + 3.0 * u * u * t * c1x + 3.0 * u * t * t * c2x + t * t * t * x1;
            let y =
                u * u * u * p0.1 + 3.0 * u * u * t * c1y + 3.0 * u * t * t * c2y + t * t * t * y1;
            out.push((x, y));
        }
        p0 = (x1, y1);
    }
    out
}

fn render_radial_with<B: ChartCanvas>(
    canvas: &mut B,
    plot: Rect,
    doughnut: bool,
    data: &ChartData,
    theme: &Theme,
    opacity: f32,
) {
    let Some(ser) = data.series.first() else {
        return;
    };
    let total: f64 = ser
        .values
        .iter()
        .copied()
        .filter(|v| v.is_finite() && *v > 0.0)
        .sum();
    if !total.is_finite() || total <= 0.0 {
        return;
    }
    let (cx, cy) = plot.center();
    let r_out = (plot.width.min(plot.height) * 0.44).max(8.0);
    let r_in = if doughnut { r_out * 0.55 } else { 0.0 };
    let mut start_ang = -FRAC_PI_2;

    for (i, &val) in ser.values.iter().enumerate() {
        if !val.is_finite() || val <= 0.0 {
            continue;
        }
        let sweep = (val / total) as f32 * TAU;
        let end_ang = start_ang + sweep;
        let steps = ((sweep / 0.08).ceil() as usize).clamp(8, 128);
        let mut poly = Vec::with_capacity(steps * 2 + 2);
        for s in 0..=steps {
            let a = start_ang + sweep * (s as f32 / steps as f32);
            poly.push((cx + r_out * a.cos(), cy + r_out * a.sin()));
        }
        if r_in > 0.5 {
            for s in (0..=steps).rev() {
                let a = start_ang + sweep * (s as f32 / steps as f32);
                poly.push((cx + r_in * a.cos(), cy + r_in * a.sin()));
            }
        } else {
            poly.push((cx, cy));
        }
        let col = series_color(i, None, theme).with_opacity(opacity);
        canvas.fill_polygon(&poly, col);
        start_ang = end_ang;
    }
}

fn combo_bar_count(kind: ChartKind, series_len: usize) -> usize {
    if kind == ChartKind::Combo && series_len >= 2 {
        series_len - 1
    } else {
        series_len
    }
}

fn compute_value_bounds(data: &ChartData, kind: ChartKind) -> (f64, f64) {
    let mut min_v = 0.0f64;
    let mut max_v = 0.0f64;
    if data.stacked && matches!(kind, ChartKind::Bar | ChartKind::Area | ChartKind::Combo) {
        let bar_count = combo_bar_count(kind, data.series.len());
        let n = data
            .series
            .iter()
            .map(|s| s.values.len())
            .max()
            .unwrap_or(0);
        for ci in 0..n {
            let sum: f64 = data.series[..bar_count]
                .iter()
                .filter_map(|s| s.values.get(ci).copied().filter(|v| v.is_finite()))
                .map(|v| v.max(0.0))
                .sum();
            if sum.is_finite() {
                max_v = max_v.max(sum);
            }
        }
        for s in &data.series[bar_count..] {
            for &v in &s.values {
                if v.is_finite() {
                    min_v = min_v.min(v);
                    max_v = max_v.max(v);
                }
            }
        }
    } else {
        for s in &data.series {
            for &v in s.values.iter().chain(&s.error_low).chain(&s.error_high) {
                if !v.is_finite() {
                    continue;
                }
                min_v = min_v.min(v);
                max_v = max_v.max(v);
            }
        }
    }
    for ann in &data.annotations {
        if let ChartAnnotation::HorizontalLine { value, .. } = ann
            && value.is_finite()
        {
            min_v = min_v.min(*value);
            max_v = max_v.max(*value);
        }
    }
    if let (Some(lo), Some(hi)) = (data.y_min, data.y_max)
        && lo.is_finite()
        && hi.is_finite()
        && hi > lo
    {
        return (lo, hi);
    }
    if !min_v.is_finite() || !max_v.is_finite() {
        return (0.0, 10.0);
    }
    let diff = max_v - min_v;
    if !diff.is_finite() {
        return (0.0, 10.0);
    }
    if diff.abs() < 1e-6 {
        max_v = min_v + 10.0;
    } else {
        let ticks = 4.0f64;
        let raw_step = diff / ticks;
        let mag = 10.0f64.powf(raw_step.log10().floor());
        if !mag.is_finite() || mag <= 0.0 {
            return (0.0, 10.0);
        }
        let norm = raw_step / mag;
        let nice_norm = if norm <= 1.0 {
            1.0
        } else if norm <= 2.0 {
            2.0
        } else if norm <= 2.5 {
            2.5
        } else if norm <= 5.0 {
            5.0
        } else {
            10.0
        };
        let step = nice_norm * mag;
        min_v = if min_v < 0.0 {
            (min_v / step).floor() * step
        } else {
            0.0
        };
        let mut hi = (max_v / step).ceil() * step;
        if hi < min_v + step * ticks {
            hi = min_v + step * ticks;
        }
        max_v = hi;
    }
    if let Some(lo) = data.y_min
        && lo.is_finite()
        && lo < max_v
    {
        min_v = lo;
    }
    if let Some(hi) = data.y_max
        && hi.is_finite()
        && hi > min_v
    {
        max_v = hi;
    }
    (min_v, max_v)
}

fn format_compact(v: f64) -> String {
    if !v.is_finite() {
        return "0".to_string();
    }
    let a = v.abs();
    if a >= 1_000_000.0 {
        format!("{:.1}M", v / 1_000_000.0)
    } else if a >= 10_000.0 {
        format!("{:.0}k", v / 1_000.0)
    } else if (v - v.round()).abs() < 0.005 {
        format!("{:.0}", v)
    } else if a < 10.0 && (v * 10.0 - (v * 10.0).round()).abs() >= 0.05 {
        format!("{:.2}", v)
    } else {
        format!("{:.1}", v)
    }
}

fn fill_rect(pixmap: &mut Pixmap, rect: Rect, color: Rgba, scale: f32) {
    if rect.width <= 0.0 || rect.height <= 0.0 {
        return;
    }
    if let Some(sr) = SkiaRect::from_xywh(
        rect.x * scale,
        rect.y * scale,
        rect.width * scale,
        rect.height * scale,
    ) {
        let mut paint = Paint::default();
        paint.set_color(Color::from_rgba8(color.r, color.g, color.b, color.a));
        pixmap.fill_rect(sr, &paint, Transform::identity(), None);
    }
}

fn fill_circle(pixmap: &mut Pixmap, cx: f32, cy: f32, r: f32, color: Rgba, scale: f32) {
    if let Some(path) = PathBuilder::from_circle(cx * scale, cy * scale, (r * scale).max(1.0)) {
        let mut paint = Paint::default();
        paint.set_color(Color::from_rgba8(color.r, color.g, color.b, color.a));
        paint.anti_alias = true;
        pixmap.fill_path(
            &path,
            &paint,
            FillRule::Winding,
            Transform::identity(),
            None,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_line(
    pixmap: &mut Pixmap,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    color: Rgba,
    width: f32,
    scale: f32,
) {
    let mut pb = PathBuilder::new();
    pb.move_to(x0 * scale, y0 * scale);
    pb.line_to(x1 * scale, y1 * scale);
    if let Some(path) = pb.finish() {
        let mut paint = Paint::default();
        paint.set_color(Color::from_rgba8(color.r, color.g, color.b, color.a));
        let st = SkiaStroke {
            width: (width * scale).max(0.75),
            ..SkiaStroke::default()
        };
        pixmap.stroke_path(&path, &paint, &st, Transform::identity(), None);
    }
}

/// Native editable annotation overlay geometry computed in chart-node coordinates
/// so backends like `.pptx` (whose `<c:chartSpace>` lacks native forecast bands / reference lines)
/// can emit aligned native `<p:sp>` overlays matching the PNG/SVG/PDF chart layout.
#[derive(Debug, Clone)]
pub enum ChartOverlayShape {
    /// Translucent vertical regime band (e.g. "2026–2030E Forecast").
    Band {
        rect: Rect,
        fill: Rgba,
        label: Option<String>,
        label_color: Rgba,
    },
    /// Horizontal reference / threshold rule (e.g. "Current Interconnect Ceiling (1,050 TWh)").
    HLine {
        x0: f32,
        x1: f32,
        y: f32,
        color: Rgba,
        dashed: bool,
        label: Option<String>,
        label_below: bool,
    },
}

/// Shared plot-area edge fractions `(x, y, w, h)` used by BOTH OOXML `<c:manualLayout>`
/// and `compute_chart_annotation_overlays` so PowerPoint's plot frame aligns with
/// native overlay bands and threshold rules to sub-point precision.
pub(crate) fn ooxml_plot_box_fractions(
    rect: Rect,
    title: &str,
    data: &ChartData,
) -> (f32, f32, f32, f32) {
    let has_title = !title.trim().is_empty();
    let show_legend = data.show_legend && data.series.len() > 1;
    let has_y_title = data
        .y_axis_label
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    let top_inset = if has_title { 28.0 } else { 10.0 };
    let bot_inset = if show_legend { 42.0 } else { 24.0 };
    let left_inset = (if has_y_title { 52.0f32 } else { 38.0f32 }).min(rect.width * 0.25);
    let right_inset = 12.0;

    let x_frac = (left_inset / rect.width.max(1.0)).clamp(0.04, 0.35);
    let y_frac = (top_inset / rect.height.max(1.0)).clamp(0.04, 0.35);
    let w_frac = ((rect.width - left_inset - right_inset) / rect.width.max(1.0)).clamp(0.25, 0.92);
    let h_frac = ((rect.height - top_inset - bot_inset) / rect.height.max(1.0)).clamp(0.25, 0.88);
    (x_frac, y_frac, w_frac, h_frac)
}

/// Compute plot-aligned overlay shapes for `ChartData::annotations` (`VerticalBand` and `HorizontalLine`).
pub fn compute_chart_annotation_overlays(
    rect: Rect,
    title: &str,
    kind: ChartKind,
    data: &ChartData,
    theme: &Theme,
) -> Vec<ChartOverlayShape> {
    if data.annotations.is_empty()
        || matches!(
            kind,
            ChartKind::Pie | ChartKind::Doughnut | ChartKind::HorizontalBar
        )
        || rect.width < 60.0
        || rect.height < 40.0
    {
        return Vec::new();
    }
    let (xf, yf, wf, hf) = ooxml_plot_box_fractions(rect, title, data);
    let px = rect.x + rect.width * xf;
    let py = rect.y + rect.height * yf;
    let pw = (rect.width * wf).max(20.0);
    let ph = (rect.height * hf).max(20.0);

    let (min_v, max_v) = compute_value_bounds(data, kind);
    let span = (max_v - min_v).max(1e-6);
    let y_of = |v: f64| -> f32 {
        let t = ((v - min_v) / span).clamp(0.0, 1.0) as f32;
        py + ph * (1.0 - t)
    };
    let n_cats = data.categories.len().max(
        data.series
            .iter()
            .map(|s| s.values.len())
            .max()
            .unwrap_or(0),
    );
    let x_of = |idx: f32| -> f32 {
        if n_cats <= 1 {
            px + pw * 0.5
        } else {
            let step = pw / n_cats as f32;
            px + step * (idx + 0.5)
        }
    };

    let mut out = Vec::new();
    for ann in &data.annotations {
        match ann {
            ChartAnnotation::VerticalBand {
                start_index,
                end_index,
                label,
                color,
            } => {
                if n_cats == 0 {
                    continue;
                }
                let x0 = x_of(*start_index).clamp(px, px + pw);
                let x1 = x_of(*end_index).clamp(px, px + pw);
                let bx0 = x0.min(x1);
                let bw = (x1 - x0).abs().max(8.0).min(px + pw - bx0);
                let fill = color.as_ref().map(|c| c.to_rgba_lossy()).unwrap_or(Rgba {
                    r: 234,
                    g: 217,
                    b: 184,
                    a: 72,
                });
                out.push(ChartOverlayShape::Band {
                    rect: Rect::new(bx0, py, bw, ph),
                    fill,
                    label: label.clone(),
                    label_color: theme.text_muted.to_rgba_lossy(),
                });
            }
            ChartAnnotation::HorizontalLine {
                value,
                label,
                color,
                dashed,
            } => {
                let y = y_of(*value);
                let col = color
                    .as_ref()
                    .map(|c| c.to_rgba_lossy())
                    .unwrap_or_else(|| theme.accent.to_rgba_lossy());
                out.push(ChartOverlayShape::HLine {
                    x0: px,
                    x1: px + pw,
                    y,
                    color: col,
                    dashed: *dashed,
                    label: label.clone(),
                    label_below: (y - py) < 15.0,
                });
            }
        }
    }
    out
}

/// Emit a native, PowerPoint-editable ECMA-376 `<c:chartSpace>` XML document using inline `<c:strLit>`/`<c:numLit>`.
pub fn render_chart_xml(
    title: &str,
    kind: ChartKind,
    data: &ChartData,
    theme: &Theme,
    locale: &str,
) -> Result<Vec<u8>, quick_xml::Error> {
    render_chart_xml_with_layout(title, kind, data, theme, locale, None, None)
}

/// Emit a native ECMA-376 `<c:chartSpace>` XML document. When `external_rel_id` is `Some(rid)`
/// (e.g. `"rId1"` pointing to `../embeddings/Microsoft_Excel_WorksheetN.xlsx`), every series uses
/// `<c:strRef>`/`<c:numRef>` with cached values plus `<c:externalData>` so PowerPoint/Excel/WPS/Calc
/// open the embedded workbook directly on "Edit Data".
pub fn render_chart_xml_with_workbook(
    title: &str,
    kind: ChartKind,
    data: &ChartData,
    theme: &Theme,
    locale: &str,
    external_rel_id: Option<&str>,
) -> Result<Vec<u8>, quick_xml::Error> {
    render_chart_xml_with_layout(title, kind, data, theme, locale, external_rel_id, None)
}

/// Emit a native ECMA-376 `<c:chartSpace>` XML document with optional plot-frame rectangle
/// so `<c:plotArea><c:layout><c:manualLayout>` aligns exactly with native DrawingML overlays.
#[allow(clippy::too_many_arguments)]
pub fn render_chart_xml_with_layout(
    title: &str,
    kind: ChartKind,
    data: &ChartData,
    theme: &Theme,
    locale: &str,
    external_rel_id: Option<&str>,
    frame_rect: Option<Rect>,
) -> Result<Vec<u8>, quick_xml::Error> {
    let use_refs = external_rel_id.is_some();
    let (fg_rgb, _) = theme.text_primary.to_rgba_lossy().to_ooxml_srgb();
    let (muted_rgb, _) = theme.text_muted.to_rgba_lossy().to_ooxml_srgb();
    let (border_rgb, _) = theme.border.to_rgba_lossy().to_ooxml_srgb();
    let font_face = &theme.latin_font;

    let mut w = Writer::new(Cursor::new(Vec::new()));
    w.write_event(Event::Decl(BytesDecl::new(
        "1.0",
        Some("UTF-8"),
        Some("yes"),
    )))?;

    let mut root = BytesStart::new("c:chartSpace");
    root.push_attribute(("xmlns:c", NS_C));
    root.push_attribute(("xmlns:a", NS_A));
    root.push_attribute(("xmlns:r", NS_R));
    w.write_event(Event::Start(root))?;

    if use_refs {
        write_val_empty(&mut w, "c:date1904", "0")?;
    }
    write_val_empty(&mut w, "c:lang", locale)?;
    write_val_empty(&mut w, "c:roundedCorners", "0")?;
    w.write_event(Event::Start(BytesStart::new("c:chart")))?;

    if !title.is_empty() {
        let title_sz = frame_rect
            .map(|r| {
                let by_w = (r.width / 28.0).clamp(9.0, 11.0);
                let chars = title.chars().count().max(16) as f32;
                let by_len = (r.width * 0.92) / (chars * 0.56);
                let pt = by_w.min(by_len).clamp(8.2, 11.0);
                ((pt * 100.0).round() as u32).to_string()
            })
            .unwrap_or_else(|| "1050".to_string());
        w.write_event(Event::Start(BytesStart::new("c:title")))?;
        w.write_event(Event::Start(BytesStart::new("c:tx")))?;
        w.write_event(Event::Start(BytesStart::new("c:rich")))?;
        w.write_event(Event::Empty(BytesStart::new("a:bodyPr")))?;
        w.write_event(Event::Empty(BytesStart::new("a:lstStyle")))?;
        w.write_event(Event::Start(BytesStart::new("a:p")))?;
        w.write_event(Event::Start(BytesStart::new("a:r")))?;
        let mut rpr = BytesStart::new("a:rPr");
        rpr.push_attribute(("lang", locale));
        rpr.push_attribute(("sz", title_sz.as_str()));
        rpr.push_attribute(("b", "1"));
        w.write_event(Event::Start(rpr))?;
        w.write_event(Event::Start(BytesStart::new("a:solidFill")))?;
        write_val_empty(&mut w, "a:srgbClr", &fg_rgb)?;
        w.write_event(Event::End(BytesEnd::new("a:solidFill")))?;
        let mut lat = BytesStart::new("a:latin");
        lat.push_attribute(("typeface", font_face.as_str()));
        w.write_event(Event::Empty(lat))?;
        w.write_event(Event::End(BytesEnd::new("a:rPr")))?;
        w.write_event(Event::Start(BytesStart::new("a:t")))?;
        w.write_event(Event::Text(BytesText::new(&sanitize_xml_text(title))))?;
        w.write_event(Event::End(BytesEnd::new("a:t")))?;
        w.write_event(Event::End(BytesEnd::new("a:r")))?;
        w.write_event(Event::End(BytesEnd::new("a:p")))?;
        w.write_event(Event::End(BytesEnd::new("c:rich")))?;
        w.write_event(Event::End(BytesEnd::new("c:tx")))?;
        write_val_empty(&mut w, "c:overlay", "0")?;
        w.write_event(Event::End(BytesEnd::new("c:title")))?;
        write_val_empty(&mut w, "c:autoTitleDeleted", "0")?;
    } else {
        write_val_empty(&mut w, "c:autoTitleDeleted", "1")?;
    }

    let is_radial = matches!(kind, ChartKind::Pie | ChartKind::Doughnut);
    let is_scatter = kind == ChartKind::Scatter;
    let is_hbar = kind == ChartKind::HorizontalBar;

    w.write_event(Event::Start(BytesStart::new("c:plotArea")))?;
    if let Some(r) = frame_rect
        && !is_radial
        && !is_hbar
        && !data.annotations.is_empty()
        && r.width >= 60.0
        && r.height >= 40.0
    {
        let (xf, yf, wf, hf) = ooxml_plot_box_fractions(r, title, data);
        w.write_event(Event::Start(BytesStart::new("c:layout")))?;
        w.write_event(Event::Start(BytesStart::new("c:manualLayout")))?;
        write_val_empty(&mut w, "c:layoutTarget", "inner")?;
        write_val_empty(&mut w, "c:xMode", "edge")?;
        write_val_empty(&mut w, "c:yMode", "edge")?;
        let xs = format!("{xf:.5}");
        let ys = format!("{yf:.5}");
        let ws = format!("{wf:.5}");
        let hs = format!("{hf:.5}");
        write_val_empty(&mut w, "c:x", &xs)?;
        write_val_empty(&mut w, "c:y", &ys)?;
        write_val_empty(&mut w, "c:w", &ws)?;
        write_val_empty(&mut w, "c:h", &hs)?;
        w.write_event(Event::End(BytesEnd::new("c:manualLayout")))?;
        w.write_event(Event::End(BytesEnd::new("c:layout")))?;
    } else {
        w.write_event(Event::Empty(BytesStart::new("c:layout")))?;
    }

    match kind {
        ChartKind::Bar | ChartKind::HorizontalBar | ChartKind::Combo => {
            let bar_count = combo_bar_count(kind, data.series.len());
            let highlight_first_point =
                is_hbar && bar_count == 1 && data.series.first().is_some_and(|s| s.color.is_none());
            w.write_event(Event::Start(BytesStart::new("c:barChart")))?;
            write_val_empty(&mut w, "c:barDir", if is_hbar { "bar" } else { "col" })?;
            write_val_empty(
                &mut w,
                "c:grouping",
                if data.stacked { "stacked" } else { "clustered" },
            )?;
            write_val_empty(&mut w, "c:varyColors", "0")?;
            for (si, ser) in data.series[..bar_count].iter().enumerate() {
                write_cartesian_series(
                    &mut w,
                    si,
                    ser,
                    &data.categories,
                    theme,
                    SeriesGeom::Bar {
                        highlight_first_point,
                    },
                    false,
                    None,
                    use_refs,
                )?;
            }
            write_dlbls(
                &mut w,
                data.show_values,
                false,
                if is_hbar && data.show_values {
                    Some("outEnd")
                } else {
                    None
                },
                &fg_rgb,
                font_face,
                locale,
            )?;
            write_val_empty(&mut w, "c:gapWidth", "80")?;
            if data.stacked {
                write_val_empty(&mut w, "c:overlap", "100")?;
            }
            write_val_empty(&mut w, "c:axId", "1")?;
            write_val_empty(&mut w, "c:axId", "2")?;
            w.write_event(Event::End(BytesEnd::new("c:barChart")))?;

            if bar_count < data.series.len() {
                w.write_event(Event::Start(BytesStart::new("c:lineChart")))?;
                write_val_empty(&mut w, "c:grouping", "standard")?;
                write_val_empty(&mut w, "c:varyColors", "0")?;
                for (offset, ser) in data.series[bar_count..].iter().enumerate() {
                    let si = bar_count + offset;
                    write_cartesian_series(
                        &mut w,
                        si,
                        ser,
                        &data.categories,
                        theme,
                        SeriesGeom::Line,
                        data.smooth,
                        data.show_markers,
                        use_refs,
                    )?;
                }
                write_dlbls(
                    &mut w,
                    data.show_values,
                    false,
                    None,
                    &fg_rgb,
                    font_face,
                    locale,
                )?;
                write_val_empty(&mut w, "c:axId", "1")?;
                write_val_empty(&mut w, "c:axId", "2")?;
                w.write_event(Event::End(BytesEnd::new("c:lineChart")))?;
            }
        }
        ChartKind::Line => {
            w.write_event(Event::Start(BytesStart::new("c:lineChart")))?;
            write_val_empty(
                &mut w,
                "c:grouping",
                if data.stacked { "stacked" } else { "standard" },
            )?;
            write_val_empty(&mut w, "c:varyColors", "0")?;
            for (si, ser) in data.series.iter().enumerate() {
                write_cartesian_series(
                    &mut w,
                    si,
                    ser,
                    &data.categories,
                    theme,
                    SeriesGeom::Line,
                    data.smooth,
                    data.show_markers,
                    use_refs,
                )?;
            }
            write_dlbls(
                &mut w,
                data.show_values,
                false,
                None,
                &fg_rgb,
                font_face,
                locale,
            )?;
            write_val_empty(&mut w, "c:axId", "1")?;
            write_val_empty(&mut w, "c:axId", "2")?;
            w.write_event(Event::End(BytesEnd::new("c:lineChart")))?;
        }
        ChartKind::Area => {
            w.write_event(Event::Start(BytesStart::new("c:areaChart")))?;
            write_val_empty(
                &mut w,
                "c:grouping",
                if data.stacked { "stacked" } else { "standard" },
            )?;
            write_val_empty(&mut w, "c:varyColors", "0")?;
            for (si, ser) in data.series.iter().enumerate() {
                write_cartesian_series(
                    &mut w,
                    si,
                    ser,
                    &data.categories,
                    theme,
                    SeriesGeom::Area {
                        stacked: data.stacked,
                    },
                    false,
                    None,
                    use_refs,
                )?;
            }
            write_dlbls(
                &mut w,
                data.show_values,
                false,
                None,
                &fg_rgb,
                font_face,
                locale,
            )?;
            write_val_empty(&mut w, "c:axId", "1")?;
            write_val_empty(&mut w, "c:axId", "2")?;
            w.write_event(Event::End(BytesEnd::new("c:areaChart")))?;
        }
        ChartKind::Pie | ChartKind::Doughnut => {
            let tag = if kind == ChartKind::Pie {
                "c:pieChart"
            } else {
                "c:doughnutChart"
            };
            w.write_event(Event::Start(BytesStart::new(tag)))?;
            write_val_empty(&mut w, "c:varyColors", "1")?;
            if let Some(ser) = data.series.first() {
                w.write_event(Event::Start(BytesStart::new("c:ser")))?;
                write_val_empty(&mut w, "c:idx", "0")?;
                write_val_empty(&mut w, "c:order", "0")?;
                let tx_ref = use_refs.then(|| "Sheet1!$B$1".to_string());
                write_ser_tx(&mut w, &ser.name, tx_ref.as_deref())?;
                for i in 0..ser.values.len() {
                    let (rgb, _) = series_color(i, None, theme).to_ooxml_srgb();
                    w.write_event(Event::Start(BytesStart::new("c:dPt")))?;
                    let is = i.to_string();
                    write_val_empty(&mut w, "c:idx", &is)?;
                    w.write_event(Event::Start(BytesStart::new("c:spPr")))?;
                    w.write_event(Event::Start(BytesStart::new("a:solidFill")))?;
                    write_val_empty(&mut w, "a:srgbClr", &rgb)?;
                    w.write_event(Event::End(BytesEnd::new("a:solidFill")))?;
                    w.write_event(Event::End(BytesEnd::new("c:spPr")))?;
                    w.write_event(Event::End(BytesEnd::new("c:dPt")))?;
                }
                write_cat_data(&mut w, &data.categories, use_refs)?;
                let val_ref = (use_refs && !ser.values.is_empty())
                    .then(|| format!("Sheet1!$B$2:$B${}", ser.values.len() + 1));
                write_num_data(&mut w, "c:val", &ser.values, val_ref.as_deref())?;
                w.write_event(Event::End(BytesEnd::new("c:ser")))?;
            }
            write_dlbls(
                &mut w,
                false,
                data.show_values,
                None,
                &fg_rgb,
                font_face,
                locale,
            )?;
            if kind == ChartKind::Doughnut {
                write_val_empty(&mut w, "c:holeSize", "55")?;
            }
            w.write_event(Event::End(BytesEnd::new(tag)))?;
        }
        ChartKind::Scatter => {
            w.write_event(Event::Start(BytesStart::new("c:scatterChart")))?;
            write_val_empty(&mut w, "c:scatterStyle", "marker")?;
            write_val_empty(&mut w, "c:varyColors", "0")?;
            for (si, ser) in data.series.iter().enumerate() {
                let (rgb, _) = series_color(si, ser.color.as_ref(), theme).to_ooxml_srgb();
                let is = si.to_string();
                w.write_event(Event::Start(BytesStart::new("c:ser")))?;
                write_val_empty(&mut w, "c:idx", &is)?;
                write_val_empty(&mut w, "c:order", &is)?;
                let col = excel_col_name(si + 1);
                let tx_ref = use_refs.then(|| format!("Sheet1!${col}$1"));
                write_ser_tx(&mut w, &ser.name, tx_ref.as_deref())?;
                w.write_event(Event::Start(BytesStart::new("c:spPr")))?;
                w.write_event(Event::Start(BytesStart::new("a:ln")))?;
                w.write_event(Event::Empty(BytesStart::new("a:noFill")))?;
                w.write_event(Event::End(BytesEnd::new("a:ln")))?;
                w.write_event(Event::End(BytesEnd::new("c:spPr")))?;
                w.write_event(Event::Start(BytesStart::new("c:marker")))?;
                write_val_empty(&mut w, "c:symbol", "circle")?;
                write_val_empty(&mut w, "c:size", "6")?;
                w.write_event(Event::Start(BytesStart::new("c:spPr")))?;
                w.write_event(Event::Start(BytesStart::new("a:solidFill")))?;
                write_val_empty(&mut w, "a:srgbClr", &rgb)?;
                w.write_event(Event::End(BytesEnd::new("a:solidFill")))?;
                w.write_event(Event::End(BytesEnd::new("c:spPr")))?;
                w.write_event(Event::End(BytesEnd::new("c:marker")))?;
                let xs: Vec<f64> = (1..=ser.values.len()).map(|k| k as f64).collect();
                let x_ref = (use_refs && !xs.is_empty())
                    .then(|| format!("Sheet1!$A$2:$A${}", xs.len() + 1));
                let y_ref = (use_refs && !ser.values.is_empty())
                    .then(|| format!("Sheet1!${col}$2:${col}${}", ser.values.len() + 1));
                write_num_data(&mut w, "c:xVal", &xs, x_ref.as_deref())?;
                write_num_data(&mut w, "c:yVal", &ser.values, y_ref.as_deref())?;
                w.write_event(Event::End(BytesEnd::new("c:ser")))?;
            }
            write_dlbls(
                &mut w,
                data.show_values,
                false,
                None,
                &fg_rgb,
                font_face,
                locale,
            )?;
            write_val_empty(&mut w, "c:axId", "1")?;
            write_val_empty(&mut w, "c:axId", "2")?;
            w.write_event(Event::End(BytesEnd::new("c:scatterChart")))?;
        }
    }

    if !is_radial {
        // Lock explicit min/max when annotations include a HorizontalLine so PowerPoint's
        // auto-scaled Y axis matches `compute_chart_annotation_overlays` identically.
        let lock_bounds = data
            .annotations
            .iter()
            .any(|a| matches!(a, ChartAnnotation::HorizontalLine { .. }));
        let (eff_ymin, eff_ymax) = if lock_bounds {
            let (lo, hi) = compute_value_bounds(data, kind);
            (Some(lo), Some(hi))
        } else {
            (data.y_min, data.y_max)
        };
        if is_scatter {
            write_val_ax(
                &mut w,
                "1",
                "b",
                "2",
                false,
                false,
                None,
                None,
                None,
                &muted_rgb,
                &border_rgb,
                font_face,
                locale,
            )?;
            write_val_ax(
                &mut w,
                "2",
                "l",
                "1",
                true,
                false,
                data.y_axis_label.as_deref(),
                eff_ymin,
                eff_ymax,
                &muted_rgb,
                &border_rgb,
                font_face,
                locale,
            )?;
        } else if is_hbar {
            // Reversed category axis (`maxMin`) places item 0 at top while keeping `catAx` at `val = 0`
            // (left edge, `crosses="autoZero"`), and `valAx` crosses at `catAx` max (bottom edge).
            write_cat_ax(
                &mut w,
                "1",
                "l",
                "2",
                true,
                &muted_rgb,
                &border_rgb,
                font_face,
                locale,
            )?;
            write_val_ax(
                &mut w,
                "2",
                "b",
                "1",
                true,
                true,
                data.y_axis_label.as_deref(),
                eff_ymin,
                eff_ymax,
                &muted_rgb,
                &border_rgb,
                font_face,
                locale,
            )?;
        } else {
            write_cat_ax(
                &mut w,
                "1",
                "b",
                "2",
                false,
                &muted_rgb,
                &border_rgb,
                font_face,
                locale,
            )?;
            write_val_ax(
                &mut w,
                "2",
                "l",
                "1",
                true,
                false,
                data.y_axis_label.as_deref(),
                eff_ymin,
                eff_ymax,
                &muted_rgb,
                &border_rgb,
                font_face,
                locale,
            )?;
        }
    }

    // Transparent plotArea (no automatic PowerPoint box outline/fill).
    write_transparent_sppr(&mut w)?;
    w.write_event(Event::End(BytesEnd::new("c:plotArea")))?;

    if data.show_legend && (data.series.len() > 1 || is_radial) {
        w.write_event(Event::Start(BytesStart::new("c:legend")))?;
        write_val_empty(&mut w, "c:legendPos", "b")?;
        write_val_empty(&mut w, "c:overlay", "0")?;
        write_chart_txpr(&mut w, 800, false, &muted_rgb, font_face, locale)?;
        w.write_event(Event::End(BytesEnd::new("c:legend")))?;
    }

    write_val_empty(&mut w, "c:plotVisOnly", "1")?;
    write_val_empty(&mut w, "c:dispBlanksAs", "gap")?;
    w.write_event(Event::End(BytesEnd::new("c:chart")))?;
    // Transparent chartSpace so slide/card background and behind-chart bands show cleanly through.
    write_transparent_sppr(&mut w)?;
    if let Some(rid) = external_rel_id {
        let mut ext = BytesStart::new("c:externalData");
        ext.push_attribute(("r:id", rid));
        w.write_event(Event::Start(ext))?;
        write_val_empty(&mut w, "c:autoUpdate", "0")?;
        w.write_event(Event::End(BytesEnd::new("c:externalData")))?;
    }
    w.write_event(Event::End(BytesEnd::new("c:chartSpace")))?;
    Ok(w.into_inner().into_inner())
}

#[derive(Clone, Copy)]
enum SeriesGeom {
    Bar { highlight_first_point: bool },
    Line,
    Area { stacked: bool },
}

#[allow(clippy::too_many_arguments)]
fn write_cartesian_series<W: std::io::Write>(
    w: &mut Writer<W>,
    idx: usize,
    ser: &crate::ir::ChartSeries,
    categories: &[String],
    theme: &Theme,
    geom: SeriesGeom,
    smooth: bool,
    show_markers: Option<bool>,
    use_refs: bool,
) -> Result<(), quick_xml::Error> {
    let is = idx.to_string();
    let col = excel_col_name(idx + 1);
    let (rgb, _) = series_color(idx, ser.color.as_ref(), theme).to_ooxml_srgb();
    w.write_event(Event::Start(BytesStart::new("c:ser")))?;
    write_val_empty(w, "c:idx", &is)?;
    write_val_empty(w, "c:order", &is)?;
    let tx_ref = use_refs.then(|| format!("Sheet1!${col}$1"));
    write_ser_tx(w, &ser.name, tx_ref.as_deref())?;
    w.write_event(Event::Start(BytesStart::new("c:spPr")))?;
    match geom {
        SeriesGeom::Line => {
            let mut ln = BytesStart::new("a:ln");
            ln.push_attribute(("w", "25400"));
            w.write_event(Event::Start(ln))?;
            w.write_event(Event::Start(BytesStart::new("a:solidFill")))?;
            write_val_empty(w, "a:srgbClr", &rgb)?;
            w.write_event(Event::End(BytesEnd::new("a:solidFill")))?;
            if ser.dashed {
                write_val_empty(w, "a:prstDash", "dash")?;
            }
            w.write_event(Event::End(BytesEnd::new("a:ln")))?;
        }
        SeriesGeom::Area { stacked } => {
            w.write_event(Event::Start(BytesStart::new("a:solidFill")))?;
            let mut clr = BytesStart::new("a:srgbClr");
            clr.push_attribute(("val", rgb.as_str()));
            if stacked {
                w.write_event(Event::Empty(clr))?;
            } else {
                w.write_event(Event::Start(clr))?;
                write_val_empty(w, "a:alpha", "26000")?;
                w.write_event(Event::End(BytesEnd::new("a:srgbClr")))?;
            }
            w.write_event(Event::End(BytesEnd::new("a:solidFill")))?;
            let mut ln = BytesStart::new("a:ln");
            ln.push_attribute(("w", "22225"));
            w.write_event(Event::Start(ln))?;
            w.write_event(Event::Start(BytesStart::new("a:solidFill")))?;
            write_val_empty(w, "a:srgbClr", &rgb)?;
            w.write_event(Event::End(BytesEnd::new("a:solidFill")))?;
            if ser.dashed {
                write_val_empty(w, "a:prstDash", "dash")?;
            }
            w.write_event(Event::End(BytesEnd::new("a:ln")))?;
        }
        SeriesGeom::Bar { .. } => {
            w.write_event(Event::Start(BytesStart::new("a:solidFill")))?;
            write_val_empty(w, "a:srgbClr", &rgb)?;
            w.write_event(Event::End(BytesEnd::new("a:solidFill")))?;
        }
    }
    w.write_event(Event::End(BytesEnd::new("c:spPr")))?;
    if let SeriesGeom::Bar {
        highlight_first_point,
    } = geom
    {
        write_val_empty(w, "c:invertIfNegative", "0")?;
        if highlight_first_point {
            let (accent_rgb, _) = theme.accent.to_rgba_lossy().to_ooxml_srgb();
            let (muted_rgb, _) = theme.text_muted.to_rgba_lossy().to_ooxml_srgb();
            for pi in 0..ser.values.len() {
                let pis = pi.to_string();
                w.write_event(Event::Start(BytesStart::new("c:dPt")))?;
                write_val_empty(w, "c:idx", &pis)?;
                w.write_event(Event::Start(BytesStart::new("c:spPr")))?;
                w.write_event(Event::Start(BytesStart::new("a:solidFill")))?;
                if pi == 0 {
                    write_val_empty(w, "a:srgbClr", &accent_rgb)?;
                } else {
                    let mut clr = BytesStart::new("a:srgbClr");
                    clr.push_attribute(("val", muted_rgb.as_str()));
                    w.write_event(Event::Start(clr))?;
                    write_val_empty(w, "a:alpha", "52000")?;
                    w.write_event(Event::End(BytesEnd::new("a:srgbClr")))?;
                }
                w.write_event(Event::End(BytesEnd::new("a:solidFill")))?;
                w.write_event(Event::End(BytesEnd::new("c:spPr")))?;
                w.write_event(Event::End(BytesEnd::new("c:dPt")))?;
            }
        }
    }
    if matches!(geom, SeriesGeom::Line) {
        let draw_m = show_markers.unwrap_or(!smooth);
        w.write_event(Event::Start(BytesStart::new("c:marker")))?;
        if draw_m {
            write_val_empty(w, "c:symbol", "circle")?;
            write_val_empty(w, "c:size", "5")?;
            w.write_event(Event::Start(BytesStart::new("c:spPr")))?;
            w.write_event(Event::Start(BytesStart::new("a:solidFill")))?;
            write_val_empty(w, "a:srgbClr", &rgb)?;
            w.write_event(Event::End(BytesEnd::new("a:solidFill")))?;
            w.write_event(Event::Start(BytesStart::new("a:ln")))?;
            w.write_event(Event::Empty(BytesStart::new("a:noFill")))?;
            w.write_event(Event::End(BytesEnd::new("a:ln")))?;
            w.write_event(Event::End(BytesEnd::new("c:spPr")))?;
        } else {
            write_val_empty(w, "c:symbol", "none")?;
        }
        w.write_event(Event::End(BytesEnd::new("c:marker")))?;
    }
    if !ser.error_low.is_empty()
        && ser.error_low.len() == ser.values.len()
        && ser.error_high.len() == ser.values.len()
    {
        let plus: Vec<f64> = ser
            .values
            .iter()
            .zip(ser.error_high.iter())
            .map(|(&v, &hi)| (hi - v).max(0.0))
            .collect();
        let minus: Vec<f64> = ser
            .values
            .iter()
            .zip(ser.error_low.iter())
            .map(|(&v, &lo)| (v - lo).max(0.0))
            .collect();
        w.write_event(Event::Start(BytesStart::new("c:errBars")))?;
        write_val_empty(w, "c:errBarType", "both")?;
        write_val_empty(w, "c:errValType", "cust")?;
        write_val_empty(w, "c:noEndCap", "0")?;
        write_num_data(w, "c:plus", &plus, None)?;
        write_num_data(w, "c:minus", &minus, None)?;
        w.write_event(Event::Start(BytesStart::new("c:spPr")))?;
        let mut ln = BytesStart::new("a:ln");
        ln.push_attribute(("w", "9525"));
        w.write_event(Event::Start(ln))?;
        w.write_event(Event::Start(BytesStart::new("a:solidFill")))?;
        write_val_empty(w, "a:srgbClr", &rgb)?;
        w.write_event(Event::End(BytesEnd::new("a:solidFill")))?;
        w.write_event(Event::End(BytesEnd::new("a:ln")))?;
        w.write_event(Event::End(BytesEnd::new("c:spPr")))?;
        w.write_event(Event::End(BytesEnd::new("c:errBars")))?;
    }
    if !categories.is_empty() {
        write_cat_data(w, categories, use_refs)?;
    }
    let val_ref = (use_refs && !ser.values.is_empty())
        .then(|| format!("Sheet1!${col}$2:${col}${}", ser.values.len() + 1));
    write_num_data(w, "c:val", &ser.values, val_ref.as_deref())?;
    if matches!(geom, SeriesGeom::Line) {
        write_val_empty(w, "c:smooth", if smooth { "1" } else { "0" })?;
    }
    w.write_event(Event::End(BytesEnd::new("c:ser")))?;
    Ok(())
}

fn write_ser_tx<W: std::io::Write>(
    w: &mut Writer<W>,
    name: &str,
    formula: Option<&str>,
) -> Result<(), quick_xml::Error> {
    w.write_event(Event::Start(BytesStart::new("c:tx")))?;
    if let Some(f) = formula {
        w.write_event(Event::Start(BytesStart::new("c:strRef")))?;
        w.write_event(Event::Start(BytesStart::new("c:f")))?;
        w.write_event(Event::Text(BytesText::new(f)))?;
        w.write_event(Event::End(BytesEnd::new("c:f")))?;
        w.write_event(Event::Start(BytesStart::new("c:strCache")))?;
        write_val_empty(w, "c:ptCount", "1")?;
        let mut pt = BytesStart::new("c:pt");
        pt.push_attribute(("idx", "0"));
        w.write_event(Event::Start(pt))?;
        w.write_event(Event::Start(BytesStart::new("c:v")))?;
        w.write_event(Event::Text(BytesText::new(&sanitize_xml_text(name))))?;
        w.write_event(Event::End(BytesEnd::new("c:v")))?;
        w.write_event(Event::End(BytesEnd::new("c:pt")))?;
        w.write_event(Event::End(BytesEnd::new("c:strCache")))?;
        w.write_event(Event::End(BytesEnd::new("c:strRef")))?;
    } else {
        w.write_event(Event::Start(BytesStart::new("c:v")))?;
        w.write_event(Event::Text(BytesText::new(&sanitize_xml_text(name))))?;
        w.write_event(Event::End(BytesEnd::new("c:v")))?;
    }
    w.write_event(Event::End(BytesEnd::new("c:tx")))?;
    Ok(())
}

fn write_cat_data<W: std::io::Write>(
    w: &mut Writer<W>,
    cats: &[String],
    use_refs: bool,
) -> Result<(), quick_xml::Error> {
    w.write_event(Event::Start(BytesStart::new("c:cat")))?;
    let inner_tag = if use_refs && !cats.is_empty() {
        w.write_event(Event::Start(BytesStart::new("c:strRef")))?;
        w.write_event(Event::Start(BytesStart::new("c:f")))?;
        let f = format!("Sheet1!$A$2:$A${}", cats.len() + 1);
        w.write_event(Event::Text(BytesText::new(&f)))?;
        w.write_event(Event::End(BytesEnd::new("c:f")))?;
        "c:strCache"
    } else {
        "c:strLit"
    };
    w.write_event(Event::Start(BytesStart::new(inner_tag)))?;
    let cnt = cats.len().to_string();
    write_val_empty(w, "c:ptCount", &cnt)?;
    for (i, c) in cats.iter().enumerate() {
        let mut pt = BytesStart::new("c:pt");
        let is = i.to_string();
        pt.push_attribute(("idx", is.as_str()));
        w.write_event(Event::Start(pt))?;
        w.write_event(Event::Start(BytesStart::new("c:v")))?;
        w.write_event(Event::Text(BytesText::new(&sanitize_xml_text(c))))?;
        w.write_event(Event::End(BytesEnd::new("c:v")))?;
        w.write_event(Event::End(BytesEnd::new("c:pt")))?;
    }
    w.write_event(Event::End(BytesEnd::new(inner_tag)))?;
    if inner_tag == "c:strCache" {
        w.write_event(Event::End(BytesEnd::new("c:strRef")))?;
    }
    w.write_event(Event::End(BytesEnd::new("c:cat")))?;
    Ok(())
}

fn write_num_data<W: std::io::Write>(
    w: &mut Writer<W>,
    outer: &str,
    vals: &[f64],
    formula: Option<&str>,
) -> Result<(), quick_xml::Error> {
    w.write_event(Event::Start(BytesStart::new(outer)))?;
    let inner_tag = if let Some(f) = formula
        && !vals.is_empty()
    {
        w.write_event(Event::Start(BytesStart::new("c:numRef")))?;
        w.write_event(Event::Start(BytesStart::new("c:f")))?;
        w.write_event(Event::Text(BytesText::new(f)))?;
        w.write_event(Event::End(BytesEnd::new("c:f")))?;
        "c:numCache"
    } else {
        "c:numLit"
    };
    w.write_event(Event::Start(BytesStart::new(inner_tag)))?;
    w.write_event(Event::Start(BytesStart::new("c:formatCode")))?;
    w.write_event(Event::Text(BytesText::new("General")))?;
    w.write_event(Event::End(BytesEnd::new("c:formatCode")))?;
    let cnt = vals.len().to_string();
    write_val_empty(w, "c:ptCount", &cnt)?;
    for (i, &v) in vals.iter().enumerate() {
        let mut pt = BytesStart::new("c:pt");
        let is = i.to_string();
        pt.push_attribute(("idx", is.as_str()));
        w.write_event(Event::Start(pt))?;
        w.write_event(Event::Start(BytesStart::new("c:v")))?;
        let vs = if v.is_finite() {
            v.to_string()
        } else {
            "0".to_string()
        };
        w.write_event(Event::Text(BytesText::new(&vs)))?;
        w.write_event(Event::End(BytesEnd::new("c:v")))?;
        w.write_event(Event::End(BytesEnd::new("c:pt")))?;
    }
    w.write_event(Event::End(BytesEnd::new(inner_tag)))?;
    if inner_tag == "c:numCache" {
        w.write_event(Event::End(BytesEnd::new("c:numRef")))?;
    }
    w.write_event(Event::End(BytesEnd::new(outer)))?;
    Ok(())
}

fn excel_col_name(mut col: usize) -> String {
    let mut out = Vec::new();
    loop {
        out.push((b'A' + (col % 26) as u8) as char);
        if col < 26 {
            break;
        }
        col = col / 26 - 1;
    }
    out.into_iter().rev().collect()
}

/// Build a minimal, valid OOXML `.xlsx` workbook (`Sheet1`) backing a native PPTX chart
/// so PowerPoint/Excel/WPS/LibreOffice can edit the underlying data table directly.
/// All strings are stored as literal `sharedStrings` entries (`t="s"`, never formulas).
pub fn build_chart_xlsx(
    kind: ChartKind,
    data: &ChartData,
) -> Result<Vec<u8>, zip::result::ZipError> {
    build_chart_xlsx_with_sheet(kind, data, "Sheet1")
}

/// Build an OOXML `.xlsx` workbook using a custom worksheet tab name (preserving existing chart `<c:f>` formulas).
pub fn build_chart_xlsx_with_sheet(
    kind: ChartKind,
    data: &ChartData,
    sheet_name: &str,
) -> Result<Vec<u8>, zip::result::ZipError> {
    let map_xml = zip::result::ZipError::Io;
    let active_series = if matches!(kind, ChartKind::Pie | ChartKind::Doughnut) {
        &data.series[..data.series.len().min(1)]
    } else {
        &data.series[..]
    };
    let is_scatter = kind == ChartKind::Scatter;
    let n_rows = data.categories.len().max(
        active_series
            .iter()
            .map(|s| s.values.len())
            .max()
            .unwrap_or(0),
    );

    let mut sst_index: HashMap<String, usize> = HashMap::new();
    let mut sst_items: Vec<String> = Vec::new();
    let mut sst_total: usize = 0;
    let mut intern = |raw: &str| -> usize {
        let clean = sanitize_xml_text(raw).into_owned();
        sst_total += 1;
        if let Some(&id) = sst_index.get(&clean) {
            id
        } else {
            let id = sst_items.len();
            sst_index.insert(clean.clone(), id);
            sst_items.push(clean);
            id
        }
    };

    // Build xl/worksheets/sheet1.xml.
    let mut sw = Writer::new(Cursor::new(Vec::new()));
    sw.write_event(Event::Decl(BytesDecl::new(
        "1.0",
        Some("UTF-8"),
        Some("yes"),
    )))
    .map_err(map_xml)?;
    let mut ws = BytesStart::new("worksheet");
    ws.push_attribute((
        "xmlns",
        "http://schemas.openxmlformats.org/spreadsheetml/2006/main",
    ));
    ws.push_attribute(("xmlns:r", NS_R));
    sw.write_event(Event::Start(ws)).map_err(map_xml)?;

    let last_col = excel_col_name(active_series.len().max(1));
    let last_row = n_rows + 1;
    let dim_ref = format!("A1:{last_col}{last_row}");
    let mut dim = BytesStart::new("dimension");
    dim.push_attribute(("ref", dim_ref.as_str()));
    sw.write_event(Event::Empty(dim)).map_err(map_xml)?;

    sw.write_event(Event::Start(BytesStart::new("sheetViews")))
        .map_err(map_xml)?;
    let mut sv = BytesStart::new("sheetView");
    sv.push_attribute(("tabSelected", "1"));
    sv.push_attribute(("workbookViewId", "0"));
    sw.write_event(Event::Empty(sv)).map_err(map_xml)?;
    sw.write_event(Event::End(BytesEnd::new("sheetViews")))
        .map_err(map_xml)?;

    let mut sfp = BytesStart::new("sheetFormatPr");
    sfp.push_attribute(("defaultRowHeight", "15"));
    sw.write_event(Event::Empty(sfp)).map_err(map_xml)?;

    sw.write_event(Event::Start(BytesStart::new("sheetData")))
        .map_err(map_xml)?;

    // Header row (row 1): optional "X" in A1 for scatter, series names in B1..
    let mut r1 = BytesStart::new("row");
    r1.push_attribute(("r", "1"));
    sw.write_event(Event::Start(r1)).map_err(map_xml)?;
    if is_scatter {
        let sid = intern("X");
        write_xlsx_str_cell(&mut sw, "A1", sid).map_err(map_xml)?;
    }
    for (si, ser) in active_series.iter().enumerate() {
        let cell_ref = format!("{}1", excel_col_name(si + 1));
        let sid = intern(&ser.name);
        write_xlsx_str_cell(&mut sw, &cell_ref, sid).map_err(map_xml)?;
    }
    sw.write_event(Event::End(BytesEnd::new("row")))
        .map_err(map_xml)?;

    // Data rows (row 2..=n_rows+1).
    for i in 0..n_rows {
        let rnum = i + 2;
        let rs = rnum.to_string();
        let mut row = BytesStart::new("row");
        row.push_attribute(("r", rs.as_str()));
        sw.write_event(Event::Start(row)).map_err(map_xml)?;
        let a_ref = format!("A{rnum}");
        if is_scatter {
            write_xlsx_num_cell(&mut sw, &a_ref, (i + 1) as f64).map_err(map_xml)?;
        } else {
            let fallback = (i + 1).to_string();
            let cat = data
                .categories
                .get(i)
                .map(String::as_str)
                .unwrap_or(&fallback);
            let sid = intern(cat);
            write_xlsx_str_cell(&mut sw, &a_ref, sid).map_err(map_xml)?;
        }
        for (si, ser) in active_series.iter().enumerate() {
            if let Some(&v) = ser.values.get(i) {
                let cell_ref = format!("{}{rnum}", excel_col_name(si + 1));
                write_xlsx_num_cell(&mut sw, &cell_ref, v).map_err(map_xml)?;
            }
        }
        sw.write_event(Event::End(BytesEnd::new("row")))
            .map_err(map_xml)?;
    }

    sw.write_event(Event::End(BytesEnd::new("sheetData")))
        .map_err(map_xml)?;
    sw.write_event(Event::End(BytesEnd::new("worksheet")))
        .map_err(map_xml)?;
    let sheet_xml = sw.into_inner().into_inner();

    // Build xl/sharedStrings.xml.
    let mut tw = Writer::new(Cursor::new(Vec::new()));
    tw.write_event(Event::Decl(BytesDecl::new(
        "1.0",
        Some("UTF-8"),
        Some("yes"),
    )))
    .map_err(map_xml)?;
    let mut sst = BytesStart::new("sst");
    let total_s = sst_total.to_string();
    let uniq_s = sst_items.len().to_string();
    sst.push_attribute((
        "xmlns",
        "http://schemas.openxmlformats.org/spreadsheetml/2006/main",
    ));
    sst.push_attribute(("count", total_s.as_str()));
    sst.push_attribute(("uniqueCount", uniq_s.as_str()));
    tw.write_event(Event::Start(sst)).map_err(map_xml)?;
    for item in &sst_items {
        tw.write_event(Event::Start(BytesStart::new("si")))
            .map_err(map_xml)?;
        let mut t = BytesStart::new("t");
        if item.starts_with(char::is_whitespace) || item.ends_with(char::is_whitespace) {
            t.push_attribute(("xml:space", "preserve"));
        }
        tw.write_event(Event::Start(t)).map_err(map_xml)?;
        tw.write_event(Event::Text(BytesText::new(item)))
            .map_err(map_xml)?;
        tw.write_event(Event::End(BytesEnd::new("t")))
            .map_err(map_xml)?;
        tw.write_event(Event::End(BytesEnd::new("si")))
            .map_err(map_xml)?;
    }
    tw.write_event(Event::End(BytesEnd::new("sst")))
        .map_err(map_xml)?;
    let sst_xml = tw.into_inner().into_inner();

    let content_types = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/sharedStrings.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml"/><Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/></Types>"#;
    let root_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#;
    let clean_sheet: String = sanitize_xml_text(sheet_name)
        .chars()
        .filter(|&c| !matches!(c, '\\' | '/' | '?' | '*' | '[' | ']' | ':'))
        .take(31)
        .collect();
    let safe_sheet = if clean_sheet.trim().is_empty() {
        "Sheet1".to_string()
    } else {
        clean_sheet
            .replace('&', "&amp;")
            .replace('"', "&quot;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    let workbook = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="{safe_sheet}" sheetId="1" r:id="rId1"/></sheets></workbook>"#
    );
    let wb_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings" Target="sharedStrings.xml"/><Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/></Relationships>"#;
    let styles = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><fonts count="1"><font><sz val="11"/><name val="Calibri"/></font></fonts><fills count="2"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill></fills><borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders><cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs><cellXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/></cellXfs><cellStyles count="1"><cellStyle name="Normal" xfId="0" builtinId="0"/></cellStyles></styleSheet>"#;

    let mut cur = Cursor::new(Vec::new());
    {
        let mut zw = ZipWriter::new(&mut cur);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for (name, bytes) in [
            ("[Content_Types].xml", content_types.as_bytes()),
            ("_rels/.rels", root_rels.as_bytes()),
            ("xl/workbook.xml", workbook.as_bytes()),
            ("xl/_rels/workbook.xml.rels", wb_rels.as_bytes()),
            ("xl/styles.xml", styles.as_bytes()),
            ("xl/sharedStrings.xml", sst_xml.as_slice()),
            ("xl/worksheets/sheet1.xml", sheet_xml.as_slice()),
        ] {
            zw.start_file(name, opts)?;
            zw.write_all(bytes)?;
        }
        zw.finish()?;
    }
    Ok(cur.into_inner())
}

fn write_xlsx_str_cell<W: Write>(
    w: &mut Writer<W>,
    cell_ref: &str,
    sst_idx: usize,
) -> Result<(), io::Error> {
    let mut c = BytesStart::new("c");
    c.push_attribute(("r", cell_ref));
    c.push_attribute(("t", "s"));
    w.write_event(Event::Start(c))?;
    w.write_event(Event::Start(BytesStart::new("v")))?;
    let s = sst_idx.to_string();
    w.write_event(Event::Text(BytesText::new(&s)))?;
    w.write_event(Event::End(BytesEnd::new("v")))?;
    w.write_event(Event::End(BytesEnd::new("c")))?;
    Ok(())
}

fn write_xlsx_num_cell<W: Write>(
    w: &mut Writer<W>,
    cell_ref: &str,
    val: f64,
) -> Result<(), io::Error> {
    let mut c = BytesStart::new("c");
    c.push_attribute(("r", cell_ref));
    w.write_event(Event::Start(c))?;
    w.write_event(Event::Start(BytesStart::new("v")))?;
    let s = if val.is_finite() {
        val.to_string()
    } else {
        "0".to_string()
    };
    w.write_event(Event::Text(BytesText::new(&s)))?;
    w.write_event(Event::End(BytesEnd::new("v")))?;
    w.write_event(Event::End(BytesEnd::new("c")))?;
    Ok(())
}

fn write_transparent_sppr<W: std::io::Write>(w: &mut Writer<W>) -> Result<(), quick_xml::Error> {
    w.write_event(Event::Start(BytesStart::new("c:spPr")))?;
    w.write_event(Event::Empty(BytesStart::new("a:noFill")))?;
    w.write_event(Event::Start(BytesStart::new("a:ln")))?;
    w.write_event(Event::Empty(BytesStart::new("a:noFill")))?;
    w.write_event(Event::End(BytesEnd::new("a:ln")))?;
    w.write_event(Event::End(BytesEnd::new("c:spPr")))?;
    Ok(())
}

fn write_chart_txpr<W: std::io::Write>(
    w: &mut Writer<W>,
    sz_hundredths: u32,
    bold: bool,
    rgb: &str,
    font_face: &str,
    locale: &str,
) -> Result<(), quick_xml::Error> {
    let sz_s = sz_hundredths.to_string();
    w.write_event(Event::Start(BytesStart::new("c:txPr")))?;
    w.write_event(Event::Empty(BytesStart::new("a:bodyPr")))?;
    w.write_event(Event::Empty(BytesStart::new("a:lstStyle")))?;
    w.write_event(Event::Start(BytesStart::new("a:p")))?;
    w.write_event(Event::Start(BytesStart::new("a:pPr")))?;
    let mut def = BytesStart::new("a:defRPr");
    def.push_attribute(("sz", sz_s.as_str()));
    def.push_attribute(("b", if bold { "1" } else { "0" }));
    w.write_event(Event::Start(def))?;
    w.write_event(Event::Start(BytesStart::new("a:solidFill")))?;
    write_val_empty(w, "a:srgbClr", rgb)?;
    w.write_event(Event::End(BytesEnd::new("a:solidFill")))?;
    let mut lat = BytesStart::new("a:latin");
    lat.push_attribute(("typeface", font_face));
    w.write_event(Event::Empty(lat))?;
    w.write_event(Event::End(BytesEnd::new("a:defRPr")))?;
    w.write_event(Event::End(BytesEnd::new("a:pPr")))?;
    let mut end_rpr = BytesStart::new("a:endParaRPr");
    end_rpr.push_attribute(("lang", locale));
    w.write_event(Event::Empty(end_rpr))?;
    w.write_event(Event::End(BytesEnd::new("a:p")))?;
    w.write_event(Event::End(BytesEnd::new("c:txPr")))?;
    Ok(())
}

fn write_axis_line_sppr<W: std::io::Write>(
    w: &mut Writer<W>,
    rgb: &str,
    alpha_pct_1000: Option<&str>,
    width_emu: &str,
) -> Result<(), quick_xml::Error> {
    w.write_event(Event::Start(BytesStart::new("c:spPr")))?;
    let mut ln = BytesStart::new("a:ln");
    ln.push_attribute(("w", width_emu));
    w.write_event(Event::Start(ln))?;
    w.write_event(Event::Start(BytesStart::new("a:solidFill")))?;
    if let Some(a) = alpha_pct_1000 {
        let mut clr = BytesStart::new("a:srgbClr");
        clr.push_attribute(("val", rgb));
        w.write_event(Event::Start(clr))?;
        write_val_empty(w, "a:alpha", a)?;
        w.write_event(Event::End(BytesEnd::new("a:srgbClr")))?;
    } else {
        write_val_empty(w, "a:srgbClr", rgb)?;
    }
    w.write_event(Event::End(BytesEnd::new("a:solidFill")))?;
    w.write_event(Event::End(BytesEnd::new("a:ln")))?;
    w.write_event(Event::End(BytesEnd::new("c:spPr")))?;
    Ok(())
}

fn write_dlbls<W: std::io::Write>(
    w: &mut Writer<W>,
    show_val: bool,
    show_pct: bool,
    dlbl_pos: Option<&str>,
    fg_rgb: &str,
    font_face: &str,
    locale: &str,
) -> Result<(), quick_xml::Error> {
    w.write_event(Event::Start(BytesStart::new("c:dLbls")))?;
    if show_val || show_pct {
        write_chart_txpr(w, 850, true, fg_rgb, font_face, locale)?;
    }
    if let Some(pos) = dlbl_pos {
        write_val_empty(w, "c:dLblPos", pos)?;
    }
    write_val_empty(w, "c:showLegendKey", "0")?;
    write_val_empty(w, "c:showVal", if show_val { "1" } else { "0" })?;
    write_val_empty(w, "c:showCatName", "0")?;
    write_val_empty(w, "c:showSerName", "0")?;
    write_val_empty(w, "c:showPercent", if show_pct { "1" } else { "0" })?;
    write_val_empty(w, "c:showBubbleSize", "0")?;
    w.write_event(Event::End(BytesEnd::new("c:dLbls")))?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_cat_ax<W: std::io::Write>(
    w: &mut Writer<W>,
    id: &str,
    pos: &str,
    cross_ax: &str,
    reverse: bool,
    text_rgb: &str,
    axis_rgb: &str,
    font_face: &str,
    locale: &str,
) -> Result<(), quick_xml::Error> {
    w.write_event(Event::Start(BytesStart::new("c:catAx")))?;
    write_val_empty(w, "c:axId", id)?;
    w.write_event(Event::Start(BytesStart::new("c:scaling")))?;
    write_val_empty(
        w,
        "c:orientation",
        if reverse { "maxMin" } else { "minMax" },
    )?;
    w.write_event(Event::End(BytesEnd::new("c:scaling")))?;
    write_val_empty(w, "c:delete", "0")?;
    write_val_empty(w, "c:axPos", pos)?;
    write_val_empty(w, "c:majorTickMark", "none")?;
    write_val_empty(w, "c:minorTickMark", "none")?;
    write_val_empty(w, "c:tickLblPos", "low")?;
    write_axis_line_sppr(w, axis_rgb, Some("75000"), "9525")?;
    write_chart_txpr(w, 800, false, text_rgb, font_face, locale)?;
    write_val_empty(w, "c:crossAx", cross_ax)?;
    // `catAx` always crosses the value axis at 0 (`autoZero`) so bars start from 0 on the left/bottom.
    write_val_empty(w, "c:crosses", "autoZero")?;
    write_val_empty(w, "c:auto", "1")?;
    write_val_empty(w, "c:lblAlgn", "ctr")?;
    write_val_empty(w, "c:lblOffset", "100")?;
    w.write_event(Event::End(BytesEnd::new("c:catAx")))?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_val_ax<W: std::io::Write>(
    w: &mut Writer<W>,
    id: &str,
    pos: &str,
    cross_ax: &str,
    gridlines: bool,
    cross_at_max: bool,
    axis_title: Option<&str>,
    y_min: Option<f64>,
    y_max: Option<f64>,
    text_rgb: &str,
    axis_rgb: &str,
    font_face: &str,
    locale: &str,
) -> Result<(), quick_xml::Error> {
    w.write_event(Event::Start(BytesStart::new("c:valAx")))?;
    write_val_empty(w, "c:axId", id)?;
    w.write_event(Event::Start(BytesStart::new("c:scaling")))?;
    write_val_empty(w, "c:orientation", "minMax")?;
    if let Some(mx) = y_max.filter(|v| v.is_finite()) {
        let s = mx.to_string();
        write_val_empty(w, "c:max", &s)?;
    }
    if let Some(mn) = y_min.filter(|v| v.is_finite()) {
        let s = mn.to_string();
        write_val_empty(w, "c:min", &s)?;
    }
    w.write_event(Event::End(BytesEnd::new("c:scaling")))?;
    write_val_empty(w, "c:delete", "0")?;
    write_val_empty(w, "c:axPos", pos)?;
    if gridlines {
        w.write_event(Event::Start(BytesStart::new("c:majorGridlines")))?;
        write_axis_line_sppr(w, axis_rgb, Some("38000"), "6350")?;
        w.write_event(Event::End(BytesEnd::new("c:majorGridlines")))?;
    }
    if let Some(t) = axis_title.filter(|s| !s.trim().is_empty()) {
        w.write_event(Event::Start(BytesStart::new("c:title")))?;
        w.write_event(Event::Start(BytesStart::new("c:tx")))?;
        w.write_event(Event::Start(BytesStart::new("c:rich")))?;
        w.write_event(Event::Empty(BytesStart::new("a:bodyPr")))?;
        w.write_event(Event::Empty(BytesStart::new("a:lstStyle")))?;
        w.write_event(Event::Start(BytesStart::new("a:p")))?;
        w.write_event(Event::Start(BytesStart::new("a:r")))?;
        let mut rpr = BytesStart::new("a:rPr");
        rpr.push_attribute(("lang", locale));
        rpr.push_attribute(("sz", "800"));
        w.write_event(Event::Start(rpr))?;
        w.write_event(Event::Start(BytesStart::new("a:solidFill")))?;
        write_val_empty(w, "a:srgbClr", text_rgb)?;
        w.write_event(Event::End(BytesEnd::new("a:solidFill")))?;
        let mut lat = BytesStart::new("a:latin");
        lat.push_attribute(("typeface", font_face));
        w.write_event(Event::Empty(lat))?;
        w.write_event(Event::End(BytesEnd::new("a:rPr")))?;
        w.write_event(Event::Start(BytesStart::new("a:t")))?;
        let clean = sanitize_xml_text(t);
        w.write_event(Event::Text(BytesText::new(clean.as_ref())))?;
        w.write_event(Event::End(BytesEnd::new("a:t")))?;
        w.write_event(Event::End(BytesEnd::new("a:r")))?;
        w.write_event(Event::End(BytesEnd::new("a:p")))?;
        w.write_event(Event::End(BytesEnd::new("c:rich")))?;
        w.write_event(Event::End(BytesEnd::new("c:tx")))?;
        write_val_empty(w, "c:overlay", "0")?;
        w.write_event(Event::End(BytesEnd::new("c:title")))?;
    }
    write_val_empty(w, "c:majorTickMark", "none")?;
    write_val_empty(w, "c:minorTickMark", "none")?;
    write_val_empty(
        w,
        "c:tickLblPos",
        if cross_at_max { "low" } else { "nextTo" },
    )?;
    write_axis_line_sppr(w, axis_rgb, Some("75000"), "9525")?;
    write_chart_txpr(w, 800, false, text_rgb, font_face, locale)?;
    write_val_empty(w, "c:crossAx", cross_ax)?;
    write_val_empty(
        w,
        "c:crosses",
        if cross_at_max { "max" } else { "autoZero" },
    )?;
    write_val_empty(w, "c:crossBetween", "between")?;
    w.write_event(Event::End(BytesEnd::new("c:valAx")))?;
    Ok(())
}

fn write_val_empty<W: std::io::Write>(
    w: &mut Writer<W>,
    tag: &str,
    val: &str,
) -> Result<(), quick_xml::Error> {
    let mut el = BytesStart::new(tag);
    el.push_attribute(("val", val));
    w.write_event(Event::Empty(el))?;
    Ok(())
}
