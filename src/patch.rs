use crate::connectors::{
    ResolvedConnector, anchor_point, point_and_normal_at_t, route_segments, sample_polyline,
    segment_intersects_rect, segments_intersect, side_normal,
};
use crate::critique::{
    CritiqueReport, CrossingKind, IssueDetail, OverflowAxis, SlideEdge, participates_in_overlap,
    pick_accessible_fg,
};
use crate::ir::{
    Anchor, AnchorSide, BulletItem, ConnectorRouting, Deck, Dim, Edges, Fill, HexColor, Node,
    NodeConstraints, NodeKind, Placement, Rect, TextStyleOverride,
};
use crate::layout::{ResolvedDeck, ResolvedNode, ResolvedSlide};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum PatchError {
    #[error("slide '{0}' not found")]
    SlideNotFound(String),
    #[error("node '{node_id}' not found in slide '{slide_id}'")]
    NodeNotFound { slide_id: String, node_id: String },
    #[error("connector '{connector_id}' not found in slide '{slide_id}'")]
    ConnectorNotFound {
        slide_id: String,
        connector_id: String,
    },
    #[error("operation '{op}' is not applicable to node '{node_id}'")]
    UnsupportedNodeKind { op: &'static str, node_id: String },
    #[error("node '{0}' has lock_size=true and cannot be resized")]
    SizeLocked(String),
    #[error("node '{0}' has lock_position=true and cannot be moved")]
    PositionLocked(String),
    #[error("node '{0}' has lock_text=true and cannot have its text mutated")]
    TextLocked(String),
    #[error("invalid patch value: {0}")]
    InvalidValue(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PatchSet {
    #[serde(default = "default_version")]
    pub version: String,
    pub ops: Vec<PatchOp>,
}

fn default_version() -> String {
    "0.2.0".to_string()
}

/// Controlled, constraint-checked semantic patch operations for the `--critique` review loop.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum PatchOp {
    SetFontSize {
        slide_id: String,
        node_id: String,
        size_pt: f32,
    },
    ScaleFontSize {
        slide_id: String,
        node_id: String,
        factor: f32,
        min_pt: f32,
    },
    SetLineHeight {
        slide_id: String,
        node_id: String,
        line_height: f32,
    },
    SetHeight {
        slide_id: String,
        node_id: String,
        height: Dim,
    },
    SetWidth {
        slide_id: String,
        node_id: String,
        width: Dim,
    },
    SetPadding {
        slide_id: String,
        node_id: String,
        padding: Edges,
    },
    SetGap {
        slide_id: String,
        node_id: String,
        gap_pt: f32,
    },
    SetPosition {
        slide_id: String,
        node_id: String,
        x_pt: f32,
        y_pt: f32,
    },
    SetTextColor {
        slide_id: String,
        node_id: String,
        color: HexColor,
    },
    SetBackgroundColor {
        slide_id: String,
        node_id: String,
        color: Fill,
    },
    ReplaceText {
        slide_id: String,
        node_id: String,
        text: String,
    },
    SetBullets {
        slide_id: String,
        node_id: String,
        items: Vec<BulletItem>,
    },
    SetConstraints {
        slide_id: String,
        node_id: String,
        constraints: NodeConstraints,
    },
    AdjustConnectorLabel {
        slide_id: String,
        connector_id: String,
        label_t: f32,
        label_offset_pt: f32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label_bg: Option<HexColor>,
    },
    AdjustConnectorRouting {
        slide_id: String,
        connector_id: String,
        routing: ConnectorRouting,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        curve_offset_pt: Option<f32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from_anchor: Option<AnchorSide>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to_anchor: Option<AnchorSide>,
    },
    ExpandCanvas {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        width_pt: Option<f32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        height_pt: Option<f32>,
        #[serde(default)]
        shift_x_pt: f32,
        #[serde(default)]
        shift_y_pt: f32,
    },
}

/// Pure function applying `ops` to a cloned `Deck`, enforcing `lock_size`, `lock_position`, `lock_text`.
pub fn apply_patches(deck: &Deck, ops: &[PatchOp]) -> Result<Deck, PatchError> {
    let mut next = deck.clone();
    for op in ops {
        apply_one(&mut next, op)?;
    }
    Ok(next)
}

fn apply_one(deck: &mut Deck, op: &PatchOp) -> Result<(), PatchError> {
    match op {
        PatchOp::SetFontSize {
            slide_id,
            node_id,
            size_pt,
        } => {
            if !size_pt.is_finite() || !(1.0..=500.0).contains(size_pt) {
                return Err(PatchError::InvalidValue(format!("size_pt={size_pt}")));
            }
            let node = find_node_mut(deck, slide_id, node_id)?;
            let ts = text_style_slot_mut(node, "set_font_size")?;
            ts.get_or_insert_with(Default::default).size_pt = Some(*size_pt);
        }
        PatchOp::ScaleFontSize {
            slide_id,
            node_id,
            factor,
            min_pt,
        } => {
            if !factor.is_finite() || *factor <= 0.0 || !min_pt.is_finite() || *min_pt <= 0.0 {
                return Err(PatchError::InvalidValue(format!(
                    "factor={factor}, min_pt={min_pt}"
                )));
            }
            let theme = deck.theme.clone();
            let node = find_node_mut(deck, slide_id, node_id)?;
            let current =
                current_font_size(node, &theme).ok_or_else(|| PatchError::UnsupportedNodeKind {
                    op: "scale_font_size",
                    node_id: node_id.clone(),
                })?;
            let floor = node.constraints.min_font_pt.unwrap_or(*min_pt).max(*min_pt);
            let scaled = (current * *factor).max(floor).min(current.max(floor));
            let rounded = (scaled * 2.0).round() / 2.0;
            let ts = text_style_slot_mut(node, "scale_font_size")?;
            ts.get_or_insert_with(Default::default).size_pt = Some(rounded.max(floor));
        }
        PatchOp::SetLineHeight {
            slide_id,
            node_id,
            line_height,
        } => {
            if !line_height.is_finite() || !(0.8..=3.0).contains(line_height) {
                return Err(PatchError::InvalidValue(format!(
                    "line_height={line_height} out of [0.8, 3.0]"
                )));
            }
            let node = find_node_mut(deck, slide_id, node_id)?;
            let ts = text_style_slot_mut(node, "set_line_height")?;
            ts.get_or_insert_with(Default::default).line_height = Some(*line_height);
        }
        PatchOp::SetHeight {
            slide_id,
            node_id,
            height,
        } => {
            let node = find_node_mut(deck, slide_id, node_id)?;
            if node.constraints.lock_size {
                return Err(PatchError::SizeLocked(node_id.clone()));
            }
            node.height = *height;
        }
        PatchOp::SetWidth {
            slide_id,
            node_id,
            width,
        } => {
            let node = find_node_mut(deck, slide_id, node_id)?;
            if node.constraints.lock_size {
                return Err(PatchError::SizeLocked(node_id.clone()));
            }
            node.width = *width;
        }
        PatchOp::SetPadding {
            slide_id,
            node_id,
            padding,
        } => {
            for v in [padding.top, padding.right, padding.bottom, padding.left] {
                if !v.is_finite() || v < 0.0 {
                    return Err(PatchError::InvalidValue(format!("padding={padding:?}")));
                }
            }
            let node = find_node_mut(deck, slide_id, node_id)?;
            node.style.padding = *padding;
        }
        PatchOp::SetGap {
            slide_id,
            node_id,
            gap_pt,
        } => {
            if !gap_pt.is_finite() || *gap_pt < 0.0 {
                return Err(PatchError::InvalidValue(format!("gap_pt={gap_pt}")));
            }
            let node = find_node_mut(deck, slide_id, node_id)?;
            match &mut node.kind {
                NodeKind::Container { layout, .. } => layout.gap_pt = *gap_pt,
                NodeKind::Cards { gap_pt: g, .. } => *g = *gap_pt,
                NodeKind::BulletList { item_gap_pt, .. } => *item_gap_pt = *gap_pt,
                _ => {
                    return Err(PatchError::UnsupportedNodeKind {
                        op: "set_gap",
                        node_id: node_id.clone(),
                    });
                }
            }
        }
        PatchOp::SetPosition {
            slide_id,
            node_id,
            x_pt,
            y_pt,
        } => {
            if !x_pt.is_finite() || !y_pt.is_finite() {
                return Err(PatchError::InvalidValue(format!("pos=({x_pt}, {y_pt})")));
            }
            let node = find_node_mut(deck, slide_id, node_id)?;
            if node.constraints.lock_position {
                return Err(PatchError::PositionLocked(node_id.clone()));
            }
            match &mut node.placement {
                Placement::Absolute {
                    x_pt: x, y_pt: y, ..
                } => {
                    *x = *x_pt;
                    *y = *y_pt;
                }
                Placement::Flow => {
                    return Err(PatchError::UnsupportedNodeKind {
                        op: "set_position (requires absolute placement)",
                        node_id: node_id.clone(),
                    });
                }
            }
        }
        PatchOp::SetTextColor {
            slide_id,
            node_id,
            color,
        } => {
            color
                .parse_rgba()
                .map_err(|e| PatchError::InvalidValue(e.to_string()))?;
            let node = find_node_mut(deck, slide_id, node_id)?;
            let ts = text_style_slot_mut(node, "set_text_color")?;
            ts.get_or_insert_with(Default::default).color = Some(color.clone());
        }
        PatchOp::SetBackgroundColor {
            slide_id,
            node_id,
            color,
        } => {
            color
                .validate(node_id)
                .map_err(|e| PatchError::InvalidValue(e.to_string()))?;
            let node = find_node_mut(deck, slide_id, node_id)?;
            node.style.fill = Some(color.clone());
        }
        PatchOp::ReplaceText {
            slide_id,
            node_id,
            text,
        } => {
            let node = find_node_mut(deck, slide_id, node_id)?;
            if node.constraints.lock_text {
                return Err(PatchError::TextLocked(node_id.clone()));
            }
            match &mut node.kind {
                NodeKind::Title { text: t, runs, .. }
                | NodeKind::Subtitle { text: t, runs, .. }
                | NodeKind::Body { text: t, runs, .. } => {
                    *t = text.clone();
                    runs.clear();
                }
                NodeKind::Decor { label, .. } => *label = Some(text.clone()),
                _ => {
                    return Err(PatchError::UnsupportedNodeKind {
                        op: "replace_text",
                        node_id: node_id.clone(),
                    });
                }
            }
        }
        PatchOp::SetBullets {
            slide_id,
            node_id,
            items,
        } => {
            let node = find_node_mut(deck, slide_id, node_id)?;
            if node.constraints.lock_text {
                return Err(PatchError::TextLocked(node_id.clone()));
            }
            match &mut node.kind {
                NodeKind::BulletList { items: cur, .. } => *cur = items.clone(),
                _ => {
                    return Err(PatchError::UnsupportedNodeKind {
                        op: "set_bullets",
                        node_id: node_id.clone(),
                    });
                }
            }
        }
        PatchOp::SetConstraints {
            slide_id,
            node_id,
            constraints,
        } => {
            let node = find_node_mut(deck, slide_id, node_id)?;
            node.constraints = constraints.clone();
        }
        PatchOp::AdjustConnectorLabel {
            slide_id,
            connector_id,
            label_t,
            label_offset_pt,
            label_bg,
        } => {
            if !label_t.is_finite()
                || !(0.05..=0.95).contains(label_t)
                || !label_offset_pt.is_finite()
                || !(-240.0..=240.0).contains(label_offset_pt)
            {
                return Err(PatchError::InvalidValue(format!(
                    "label_t={label_t}, label_offset_pt={label_offset_pt}"
                )));
            }
            if let Some(bg) = label_bg {
                bg.parse_rgba()
                    .map_err(|e| PatchError::InvalidValue(e.to_string()))?;
            }
            let slide = deck
                .slides
                .iter_mut()
                .find(|s| s.id == *slide_id)
                .ok_or_else(|| PatchError::SlideNotFound(slide_id.clone()))?;
            let conn = slide
                .connectors
                .iter_mut()
                .find(|c| c.id == *connector_id)
                .ok_or_else(|| PatchError::ConnectorNotFound {
                    slide_id: slide_id.clone(),
                    connector_id: connector_id.clone(),
                })?;
            conn.label_pos = *label_t;
            conn.label_offset_pt = *label_offset_pt;
            if let Some(bg) = label_bg {
                conn.label_bg = Some(bg.clone());
            }
        }
        PatchOp::AdjustConnectorRouting {
            slide_id,
            connector_id,
            routing,
            curve_offset_pt,
            from_anchor,
            to_anchor,
        } => {
            if let Some(off) = curve_offset_pt
                && (!off.is_finite() || !(-400.0..=400.0).contains(off))
            {
                return Err(PatchError::InvalidValue(format!("curve_offset_pt={off}")));
            }
            let slide = deck
                .slides
                .iter_mut()
                .find(|s| s.id == *slide_id)
                .ok_or_else(|| PatchError::SlideNotFound(slide_id.clone()))?;
            let conn = slide
                .connectors
                .iter_mut()
                .find(|c| c.id == *connector_id)
                .ok_or_else(|| PatchError::ConnectorNotFound {
                    slide_id: slide_id.clone(),
                    connector_id: connector_id.clone(),
                })?;
            conn.routing = *routing;
            if let Some(off) = curve_offset_pt {
                conn.bend_pt = *off;
            }
            if let Some(fa) = from_anchor {
                conn.from.anchor = *fa;
            }
            if let Some(ta) = to_anchor {
                conn.to.anchor = *ta;
            }
        }
        PatchOp::ExpandCanvas {
            width_pt,
            height_pt,
            shift_x_pt,
            shift_y_pt,
        } => {
            if !shift_x_pt.is_finite() || !shift_y_pt.is_finite() {
                return Err(PatchError::InvalidValue(format!(
                    "shift=({shift_x_pt}, {shift_y_pt})"
                )));
            }
            let mut canvas = deck.canvas.materialized();
            canvas.preset = None;
            if let Some(w) = width_pt {
                if !w.is_finite() || !(16.0..=10_000.0).contains(w) {
                    return Err(PatchError::InvalidValue(format!("width_pt={w}")));
                }
                canvas.width_pt = *w;
            }
            if let Some(h) = height_pt {
                if !h.is_finite() || !(16.0..=10_000.0).contains(h) {
                    return Err(PatchError::InvalidValue(format!("height_pt={h}")));
                }
                canvas.height_pt = *h;
            }
            if *shift_x_pt > 0.0 {
                canvas.safe_margin.left += *shift_x_pt;
            }
            if *shift_y_pt > 0.0 {
                canvas.safe_margin.top += *shift_y_pt;
            }
            deck.canvas = canvas;
            if *shift_x_pt != 0.0 || *shift_y_pt != 0.0 {
                for slide in &mut deck.slides {
                    for node in &mut slide.nodes {
                        shift_absolute_node(node, *shift_x_pt, *shift_y_pt);
                    }
                }
            }
        }
    }
    Ok(())
}

/// Propose safe, deterministic patches from a `CritiqueReport`.
/// Respects `lock_size`, `lock_position`, `lock_text`, and `min_font_pt`.
pub fn suggest_patches(
    deck: &Deck,
    resolved: &ResolvedDeck,
    report: &CritiqueReport,
) -> Vec<PatchOp> {
    let mut ops = Vec::new();
    let mut touched: HashSet<(String, String, &'static str)> = HashSet::new();

    for issue in &report.issues {
        let Some(slide) = deck.slides.iter().find(|s| s.id == issue.slide_id) else {
            continue;
        };
        let Some(res_slide) = resolved.slides.iter().find(|s| s.id == issue.slide_id) else {
            continue;
        };

        if let IssueDetail::ElementOverlap {
            pair,
            caused_by_overflow,
            ..
        } = &issue.detail
        {
            if *caused_by_overflow {
                // Prioritize fixing the upstream TEXT_OVERFLOW instead of scattering shapes.
                continue;
            }
            propose_overlap_fix(slide, res_slide, pair, &mut touched, &mut ops);
            continue;
        }

        if let IssueDetail::LabelOverlap { connector_id, .. } = &issue.detail {
            propose_label_overlap_fix(
                deck,
                slide,
                res_slide,
                resolved.canvas.rect(),
                connector_id,
                &mut touched,
                &mut ops,
            );
            continue;
        }

        if let IssueDetail::ArrowCrossing { pair, kind, .. } = &issue.detail {
            propose_arrow_crossing_fix(
                slide,
                res_slide,
                resolved.canvas.rect(),
                pair,
                *kind,
                &mut touched,
                &mut ops,
            );
            continue;
        }

        if let IssueDetail::ViewboxCrop {
            required_viewbox, ..
        } = &issue.detail
        {
            if touched.insert((slide.id.clone(), "__canvas__".to_string(), "viewbox")) {
                let canvas_rect = resolved.canvas.rect();
                let [rv_x, rv_y, rv_w, rv_h] = *required_viewbox;
                let shift_x = if rv_x < 0.0 {
                    (-rv_x + 8.0).ceil()
                } else {
                    0.0
                };
                let shift_y = if rv_y < 0.0 {
                    (-rv_y + 8.0).ceil()
                } else {
                    0.0
                };
                let target_w = (rv_x + rv_w + shift_x + 8.0)
                    .max(canvas_rect.width + shift_x)
                    .ceil();
                let target_h = (rv_y + rv_h + shift_y + 8.0)
                    .max(canvas_rect.height + shift_y)
                    .ceil();
                let width_pt = if target_w > canvas_rect.width + 0.5 {
                    Some(target_w)
                } else {
                    None
                };
                let height_pt = if target_h > canvas_rect.height + 0.5 {
                    Some(target_h)
                } else {
                    None
                };
                if width_pt.is_some() || height_pt.is_some() || shift_x > 0.0 || shift_y > 0.0 {
                    ops.push(PatchOp::ExpandCanvas {
                        width_pt,
                        height_pt,
                        shift_x_pt: shift_x,
                        shift_y_pt: shift_y,
                    });
                }
            }
            continue;
        }

        let Some(node_id) = issue.node_id.as_ref() else {
            continue;
        };
        let Some(node) = slide.nodes.iter().find_map(|n| n.find(node_id)) else {
            continue;
        };
        let Some(res_node) = res_slide.find_node(node_id) else {
            continue;
        };

        match &issue.detail {
            IssueDetail::TextOverflow {
                overflow_pt,
                axis: OverflowAxis::Vertical,
                content_size_pt,
                box_size_pt,
                ..
            } => {
                if let Some(slot) = res_node.text_slots.first() {
                    let min_pt = node
                        .constraints
                        .min_font_pt
                        .unwrap_or(match slot.role.as_str() {
                            "title" => deck.constraints.min_title_font_pt,
                            "caption" | "footnote" | "badge" => {
                                deck.constraints.min_caption_font_pt
                            }
                            _ => deck.constraints.min_font_pt,
                        });

                    if !matches!(node.kind, NodeKind::Table { .. }) {
                        // 1. Tighten line-height slightly before scaling font size aggressively.
                        if slot.style.line_height > 1.2
                            && touched.insert((slide.id.clone(), node.id.clone(), "lh"))
                        {
                            let next_lh =
                                ((slot.style.line_height * 0.90).max(1.18) * 100.0).round() / 100.0;
                            if next_lh + 0.01 < slot.style.line_height {
                                ops.push(PatchOp::SetLineHeight {
                                    slide_id: slide.id.clone(),
                                    node_id: node.id.clone(),
                                    line_height: next_lh,
                                });
                            }
                        }

                        // 2. Scale font size down toward sqrt(box/content), respecting min_pt floor.
                        if slot.style.size_pt > min_pt + 0.25
                            && *content_size_pt > 0.0
                            && touched.insert((slide.id.clone(), node.id.clone(), "font"))
                        {
                            let ratio = (*box_size_pt / *content_size_pt).clamp(0.4, 0.95).sqrt();
                            let factor = ratio.clamp(0.78, 0.94);
                            ops.push(PatchOp::ScaleFontSize {
                                slide_id: slide.id.clone(),
                                node_id: node.id.clone(),
                                factor: (factor * 100.0).round() / 100.0,
                                min_pt,
                            });
                        } else if !node.constraints.lock_size
                            && let Dim::Pt(cur_h) = node.height
                            && res_node.rect.bottom() + *overflow_pt + 4.0
                                <= res_slide.safe_rect.bottom()
                            && touched.insert((slide.id.clone(), node.id.clone(), "height"))
                        {
                            ops.push(PatchOp::SetHeight {
                                slide_id: slide.id.clone(),
                                node_id: node.id.clone(),
                                height: Dim::Pt((cur_h + *overflow_pt + 4.0).ceil()),
                            });
                        } else {
                            // 3. Check if an unlocked fixed-height ancestor card can expand to relieve overflow.
                            for anc_id in res_node.ancestors.iter().rev() {
                                if let Some(anc_node) =
                                    slide.nodes.iter().find_map(|n| n.find(anc_id))
                                    && let Some(anc_res) = res_slide.find_node(anc_id)
                                    && !anc_node.constraints.lock_size
                                    && let Dim::Pt(ah) = anc_node.height
                                    && anc_res.rect.bottom() + *overflow_pt + 4.0
                                        <= res_slide.safe_rect.bottom()
                                    && touched.insert((
                                        slide.id.clone(),
                                        anc_node.id.clone(),
                                        "height",
                                    ))
                                {
                                    ops.push(PatchOp::SetHeight {
                                        slide_id: slide.id.clone(),
                                        node_id: anc_node.id.clone(),
                                        height: Dim::Pt((ah + *overflow_pt + 4.0).ceil()),
                                    });
                                    break;
                                }
                            }
                        }

                        // 4. For bullet lists, tighten item gap down to 3 pt.
                        if let NodeKind::BulletList { item_gap_pt, .. } = node.kind
                            && item_gap_pt > 3.0
                            && touched.insert((slide.id.clone(), node.id.clone(), "gap"))
                        {
                            ops.push(PatchOp::SetGap {
                                slide_id: slide.id.clone(),
                                node_id: node.id.clone(),
                                gap_pt: (item_gap_pt - 2.0).max(3.0),
                            });
                        }
                    }
                }
            }
            IssueDetail::TextOverflow {
                overflow_pt,
                axis: OverflowAxis::Horizontal,
                ..
            } => {
                if !node.constraints.lock_size
                    && let Dim::Pt(cur_w) = node.width
                    && res_node.rect.right() + *overflow_pt + 4.0 <= res_slide.safe_rect.right()
                    && touched.insert((slide.id.clone(), node.id.clone(), "width"))
                {
                    ops.push(PatchOp::SetWidth {
                        slide_id: slide.id.clone(),
                        node_id: node.id.clone(),
                        width: Dim::Pt((cur_w + *overflow_pt + 4.0).ceil()),
                    });
                }
            }
            IssueDetail::FontTooSmall { min_pt, .. } => {
                if !matches!(node.kind, NodeKind::Table { .. })
                    && touched.insert((slide.id.clone(), node.id.clone(), "font"))
                {
                    ops.push(PatchOp::SetFontSize {
                        slide_id: slide.id.clone(),
                        node_id: node.id.clone(),
                        size_pt: *min_pt,
                    });
                }
            }
            IssueDetail::LowContrast { bg, .. } => {
                if !matches!(node.kind, NodeKind::Table { .. })
                    && touched.insert((slide.id.clone(), node.id.clone(), "fg"))
                    && let Ok(bg_rgba) = HexColor(bg.clone()).parse_rgba()
                {
                    let best = HexColor::from(pick_accessible_fg(bg_rgba));
                    ops.push(PatchOp::SetTextColor {
                        slide_id: slide.id.clone(),
                        node_id: node.id.clone(),
                        color: best,
                    });
                }
            }
            IssueDetail::ClippedSlide { edge, clip_pt, .. } => {
                if let Placement::Absolute { x_pt, y_pt, .. } = node.placement
                    && !node.constraints.lock_position
                    && touched.insert((slide.id.clone(), node.id.clone(), "pos"))
                {
                    let (nx, ny) = match edge {
                        SlideEdge::Left => (x_pt + *clip_pt + 1.0, y_pt),
                        SlideEdge::Right => (x_pt - *clip_pt - 1.0, y_pt),
                        SlideEdge::Top => (x_pt, y_pt + *clip_pt + 1.0),
                        SlideEdge::Bottom => (x_pt, y_pt - *clip_pt - 1.0),
                    };
                    ops.push(PatchOp::SetPosition {
                        slide_id: slide.id.clone(),
                        node_id: node.id.clone(),
                        x_pt: nx.round(),
                        y_pt: ny.round(),
                    });
                }
            }
            IssueDetail::ElementOverlap { .. }
            | IssueDetail::DensityTooHigh { .. }
            | IssueDetail::LabelOverlap { .. }
            | IssueDetail::ArrowCrossing { .. }
            | IssueDetail::ViewboxCrop { .. } => {}
        }
    }

    ops
}

fn shift_absolute_node(node: &mut Node, dx: f32, dy: f32) {
    if let Placement::Absolute {
        anchor: Anchor::Slide,
        x_pt,
        y_pt,
    } = &mut node.placement
        && !node.constraints.lock_position
    {
        *x_pt += dx;
        *y_pt += dy;
    }
    match &mut node.kind {
        NodeKind::Container { children, .. } | NodeKind::Cards { children, .. } => {
            for ch in children {
                shift_absolute_node(ch, dx, dy);
            }
        }
        _ => {}
    }
}

fn propose_label_overlap_fix(
    deck: &Deck,
    slide: &crate::ir::Slide,
    res_slide: &ResolvedSlide,
    canvas: Rect,
    connector_id: &str,
    touched: &mut HashSet<(String, String, &'static str)>,
    ops: &mut Vec<PatchOp>,
) {
    if !touched.insert((slide.id.clone(), connector_id.to_string(), "conn_label")) {
        return;
    }
    let Some(conn) = slide.connectors.iter().find(|c| c.id == connector_id) else {
        return;
    };
    let Some(rconn) = res_slide.connectors.iter().find(|c| c.id == connector_id) else {
        return;
    };
    let Some(label) = &rconn.label else {
        return;
    };

    let halo_bg = conn.label_bg.clone().or_else(|| {
        let bg_fill = slide.background.as_ref().unwrap_or(&res_slide.background);
        match bg_fill {
            Fill::Solid(color) => Some(color.clone()),
            Fill::Gradient(g) => g
                .gradient
                .stops
                .first()
                .map(|s| s.color.clone())
                .or_else(|| Some(deck.theme.background.clone())),
            Fill::Radial(r) => r
                .radial
                .stops
                .last()
                .or_else(|| r.radial.stops.first())
                .map(|s| s.color.clone())
                .or_else(|| Some(deck.theme.background.clone())),
        }
    });

    let lw = label.rect.width;
    let lh = label.rect.height;
    let t_candidates = [conn.label_pos, 0.5, 0.35, 0.65, 0.25, 0.75, 0.2, 0.8];
    let off_candidates = [14.0f32, -14.0, 22.0, -22.0, 32.0, -32.0, 0.0, 42.0, -42.0];

    let mut best: Option<(f32, f32, f32)> = None; // (penalty, t, off)
    for &t in &t_candidates {
        let ([px, py], [nx, ny]) = point_and_normal_at_t(&rconn.polyline, t);
        for &off in &off_candidates {
            let cx = px + nx * off;
            let cy = py + ny * off;
            let cand = Rect::new(cx - lw * 0.5, cy - lh * 0.5, lw, lh);
            let mut penalty = 0.0f32;
            // Strong penalty for leaving canvas bounds.
            if cand.x < canvas.x + 2.0
                || cand.y < canvas.y + 2.0
                || cand.right() > canvas.right() - 2.0
                || cand.bottom() > canvas.bottom() - 2.0
            {
                penalty += 10_000.0;
            }
            // Overlap against nodes.
            for n in &res_slide.nodes {
                if !participates_in_overlap(n) {
                    continue;
                }
                if let Some(inter) = cand.intersect(&n.visual_rect) {
                    penalty += 200.0 + inter.area();
                }
            }
            // Overlap against other connector labels.
            for other in &res_slide.connectors {
                if other.id == rconn.id {
                    continue;
                }
                if let Some(ol) = &other.label
                    && let Some(inter) = cand.intersect(&ol.rect)
                {
                    penalty += 300.0 + inter.area();
                }
                // Crossing other connector strokes.
                for seg in other.polyline.windows(2) {
                    if segment_intersects_rect(seg[0], seg[1], cand).is_some() {
                        penalty += 250.0;
                        break;
                    }
                }
            }
            // Small preference for staying close to midpoint and minimal offset.
            let dist_bias = (t - 0.5).abs() * 12.0 + (off.abs() - 14.0).abs() * 0.25;
            let score = penalty + dist_bias;
            if best.map(|(bs, _, _)| score < bs).unwrap_or(true) {
                best = Some((score, t, off));
            }
        }
    }

    if let Some((_, best_t, best_off)) = best {
        let changed = (best_t - conn.label_pos).abs() > 0.01
            || (best_off - conn.label_offset_pt).abs() > 0.5
            || conn.label_bg.is_none();
        if changed {
            ops.push(PatchOp::AdjustConnectorLabel {
                slide_id: slide.id.clone(),
                connector_id: connector_id.to_string(),
                label_t: (best_t * 100.0).round() / 100.0,
                label_offset_pt: best_off.round(),
                label_bg: halo_bg,
            });
        }
    }
}

fn propose_arrow_crossing_fix(
    slide: &crate::ir::Slide,
    res_slide: &ResolvedSlide,
    canvas: Rect,
    pair: &[String; 2],
    kind: CrossingKind,
    touched: &mut HashSet<(String, String, &'static str)>,
    ops: &mut Vec<PatchOp>,
) {
    let target_id = match kind {
        CrossingKind::EdgeNode => &pair[0],
        CrossingKind::EdgeEdge => {
            if touched.contains(&(slide.id.clone(), pair[0].clone(), "conn_route")) {
                &pair[1]
            } else {
                &pair[0]
            }
        }
    };
    if !touched.insert((slide.id.clone(), target_id.clone(), "conn_route")) {
        return;
    }
    let Some(conn) = slide.connectors.iter().find(|c| c.id == *target_id) else {
        return;
    };
    let Some(rconn) = res_slide.connectors.iter().find(|c| c.id == *target_id) else {
        return;
    };
    let (Some(from_node), Some(to_node)) = (
        res_slide.find_node(&conn.from.node),
        res_slide.find_node(&conn.to.node),
    ) else {
        return;
    };

    let current_score = count_connector_crossings(res_slide, rconn, &rconn.polyline);
    let mut candidates: Vec<(ConnectorRouting, f32, AnchorSide, AnchorSide)> = Vec::new();
    for off in [36.0f32, -36.0, 64.0, -64.0, 96.0, -96.0, 128.0, -128.0] {
        candidates.push((
            ConnectorRouting::Curved,
            off,
            rconn.from_anchor,
            rconn.to_anchor,
        ));
    }
    for (fa, ta) in [
        (AnchorSide::Top, AnchorSide::Top),
        (AnchorSide::Bottom, AnchorSide::Bottom),
        (AnchorSide::Left, AnchorSide::Left),
        (AnchorSide::Right, AnchorSide::Right),
        (AnchorSide::Top, AnchorSide::Right),
        (AnchorSide::Top, AnchorSide::Left),
        (AnchorSide::Bottom, AnchorSide::Right),
        (AnchorSide::Bottom, AnchorSide::Left),
        (AnchorSide::Left, AnchorSide::Top),
        (AnchorSide::Left, AnchorSide::Bottom),
        (AnchorSide::Right, AnchorSide::Top),
        (AnchorSide::Right, AnchorSide::Bottom),
    ] {
        candidates.push((ConnectorRouting::Elbow, 0.0, fa, ta));
        candidates.push((ConnectorRouting::Elbow, 24.0, fa, ta));
        candidates.push((ConnectorRouting::Elbow, -24.0, fa, ta));
        candidates.push((ConnectorRouting::Curved, 0.0, fa, ta));
        candidates.push((ConnectorRouting::Curved, 48.0, fa, ta));
        candidates.push((ConnectorRouting::Curved, -48.0, fa, ta));
        candidates.push((ConnectorRouting::Curved, 96.0, fa, ta));
        candidates.push((ConnectorRouting::Curved, -96.0, fa, ta));
    }

    let mut best: Option<(f32, ConnectorRouting, f32, AnchorSide, AnchorSide)> = None;
    for (routing, curve_off, fa, ta) in candidates {
        let p0 = anchor_point(from_node.rect, fa, conn.from.offset_pt);
        let p1 = anchor_point(to_node.rect, ta, conn.to.offset_pt);
        let n0 = side_normal(fa, p0, p1);
        let n1 = side_normal(ta, p1, p0);
        let segs = route_segments(
            p0,
            p1,
            n0,
            n1,
            fa,
            ta,
            routing,
            curve_off,
            conn.corner_radius_pt,
        );
        let poly = sample_polyline(&segs);
        let crossings = count_connector_crossings(res_slide, rconn, &poly);
        let mut out_pen = 0.0f32;
        for pt in &poly {
            if pt[0] < canvas.x + 2.0
                || pt[0] > canvas.right() - 2.0
                || pt[1] < canvas.y + 2.0
                || pt[1] > canvas.bottom() - 2.0
            {
                out_pen += 50.0;
            }
        }
        let detour = curve_off.abs() * 0.05;
        let total = crossings as f32 * 100.0 + out_pen + detour;
        if crossings < current_score && best.map(|(bs, _, _, _, _)| total < bs).unwrap_or(true) {
            best = Some((total, routing, curve_off, fa, ta));
        }
    }

    if let Some((_, routing, curve_off, fa, ta)) = best {
        ops.push(PatchOp::AdjustConnectorRouting {
            slide_id: slide.id.clone(),
            connector_id: target_id.clone(),
            routing,
            curve_offset_pt: Some(curve_off),
            from_anchor: Some(fa),
            to_anchor: Some(ta),
        });
    }
}

fn count_connector_crossings(
    slide: &ResolvedSlide,
    rconn: &ResolvedConnector,
    poly: &[[f32; 2]],
) -> usize {
    let mut count = 0usize;
    for other in &slide.connectors {
        if other.id == rconn.id {
            continue;
        }
        'edge_check: for seg_a in poly.windows(2) {
            for seg_b in other.polyline.windows(2) {
                if let Some(pt) = segments_intersect(seg_a[0], seg_a[1], seg_b[0], seg_b[1]) {
                    let near_ep = [rconn.start_pt, rconn.end_pt, other.start_pt, other.end_pt]
                        .iter()
                        .any(|ep| (pt[0] - ep[0]).hypot(pt[1] - ep[1]) <= 3.5);
                    if !near_ep {
                        count += 1;
                        break 'edge_check;
                    }
                }
            }
        }
    }
    let from_node = slide.find_node(&rconn.from_node);
    let to_node = slide.find_node(&rconn.to_node);
    for node in &slide.nodes {
        if !participates_in_overlap(node)
            || node.id == rconn.from_node
            || node.id == rconn.to_node
            || from_node.is_some_and(|f| node.is_ancestor_of(f))
            || to_node.is_some_and(|t| node.is_ancestor_of(t))
        {
            continue;
        }
        let inset = Rect::new(
            node.rect.x + 2.0,
            node.rect.y + 2.0,
            (node.rect.width - 4.0).max(0.5),
            (node.rect.height - 4.0).max(0.5),
        );
        if poly
            .windows(2)
            .any(|s| segment_intersects_rect(s[0], s[1], inset).is_some())
        {
            count += 1;
        }
    }
    count
}

fn propose_overlap_fix(
    slide: &crate::ir::Slide,
    res_slide: &ResolvedSlide,
    pair: &[String; 2],
    touched: &mut HashSet<(String, String, &'static str)>,
    ops: &mut Vec<PatchOp>,
) {
    let (Some(na), Some(nb)) = (
        slide.nodes.iter().find_map(|n| n.find(&pair[0])),
        slide.nodes.iter().find_map(|n| n.find(&pair[1])),
    ) else {
        return;
    };
    let (Some(ra), Some(rb)) = (res_slide.find_node(&pair[0]), res_slide.find_node(&pair[1]))
    else {
        return;
    };

    let movable = |n: &Node| {
        matches!(n.placement, Placement::Absolute { .. }) && !n.constraints.lock_position
    };
    let (mover, mover_r, anchor_r) = match (movable(na), movable(nb)) {
        (true, false) => (na, ra, rb),
        (false, true) => (nb, rb, ra),
        (true, true) => {
            // Move whichever sits lower / further right (preserves top/left headers).
            if rb.rect.y > ra.rect.y
                || ((rb.rect.y - ra.rect.y).abs() < 1.0 && rb.rect.x >= ra.rect.x)
            {
                (nb, rb, ra)
            } else {
                (na, ra, rb)
            }
        }
        (false, false) => return,
    };

    if !touched.insert((slide.id.clone(), mover.id.clone(), "pos")) {
        return;
    }
    let Placement::Absolute { anchor, x_pt, y_pt } = mover.placement else {
        return;
    };
    let (ox, oy) = match anchor {
        Anchor::Slide => (0.0, 0.0),
        Anchor::SafeArea => (res_slide.safe_rect.x, res_slide.safe_rect.y),
    };
    let gap = 8.0f32;
    let candidates = [
        (0.0, anchor_r.visual_rect.bottom() + gap - mover_r.rect.y), // down
        (anchor_r.visual_rect.right() + gap - mover_r.rect.x, 0.0),  // right
        (0.0, anchor_r.visual_rect.y - gap - mover_r.rect.bottom()), // up
        (anchor_r.visual_rect.x - gap - mover_r.rect.right(), 0.0),  // left
    ];

    let cur_overlap = total_overlap_for(res_slide, mover_r, mover_r.rect);
    let safe = res_slide.safe_rect;
    let mut best: Option<(f32, f32, f32, f32)> = None; // (overlap, dist, dx, dy)
    for (dx, dy) in candidates {
        let moved = Rect::new(
            mover_r.rect.x + dx,
            mover_r.rect.y + dy,
            mover_r.rect.width,
            mover_r.rect.height,
        );
        if moved.x < safe.x - 0.5
            || moved.y < safe.y - 0.5
            || moved.right() > safe.right() + 0.5
            || moved.bottom() > safe.bottom() + 0.5
        {
            continue;
        }
        let ov = total_overlap_for(res_slide, mover_r, moved);
        let dist = dx.abs() + dy.abs();
        if ov + 0.5 < cur_overlap
            && best
                .map(|(bo, bd, _, _)| ov < bo - 0.5 || ((ov - bo).abs() <= 0.5 && dist < bd))
                .unwrap_or(true)
        {
            best = Some((ov, dist, dx, dy));
        }
    }

    if let Some((_, _, dx, dy)) = best {
        let nx = (mover_r.rect.x + dx - ox).round();
        let ny = (mover_r.rect.y + dy - oy).round();
        if (nx - x_pt).abs() > 0.5 || (ny - y_pt).abs() > 0.5 {
            ops.push(PatchOp::SetPosition {
                slide_id: slide.id.clone(),
                node_id: mover.id.clone(),
                x_pt: nx,
                y_pt: ny,
            });
        }
    }
}

fn total_overlap_for(slide: &ResolvedSlide, mover: &ResolvedNode, candidate: Rect) -> f32 {
    let mut sum = 0.0f32;
    for other in &slide.nodes {
        if other.id == mover.id
            || !participates_in_overlap(other)
            || mover.is_ancestor_of(other)
            || other.is_ancestor_of(mover)
        {
            continue;
        }
        if let Some(inter) = candidate.intersect(&other.visual_rect) {
            sum += inter.area();
        }
    }
    sum
}

fn find_node_mut<'a>(
    deck: &'a mut Deck,
    slide_id: &str,
    node_id: &str,
) -> Result<&'a mut Node, PatchError> {
    let slide = deck
        .slides
        .iter_mut()
        .find(|s| s.id == slide_id)
        .ok_or_else(|| PatchError::SlideNotFound(slide_id.to_string()))?;
    slide
        .nodes
        .iter_mut()
        .find_map(|n| n.find_mut(node_id))
        .ok_or_else(|| PatchError::NodeNotFound {
            slide_id: slide_id.to_string(),
            node_id: node_id.to_string(),
        })
}

fn text_style_slot_mut<'a>(
    node: &'a mut Node,
    op: &'static str,
) -> Result<&'a mut Option<TextStyleOverride>, PatchError> {
    let id = node.id.clone();
    match &mut node.kind {
        NodeKind::Title { text_style, .. }
        | NodeKind::Subtitle { text_style, .. }
        | NodeKind::Body { text_style, .. }
        | NodeKind::BulletList { text_style, .. }
        | NodeKind::Decor { text_style, .. } => Ok(text_style),
        _ => Err(PatchError::UnsupportedNodeKind { op, node_id: id }),
    }
}

fn current_font_size(node: &Node, theme: &crate::ir::Theme) -> Option<f32> {
    match &node.kind {
        NodeKind::Title { text_style, .. } => Some(
            text_style
                .as_ref()
                .and_then(|s| s.size_pt)
                .unwrap_or(theme.typography.title.size_pt),
        ),
        NodeKind::Subtitle { text_style, .. } => Some(
            text_style
                .as_ref()
                .and_then(|s| s.size_pt)
                .unwrap_or(theme.typography.subtitle.size_pt),
        ),
        NodeKind::Body {
            role, text_style, ..
        } => {
            let base = match role {
                crate::ir::TextRole::Title => theme.typography.title.size_pt,
                crate::ir::TextRole::Subtitle => theme.typography.subtitle.size_pt,
                crate::ir::TextRole::Body => theme.typography.body.size_pt,
                crate::ir::TextRole::CardTitle => theme.typography.card_title.size_pt,
                crate::ir::TextRole::Caption | crate::ir::TextRole::Footnote => {
                    theme.typography.caption.size_pt
                }
            };
            Some(text_style.as_ref().and_then(|s| s.size_pt).unwrap_or(base))
        }
        NodeKind::BulletList { text_style, .. } => Some(
            text_style
                .as_ref()
                .and_then(|s| s.size_pt)
                .unwrap_or(theme.typography.body.size_pt),
        ),
        NodeKind::Decor { text_style, .. } => Some(
            text_style
                .as_ref()
                .and_then(|s| s.size_pt)
                .unwrap_or(theme.typography.caption.size_pt),
        ),
        _ => None,
    }
}
