//! Shared 2D vector geometry helpers consumed by PNG, SVG, PDF, and PPTX backends
//! so shapes, wireframe chrome, bullets, surface patterns, and per-side editorial
//! borders share a single source of truth.

use crate::ir::{
    BoxStyle, BulletItem, BulletMarker, CellBorders, ChartKind, DecorShape, HexColor, PathOp, Rect,
    Rgba, Stroke, SurfacePattern, TableGridMode, TextStyle, Theme, VerticalAlign,
};
use crate::layout::ResolvedContent;
use std::f32::consts::{FRAC_PI_2, TAU};
use tiny_skia::{Path as SkiaPath, PathBuilder};

/// Resolved single-side border segment in slide point coordinates.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BorderSegment {
    pub side: &'static str,
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
    pub color: Rgba,
    pub width_pt: f32,
    pub dashed: bool,
}

/// Resolve enabled edges of a `CellBorders` spec into explicit point-space line segments.
pub(crate) fn resolve_border_segments(
    rect: Rect,
    borders: &CellBorders,
    opacity: f32,
) -> Vec<BorderSegment> {
    let candidates = [
        (
            "top",
            rect.x,
            rect.y,
            rect.right(),
            rect.y,
            borders.top.as_ref(),
        ),
        (
            "bottom",
            rect.x,
            rect.bottom(),
            rect.right(),
            rect.bottom(),
            borders.bottom.as_ref(),
        ),
        (
            "left",
            rect.x,
            rect.y,
            rect.x,
            rect.bottom(),
            borders.left.as_ref(),
        ),
        (
            "right",
            rect.right(),
            rect.y,
            rect.right(),
            rect.bottom(),
            borders.right.as_ref(),
        ),
    ];
    let mut out = Vec::with_capacity(4);
    for (side, x0, y0, x1, y1, st_opt) in candidates {
        if let Some(st) = st_opt
            && st.width_pt > 0.0
        {
            let color = st.color.to_rgba_lossy().with_opacity(opacity);
            if color.a > 0 {
                out.push(BorderSegment {
                    side,
                    x0,
                    y0,
                    x1,
                    y1,
                    color,
                    width_pt: st.width_pt,
                    dashed: st.dashed,
                });
            }
        }
    }
    out
}

/// Geometry primitives produced for a `SurfacePattern` inside a bounding `Rect`.
#[derive(Debug, Clone)]
pub(crate) enum PatternPrimitives {
    Empty,
    Dots {
        points: Vec<(f32, f32)>,
        radius_pt: f32,
        color: Rgba,
    },
    Lines {
        segments: Vec<(f32, f32, f32, f32)>,
        width_pt: f32,
        color: Rgba,
    },
}

/// Expand a `SurfacePattern` into deterministic point-space dots or line segments.
pub(crate) fn build_surface_pattern_primitives(
    rect: Rect,
    pattern: &SurfacePattern,
    opacity: f32,
) -> PatternPrimitives {
    if rect.width <= 0.5 || rect.height <= 0.5 || opacity <= 0.0 {
        return PatternPrimitives::Empty;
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
            if c.a == 0 {
                return PatternPrimitives::Empty;
            }
            let mut points = Vec::new();
            let mut y = rect.y + sp * 0.5;
            while y < rect.bottom() {
                let mut x = rect.x + sp * 0.5;
                while x < rect.right() {
                    points.push((x, y));
                    x += sp;
                }
                y += sp;
            }
            PatternPrimitives::Dots {
                points,
                radius_pt: r,
                color: c,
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
                return PatternPrimitives::Empty;
            }
            let mut segments = Vec::new();
            let mut x = rect.x + sp;
            while x < rect.right() {
                segments.push((x, rect.y, x, rect.bottom()));
                x += sp;
            }
            let mut y = rect.y + sp;
            while y < rect.bottom() {
                segments.push((rect.x, y, rect.right(), y));
                y += sp;
            }
            PatternPrimitives::Lines {
                segments,
                width_pt: width_pt.clamp(0.25, 4.0),
                color: c,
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
                return PatternPrimitives::Empty;
            }
            let mut segments = Vec::new();
            let mut y = rect.y + sp * 0.5;
            while y < rect.bottom() {
                let mut x = rect.x + sp * 0.5;
                while x < rect.right() {
                    segments.push((x - half, y, x + half, y));
                    segments.push((x, y - half, x, y + half));
                    x += sp;
                }
                y += sp;
            }
            PatternPrimitives::Lines {
                segments,
                width_pt: width_pt.clamp(0.25, 4.0),
                color: c,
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
                return PatternPrimitives::Empty;
            }
            let mut segments = Vec::new();
            let span = rect.width + rect.height;
            let mut d = 0.0f32;
            while d < span {
                segments.push((rect.x + d, rect.y, rect.x, rect.y + d));
                d += sp;
            }
            PatternPrimitives::Lines {
                segments,
                width_pt: width_pt.clamp(0.25, 4.0),
                color: c,
            }
        }
    }
}

