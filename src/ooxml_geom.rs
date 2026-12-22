use crate::ir::{CustomPath, CustomSubpath, DecorShape, PathOp, Rect};
use roxmltree::Node as XmlNode;
use std::collections::HashMap;
use std::f64::consts::FRAC_PI_2;

const MAX_CUSTOM_PATH_OPS: usize = 4_096;

/// Parse `<a:prstGeom>` into a semantic `DecorShape` and corner radius (in pt).
pub(crate) fn parse_preset_geom(sp_pr: XmlNode<'_, '_>, rect: Rect) -> (DecorShape, f32) {
    let Some(pg) = sp_pr.children().find(|n| n.tag_name().name() == "prstGeom") else {
        return (DecorShape::Rect, 0.0);
    };
    match pg.attribute("prst").unwrap_or("rect") {
        "ellipse" => (DecorShape::Ellipse, 0.0),
        "triangle" | "rtTriangle" => (DecorShape::Triangle, 0.0),
        "diamond" | "flowChartDecision" => (DecorShape::Diamond, 0.0),
        "rightArrow" | "stripedRightArrow" | "notchedRightArrow" => (DecorShape::RightArrow, 0.0),
        "leftArrow" => (DecorShape::LeftArrow, 0.0),
        "upArrow" => (DecorShape::UpArrow, 0.0),
        "downArrow" => (DecorShape::DownArrow, 0.0),
        "chevron" => (DecorShape::Chevron, 0.0),
        "parallelogram" | "flowChartInputOutput" => (DecorShape::Parallelogram, 0.0),
        "trapezoid" | "flowChartManualOperation" => (DecorShape::Trapezoid, 0.0),
        "homePlate" | "pentagon" => (DecorShape::Pentagon, 0.0),
        "hexagon" | "flowChartPreparation" => (DecorShape::Hexagon, 0.0),
        "octagon" => (DecorShape::Octagon, 0.0),
        "plus" | "mathPlus" => (DecorShape::Plus, 0.0),
        "star5" | "star4" | "star6" | "star8" => (DecorShape::Star5, 0.0),
        "wedgeRoundRectCallout" | "wedgeRectCallout" | "wedgeEllipseCallout" | "cloudCallout" => {
            (DecorShape::Callout, 0.0)
        }
        "line" | "straightConnector1" => (
            if rect.width >= rect.height {
                DecorShape::LineH
            } else {
                DecorShape::LineV
            },
            0.0,
        ),
        "roundRect"
        | "snip1Rect"
        | "snip2SameRect"
        | "round1Rect"
        | "round2SameRect"
        | "flowChartAlternateProcess"
        | "flowChartTerminator" => {
            let adj = pg
                .descendants()
                .find(|n| n.tag_name().name() == "gd" && n.attribute("name") == Some("adj"))
                .and_then(|n| n.attribute("fmla"))
                .and_then(|f| f.strip_prefix("val "))
                .and_then(|v| v.parse::<f32>().ok())
                .unwrap_or(16_667.0);
            let r = (adj / 100_000.0).clamp(0.0, 0.5) * rect.width.min(rect.height);
            (DecorShape::RoundRect, r)
        }
        _ => (DecorShape::Rect, 0.0),
    }
}

