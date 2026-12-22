use crate::ir::{
    AnchorSide, ArrowHead, Connector, ConnectorRouting, HexColor, Rect, TextAlign, TextStyle,
    Theme, VerticalAlign,
};
use crate::layout::ResolvedNode;
use crate::measure::TextMeasurer;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Single vector path segment of a resolved connector (shared by PNG, SVG, PDF, PPTX, and critique).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ConnectorSegment {
    Line {
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
    },
    Cubic {
        x0: f32,
        y0: f32,
        c1x: f32,
        c1y: f32,
        c2x: f32,
        c2y: f32,
        x1: f32,
        y1: f32,
    },
}

/// Measured inline label attached to a connector (with optional halo pill background).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ResolvedEdgeLabel {
    pub text: String,
    pub rect: Rect,
    pub style: TextStyle,
    pub fg: HexColor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bg: Option<HexColor>,
    pub resolved_latin: String,
    pub resolved_ea: String,
}

/// Fully routed anchor-to-anchor connector with exact Bezier segments, polyline samples, and ink bounds.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ResolvedConnector {
    pub id: String,
    pub from_node: String,
    pub to_node: String,
    pub from_anchor: AnchorSide,
    pub to_anchor: AnchorSide,
    pub routing: ConnectorRouting,
    pub start_arrow: ArrowHead,
    pub end_arrow: ArrowHead,
    pub color: HexColor,
    pub width_pt: f32,
    pub dashed: bool,
    pub z_index: i32,
    pub start_pt: [f32; 2],
    pub end_pt: [f32; 2],
    /// Outward unit tangent leaving `start_pt`.
    pub start_tangent: [f32; 2],
    /// Inward unit tangent arriving at `end_pt`.
    pub end_tangent: [f32; 2],
    pub segments: Vec<ConnectorSegment>,
    pub polyline: Vec<[f32; 2]>,
    /// Exact visual ink bounding box (curves + stroke + arrowheads; excludes label).
    pub bounds: Rect,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<ResolvedEdgeLabel>,
}

/// Resolve every `Connector` in a slide against the already-solved node geometry.
pub fn resolve_connectors(
    connectors: &[Connector],
    nodes: &[ResolvedNode],
    theme: &Theme,
    slide_id: &str,
    measurer: &mut dyn TextMeasurer,
) -> Vec<ResolvedConnector> {
    let mut out = Vec::with_capacity(connectors.len());
    for conn in connectors {
        let Some(from_n) = nodes.iter().find(|n| n.id == conn.from.node) else {
            continue;
        };
        let Some(to_n) = nodes.iter().find(|n| n.id == conn.to.node) else {
            continue;
        };
        let (from_side, to_side) =
            choose_anchors(from_n.rect, to_n.rect, conn.from.anchor, conn.to.anchor);
        let p0 = anchor_point(from_n.rect, from_side, conn.from.offset_pt);
        let p1 = anchor_point(to_n.rect, to_side, conn.to.offset_pt);
        let n0 = side_normal(from_side, p0, p1);
        let n1 = side_normal(to_side, p1, p0);

        let segments = route_segments(
            p0,
            p1,
            n0,
            n1,
            from_side,
            to_side,
            conn.routing,
            conn.bend_pt,
            conn.corner_radius_pt,
        );
        let polyline = sample_polyline(&segments);
        let (start_tangent, end_tangent) = compute_end_tangents(&polyline, p0, p1);
        let arrow_pad = if conn.start_arrow != ArrowHead::None || conn.end_arrow != ArrowHead::None
        {
            (conn.width_pt * 4.5).max(7.0)
        } else {
            0.0
        };
        let bounds = polyline_bounds(&polyline, conn.width_pt * 0.5 + arrow_pad * 0.5);

        let color = conn
            .color
            .clone()
            .unwrap_or_else(|| theme.text_muted.clone());
        let label = conn
            .label
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|txt| {
                let mut st =
                    TextStyle::merged_over(conn.label_style.as_ref(), &theme.typography.caption);
                st.align = TextAlign::Center;
                st.valign = VerticalAlign::Middle;
                let fg = st
                    .color
                    .clone()
                    .unwrap_or_else(|| theme.text_primary.clone());
                let m = measurer.measure_text(
                    txt,
                    &st,
                    theme,
                    Some(220.0),
                    true,
                    Some((slide_id, &conn.id)),
                );
                let pad_x = 5.0f32;
                let pad_y = 2.5f32;
                let w = (m.width_pt + pad_x * 2.0).max(16.0);
                let h = (m.height_pt + pad_y * 2.0).max(12.0);
                let (pt, normal) = point_and_normal_at_t(&polyline, conn.label_pos.clamp(0.0, 1.0));
                let cx = pt[0] + normal[0] * conn.label_offset_pt;
                let cy = pt[1] + normal[1] * conn.label_offset_pt;
                ResolvedEdgeLabel {
                    text: txt.to_string(),
                    rect: Rect::new(cx - w * 0.5, cy - h * 0.5, w, h),
                    style: st,
                    fg,
                    bg: conn.label_bg.clone(),
                    resolved_latin: m.resolved_latin,
                    resolved_ea: m.resolved_ea,
                }
            });

        out.push(ResolvedConnector {
            id: conn.id.clone(),
            from_node: conn.from.node.clone(),
            to_node: conn.to.node.clone(),
            from_anchor: from_side,
            to_anchor: to_side,
            routing: conn.routing,
            start_arrow: conn.start_arrow,
            end_arrow: conn.end_arrow,
            color,
            width_pt: conn.width_pt.max(0.25),
            dashed: conn.dashed,
            z_index: conn.z_index,
            start_pt: p0,
            end_pt: p1,
            start_tangent,
            end_tangent,
            segments,
            polyline,
            bounds,
            label,
        });
    }
    out.sort_by_key(|c| c.z_index);
    out
}