/// Resolve the effective corner radius for a decorative shape node.
pub(crate) fn decor_corner_radius(shape: DecorShape, rect: Rect, style_radius: f32) -> f32 {
    match shape {
        DecorShape::Pill => (rect.height * 0.5).max(style_radius),
        DecorShape::RoundRect | DecorShape::BrowserFrame if style_radius <= 0.0 => 8.0,
        DecorShape::PhoneFrame if style_radius <= 0.0 => 22.0,
        _ => style_radius,
    }
}

/// Returns `true` when `shape` is an open curly brace that should be stroked rather than filled.
pub(crate) fn is_open_brace(shape: DecorShape) -> bool {
    matches!(
        shape,
        DecorShape::BraceLeft
            | DecorShape::BraceRight
            | DecorShape::BraceTop
            | DecorShape::BraceBottom
    )
}

/// Resolve stroke fallback for open-brace shapes that omit an explicit stroke.
pub(crate) fn resolve_effective_stroke(
    is_brace: bool,
    style: &BoxStyle,
    theme: &Theme,
) -> Option<Stroke> {
    if is_brace && style.stroke.is_none() {
        Some(Stroke {
            color: style
                .fill
                .as_ref()
                .map(|f| HexColor(f.representative_rgba().to_hex()))
                .unwrap_or_else(|| theme.text_muted.clone()),
            width_pt: 1.5,
            dashed: false,
        })
    } else {
        style.stroke.clone()
    }
}

/// Resolved straight decorative line segment (`LineH` / `LineV`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct DecorLine {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
    pub color: Rgba,
    pub width_pt: f32,
    pub dashed: bool,
}

/// Resolve endpoints and styling for a `DecorShape::LineH` or `DecorShape::LineV` node.
pub(crate) fn resolve_decor_line(
    shape: DecorShape,
    rect: Rect,
    style: &BoxStyle,
    theme: &Theme,
    opacity: f32,
) -> DecorLine {
    let is_h = shape == DecorShape::LineH;
    let (color, width_pt, dashed) = if let Some(st) = &style.stroke {
        (
            st.color.to_rgba_lossy().with_opacity(opacity),
            st.width_pt,
            st.dashed,
        )
    } else if let Some(fill) = &style.fill {
        (
            fill.representative_rgba().with_opacity(opacity),
            if is_h {
                rect.height.max(1.0)
            } else {
                rect.width.max(1.0)
            },
            false,
        )
    } else {
        (
            theme.border.to_rgba_lossy().with_opacity(opacity),
            1.0,
            false,
        )
    };
    let (x0, y0, x1, y1) = if is_h {
        let y = rect.y + rect.height * 0.5;
        (rect.x, y, rect.right(), y)
    } else {
        let x = rect.x + rect.width * 0.5;
        (x, rect.y, x, rect.bottom())
    };
    DecorLine {
        x0,
        y0,
        x1,
        y1,
        color,
        width_pt,
        dashed,
    }
}

fn polygon_ops(pts: &[(f32, f32)]) -> Vec<PathOp> {
    let mut ops = Vec::with_capacity(pts.len() + 1);
    for (i, &(x, y)) in pts.iter().enumerate() {
        if i == 0 {
            ops.push(PathOp::MoveTo { x, y });
        } else {
            ops.push(PathOp::LineTo { x, y });
        }
    }
    ops.push(PathOp::Close);
    ops
}