/// Parse `<a:custGeom>` (with `<a:avLst>` / `<a:gdLst>` formulas and `<a:pathLst>` Bezier/arc ops)
/// into a normalized `CustomPath` relative to the shape's box.
pub(crate) fn parse_custom_geom(
    sp_pr: XmlNode<'_, '_>,
    shape_w_pt: f64,
    shape_h_pt: f64,
) -> Option<CustomPath> {
    let cg = sp_pr
        .children()
        .find(|n| n.tag_name().name() == "custGeom")?;
    let path_lst = cg.children().find(|n| n.tag_name().name() == "pathLst")?;

    let w_emu = (shape_w_pt.abs() * 12_700.0).max(1.0);
    let h_emu = (shape_h_pt.abs() * 12_700.0).max(1.0);
    let mut guides = init_builtin_guides(w_emu, h_emu);

    for list_tag in ["avLst", "gdLst"] {
        if let Some(lst) = cg.children().find(|n| n.tag_name().name() == list_tag) {
            for gd in lst.children().filter(|n| n.tag_name().name() == "gd") {
                if let (Some(name), Some(fmla)) = (gd.attribute("name"), gd.attribute("fmla"))
                    && let Some(val) = eval_guide_formula(fmla, &guides)
                    && val.is_finite()
                {
                    guides.insert(name.to_string(), val);
                }
            }
        }
    }

    let mut subpaths = Vec::new();
    let mut total_ops = 0usize;

    for path in path_lst
        .children()
        .filter(|n| n.tag_name().name() == "path")
    {
        let pw = path
            .attribute("w")
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| *v > 0.0)
            .unwrap_or(w_emu);
        let ph = path
            .attribute("h")
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| *v > 0.0)
            .unwrap_or(h_emu);
        let fill = path.attribute("fill") != Some("none");
        let stroke = !matches!(path.attribute("stroke"), Some("0" | "false"));

        let mut ops = Vec::new();
        let mut cur = (0.0f64, 0.0f64);
        let mut start = (0.0f64, 0.0f64);

        for cmd in path.children().filter(|n| n.is_element()) {
            if total_ops >= MAX_CUSTOM_PATH_OPS {
                break;
            }
            match cmd.tag_name().name() {
                "moveTo" => {
                    if let Some((x, y)) = first_pt(cmd, &guides) {
                        cur = (x, y);
                        start = cur;
                        ops.push(PathOp::MoveTo {
                            x: (x / pw) as f32,
                            y: (y / ph) as f32,
                        });
                        total_ops += 1;
                    }
                }
                "lnTo" => {
                    if let Some((x, y)) = first_pt(cmd, &guides) {
                        cur = (x, y);
                        ops.push(PathOp::LineTo {
                            x: (x / pw) as f32,
                            y: (y / ph) as f32,
                        });
                        total_ops += 1;
                    }
                }
                "quadBezTo" => {
                    let pts = collect_pts(cmd, &guides);
                    if pts.len() >= 2 {
                        let (cx, cy) = pts[0];
                        let (x, y) = pts[1];
                        cur = (x, y);
                        ops.push(PathOp::QuadTo {
                            cx: (cx / pw) as f32,
                            cy: (cy / ph) as f32,
                            x: (x / pw) as f32,
                            y: (y / ph) as f32,
                        });
                        total_ops += 1;
                    }
                }
                "cubicBezTo" => {
                    let pts = collect_pts(cmd, &guides);
                    if pts.len() >= 3 {
                        let (c1x, c1y) = pts[0];
                        let (c2x, c2y) = pts[1];
                        let (x, y) = pts[2];
                        cur = (x, y);
                        ops.push(PathOp::CubicTo {
                            c1x: (c1x / pw) as f32,
                            c1y: (c1y / ph) as f32,
                            c2x: (c2x / pw) as f32,
                            c2y: (c2y / ph) as f32,
                            x: (x / pw) as f32,
                            y: (y / ph) as f32,
                        });
                        total_ops += 1;
                    }
                }
                "arcTo" => {
                    let wr = cmd
                        .attribute("wR")
                        .and_then(|v| resolve_arg(v, &guides))
                        .unwrap_or(0.0)
                        .abs();
                    let hr = cmd
                        .attribute("hR")
                        .and_then(|v| resolve_arg(v, &guides))
                        .unwrap_or(0.0)
                        .abs();
                    let st_ang = cmd
                        .attribute("stAng")
                        .and_then(|v| resolve_arg(v, &guides))
                        .unwrap_or(0.0);
                    let sw_ang = cmd
                        .attribute("swAng")
                        .and_then(|v| resolve_arg(v, &guides))
                        .unwrap_or(0.0);
                    if wr > 1e-6 && hr > 1e-6 && sw_ang.abs() > 1e-6 {
                        let st = (st_ang / 60_000.0).to_radians();
                        let sw = (sw_ang / 60_000.0).to_radians();
                        let cx = cur.0 - wr * st.cos();
                        let cy = cur.1 - hr * st.sin();
                        let segs = (sw.abs() / FRAC_PI_2).ceil().clamp(1.0, 16.0) as usize;
                        let step = sw / segs as f64;
                        let k = (4.0 / 3.0) * (step * 0.25).tan();
                        for i in 0..segs {
                            if total_ops >= MAX_CUSTOM_PATH_OPS {
                                break;
                            }
                            let a0 = st + step * i as f64;
                            let a1 = a0 + step;
                            let (s0, c0) = a0.sin_cos();
                            let (s1, c1) = a1.sin_cos();
                            let p0x = cx + wr * c0;
                            let p0y = cy + hr * s0;
                            let p1x = cx + wr * c1;
                            let p1y = cy + hr * s1;
                            let c1x = p0x - k * wr * s0;
                            let c1y = p0y + k * hr * c0;
                            let c2x = p1x + k * wr * s1;
                            let c2y = p1y - k * hr * c1;
                            ops.push(PathOp::CubicTo {
                                c1x: (c1x / pw) as f32,
                                c1y: (c1y / ph) as f32,
                                c2x: (c2x / pw) as f32,
                                c2y: (c2y / ph) as f32,
                                x: (p1x / pw) as f32,
                                y: (p1y / ph) as f32,
                            });
                            cur = (p1x, p1y);
                            total_ops += 1;
                        }
                    }
                }
                "close" => {
                    cur = start;
                    ops.push(PathOp::Close);
                    total_ops += 1;
                }
                _ => {}
            }
        }

        if !ops.is_empty() {
            subpaths.push(CustomSubpath { fill, stroke, ops });
        }
    }

    if subpaths.is_empty() {
        None
    } else {
        Some(CustomPath { subpaths })
    }
}