pub fn choose_anchors(
    from: Rect,
    to: Rect,
    req_from: AnchorSide,
    req_to: AnchorSide,
) -> (AnchorSide, AnchorSide) {
    let (fx, fy) = from.center();
    let (tx, ty) = to.center();
    let dx = tx - fx;
    let dy = ty - fy;
    let (auto_from, auto_to) = if dx.abs() >= dy.abs() {
        if dx >= 0.0 {
            (AnchorSide::Right, AnchorSide::Left)
        } else {
            (AnchorSide::Left, AnchorSide::Right)
        }
    } else if dy >= 0.0 {
        (AnchorSide::Bottom, AnchorSide::Top)
    } else {
        (AnchorSide::Top, AnchorSide::Bottom)
    };
    (
        if req_from == AnchorSide::Auto {
            auto_from
        } else {
            req_from
        },
        if req_to == AnchorSide::Auto {
            auto_to
        } else {
            req_to
        },
    )
}

pub fn anchor_point(r: Rect, side: AnchorSide, offset: [f32; 2]) -> [f32; 2] {
    let (cx, cy) = r.center();
    let (bx, by) = match side {
        AnchorSide::Top => (cx, r.y),
        AnchorSide::Bottom => (cx, r.bottom()),
        AnchorSide::Left => (r.x, cy),
        AnchorSide::Right => (r.right(), cy),
        AnchorSide::TopLeft => (r.x, r.y),
        AnchorSide::TopRight => (r.right(), r.y),
        AnchorSide::BottomLeft => (r.x, r.bottom()),
        AnchorSide::BottomRight => (r.right(), r.bottom()),
        AnchorSide::Center | AnchorSide::Auto => (cx, cy),
    };
    [bx + offset[0], by + offset[1]]
}