/// Build an axis-aligned ellipse as 4 cubic Bezier segments in slide pt coordinates.
pub(crate) fn build_ellipse_ops(cx: f32, cy: f32, rx: f32, ry: f32) -> Vec<PathOp> {
    if rx <= 0.0 || ry <= 0.0 {
        return Vec::new();
    }
    let kx = rx * 0.552_284_8;
    let ky = ry * 0.552_284_8;
    vec![
        PathOp::MoveTo { x: cx, y: cy - ry },
        PathOp::CubicTo {
            c1x: cx + kx,
            c1y: cy - ry,
            c2x: cx + rx,
            c2y: cy - ky,
            x: cx + rx,
            y: cy,
        },
        PathOp::CubicTo {
            c1x: cx + rx,
            c1y: cy + ky,
            c2x: cx + kx,
            c2y: cy + ry,
            x: cx,
            y: cy + ry,
        },
        PathOp::CubicTo {
            c1x: cx - kx,
            c1y: cy + ry,
            c2x: cx - rx,
            c2y: cy + ky,
            x: cx - rx,
            y: cy,
        },
        PathOp::CubicTo {
            c1x: cx - rx,
            c1y: cy - ky,
            c2x: cx - kx,
            c2y: cy - ry,
            x: cx,
            y: cy - ry,
        },
        PathOp::Close,
    ]
}

/// Build a sharp or rounded rectangle in slide pt coordinates.
pub(crate) fn build_rounded_rect_ops(rect: Rect, radius_pt: f32) -> Vec<PathOp> {
    let (x, y, w, h) = (rect.x, rect.y, rect.width, rect.height);
    if w <= 0.0 || h <= 0.0 {
        return Vec::new();
    }
    let r = radius_pt.clamp(0.0, (w * 0.5).min(h * 0.5));
    if r <= 0.25 {
        return polygon_ops(&[(x, y), (x + w, y), (x + w, y + h), (x, y + h)]);
    }
    let k = r * 0.552_284_8;
    vec![
        PathOp::MoveTo { x: x + r, y },
        PathOp::LineTo { x: x + w - r, y },
        PathOp::CubicTo {
            c1x: x + w - r + k,
            c1y: y,
            c2x: x + w,
            c2y: y + r - k,
            x: x + w,
            y: y + r,
        },
        PathOp::LineTo {
            x: x + w,
            y: y + h - r,
        },
        PathOp::CubicTo {
            c1x: x + w,
            c1y: y + h - r + k,
            c2x: x + w - r + k,
            c2y: y + h,
            x: x + w - r,
            y: y + h,
        },
        PathOp::LineTo { x: x + r, y: y + h },
        PathOp::CubicTo {
            c1x: x + r - k,
            c1y: y + h,
            c2x: x,
            c2y: y + h - r + k,
            x,
            y: y + h - r,
        },
        PathOp::LineTo { x, y: y + r },
        PathOp::CubicTo {
            c1x: x,
            c1y: y + r - k,
            c2x: x + r - k,
            c2y: y,
            x: x + r,
            y,
        },
        PathOp::Close,
    ]
}