/// Build a connector custom path from `(0, 0)` to `(1, 1)` (diagonal) or mid-axis (flat),
/// optionally adding crisp filled arrowheads for `headEnd` / `tailEnd`.
pub(crate) fn build_connector_path(
    rect: Rect,
    has_head_arrow: bool,
    has_tail_arrow: bool,
) -> Option<CustomPath> {
    let diagonal = rect.width > 4.0 && rect.height > 4.0;
    if !diagonal && !has_head_arrow && !has_tail_arrow {
        return None;
    }
    let (x0, y0, x1, y1) = if diagonal {
        (0.0f32, 0.0f32, 1.0f32, 1.0f32)
    } else if rect.width >= rect.height {
        (0.0, 0.5, 1.0, 0.5)
    } else {
        (0.5, 0.0, 0.5, 1.0)
    };

    let mut subpaths = vec![CustomSubpath {
        fill: false,
        stroke: true,
        ops: vec![
            PathOp::MoveTo { x: x0, y: y0 },
            PathOp::LineTo { x: x1, y: y1 },
        ],
    }];

    let rw = rect.width.max(1.0);
    let rh = rect.height.max(1.0);
    let dx = (x1 - x0) * rw;
    let dy = (y1 - y0) * rh;
    let len = dx.hypot(dy);
    if len > 2.0 {
        let ux = dx / len;
        let uy = dy / len;
        let px = -uy;
        let py = ux;
        let ah = (len * 0.16).clamp(5.0, 10.0);
        let aw = ah * 0.55;

        let push_arrow = |subpaths: &mut Vec<CustomSubpath>, tip_x: f32, tip_y: f32, dir: f32| {
            let bx = tip_x * rw - dir * ux * ah;
            let by = tip_y * rh - dir * uy * ah;
            let lx = (bx + px * aw) / rw;
            let ly = (by + py * aw) / rh;
            let rx = (bx - px * aw) / rw;
            let ry = (by - py * aw) / rh;
            subpaths.push(CustomSubpath {
                fill: true,
                stroke: false,
                ops: vec![
                    PathOp::MoveTo { x: tip_x, y: tip_y },
                    PathOp::LineTo { x: lx, y: ly },
                    PathOp::LineTo { x: rx, y: ry },
                    PathOp::Close,
                ],
            });
        };
        if has_tail_arrow {
            push_arrow(&mut subpaths, x1, y1, 1.0);
        }
        if has_head_arrow {
            push_arrow(&mut subpaths, x0, y0, -1.0);
        }
    }

    Some(CustomPath { subpaths })
}

fn init_builtin_guides(w: f64, h: f64) -> HashMap<String, f64> {
    let ss = w.min(h);
    let ls = w.max(h);
    let mut m = HashMap::with_capacity(40);
    let pairs: [(&str, f64); 34] = [
        ("l", 0.0),
        ("t", 0.0),
        ("r", w),
        ("b", h),
        ("w", w),
        ("h", h),
        ("hc", w * 0.5),
        ("vc", h * 0.5),
        ("wd2", w * 0.5),
        ("hd2", h * 0.5),
        ("wd4", w * 0.25),
        ("hd4", h * 0.25),
        ("wd5", w / 5.0),
        ("hd5", h / 5.0),
        ("wd6", w / 6.0),
        ("hd6", h / 6.0),
        ("wd8", w / 8.0),
        ("hd8", h / 8.0),
        ("wd10", w / 10.0),
        ("hd10", h / 10.0),
        ("wd12", w / 12.0),
        ("hd12", h / 12.0),
        ("wd32", w / 32.0),
        ("hd32", h / 32.0),
        ("ss", ss),
        ("ls", ls),
        ("ssd2", ss * 0.5),
        ("ssd4", ss * 0.25),
        ("ssd6", ss / 6.0),
        ("ssd8", ss / 8.0),
        ("cd2", 10_800_000.0),
        ("cd4", 5_400_000.0),
        ("cd8", 2_700_000.0),
        ("3cd4", 16_200_000.0),
    ];
    for (k, v) in pairs {
        m.insert(k.to_string(), v);
    }
    m.insert("3cd8".to_string(), 8_100_000.0);
    m.insert("5cd8".to_string(), 13_500_000.0);
    m.insert("7cd8".to_string(), 18_900_000.0);
    m
}