pub(crate) fn side_normal(side: AnchorSide, from: [f32; 2], toward: [f32; 2]) -> [f32; 2] {
    match side {
        AnchorSide::Top => [0.0, -1.0],
        AnchorSide::Bottom => [0.0, 1.0],
        AnchorSide::Left => [-1.0, 0.0],
        AnchorSide::Right => [1.0, 0.0],
        AnchorSide::TopLeft => [
            -std::f32::consts::FRAC_1_SQRT_2,
            -std::f32::consts::FRAC_1_SQRT_2,
        ],
        AnchorSide::TopRight => [
            std::f32::consts::FRAC_1_SQRT_2,
            -std::f32::consts::FRAC_1_SQRT_2,
        ],
        AnchorSide::BottomLeft => [
            -std::f32::consts::FRAC_1_SQRT_2,
            std::f32::consts::FRAC_1_SQRT_2,
        ],
        AnchorSide::BottomRight => [
            std::f32::consts::FRAC_1_SQRT_2,
            std::f32::consts::FRAC_1_SQRT_2,
        ],
        AnchorSide::Center | AnchorSide::Auto => {
            let dx = toward[0] - from[0];
            let dy = toward[1] - from[1];
            let len = dx.hypot(dy).max(1e-4);
            [dx / len, dy / len]
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn route_segments(
    p0: [f32; 2],
    p1: [f32; 2],
    n0: [f32; 2],
    n1: [f32; 2],
    s0: AnchorSide,
    s1: AnchorSide,
    routing: ConnectorRouting,
    bend_pt: f32,
    corner_radius: f32,
) -> Vec<ConnectorSegment> {
    let dx = p1[0] - p0[0];
    let dy = p1[1] - p0[1];
    let dist = dx.hypot(dy);
    if dist < 1e-3 {
        return vec![ConnectorSegment::Line {
            x0: p0[0],
            y0: p0[1],
            x1: p1[0],
            y1: p1[1],
        }];
    }
    let perp = [-dy / dist, dx / dist];

    match routing {
        ConnectorRouting::Straight => {
            if bend_pt.abs() <= 0.5 {
                vec![ConnectorSegment::Line {
                    x0: p0[0],
                    y0: p0[1],
                    x1: p1[0],
                    y1: p1[1],
                }]
            } else {
                let mx = (p0[0] + p1[0]) * 0.5 + perp[0] * bend_pt;
                let my = (p0[1] + p1[1]) * 0.5 + perp[1] * bend_pt;
                let c1x = p0[0] + (2.0 / 3.0) * (mx - p0[0]);
                let c1y = p0[1] + (2.0 / 3.0) * (my - p0[1]);
                let c2x = p1[0] + (2.0 / 3.0) * (mx - p1[0]);
                let c2y = p1[1] + (2.0 / 3.0) * (my - p1[1]);
                vec![ConnectorSegment::Cubic {
                    x0: p0[0],
                    y0: p0[1],
                    c1x,
                    c1y,
                    c2x,
                    c2y,
                    x1: p1[0],
                    y1: p1[1],
                }]
            }
        }
        ConnectorRouting::Curved => {
            let handle = if s0 == s1 {
                (dist * 0.20).clamp(14.0, 44.0)
            } else {
                (dist * 0.36).clamp(16.0, 140.0)
            };
            let c1x = p0[0] + n0[0] * handle + perp[0] * bend_pt;
            let c1y = p0[1] + n0[1] * handle + perp[1] * bend_pt;
            let c2x = p1[0] + n1[0] * handle + perp[0] * bend_pt;
            let c2y = p1[1] + n1[1] * handle + perp[1] * bend_pt;
            vec![ConnectorSegment::Cubic {
                x0: p0[0],
                y0: p0[1],
                c1x,
                c1y,
                c2x,
                c2y,
                x1: p1[0],
                y1: p1[1],
            }]
        }
        ConnectorRouting::Elbow => {
            let h0 = matches!(s0, AnchorSide::Left | AnchorSide::Right);
            let h1 = matches!(s1, AnchorSide::Left | AnchorSide::Right);
            let v0 = matches!(s0, AnchorSide::Top | AnchorSide::Bottom);
            let v1 = matches!(s1, AnchorSide::Top | AnchorSide::Bottom);
            let stub = 16.0f32;
            let mut pts: Vec<[f32; 2]> = Vec::with_capacity(6);
            pts.push(p0);
            if h0 && h1 {
                if s0 == s1 {
                    // Same-side U-turn (e.g. Right -> Right)
                    let rail_x = if s0 == AnchorSide::Right {
                        p0[0].max(p1[0]) + stub + bend_pt
                    } else {
                        p0[0].min(p1[0]) - stub + bend_pt
                    };
                    pts.push([rail_x, p0[1]]);
                    pts.push([rail_x, p1[1]]);
                } else {
                    let mid_x = (p0[0] + p1[0]) * 0.5 + bend_pt;
                    pts.push([mid_x, p0[1]]);
                    pts.push([mid_x, p1[1]]);
                }
            } else if v0 && v1 {
                if s0 == s1 {
                    let rail_y = if s0 == AnchorSide::Bottom {
                        p0[1].max(p1[1]) + stub + bend_pt
                    } else {
                        p0[1].min(p1[1]) - stub + bend_pt
                    };
                    pts.push([p0[0], rail_y]);
                    pts.push([p1[0], rail_y]);
                } else {
                    let mid_y = (p0[1] + p1[1]) * 0.5 + bend_pt;
                    pts.push([p0[0], mid_y]);
                    pts.push([p1[0], mid_y]);
                }
            } else if h0 {
                if bend_pt.abs() <= 0.5 {
                    pts.push([p1[0], p0[1]]);
                } else {
                    let mid_x = p1[0] + bend_pt;
                    pts.push([mid_x, p0[1]]);
                    pts.push([mid_x, p1[1]]);
                }
            } else if bend_pt.abs() <= 0.5 {
                pts.push([p0[0], p1[1]]);
            } else {
                let mid_y = p1[1] + bend_pt;
                pts.push([p0[0], mid_y]);
                pts.push([p1[0], mid_y]);
            }
            pts.push(p1);
            pts_to_rounded_segments(&pts, corner_radius.max(0.0))
        }
        ConnectorRouting::Bracket => {
            // Smooth curly publication brace arching outward along `perp`.
            let amp = if bend_pt.abs() > 0.5 { bend_pt } else { 14.0 };
            let ux = dx / dist;
            let uy = dy / dist;
            let px = perp[0];
            let py = perp[1];
            let tip = [
                (p0[0] + p1[0]) * 0.5 + px * amp,
                (p0[1] + p1[1]) * 0.5 + py * amp,
            ];
            let q = dist * 0.25;
            let a = amp * 0.55;
            vec![
                ConnectorSegment::Cubic {
                    x0: p0[0],
                    y0: p0[1],
                    c1x: p0[0] + px * a + ux * (q * 0.2),
                    c1y: p0[1] + py * a + uy * (q * 0.2),
                    c2x: tip[0] - ux * q - px * (amp - a),
                    c2y: tip[1] - uy * q - py * (amp - a),
                    x1: tip[0],
                    y1: tip[1],
                },
                ConnectorSegment::Cubic {
                    x0: tip[0],
                    y0: tip[1],
                    c1x: tip[0] + ux * q - px * (amp - a),
                    c1y: tip[1] + uy * q - py * (amp - a),
                    c2x: p1[0] + px * a - ux * (q * 0.2),
                    c2y: p1[1] + py * a - uy * (q * 0.2),
                    x1: p1[0],
                    y1: p1[1],
                },
            ]
        }
    }
}

fn pts_to_rounded_segments(raw_pts: &[[f32; 2]], radius: f32) -> Vec<ConnectorSegment> {
    // Deduplicate consecutive coincident points.
    let mut pts: Vec<[f32; 2]> = Vec::with_capacity(raw_pts.len());
    for &p in raw_pts {
        if pts
            .last()
            .is_none_or(|prev| (prev[0] - p[0]).hypot(prev[1] - p[1]) > 0.25)
        {
            pts.push(p);
        }
    }
    if pts.len() < 2 {
        return Vec::new();
    }
    if radius <= 0.5 || pts.len() == 2 {
        return pts
            .windows(2)
            .map(|w| ConnectorSegment::Line {
                x0: w[0][0],
                y0: w[0][1],
                x1: w[1][0],
                y1: w[1][1],
            })
            .collect();
    }

    let mut segs = Vec::new();
    let mut cur = pts[0];
    for i in 1..(pts.len() - 1) {
        let prev = pts[i - 1];
        let corner = pts[i];
        let next = pts[i + 1];
        let v1 = [corner[0] - prev[0], corner[1] - prev[1]];
        let v2 = [next[0] - corner[0], next[1] - corner[1]];
        let l1 = v1[0].hypot(v1[1]);
        let l2 = v2[0].hypot(v2[1]);
        let r = radius.min(l1 * 0.45).min(l2 * 0.45);
        if r <= 0.5 {
            segs.push(ConnectorSegment::Line {
                x0: cur[0],
                y0: cur[1],
                x1: corner[0],
                y1: corner[1],
            });
            cur = corner;
            continue;
        }
        let p_in = [corner[0] - v1[0] / l1 * r, corner[1] - v1[1] / l1 * r];
        let p_out = [corner[0] + v2[0] / l2 * r, corner[1] + v2[1] / l2 * r];
        if (p_in[0] - cur[0]).hypot(p_in[1] - cur[1]) > 0.25 {
            segs.push(ConnectorSegment::Line {
                x0: cur[0],
                y0: cur[1],
                x1: p_in[0],
                y1: p_in[1],
            });
        }
        let k = 0.552_284_8;
        segs.push(ConnectorSegment::Cubic {
            x0: p_in[0],
            y0: p_in[1],
            c1x: p_in[0] + (corner[0] - p_in[0]) * k,
            c1y: p_in[1] + (corner[1] - p_in[1]) * k,
            c2x: p_out[0] + (corner[0] - p_out[0]) * k,
            c2y: p_out[1] + (corner[1] - p_out[1]) * k,
            x1: p_out[0],
            y1: p_out[1],
        });
        cur = p_out;
    }
    let last = pts[pts.len() - 1];
    if (last[0] - cur[0]).hypot(last[1] - cur[1]) > 0.25 {
        segs.push(ConnectorSegment::Line {
            x0: cur[0],
            y0: cur[1],
            x1: last[0],
            y1: last[1],
        });
    }
    segs
}

pub fn sample_polyline(segments: &[ConnectorSegment]) -> Vec<[f32; 2]> {
    let mut pts = Vec::new();
    for seg in segments {
        match *seg {
            ConnectorSegment::Line { x0, y0, x1, y1 } => {
                if pts.is_empty() {
                    pts.push([x0, y0]);
                }
                pts.push([x1, y1]);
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
                if pts.is_empty() {
                    pts.push([x0, y0]);
                }
                const STEPS: usize = 16;
                for i in 1..=STEPS {
                    let t = i as f32 / STEPS as f32;
                    let mt = 1.0 - t;
                    let x = mt * mt * mt * x0
                        + 3.0 * mt * mt * t * c1x
                        + 3.0 * mt * t * t * c2x
                        + t * t * t * x1;
                    let y = mt * mt * mt * y0
                        + 3.0 * mt * mt * t * c1y
                        + 3.0 * mt * t * t * c2y
                        + t * t * t * y1;
                    pts.push([x, y]);
                }
            }
        }
    }
    pts
}

fn compute_end_tangents(pts: &[[f32; 2]], p0: [f32; 2], p1: [f32; 2]) -> ([f32; 2], [f32; 2]) {
    let start_t = pts
        .iter()
        .skip(1)
        .find(|p| (p[0] - p0[0]).hypot(p[1] - p0[1]) > 0.25)
        .map(|p| {
            let dx = p[0] - p0[0];
            let dy = p[1] - p0[1];
            let l = dx.hypot(dy).max(1e-4);
            [dx / l, dy / l]
        })
        .unwrap_or([1.0, 0.0]);
    let end_t = pts
        .iter()
        .rev()
        .skip(1)
        .find(|p| (p1[0] - p[0]).hypot(p1[1] - p[1]) > 0.25)
        .map(|p| {
            let dx = p1[0] - p[0];
            let dy = p1[1] - p[1];
            let l = dx.hypot(dy).max(1e-4);
            [dx / l, dy / l]
        })
        .unwrap_or(start_t);
    (start_t, end_t)
}

fn polyline_bounds(pts: &[[f32; 2]], pad: f32) -> Rect {
    let Some(&first) = pts.first() else {
        return Rect::default();
    };
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (first[0], first[1], first[0], first[1]);
    for &p in pts.iter().skip(1) {
        min_x = min_x.min(p[0]);
        min_y = min_y.min(p[1]);
        max_x = max_x.max(p[0]);
        max_y = max_y.max(p[1]);
    }
    Rect::new(
        min_x - pad,
        min_y - pad,
        (max_x - min_x) + pad * 2.0,
        (max_y - min_y) + pad * 2.0,
    )
}

pub fn point_and_normal_at_t(pts: &[[f32; 2]], t: f32) -> ([f32; 2], [f32; 2]) {
    if pts.is_empty() {
        return ([0.0, 0.0], [0.0, -1.0]);
    }
    if pts.len() == 1 {
        return (pts[0], [0.0, -1.0]);
    }
    let mut total = 0.0f32;
    for w in pts.windows(2) {
        total += (w[1][0] - w[0][0]).hypot(w[1][1] - w[0][1]);
    }
    if total < 1e-4 {
        return (pts[0], [0.0, -1.0]);
    }
    let target = total * t.clamp(0.0, 1.0);
    let mut acc = 0.0f32;
    for w in pts.windows(2) {
        let dx = w[1][0] - w[0][0];
        let dy = w[1][1] - w[0][1];
        let len = dx.hypot(dy);
        if acc + len >= target || len < 1e-4 {
            let frac = if len > 1e-4 {
                ((target - acc) / len).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let pt = [w[0][0] + dx * frac, w[0][1] + dy * frac];
            let ux = dx / len.max(1e-4);
            let uy = dy / len.max(1e-4);
            // Upward/leftward normal preference for crisp readable labels.
            let mut n = [-uy, ux];
            if n[1] > 0.1 {
                n = [-n[0], -n[1]];
            }
            return (pt, n);
        }
        acc += len;
    }
    let last = pts[pts.len() - 1];
    (last, [0.0, -1.0])
}

/// Geometry primitives for drawing an arrowhead at `tip` pointing along unit vector `dir`.
#[derive(Debug, Clone)]
pub enum ArrowGraphic {
    Polygon(Vec<[f32; 2]>),
    Circle { cx: f32, cy: f32, r: f32 },
    Line { x0: f32, y0: f32, x1: f32, y1: f32 },
}

pub fn build_arrow_graphic(
    tip: [f32; 2],
    dir: [f32; 2],
    head: ArrowHead,
    stroke_w: f32,
) -> Option<ArrowGraphic> {
    let len = (stroke_w * 4.2).clamp(6.5, 13.0);
    let half_w = len * 0.44;
    let ux = dir[0];
    let uy = dir[1];
    let px = -uy;
    let py = ux;
    match head {
        ArrowHead::None => None,
        ArrowHead::Arrow => {
            let bx = tip[0] - ux * len;
            let by = tip[1] - uy * len;
            Some(ArrowGraphic::Polygon(vec![
                tip,
                [bx + px * half_w, by + py * half_w],
                [bx - px * half_w, by - py * half_w],
            ]))
        }
        ArrowHead::Stealth => {
            let bx = tip[0] - ux * len;
            let by = tip[1] - uy * len;
            let nx = tip[0] - ux * (len * 0.68);
            let ny = tip[1] - uy * (len * 0.68);
            Some(ArrowGraphic::Polygon(vec![
                tip,
                [bx + px * half_w, by + py * half_w],
                [nx, ny],
                [bx - px * half_w, by - py * half_w],
            ]))
        }
        ArrowHead::Dot => Some(ArrowGraphic::Circle {
            cx: tip[0],
            cy: tip[1],
            r: (stroke_w * 1.9).clamp(2.8, 5.5),
        }),
        ArrowHead::Diamond => {
            let hl = len * 0.52;
            let hw = half_w * 0.9;
            let cx = tip[0] - ux * hl;
            let cy = tip[1] - uy * hl;
            Some(ArrowGraphic::Polygon(vec![
                tip,
                [cx + px * hw, cy + py * hw],
                [tip[0] - ux * (hl * 2.0), tip[1] - uy * (hl * 2.0)],
                [cx - px * hw, cy - py * hw],
            ]))
        }
        ArrowHead::Bar => {
            let hw = half_w * 1.1;
            Some(ArrowGraphic::Line {
                x0: tip[0] + px * hw,
                y0: tip[1] + py * hw,
                x1: tip[0] - px * hw,
                y1: tip[1] - py * hw,
            })
        }
    }
}

/// Exact 2D segment-segment intersection test (returns intersection point when strictly crossing).
pub fn segments_intersect(
    a0: [f32; 2],
    a1: [f32; 2],
    b0: [f32; 2],
    b1: [f32; 2],
) -> Option<[f32; 2]> {
    let dax = a1[0] - a0[0];
    let day = a1[1] - a0[1];
    let dbx = b1[0] - b0[0];
    let dby = b1[1] - b0[1];
    let denom = dax * dby - day * dbx;
    if denom.abs() < 1e-6 {
        return None;
    }
    let rx = b0[0] - a0[0];
    let ry = b0[1] - a0[1];
    let t = (rx * dby - ry * dbx) / denom;
    let u = (rx * day - ry * dax) / denom;
    if (0.0..=1.0).contains(&t) && (0.0..=1.0).contains(&u) {
        Some([a0[0] + t * dax, a0[1] + t * day])
    } else {
        None
    }
}

/// Exact Liang-Barsky segment vs axis-aligned rectangle intersection test.
pub fn segment_intersects_rect(p0: [f32; 2], p1: [f32; 2], r: Rect) -> Option<[f32; 2]> {
    if r.width <= 0.0 || r.height <= 0.0 {
        return None;
    }
    let dx = p1[0] - p0[0];
    let dy = p1[1] - p0[1];
    let mut t0 = 0.0f32;
    let mut t1 = 1.0f32;
    let checks = [
        (-dx, p0[0] - r.x),
        (dx, r.right() - p0[0]),
        (-dy, p0[1] - r.y),
        (dy, r.bottom() - p0[1]),
    ];
    for (p, q) in checks {
        if p.abs() < 1e-6 {
            if q < 0.0 {
                return None;
            }
        } else {
            let t = q / p;
            if p < 0.0 {
                if t > t1 {
                    return None;
                }
                t0 = t0.max(t);
            } else {
                if t < t0 {
                    return None;
                }
                t1 = t1.min(t);
            }
        }
    }
    if t0 <= t1 {
        let tm = (t0 + t1) * 0.5;
        Some([p0[0] + dx * tm, p0[1] + dy * tm])
    } else {
        None
    }
}

/// Axis-aligned bounding box of a rectangle rotated clockwise around its center by `rotation_deg`.
pub fn rotated_rect_bounds(r: Rect, rotation_deg: f32) -> Rect {
    if rotation_deg.abs() <= 0.01 {
        return r;
    }
    let (cx, cy) = r.center();
    let (s, c) = rotation_deg.to_radians().sin_cos();
    let hw = r.width * 0.5;
    let hh = r.height * 0.5;
    let ex = hw * c.abs() + hh * s.abs();
    let ey = hw * s.abs() + hh * c.abs();
    Rect::new(cx - ex, cy - ey, ex * 2.0, ey * 2.0)
}
