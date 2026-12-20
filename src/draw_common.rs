//! Shared 2D vector geometry helpers consumed by PNG, SVG, PDF, and PPTX backends
//! so surface patterns and per-side editorial borders share a single source of truth.

use crate::ir::{CellBorders, Rect, Rgba, SurfacePattern};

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
        ("top", rect.x, rect.y, rect.right(), rect.y, borders.top.as_ref()),
        (
            "bottom",
            rect.x,
            rect.bottom(),
            rect.right(),
            rect.bottom(),
            borders.bottom.as_ref(),
        ),
        ("left", rect.x, rect.y, rect.x, rect.bottom(), borders.left.as_ref()),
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