fn resolve_arg(token: &str, guides: &HashMap<String, f64>) -> Option<f64> {
    if let Some(&v) = guides.get(token) {
        return Some(v);
    }
    token.parse::<f64>().ok()
}

fn eval_guide_formula(fmla: &str, guides: &HashMap<String, f64>) -> Option<f64> {
    let mut parts = fmla.split_whitespace();
    let op = parts.next()?;
    let mut a = || parts.next().and_then(|t| resolve_arg(t, guides));
    match op {
        "val" => a(),
        "abs" => a().map(f64::abs),
        "sqrt" => a().map(|x| x.max(0.0).sqrt()),
        "+-" => {
            let (x, y, z) = (a()?, a()?, a()?);
            Some(x + y - z)
        }
        "*/" => {
            let (x, y, z) = (a()?, a()?, a()?);
            if z.abs() < 1e-12 {
                None
            } else {
                Some(x * y / z)
            }
        }
        "+/" => {
            let (x, y, z) = (a()?, a()?, a()?);
            if z.abs() < 1e-12 {
                None
            } else {
                Some((x + y) / z)
            }
        }
        "?:" => {
            let (x, y, z) = (a()?, a()?, a()?);
            Some(if x > 0.0 { y } else { z })
        }
        "min" => {
            let (x, y) = (a()?, a()?);
            Some(x.min(y))
        }
        "max" => {
            let (x, y) = (a()?, a()?);
            Some(x.max(y))
        }
        "mid" => {
            let (x, y) = (a()?, a()?);
            Some((x + y) * 0.5)
        }
        "pin" => {
            let (x, y, z) = (a()?, a()?, a()?);
            let (lo, hi) = if x <= z { (x, z) } else { (z, x) };
            Some(y.clamp(lo, hi))
        }
        "mod" => {
            let (x, y, z) = (a()?, a()?, a()?);
            Some((x * x + y * y + z * z).sqrt())
        }
        "sin" => {
            let (x, y) = (a()?, a()?);
            Some(x * (y / 60_000.0).to_radians().sin())
        }
        "cos" => {
            let (x, y) = (a()?, a()?);
            Some(x * (y / 60_000.0).to_radians().cos())
        }
        "tan" => {
            let (x, y) = (a()?, a()?);
            Some(x * (y / 60_000.0).to_radians().tan())
        }
        "at2" => {
            let (x, y) = (a()?, a()?);
            Some(y.atan2(x).to_degrees() * 60_000.0)
        }
        "cat2" => {
            let (x, y, z) = (a()?, a()?, a()?);
            Some(x * z.atan2(y).cos())
        }
        "sat2" => {
            let (x, y, z) = (a()?, a()?, a()?);
            Some(x * z.atan2(y).sin())
        }
        _ => None,
    }
}

fn first_pt(cmd: XmlNode<'_, '_>, guides: &HashMap<String, f64>) -> Option<(f64, f64)> {
    let pt = cmd.children().find(|n| n.tag_name().name() == "pt")?;
    let x = resolve_arg(pt.attribute("x")?, guides)?;
    let y = resolve_arg(pt.attribute("y")?, guides)?;
    if x.is_finite() && y.is_finite() {
        Some((x, y))
    } else {
        None
    }
}

fn collect_pts(cmd: XmlNode<'_, '_>, guides: &HashMap<String, f64>) -> Vec<(f64, f64)> {
    cmd.children()
        .filter(|n| n.tag_name().name() == "pt")
        .filter_map(|pt| {
            let x = resolve_arg(pt.attribute("x")?, guides)?;
            let y = resolve_arg(pt.attribute("y")?, guides)?;
            if x.is_finite() && y.is_finite() {
                Some((x, y))
            } else {
                None
            }
        })
        .collect()
}