/// Build the shared exact 2D vector outline for any `DecorShape` in slide pt coordinates.
pub(crate) fn build_decor_shape_ops(rect: Rect, shape: DecorShape, radius_pt: f32) -> Vec<PathOp> {
    let (x, y, w, h) = (rect.x, rect.y, rect.width, rect.height);
    if w <= 0.0 || h <= 0.0 {
        return Vec::new();
    }
    match shape {
        DecorShape::Ellipse => build_ellipse_ops(x + w * 0.5, y + h * 0.5, w * 0.5, h * 0.5),
        DecorShape::BadgeCircle => {
            let r = w.min(h) * 0.5;
            build_ellipse_ops(x + w * 0.5, y + h * 0.5, r, r)
        }
        DecorShape::BraceLeft | DecorShape::BraceRight => {
            let xm = x + w * 0.5;
            let ym = y + h * 0.5;
            let (base_x, tip_x) = if shape == DecorShape::BraceLeft {
                (x + w, x)
            } else {
                (x, x + w)
            };
            vec![
                PathOp::MoveTo { x: base_x, y },
                PathOp::CubicTo {
                    c1x: xm,
                    c1y: y,
                    c2x: xm,
                    c2y: y + h * 0.15,
                    x: xm,
                    y: y + h * 0.35,
                },
                PathOp::CubicTo {
                    c1x: xm,
                    c1y: ym - h * 0.05,
                    c2x: xm,
                    c2y: ym,
                    x: tip_x,
                    y: ym,
                },
                PathOp::CubicTo {
                    c1x: xm,
                    c1y: ym,
                    c2x: xm,
                    c2y: ym + h * 0.05,
                    x: xm,
                    y: y + h * 0.65,
                },
                PathOp::CubicTo {
                    c1x: xm,
                    c1y: y + h * 0.85,
                    c2x: xm,
                    c2y: y + h,
                    x: base_x,
                    y: y + h,
                },
            ]
        }
        DecorShape::BraceTop | DecorShape::BraceBottom => {
            let xm = x + w * 0.5;
            let ym = y + h * 0.5;
            let (base_y, tip_y) = if shape == DecorShape::BraceTop {
                (y + h, y)
            } else {
                (y, y + h)
            };
            vec![
                PathOp::MoveTo { x, y: base_y },
                PathOp::CubicTo {
                    c1x: x,
                    c1y: ym,
                    c2x: x + w * 0.15,
                    c2y: ym,
                    x: x + w * 0.35,
                    y: ym,
                },
                PathOp::CubicTo {
                    c1x: xm - w * 0.05,
                    c1y: ym,
                    c2x: xm,
                    c2y: ym,
                    x: xm,
                    y: tip_y,
                },
                PathOp::CubicTo {
                    c1x: xm,
                    c1y: ym,
                    c2x: xm + w * 0.05,
                    c2y: ym,
                    x: x + w * 0.65,
                    y: ym,
                },
                PathOp::CubicTo {
                    c1x: x + w * 0.85,
                    c1y: ym,
                    c2x: x + w,
                    c2y: ym,
                    x: x + w,
                    y: base_y,
                },
            ]
        }
        DecorShape::Triangle => polygon_ops(&[(x + w * 0.5, y), (x + w, y + h), (x, y + h)]),
        DecorShape::Diamond => polygon_ops(&[
            (x + w * 0.5, y),
            (x + w, y + h * 0.5),
            (x + w * 0.5, y + h),
            (x, y + h * 0.5),
        ]),
        DecorShape::RightArrow => {
            let head = (w * 0.35).min(h * 0.8);
            polygon_ops(&[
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
            polygon_ops(&[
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
            polygon_ops(&[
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
            polygon_ops(&[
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
            polygon_ops(&[(x + skew, y), (x + w, y), (x + w - skew, y + h), (x, y + h)])
        }
        DecorShape::Trapezoid => {
            let inset = (w * 0.2).min(h * 0.45);
            polygon_ops(&[
                (x + inset, y),
                (x + w - inset, y),
                (x + w, y + h),
                (x, y + h),
            ])
        }
        DecorShape::Pentagon => {
            let notch = (w * 0.25).min(h * 0.55);
            polygon_ops(&[
                (x, y),
                (x + w - notch, y),
                (x + w, y + h * 0.5),
                (x + w - notch, y + h),
                (x, y + h),
            ])
        }
        DecorShape::Hexagon => {
            let dx = (w * 0.22).min(h * 0.5);
            polygon_ops(&[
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
            polygon_ops(&[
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
            polygon_ops(&[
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
            polygon_ops(&[
                (x, y),
                (x + w - notch, y),
                (x + w, y + h * 0.5),
                (x + w - notch, y + h),
                (x, y + h),
                (x + notch, y + h * 0.5),
            ])
        }
        DecorShape::Star5 => {
            let (cx, cy, rx, ry) = (x + w * 0.5, y + h * 0.5, w * 0.5, h * 0.5);
            let mut pts = Vec::with_capacity(10);
            for i in 0..10 {
                let a = -FRAC_PI_2 + i as f32 * (TAU / 10.0);
                let m = if i % 2 == 0 { 1.0 } else { 0.4 };
                pts.push((cx + rx * m * a.cos(), cy + ry * m * a.sin()));
            }
            polygon_ops(&pts)
        }
        DecorShape::Callout => {
            let bh = h * 0.8;
            polygon_ops(&[
                (x, y),
                (x + w, y),
                (x + w, y + bh),
                (x + w * 0.35, y + bh),
                (x + w * 0.18, y + h),
                (x + w * 0.2, y + bh),
                (x, y + bh),
            ])
        }
        _ => build_rounded_rect_ops(rect, radius_pt),
    }
}

/// Replay `PathOp` commands into a `tiny_skia::Path` with affine scaling `(ox + x*sx, oy + y*sy)`.
pub(crate) fn path_ops_to_skia(
    ops: &[PathOp],
    ox: f32,
    oy: f32,
    sx: f32,
    sy: f32,
) -> Option<SkiaPath> {
    if ops.is_empty() {
        return None;
    }
    let mut pb = PathBuilder::new();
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

/// Decorative chrome primitives for `BrowserFrame` / `PhoneFrame` wireframe nodes.
#[derive(Debug, Default)]
pub(crate) struct WireframeChrome {
    pub lines: Vec<(f32, f32, f32, f32, Rgba, f32)>,
    pub circles: Vec<(f32, f32, f32, Rgba)>,
    pub rects: Vec<(Rect, f32, Rgba)>,
}

/// Compute shared `BrowserFrame` / `PhoneFrame` wireframe chrome geometry in slide pt coordinates.
pub(crate) fn build_wireframe_chrome(
    rect: Rect,
    shape: DecorShape,
    radius: f32,
    theme: &Theme,
    opacity: f32,
) -> WireframeChrome {
    let mut out = WireframeChrome::default();
    let border_c = theme.border.to_rgba_lossy().with_opacity(opacity);
    match shape {
        DecorShape::BrowserFrame => {
            let bar_h = 24.0f32.min(rect.height * 0.25);
            if bar_h >= 12.0 {
                out.lines.push((
                    rect.x,
                    rect.y + bar_h,
                    rect.right(),
                    rect.y + bar_h,
                    border_c,
                    0.85,
                ));
                let cy = rect.y + bar_h * 0.5;
                let r = (bar_h * 0.18).clamp(2.2, 4.0);
                let colors = [
                    Rgba {
                        r: 239,
                        g: 68,
                        b: 68,
                        a: 220,
                    }
                    .with_opacity(opacity),
                    Rgba {
                        r: 245,
                        g: 158,
                        b: 11,
                        a: 220,
                    }
                    .with_opacity(opacity),
                    Rgba {
                        r: 34,
                        g: 197,
                        b: 94,
                        a: 220,
                    }
                    .with_opacity(opacity),
                ];
                for (i, c) in colors.into_iter().enumerate() {
                    let cx = rect.x + 12.0 + i as f32 * (r * 3.1);
                    if cx + r < rect.right() {
                        out.circles.push((cx, cy, r, c));
                    }
                }
                let pill_w = (rect.width * 0.42).clamp(36.0, 220.0);
                let pill_h = (bar_h * 0.52).max(8.0);
                let px = rect.x + (rect.width - pill_w) * 0.5;
                let py = rect.y + (bar_h - pill_h) * 0.5;
                if px > rect.x + 48.0 {
                    let pill_c = Rgba {
                        r: 148,
                        g: 163,
                        b: 184,
                        a: 45,
                    }
                    .with_opacity(opacity);
                    out.rects
                        .push((Rect::new(px, py, pill_w, pill_h), pill_h * 0.5, pill_c));
                }
            }
        }
        DecorShape::PhoneFrame if rect.height > 80.0 => {
            let nw = (rect.width * 0.28).clamp(26.0, 84.0);
            let nh = (rect.height * 0.018).clamp(5.0, 12.0);
            let nx = rect.x + (rect.width - nw) * 0.5;
            let ny = rect.y + (radius * 0.45).max(8.0);
            let pill_c = Rgba {
                r: 15,
                g: 23,
                b: 42,
                a: 180,
            }
            .with_opacity(opacity);
            out.rects
                .push((Rect::new(nx, ny, nw, nh), nh * 0.5, pill_c));
            let hw = (rect.width * 0.34).clamp(32.0, 110.0);
            let hh = 3.2f32;
            let hx = rect.x + (rect.width - hw) * 0.5;
            let hy = rect.bottom() - 10.0;
            let home_c = Rgba {
                r: 148,
                g: 163,
                b: 184,
                a: 170,
            }
            .with_opacity(opacity);
            out.rects
                .push((Rect::new(hx, hy, hw, hh), hh * 0.5, home_c));
        }
        _ => {}
    }
    out
}

/// Resolved marker drawing instruction for one bullet-list item.
#[derive(Debug, Clone)]
pub(crate) enum BulletMarkerDraw {
    None,
    Text {
        text: String,
        rect: Rect,
    },
    Check {
        pts: [(f32, f32); 3],
        stroke_width_pt: f32,
    },
}

/// Resolved per-item geometry for a bullet list.
#[derive(Debug, Clone)]
pub(crate) struct BulletLayoutItem {
    pub index: usize,
    pub marker: BulletMarkerDraw,
    pub text_rect: Rect,
}

/// Compute deterministic marker prefixes, checkmarks, and text rectangles for a bullet list.
pub(crate) fn layout_bullet_items(
    rect: Rect,
    items: &[BulletItem],
    item_heights_pt: &[f32],
    marker: BulletMarker,
    indent_pt: f32,
    item_gap_pt: f32,
    style: &TextStyle,
) -> Vec<BulletLayoutItem> {
    let base_indent = indent_pt.max(0.0);
    let mut y = rect.y;
    let mut counters = [0usize; 9];
    let mut out = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        let lvl = (item.level() as usize).min(8);
        for c in &mut counters[(lvl + 1)..] {
            *c = 0;
        }
        let eff_marker = item.marker_override().unwrap_or(marker);
        let pad = if eff_marker == BulletMarker::None {
            lvl as f32 * base_indent
        } else {
            (lvl + 1) as f32 * base_indent
        };
        let ih = item_heights_pt
            .get(i)
            .copied()
            .unwrap_or(style.size_pt * style.line_height);
        let marker_draw = if eff_marker == BulletMarker::Check {
            let mx = rect.x + lvl as f32 * base_indent;
            let sz = (style.size_pt * 0.62).clamp(5.0, base_indent.max(5.0) * 0.85);
            let line_h = style.size_pt * style.line_height.max(1.0);
            let cy = y + line_h * 0.48;
            BulletMarkerDraw::Check {
                pts: [
                    (mx + sz * 0.08, cy + sz * 0.04),
                    (mx + sz * 0.40, cy + sz * 0.36),
                    (mx + sz * 0.96, cy - sz * 0.30),
                ],
                stroke_width_pt: style.size_pt * 0.13,
            }
        } else {
            let prefix = if eff_marker == BulletMarker::Numbered {
                let p = format!("{}. ", counters[lvl] + 1);
                counters[lvl] += 1;
                p
            } else if lvl > 0 && eff_marker == BulletMarker::Disc {
                "◦ ".to_string()
            } else {
                eff_marker.prefix(i)
            };
            if prefix.is_empty() {
                BulletMarkerDraw::None
            } else {
                BulletMarkerDraw::Text {
                    text: prefix,
                    rect: Rect::new(rect.x + lvl as f32 * base_indent, y, base_indent, ih),
                }
            }
        };
        let text_rect = Rect::new(rect.x + pad, y, (rect.width - pad).max(1.0), ih);
        out.push(BulletLayoutItem {
            index: i,
            marker: marker_draw,
            text_rect,
        });
        y += ih + item_gap_pt.max(0.0);
    }
    out
}

/// Resolved table cell draw primitive (background fill + optional styled text).
#[derive(Debug, Clone)]
pub(crate) struct TableCellDraw {
    pub rect: Rect,
    pub fill: Option<Rgba>,
    pub text: Option<(String, TextStyle, Rect, Rgba)>,
}

/// Resolved table border draw primitive (full box outline or individual segment).
#[derive(Debug, Clone, Copy)]
pub(crate) enum TableBorderDraw {
    Rect {
        rect: Rect,
        color: Rgba,
        width_pt: f32,
    },
    Line {
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        color: Rgba,
        width_pt: f32,
        dashed: bool,
    },
}

/// Backend-agnostic table drawing plan shared by PNG, SVG, and PDF renderers.
#[derive(Debug, Default)]
pub(crate) struct TableDrawPlan {
    pub cells: Vec<TableCellDraw>,
    pub borders: Vec<TableBorderDraw>,
}

/// Resolve headers, merged body cells, fills, text placements, and deferred borders for a table node.
pub(crate) fn build_table_draw_plan(
    content_rect: Rect,
    content: &ResolvedContent,
    theme: &Theme,
    opacity: f32,
) -> TableDrawPlan {
    let mut plan = TableDrawPlan::default();
    let ResolvedContent::Table {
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
    } = content
    else {
        return plan;
    };

    let mut col_xs = Vec::with_capacity(col_widths_pt.len() + 1);
    let mut acc_x = content_rect.x;
    for &cw in col_widths_pt {
        col_xs.push(acc_x);
        acc_x += cw;
    }
    col_xs.push(acc_x);

    let mut row_ys = Vec::with_capacity(row_heights_pt.len() + 1);
    let mut acc_y = content_rect.y;
    for &rh in row_heights_pt {
        row_ys.push(acc_y);
        acc_y += rh;
    }
    row_ys.push(acc_y);

    let border = border_color.to_rgba_lossy().with_opacity(opacity);
    let mut row_idx = 0usize;

    if !headers.is_empty() {
        let y = row_ys.first().copied().unwrap_or(content_rect.y);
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
            let text = headers.get(ci).map(|txt| {
                let mut st = header_style.clone();
                if let Some(&al) = col_aligns.get(ci) {
                    st.align = al;
                }
                st.valign = VerticalAlign::Middle;
                (txt.clone(), st, cell_padding.inset_rect(cell_rect), h_fg)
            });
            plan.cells.push(TableCellDraw {
                rect: cell_rect,
                fill: (h_bg.a > 0).then_some(h_bg),
                text,
            });
            match grid_lines {
                TableGridMode::All => plan.borders.push(TableBorderDraw::Rect {
                    rect: cell_rect,
                    color: border,
                    width_pt: 0.75,
                }),
                TableGridMode::Horizontal => plan.borders.push(TableBorderDraw::Line {
                    x0: cell_rect.x,
                    y0: cell_rect.bottom(),
                    x1: cell_rect.right(),
                    y1: cell_rect.bottom(),
                    color: border,
                    width_pt: 1.1,
                    dashed: false,
                }),
                TableGridMode::None => {}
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
    for (ri, row) in rows.iter().enumerate() {
        let gr = row_idx + ri;
        let y = row_ys.get(gr).copied().unwrap_or(content_rect.y);
        for (ci, cell) in row.iter().enumerate() {
            if cell.h_merge || cell.v_merge || ci >= col_widths_pt.len() {
                continue;
            }
            let cs = (cell.col_span.max(1) as usize).min(col_widths_pt.len() - ci);
            let rs =
                (cell.row_span.max(1) as usize).min(row_heights_pt.len().saturating_sub(gr).max(1));
            let x = col_xs[ci];
            let cw = col_xs.get(ci + cs).copied().unwrap_or(x) - x;
            let rh = row_ys.get(gr + rs).copied().unwrap_or(y + 22.0) - y;
            let cell_rect = Rect::new(x, y, cw, rh);

            let bg_hex = cell.fill.as_ref().or_else(|| {
                if cell.borders.is_some() {
                    None
                } else if ri % 2 == 1 {
                    zebra_fill.as_ref().or(match grid_lines {
                        TableGridMode::All => Some(&theme.surface),
                        _ => None,
                    })
                } else {
                    match grid_lines {
                        TableGridMode::All => Some(&theme.surface),
                        _ => None,
                    }
                }
            });
            let fill = bg_hex
                .map(|c| c.to_rgba_lossy().with_opacity(opacity))
                .filter(|c| c.a > 0);
            let text = (!cell.text.is_empty()).then(|| {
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
                (
                    cell.text.clone(),
                    st,
                    cell_padding.inset_rect(cell_rect),
                    fg,
                )
            });
            plan.cells.push(TableCellDraw {
                rect: cell_rect,
                fill,
                text,
            });
            if let Some(cb) = cell.borders.as_ref() {
                for seg in resolve_border_segments(cell_rect, cb, opacity) {
                    plan.borders.push(TableBorderDraw::Line {
                        x0: seg.x0,
                        y0: seg.y0,
                        x1: seg.x1,
                        y1: seg.y1,
                        color: seg.color,
                        width_pt: seg.width_pt,
                        dashed: seg.dashed,
                    });
                }
            } else {
                match grid_lines {
                    TableGridMode::All => plan.borders.push(TableBorderDraw::Rect {
                        rect: cell_rect,
                        color: border,
                        width_pt: 0.6,
                    }),
                    TableGridMode::Horizontal => plan.borders.push(TableBorderDraw::Line {
                        x0: cell_rect.x,
                        y0: cell_rect.bottom(),
                        x1: cell_rect.right(),
                        y1: cell_rect.bottom(),
                        color: border.with_opacity(0.65),
                        width_pt: 0.55,
                        dashed: false,
                    }),
                    TableGridMode::None => {}
                }
            }
        }
    }
    plan
}

/// Backend-agnostic chart-placeholder drawing plan shared by PNG, SVG, and PDF renderers.
#[derive(Debug)]
pub(crate) struct ChartPlaceholderPlan {
    pub texts: Vec<(String, TextStyle, Rect, Rgba)>,
    pub bars: Vec<(Rect, Rgba)>,
}

/// Build the shared wireframe bar placeholder plan for a `ChartSlot` lacking inline `data` / `preview_svg`.
pub(crate) fn build_chart_placeholder_plan(
    content_rect: Rect,
    title: &str,
    chart_kind: ChartKind,
    data_ref: &str,
    caption: Option<&str>,
    theme: &Theme,
    opacity: f32,
) -> ChartPlaceholderPlan {
    let title_fg = theme.text_primary.to_rgba_lossy().with_opacity(opacity);
    let muted_fg = theme.text_muted.to_rgba_lossy().with_opacity(opacity);
    let mut texts = vec![
        (
            title.to_string(),
            theme.typography.card_title.clone(),
            Rect::new(content_rect.x, content_rect.y, content_rect.width, 22.0),
            title_fg,
        ),
        (
            format!("[{chart_kind:?} · {data_ref}]"),
            theme.typography.caption.clone(),
            Rect::new(
                content_rect.x,
                content_rect.y + 22.0,
                content_rect.width,
                16.0,
            ),
            muted_fg,
        ),
    ];

    let plot_top = content_rect.y + 44.0;
    let plot_bottom = content_rect.bottom() - if caption.is_some() { 18.0 } else { 4.0 };
    let plot_h = (plot_bottom - plot_top).max(12.0);
    let plot_w = content_rect.width.max(20.0);
    let accent = theme.accent.to_rgba_lossy().with_opacity(opacity * 0.45);
    let accent_hi = theme.accent.to_rgba_lossy().with_opacity(opacity * 0.78);
    let fracs = [0.38f32, 0.64, 0.52, 0.86, 0.71, 0.92];
    let gap = 8.0f32;
    let bw = ((plot_w - gap * (fracs.len() - 1) as f32) / fracs.len() as f32).max(6.0);
    let bars = fracs
        .iter()
        .enumerate()
        .map(|(i, frac)| {
            let bh = plot_h * *frac;
            let bx = content_rect.x + i as f32 * (bw + gap);
            let by = plot_bottom - bh;
            let c = if i % 2 == 1 { accent_hi } else { accent };
            (Rect::new(bx, by, bw, bh), c)
        })
        .collect();
    if let Some(cap) = caption {
        texts.push((
            cap.to_string(),
            theme.typography.caption.clone(),
            Rect::new(content_rect.x, plot_bottom + 4.0, content_rect.width, 14.0),
            muted_fg,
        ));
    }
    ChartPlaceholderPlan { texts, bars }
}
