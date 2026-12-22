use crate::connectors::{rotated_rect_bounds, segment_intersects_rect, segments_intersect};
use crate::ir::{Canvas, Deck, DeckConstraints, Rect, Rgba};
use crate::layout::{ResolvedContent, ResolvedDeck, ResolvedNode, ResolvedSlide};
use crate::measure::{EffectiveFontUsage, MissingGlyphRecord};
use schemars::{JsonSchema, schema_for};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};

/// Structured output emitted by `--critique` (works on both `Layout IR` and existing `.pptx` files).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CritiqueReport {
    pub schema_version: String,
    pub summary: CritiqueSummary,
    pub slide_metrics: Vec<SlideMetrics>,
    pub issues: Vec<CritiqueIssue>,
    pub effective_fonts: Vec<EffectiveFontUsage>,
    pub missing_glyphs: Vec<MissingGlyphRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CritiqueSummary {
    pub total_slides: usize,
    pub passed: bool,
    pub error_count: usize,
    pub warning_count: usize,
    pub info_count: usize,
    pub by_code: BTreeMap<String, usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SlideMetrics {
    pub slide_id: String,
    pub slide_index: usize,
    pub node_count: usize,
    pub coverage_pct: f32,
    pub target_density_range: [f32; 2],
    pub min_font_pt: Option<f32>,
    pub max_font_pt: Option<f32>,
    pub error_count: usize,
    pub warning_count: usize,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Error,
    Warning,
    Info,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CritiqueIssue {
    pub slide_id: String,
    pub slide_index: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    pub severity: Severity,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggestion: Option<String>,
    #[serde(flatten)]
    pub detail: IssueDetail,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "code")]
pub enum IssueDetail {
    #[serde(rename = "TEXT_OVERFLOW")]
    TextOverflow {
        overflow_pt: f32,
        axis: OverflowAxis,
        content_size_pt: f32,
        box_size_pt: f32,
        #[serde(default, skip_serializing_if = "is_false")]
        is_parity_warning: bool,
    },
    #[serde(rename = "ELEMENT_OVERLAP")]
    ElementOverlap {
        pair: [String; 2],
        overlap_area_pt2: f32,
        overlap_rect: Rect,
        overlap_ratio_min: f32,
        #[serde(default, skip_serializing_if = "is_false")]
        caused_by_overflow: bool,
    },
    #[serde(rename = "CLIPPED_SLIDE")]
    ClippedSlide {
        edge: SlideEdge,
        clip_pt: f32,
        boundary: ClipBoundary,
    },
    #[serde(rename = "FONT_TOO_SMALL")]
    FontTooSmall {
        actual_pt: f32,
        min_pt: f32,
        role: String,
    },
    #[serde(rename = "LOW_CONTRAST")]
    LowContrast {
        fg: String,
        bg: String,
        ratio: f32,
        min_ratio: f32,
        is_large_text: bool,
    },
    #[serde(rename = "DENSITY_TOO_HIGH")]
    DensityTooHigh {
        coverage_pct: f32,
        target_range: [f32; 2],
        occupied_area_pt2: f32,
        reference_area_pt2: f32,
    },
    #[serde(rename = "LABEL_OVERLAP")]
    LabelOverlap {
        connector_id: String,
        other_id: String,
        other_kind: String,
        overlap_area_pt2: f32,
        overlap_rect: Rect,
    },
    #[serde(rename = "ARROW_CROSSING")]
    ArrowCrossing {
        pair: [String; 2],
        kind: CrossingKind,
        intersection_pt: [f32; 2],
    },
    #[serde(rename = "VIEWBOX_CROP")]
    ViewboxCrop {
        edge: SlideEdge,
        crop_pt: f32,
        element_id: String,
        required_viewbox: [f32; 4],
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CrossingKind {
    EdgeEdge,
    EdgeNode,
}

fn is_false(b: &bool) -> bool {
    !*b
}

impl IssueDetail {
    pub fn code_str(&self) -> &'static str {
        match self {
            IssueDetail::TextOverflow { .. } => "TEXT_OVERFLOW",
            IssueDetail::ElementOverlap { .. } => "ELEMENT_OVERLAP",
            IssueDetail::ClippedSlide { .. } => "CLIPPED_SLIDE",
            IssueDetail::FontTooSmall { .. } => "FONT_TOO_SMALL",
            IssueDetail::LowContrast { .. } => "LOW_CONTRAST",
            IssueDetail::DensityTooHigh { .. } => "DENSITY_TOO_HIGH",
            IssueDetail::LabelOverlap { .. } => "LABEL_OVERLAP",
            IssueDetail::ArrowCrossing { .. } => "ARROW_CROSSING",
            IssueDetail::ViewboxCrop { .. } => "VIEWBOX_CROP",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OverflowAxis {
    Vertical,
    Horizontal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SlideEdge {
    Left,
    Right,
    Top,
    Bottom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ClipBoundary {
    Canvas,
    SafeMargin,
}

/// Scalar badness score minimized by `--auto-patch` and `fix` to guarantee monotonic progress.
pub fn critique_score(report: &CritiqueReport) -> f64 {
    let mut score = (report.summary.error_count as f64) * 10_000.0
        + (report.summary.warning_count as f64) * 500.0
        + (report.summary.info_count as f64) * 10.0;
    for issue in &report.issues {
        match &issue.detail {
            IssueDetail::TextOverflow { overflow_pt, .. } => score += (*overflow_pt as f64) * 5.0,
            IssueDetail::ElementOverlap {
                overlap_area_pt2, ..
            } => {
                score += (*overlap_area_pt2 as f64) * 0.05;
            }
            IssueDetail::ClippedSlide { clip_pt, .. } => score += (*clip_pt as f64) * 4.0,
            IssueDetail::FontTooSmall {
                actual_pt, min_pt, ..
            } => {
                score += ((min_pt - actual_pt).max(0.0) as f64) * 20.0;
            }
            IssueDetail::LowContrast {
                ratio, min_ratio, ..
            } => {
                score += ((min_ratio - ratio).max(0.0) as f64) * 30.0;
            }
            IssueDetail::DensityTooHigh {
                coverage_pct,
                target_range,
                ..
            } => {
                score += ((coverage_pct - target_range[1]).max(0.0) as f64) * 5.0;
            }
            IssueDetail::LabelOverlap {
                overlap_area_pt2, ..
            } => {
                score += (*overlap_area_pt2 as f64) * 0.25 + 50.0;
            }
            IssueDetail::ArrowCrossing { .. } => {
                score += 200.0;
            }
            IssueDetail::ViewboxCrop { crop_pt, .. } => {
                score += (*crop_pt as f64) * 6.0;
            }
        }
    }
    score
}

/// Pure audit pass over a `ResolvedDeck` using `deck.constraints`.
pub fn critique_deck(deck: &Deck, resolved: &ResolvedDeck) -> CritiqueReport {
    critique_resolved(&deck.constraints, resolved)
}

/// Pure audit pass over any `ResolvedDeck` (including decks parsed directly from an existing `.pptx`).
pub fn critique_resolved(constraints: &DeckConstraints, resolved: &ResolvedDeck) -> CritiqueReport {
    let mut all_issues = Vec::new();
    let mut slide_metrics = Vec::with_capacity(resolved.slides.len());

    for slide in &resolved.slides {
        let (issues, metrics) = critique_slide_with(constraints, &resolved.canvas, slide);
        all_issues.extend(issues);
        slide_metrics.push(metrics);
    }

    let mut error_count = 0usize;
    let mut warning_count = 0usize;
    let mut info_count = 0usize;
    let mut by_code: BTreeMap<String, usize> = BTreeMap::new();
    for issue in &all_issues {
        match issue.severity {
            Severity::Error => error_count += 1,
            Severity::Warning => warning_count += 1,
            Severity::Info => info_count += 1,
        }
        *by_code
            .entry(issue.detail.code_str().to_string())
            .or_insert(0) += 1;
    }

    CritiqueReport {
        schema_version: resolved.schema_version.clone(),
        summary: CritiqueSummary {
            total_slides: resolved.slides.len(),
            passed: error_count == 0,
            error_count,
            warning_count,
            info_count,
            by_code,
        },
        slide_metrics,
        issues: all_issues,
        effective_fonts: resolved.effective_fonts.clone(),
        missing_glyphs: resolved.missing_glyphs.clone(),
    }
}

pub fn critique_slide(deck: &Deck, slide: &ResolvedSlide) -> (Vec<CritiqueIssue>, SlideMetrics) {
    critique_slide_with(&deck.constraints, &deck.canvas, slide)
}

pub fn critique_slide_with(
    c: &DeckConstraints,
    canvas: &Canvas,
    slide: &ResolvedSlide,
) -> (Vec<CritiqueIssue>, SlideMetrics) {
    let mut issues = Vec::new();
    let canvas_rect = canvas.rect();
    let safe_rect = slide.safe_rect;
    let mut min_font: Option<f32> = None;
    let mut max_font: Option<f32> = None;

    for (idx, node) in slide.nodes.iter().enumerate() {
        let mut reported_v_overflow = false;
        for slot in &node.text_slots {
            min_font = Some(min_font.map_or(slot.style.size_pt, |v| v.min(slot.style.size_pt)));
            max_font = Some(max_font.map_or(slot.style.size_pt, |v| v.max(slot.style.size_pt)));

            // 1a. TEXT_OVERFLOW (self box)
            if !node.constraints.allow_overflow {
                if slot.check_vertical_overflow {
                    let overflow = slot.measured.height_pt - slot.box_height_pt;
                    if overflow > c.overflow_tolerance_pt {
                        reported_v_overflow = true;
                        let trim_pct = if slot.measured.height_pt > 0.0 {
                            ((1.0 - (slot.box_height_pt / slot.measured.height_pt).clamp(0.0, 1.0))
                                * 100.0)
                                .ceil()
                        } else {
                            20.0
                        };
                        issues.push(CritiqueIssue {
                            slide_id: slide.id.clone(),
                            slide_index: slide.index,
                            node_id: Some(node.id.clone()),
                            severity: Severity::Error,
                            message: format!(
                                "Text in '{}' overflows vertically by {:.1} pt ({:.1} pt > {:.1} pt)",
                                node.id, overflow, slot.measured.height_pt, slot.box_height_pt
                            ),
                            suggestion: Some(format!(
                                "Reduce copy by ~{trim_pct:.0}%, tighten font/line_height, increase box height by {:.0} pt, or split across slides.",
                                overflow.ceil()
                            )),
                            detail: IssueDetail::TextOverflow {
                                overflow_pt: round2(overflow),
                                axis: OverflowAxis::Vertical,
                                content_size_pt: round2(slot.measured.height_pt),
                                box_size_pt: round2(slot.box_height_pt),
                                is_parity_warning: false,
                            },
                        });
                    } else if slot.parity_overflow_pt > c.overflow_tolerance_pt {
                        issues.push(CritiqueIssue {
                            slide_id: slide.id.clone(),
                            slide_index: slide.index,
                            node_id: Some(node.id.clone()),
                            severity: Severity::Warning,
                            message: format!(
                                "Text in '{}' is within {:.0}% width margin and may overflow by {:.1} pt in other viewers",
                                node.id,
                                c.parity_buffer_pct * 100.0,
                                slot.parity_overflow_pt
                            ),
                            suggestion: Some(format!(
                                "Add ~{:.0} pt height headroom or trim a few characters for cross-viewer safety.",
                                slot.parity_overflow_pt.ceil()
                            )),
                            detail: IssueDetail::TextOverflow {
                                overflow_pt: round2(slot.parity_overflow_pt),
                                axis: OverflowAxis::Vertical,
                                content_size_pt: round2(slot.box_height_pt + slot.parity_overflow_pt),
                                box_size_pt: round2(slot.box_height_pt),
                                is_parity_warning: true,
                            },
                        });
                    }
                }
                if slot.check_horizontal_overflow {
                    let overflow = slot.measured.max_line_width_pt - slot.box_width_pt;
                    if overflow > c.overflow_tolerance_pt {
                        issues.push(CritiqueIssue {
                            slide_id: slide.id.clone(),
                            slide_index: slide.index,
                            node_id: Some(node.id.clone()),
                            severity: Severity::Error,
                            message: format!(
                                "Text in '{}' overflows horizontally by {:.1} pt ({:.1} pt > {:.1} pt)",
                                node.id, overflow, slot.measured.max_line_width_pt, slot.box_width_pt
                            ),
                            suggestion: Some(format!(
                                "Widen '{}' by at least {:.0} pt or enable word wrap.",
                                node.id,
                                overflow.ceil()
                            )),
                            detail: IssueDetail::TextOverflow {
                                overflow_pt: round2(overflow),
                                axis: OverflowAxis::Horizontal,
                                content_size_pt: round2(slot.measured.max_line_width_pt),
                                box_size_pt: round2(slot.box_width_pt),
                                is_parity_warning: false,
                            },
                        });
                    }
                }
            }

            // 1b. FONT_TOO_SMALL
            let min_pt = node
                .constraints
                .min_font_pt
                .unwrap_or(match slot.role.as_str() {
                    "title" => c.min_title_font_pt,
                    "caption" | "footnote" | "badge" => c.min_caption_font_pt,
                    _ => c.min_font_pt,
                });
            let actual_min_pt = slot
                .min_run_size_pt
                .map_or(slot.style.size_pt, |r| r.min(slot.style.size_pt));
            if actual_min_pt + 0.01 < min_pt {
                issues.push(CritiqueIssue {
                    slide_id: slide.id.clone(),
                    slide_index: slide.index,
                    node_id: Some(node.id.clone()),
                    severity: Severity::Warning,
                    message: format!(
                        "Font size in '{}' ({}) is {:.1} pt, below minimum {:.1} pt",
                        node.id, slot.role, actual_min_pt, min_pt
                    ),
                    suggestion: Some(format!("Increase size_pt to at least {min_pt:.1} pt.")),
                    detail: IssueDetail::FontTooSmall {
                        actual_pt: round2(actual_min_pt),
                        min_pt: round2(min_pt),
                        role: slot.role.clone(),
                    },
                });
            }

            // 1c. LOW_CONTRAST (WCAG 2.1 with z-order alpha compositing; checks worst stop on gradients
            // and every distinct foreground color emitted by rich inline runs)
            let (cx, cy) = slot.slot_rect.center();
            let bg_candidates = sample_backgrounds_at(slide, idx, cx, cy, slot.local_bg.as_ref());
            let fg_samples = std::iter::once((&slot.effective_fg, slot.style.is_wcag_large()))
                .chain(slot.extra_fg_samples.iter().map(|s| (&s.fg, s.is_large)));
            let mut worst_deficit = f32::NEG_INFINITY;
            let mut worst_entry: Option<(f32, f32, bool, Rgba, Rgba)> = None;
            for (fg_hex, is_large) in fg_samples {
                let raw_fg = fg_hex.to_rgba_lossy().with_opacity(node.style.opacity);
                let min_ratio = node.constraints.min_contrast.unwrap_or(if is_large {
                    c.min_contrast_large
                } else {
                    c.min_contrast_normal
                });
                for &bg in &bg_candidates {
                    let eff_fg = raw_fg.composite_over(bg);
                    let ratio = eff_fg.contrast_ratio(bg);
                    let deficit = min_ratio - ratio;
                    if deficit > worst_deficit {
                        worst_deficit = deficit;
                        worst_entry = Some((ratio, min_ratio, is_large, eff_fg, bg));
                    }
                }
            }
            if let Some((worst_ratio, min_ratio, is_large, worst_fg, worst_bg)) = worst_entry
                && worst_ratio + 0.01 < min_ratio
            {
                let suggested = pick_accessible_fg(worst_bg);
                issues.push(CritiqueIssue {
                    slide_id: slide.id.clone(),
                    slide_index: slide.index,
                    node_id: Some(node.id.clone()),
                    severity: Severity::Warning,
                    message: format!(
                        "Low contrast in '{}' ({}): {} on {} = {:.2}:1 (min {:.2}:1)",
                        node.id,
                        slot.role,
                        worst_fg.to_hex(),
                        worst_bg.to_hex(),
                        worst_ratio,
                        min_ratio
                    ),
                    suggestion: Some(format!(
                        "Change text color to {suggested} for >= {min_ratio:.1}:1 contrast."
                    )),
                    detail: IssueDetail::LowContrast {
                        fg: worst_fg.to_hex(),
                        bg: worst_bg.to_hex(),
                        ratio: round2(worst_ratio),
                        min_ratio: round2(min_ratio),
                        is_large_text: is_large,
                    },
                });
            }
        }

        // 1d. Ancestor fixed-height container overflow.
        if !reported_v_overflow && !node.constraints.allow_overflow && !node.text_slots.is_empty() {
            for anc_id in node.ancestors.iter().rev() {
                if let Some(anc) = slide.find_node(anc_id)
                    && anc.has_fixed_height
                {
                    let overflow = node.visual_rect.bottom() - anc.content_rect.bottom();
                    if overflow > c.overflow_tolerance_pt {
                        let available_h = (anc.content_rect.bottom() - node.rect.y).max(0.0);
                        issues.push(CritiqueIssue {
                            slide_id: slide.id.clone(),
                            slide_index: slide.index,
                            node_id: Some(node.id.clone()),
                            severity: Severity::Error,
                            message: format!(
                                "Node '{}' overflows fixed-height container '{}' by {:.1} pt",
                                node.id, anc.id, overflow
                            ),
                            suggestion: Some(format!(
                                "Increase '{}' height by {:.0} pt or shorten '{}'.",
                                anc.id,
                                overflow.ceil(),
                                node.id
                            )),
                            detail: IssueDetail::TextOverflow {
                                overflow_pt: round2(overflow),
                                axis: OverflowAxis::Vertical,
                                content_size_pt: round2(node.visual_rect.height),
                                box_size_pt: round2(available_h),
                                is_parity_warning: false,
                            },
                        });
                    }
                    break;
                }
            }
        }

        // 1e. CLIPPED_SLIDE (canvas = error, safe_margin = warning)
        if !node.is_transparent_container() {
            let mut canvas_clipped_edges = [false; 4];
            if !node.constraints.allow_clip {
                let checks = [
                    (SlideEdge::Left, canvas_rect.x - node.rect.x, 0),
                    (SlideEdge::Right, node.rect.right() - canvas_rect.right(), 1),
                    (SlideEdge::Top, canvas_rect.y - node.rect.y, 2),
                    (
                        SlideEdge::Bottom,
                        node.rect.bottom() - canvas_rect.bottom(),
                        3,
                    ),
                ];
                for (edge, clip, slot_i) in checks {
                    if clip > c.clip_tolerance_pt {
                        canvas_clipped_edges[slot_i] = true;
                        issues.push(CritiqueIssue {
                            slide_id: slide.id.clone(),
                            slide_index: slide.index,
                            node_id: Some(node.id.clone()),
                            severity: Severity::Error,
                            message: format!(
                                "Node '{}' clips past the {:?} canvas edge by {:.1} pt",
                                node.id, edge, clip
                            ),
                            suggestion: Some(format!(
                                "Move '{}' inward by {:.0} pt.",
                                node.id,
                                clip.ceil()
                            )),
                            detail: IssueDetail::ClippedSlide {
                                edge,
                                clip_pt: round2(clip),
                                boundary: ClipBoundary::Canvas,
                            },
                        });
                    }
                }
            }

            if c.check_safe_margin && !node.constraints.bleed && !node.is_background() {
                let checks = [
                    (SlideEdge::Left, safe_rect.x - node.rect.x, 0),
                    (SlideEdge::Right, node.rect.right() - safe_rect.right(), 1),
                    (SlideEdge::Top, safe_rect.y - node.rect.y, 2),
                    (
                        SlideEdge::Bottom,
                        node.rect.bottom() - safe_rect.bottom(),
                        3,
                    ),
                ];
                for (edge, clip, slot_i) in checks {
                    if !canvas_clipped_edges[slot_i] && clip > c.clip_tolerance_pt {
                        issues.push(CritiqueIssue {
                            slide_id: slide.id.clone(),
                            slide_index: slide.index,
                            node_id: Some(node.id.clone()),
                            severity: Severity::Warning,
                            message: format!(
                                "Node '{}' crosses the {:?} safe margin by {:.1} pt",
                                node.id, edge, clip
                            ),
                            suggestion: Some("Shift inside safe_margin or set constraints.bleed = true if intentional.".to_string()),
                            detail: IssueDetail::ClippedSlide {
                                edge,
                                clip_pt: round2(clip),
                                boundary: ClipBoundary::SafeMargin,
                            },
                        });
                    }
                }
            }
        }
    }

    // 2. Pairwise ELEMENT_OVERLAP using `visual_rect` (catches both box overlap and spilled-text collisions).
    let mut seen_pairs: HashSet<(String, String)> = HashSet::new();
    for i in 0..slide.nodes.len() {
        let a = &slide.nodes[i];
        if !participates_in_overlap(a) {
            continue;
        }
        for j in (i + 1)..slide.nodes.len() {
            let b = &slide.nodes[j];
            if !participates_in_overlap(b) {
                continue;
            }
            if a.is_ancestor_of(b) || b.is_ancestor_of(a) {
                continue;
            }
            let box_inter_area = a.rect.intersect(&b.rect).map(|r| r.area()).unwrap_or(0.0);
            if let Some(inter) = a.visual_rect.intersect(&b.visual_rect) {
                let area = inter.area();
                if area > c.overlap_tolerance_pt2 {
                    let caused_by_overflow = box_inter_area <= c.overlap_tolerance_pt2;
                    let min_area = a.visual_rect.area().min(b.visual_rect.area()).max(1e-3);
                    let (first, second) = if a.id <= b.id {
                        (a.id.clone(), b.id.clone())
                    } else {
                        (b.id.clone(), a.id.clone())
                    };
                    if seen_pairs.insert((first.clone(), second.clone())) {
                        let suggestion = if caused_by_overflow {
                            "Resolve the upstream TEXT_OVERFLOW to eliminate this spilled-text collision.".to_string()
                        } else {
                            "Reposition one element or convert overlapping absolute nodes to flow layout.".to_string()
                        };
                        issues.push(CritiqueIssue {
                            slide_id: slide.id.clone(),
                            slide_index: slide.index,
                            node_id: Some(first.clone()),
                            severity: Severity::Error,
                            message: if caused_by_overflow {
                                format!(
                                    "Overflowing text causes '{}' and '{}' to overlap by {:.1} pt²",
                                    first, second, area
                                )
                            } else {
                                format!(
                                    "Nodes '{}' and '{}' overlap by {:.1} pt²",
                                    first, second, area
                                )
                            },
                            suggestion: Some(suggestion),
                            detail: IssueDetail::ElementOverlap {
                                pair: [first, second],
                                overlap_area_pt2: round2(area),
                                overlap_rect: Rect::new(
                                    round2(inter.x),
                                    round2(inter.y),
                                    round2(inter.width),
                                    round2(inter.height),
                                ),
                                overlap_ratio_min: round2(area / min_area),
                                caused_by_overflow,
                            },
                        });
                    }
                }
            }
        }
    }

    // 3. DENSITY_TOO_HIGH via exact 2D union area of non-background foreground leaf boxes clipped to safe_rect.
    let fg_rects: Vec<Rect> = slide
        .nodes
        .iter()
        .filter(|n| participates_in_density(n))
        .filter_map(|n| n.rect.intersect(&safe_rect))
        .collect();
    let occupied = rect_union_area(&fg_rects);
    let ref_area = safe_rect.area().max(1.0);
    let coverage_pct = (occupied / ref_area) * 100.0;
    let [_, max_density] = c.density_target_range;
    if coverage_pct > max_density + 0.05 {
        issues.push(CritiqueIssue {
            slide_id: slide.id.clone(),
            slide_index: slide.index,
            node_id: None,
            severity: Severity::Warning,
            message: format!(
                "Slide '{}' foreground density is {:.1}%, exceeding target range [{:.0}%, {:.0}%]",
                slide.id, coverage_pct, c.density_target_range[0], max_density
            ),
            suggestion: Some("Increase whitespace, reduce copy/items, or split content onto an additional slide.".to_string()),
            detail: IssueDetail::DensityTooHigh {
                coverage_pct: round2(coverage_pct),
                target_range: c.density_target_range,
                occupied_area_pt2: round2(occupied),
                reference_area_pt2: round2(ref_area),
            },
        });
    }

    // 4. LABEL_OVERLAP: connector labels colliding with nodes, other labels, or connector strokes.
    let mut seen_label_pairs: HashSet<(String, String)> = HashSet::new();
    for (ci, conn) in slide.connectors.iter().enumerate() {
        let Some(lbl) = &conn.label else { continue };
        // 4a. Label vs foreground nodes (excluding pure background/transparent containers).
        for node in &slide.nodes {
            if !participates_in_overlap(node) {
                continue;
            }
            if let Some(inter) = lbl.rect.intersect(&node.visual_rect)
                && inter.area() > 2.0
                && seen_label_pairs.insert((conn.id.clone(), format!("node:{}", node.id)))
            {
                issues.push(CritiqueIssue {
                    slide_id: slide.id.clone(),
                    slide_index: slide.index,
                    node_id: Some(conn.id.clone()),
                    severity: Severity::Error,
                    message: format!(
                        "Connector '{}' label overlaps node '{}' by {:.1} pt²",
                        conn.id,
                        node.id,
                        inter.area()
                    ),
                    suggestion: Some(
                        "Slide label_pos along the edge, nudge label_offset_pt, or add a label_bg halo."
                            .to_string(),
                    ),
                    detail: IssueDetail::LabelOverlap {
                        connector_id: conn.id.clone(),
                        other_id: node.id.clone(),
                        other_kind: "node".to_string(),
                        overlap_area_pt2: round2(inter.area()),
                        overlap_rect: Rect::new(
                            round2(inter.x),
                            round2(inter.y),
                            round2(inter.width),
                            round2(inter.height),
                        ),
                    },
                });
            }
        }
        // 4b. Label vs other connector labels.
        for other in slide.connectors.iter().skip(ci + 1) {
            let Some(olbl) = &other.label else { continue };
            if let Some(inter) = lbl.rect.intersect(&olbl.rect)
                && inter.area() > 2.0
            {
                let (a, b) = if conn.id <= other.id {
                    (conn.id.clone(), other.id.clone())
                } else {
                    (other.id.clone(), conn.id.clone())
                };
                if seen_label_pairs.insert((a.clone(), format!("label:{b}"))) {
                    issues.push(CritiqueIssue {
                        slide_id: slide.id.clone(),
                        slide_index: slide.index,
                        node_id: Some(a.clone()),
                        severity: Severity::Error,
                        message: format!(
                            "Connector labels '{}' and '{}' overlap by {:.1} pt²",
                            a,
                            b,
                            inter.area()
                        ),
                        suggestion: Some(
                            "Separate label_pos or nudge label_offset_pt on opposite sides of the connectors."
                                .to_string(),
                        ),
                        detail: IssueDetail::LabelOverlap {
                            connector_id: a,
                            other_id: b,
                            other_kind: "label".to_string(),
                            overlap_area_pt2: round2(inter.area()),
                            overlap_rect: Rect::new(
                                round2(inter.x),
                                round2(inter.y),
                                round2(inter.width),
                                round2(inter.height),
                            ),
                        },
                    });
                }
            }
        }
        // 4c. Label vs other connectors' strokes (and own stroke when no opaque label_bg halo is set).
        for (oj, other) in slide.connectors.iter().enumerate() {
            let is_self = oj == ci;
            if is_self && lbl.bg.is_some() {
                continue;
            }
            let hit = other
                .polyline
                .windows(2)
                .find_map(|w| segment_intersects_rect(w[0], w[1], lbl.rect));
            if let Some(pt) = hit
                && seen_label_pairs.insert((conn.id.clone(), format!("conn:{}", other.id)))
            {
                let area = (lbl.rect.width.min(lbl.rect.height) * other.width_pt.max(2.0)).max(4.0);
                issues.push(CritiqueIssue {
                    slide_id: slide.id.clone(),
                    slide_index: slide.index,
                    node_id: Some(conn.id.clone()),
                    severity: Severity::Error,
                    message: if is_self {
                        format!(
                            "Connector '{}' label sits directly over its own line without a halo background",
                            conn.id
                        )
                    } else {
                        format!(
                            "Connector '{}' label is crossed by connector '{}' at ({:.1}, {:.1})",
                            conn.id, other.id, pt[0], pt[1]
                        )
                    },
                    suggestion: Some(if is_self {
                        "Set label_offset_pt (e.g. 10 pt) or add label_bg: \"#FFFFFF\".".to_string()
                    } else {
                        "Slide label_pos away from the crossing connector or increase label_offset_pt."
                            .to_string()
                    }),
                    detail: IssueDetail::LabelOverlap {
                        connector_id: conn.id.clone(),
                        other_id: other.id.clone(),
                        other_kind: "connector".to_string(),
                        overlap_area_pt2: round2(area),
                        overlap_rect: Rect::new(
                            round2(lbl.rect.x),
                            round2(lbl.rect.y),
                            round2(lbl.rect.width),
                            round2(lbl.rect.height),
                        ),
                    },
                });
            }
        }
    }

    // 5. ARROW_CROSSING: connector-connector crossings & connector-pierces-unrelated-node collisions.
    let near_pt = |a: [f32; 2], b: [f32; 2]| (a[0] - b[0]).hypot(a[1] - b[1]) <= 3.5;
    for i in 0..slide.connectors.len() {
        let ca = &slide.connectors[i];
        for cb in slide.connectors.iter().skip(i + 1) {
            let mut hit: Option<[f32; 2]> = None;
            'outer: for wa in ca.polyline.windows(2) {
                for wb in cb.polyline.windows(2) {
                    if let Some(pt) = segments_intersect(wa[0], wa[1], wb[0], wb[1]) {
                        let shared_end = near_pt(pt, ca.start_pt)
                            || near_pt(pt, ca.end_pt)
                            || near_pt(pt, cb.start_pt)
                            || near_pt(pt, cb.end_pt);
                        if !shared_end {
                            hit = Some(pt);
                            break 'outer;
                        }
                    }
                }
            }
            if let Some(pt) = hit {
                let (first, second) = if ca.id <= cb.id {
                    (ca.id.clone(), cb.id.clone())
                } else {
                    (cb.id.clone(), ca.id.clone())
                };
                issues.push(CritiqueIssue {
                    slide_id: slide.id.clone(),
                    slide_index: slide.index,
                    node_id: Some(first.clone()),
                    severity: Severity::Error,
                    message: format!(
                        "Connectors '{}' and '{}' cross at ({:.1}, {:.1})",
                        first, second, pt[0], pt[1]
                    ),
                    suggestion: Some(
                        "Adjust bend_pt, route via elbow/curved detour, or swap anchor sides."
                            .to_string(),
                    ),
                    detail: IssueDetail::ArrowCrossing {
                        pair: [first, second],
                        kind: CrossingKind::EdgeEdge,
                        intersection_pt: [round2(pt[0]), round2(pt[1])],
                    },
                });
            }
        }

        // 5b. Connector piercing an unrelated intermediate foreground node.
        let from_anc = slide
            .find_node(&ca.from_node)
            .map(|n| n.ancestors.as_slice())
            .unwrap_or(&[]);
        let to_anc = slide
            .find_node(&ca.to_node)
            .map(|n| n.ancestors.as_slice())
            .unwrap_or(&[]);
        for node in &slide.nodes {
            if !participates_in_overlap(node)
                || node.id == ca.from_node
                || node.id == ca.to_node
                || from_anc.iter().any(|a| a == &node.id)
                || to_anc.iter().any(|a| a == &node.id)
                || matches!(node.content, ResolvedContent::Container)
            {
                continue;
            }
            let inset = Rect::new(
                node.rect.x + 1.5,
                node.rect.y + 1.5,
                (node.rect.width - 3.0).max(0.0),
                (node.rect.height - 3.0).max(0.0),
            );
            let pierce = ca.polyline.windows(2).find_map(|w| {
                let pt = segment_intersects_rect(w[0], w[1], inset)?;
                if near_pt(pt, ca.start_pt) || near_pt(pt, ca.end_pt) {
                    None
                } else {
                    Some(pt)
                }
            });
            if let Some(pt) = pierce {
                issues.push(CritiqueIssue {
                    slide_id: slide.id.clone(),
                    slide_index: slide.index,
                    node_id: Some(ca.id.clone()),
                    severity: Severity::Error,
                    message: format!(
                        "Connector '{}' pierces unrelated node '{}' at ({:.1}, {:.1})",
                        ca.id, node.id, pt[0], pt[1]
                    ),
                    suggestion: Some(
                        "Curve or elbow-route the connector around the intermediate node via bend_pt."
                            .to_string(),
                    ),
                    detail: IssueDetail::ArrowCrossing {
                        pair: [ca.id.clone(), node.id.clone()],
                        kind: CrossingKind::EdgeNode,
                        intersection_pt: [round2(pt[0]), round2(pt[1])],
                    },
                });
            }
        }
    }

    // 6. VIEWBOX_CROP: true visual ink bounds (connectors, edge labels, rotated corners, shadows, spilled text)
    //    extending beyond the artboard/canvas viewBox [0, 0, canvas.width_pt, canvas.height_pt].
    let mut ink_entries: Vec<(String, Rect, bool)> = Vec::new();
    for node in &slide.nodes {
        if node.is_transparent_container()
            || node.is_background()
            || node.constraints.bleed
            || node.constraints.allow_clip
        {
            continue;
        }
        let mut ink = rotated_rect_bounds(node.visual_rect, node.style.rotation_deg);
        let stroke_pad = node
            .style
            .stroke
            .as_ref()
            .map(|s| s.width_pt * 0.5)
            .unwrap_or(0.0);
        if stroke_pad > 0.0 {
            ink = Rect::new(
                ink.x - stroke_pad,
                ink.y - stroke_pad,
                ink.width + stroke_pad * 2.0,
                ink.height + stroke_pad * 2.0,
            );
        }
        if let Some(sh) = &node.style.shadow {
            let sh_r = Rect::new(
                ink.x + sh.offset_x_pt,
                ink.y + sh.offset_y_pt,
                ink.width + sh.blur_pt * 0.35,
                ink.height + sh.blur_pt * 0.35,
            );
            ink = ink.union(&sh_r);
        }
        // Only emit VIEWBOX_CROP for nodes when extra visual ink (rotation, shadow, spilled text,
        // or artboard with connectors/custom preset) exceeds the canvas beyond plain `node.rect`
        // (avoids double-counting ordinary slide CLIPPED_SLIDE errors in pure 16:9 PPTX tests).
        let extra_ink_beyond_box = (node.rect.x - ink.x) > 0.5
            || (ink.right() - node.rect.right()) > 0.5
            || (node.rect.y - ink.y) > 0.5
            || (ink.bottom() - node.rect.bottom()) > 0.5;
        let is_vector_artboard =
            !slide.connectors.is_empty() || canvas.preset.is_some() || canvas.auto_height;
        if extra_ink_beyond_box || is_vector_artboard {
            ink_entries.push((node.id.clone(), ink, false));
        }
    }
    for conn in &slide.connectors {
        ink_entries.push((conn.id.clone(), conn.bounds, true));
        if let Some(lbl) = &conn.label {
            ink_entries.push((format!("{}:label", conn.id), lbl.rect, true));
        }
    }
    let mut union_ink = canvas_rect;
    for (_, r, _) in &ink_entries {
        union_ink = union_ink.union(r);
    }
    let req_vb = [
        round2(union_ink.x),
        round2(union_ink.y),
        round2(union_ink.width),
        round2(union_ink.height),
    ];
    for (elem_id, ink, _is_conn) in ink_entries {
        let checks = [
            (SlideEdge::Left, canvas_rect.x - ink.x),
            (SlideEdge::Right, ink.right() - canvas_rect.right()),
            (SlideEdge::Top, canvas_rect.y - ink.y),
            (SlideEdge::Bottom, ink.bottom() - canvas_rect.bottom()),
        ];
        for (edge, crop) in checks {
            if crop > c.clip_tolerance_pt {
                issues.push(CritiqueIssue {
                    slide_id: slide.id.clone(),
                    slide_index: slide.index,
                    node_id: Some(elem_id.clone()),
                    severity: Severity::Error,
                    message: format!(
                        "Visual ink of '{}' is cropped at {:?} viewBox edge by {:.1} pt",
                        elem_id, edge, crop
                    ),
                    suggestion: Some(format!(
                        "Pull '{}' inward, enable canvas.auto_height, or expand viewBox to [{:.0}, {:.0}, {:.0}, {:.0}].",
                        elem_id, req_vb[0], req_vb[1], req_vb[2], req_vb[3]
                    )),
                    detail: IssueDetail::ViewboxCrop {
                        edge,
                        crop_pt: round2(crop),
                        element_id: elem_id.clone(),
                        required_viewbox: req_vb,
                    },
                });
            }
        }
    }

    issues.sort_by(|a, b| {
        a.severity
            .cmp(&b.severity)
            .then_with(|| a.node_id.cmp(&b.node_id))
            .then_with(|| a.detail.code_str().cmp(b.detail.code_str()))
    });

    let err_cnt = issues
        .iter()
        .filter(|i| i.severity == Severity::Error)
        .count();
    let warn_cnt = issues
        .iter()
        .filter(|i| i.severity == Severity::Warning)
        .count();

    let metrics = SlideMetrics {
        slide_id: slide.id.clone(),
        slide_index: slide.index,
        node_count: slide.nodes.len(),
        coverage_pct: round2(coverage_pct),
        target_density_range: c.density_target_range,
        min_font_pt: min_font.map(round2),
        max_font_pt: max_font.map(round2),
        error_count: err_cnt,
        warning_count: warn_cnt,
    };

    (issues, metrics)
}

pub fn participates_in_overlap(node: &ResolvedNode) -> bool {
    !node.is_background() && !node.constraints.allow_overlap && !node.is_transparent_container()
}

fn participates_in_density(node: &ResolvedNode) -> bool {
    if node.is_background() || node.is_transparent_container() {
        return false;
    }
    !matches!(node.content, ResolvedContent::Container)
}

fn sample_backgrounds_at(
    slide: &ResolvedSlide,
    node_paint_idx: usize,
    px: f32,
    py: f32,
    local_bg: Option<&crate::ir::HexColor>,
) -> Vec<Rgba> {
    let mut bgs = slide.background.sample_colors();
    if bgs.is_empty() {
        bgs.push(Rgba {
            r: 255,
            g: 255,
            b: 255,
            a: 255,
        });
    }
    let limit = node_paint_idx.min(slide.nodes.len().saturating_sub(1));
    for lower in &slide.nodes[..=limit] {
        if lower.rect.contains_point(px, py)
            && let Some(fill) = &lower.style.fill
        {
            let stops = fill.sample_colors();
            if stops.len() == 1 {
                let c = stops[0].with_opacity(lower.style.opacity);
                for bg in &mut bgs {
                    *bg = c.composite_over(*bg);
                }
            } else if !stops.is_empty() {
                let base_rep = bgs[0];
                bgs = stops
                    .into_iter()
                    .map(|s| s.with_opacity(lower.style.opacity).composite_over(base_rep))
                    .collect();
            }
        }
    }
    if let Some(lbg) = local_bg {
        let opacity = slide
            .nodes
            .get(node_paint_idx)
            .map(|n| n.style.opacity)
            .unwrap_or(1.0);
        let c = lbg.to_rgba_lossy().with_opacity(opacity);
        for bg in &mut bgs {
            *bg = c.composite_over(*bg);
        }
    }
    bgs
}

pub fn pick_accessible_fg(bg: Rgba) -> &'static str {
    let dark = Rgba {
        r: 15,
        g: 23,
        b: 42,
        a: 255,
    };
    let light = Rgba {
        r: 255,
        g: 255,
        b: 255,
        a: 255,
    };
    if dark.contrast_ratio(bg) >= light.contrast_ratio(bg) {
        "#0F172A"
    } else {
        "#FFFFFF"
    }
}

/// Exact union area of axis-aligned rectangles via coordinate compression (avoids double-counting overlaps).
pub fn rect_union_area(rects: &[Rect]) -> f32 {
    if rects.is_empty() {
        return 0.0;
    }
    let mut xs: Vec<f32> = Vec::with_capacity(rects.len() * 2);
    for r in rects {
        if r.width > 0.0 && r.height > 0.0 {
            xs.push(r.x);
            xs.push(r.right());
        }
    }
    if xs.len() < 2 {
        return 0.0;
    }
    xs.sort_by(|a, b| a.total_cmp(b));
    xs.dedup_by(|a, b| (*a - *b).abs() < 1e-4);

    let mut total = 0.0f64;
    let mut y_intervals: Vec<(f32, f32)> = Vec::new();
    for win in xs.windows(2) {
        let (x0, x1) = (win[0], win[1]);
        let dx = (x1 - x0) as f64;
        if dx <= 0.0 {
            continue;
        }
        y_intervals.clear();
        for r in rects {
            if r.x <= x0 + 1e-5 && r.right() >= x1 - 1e-5 && r.height > 0.0 {
                y_intervals.push((r.y, r.bottom()));
            }
        }
        if y_intervals.is_empty() {
            continue;
        }
        y_intervals.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut cur_s = y_intervals[0].0;
        let mut cur_e = y_intervals[0].1;
        let mut covered_y = 0.0f64;
        for &(s, e) in &y_intervals[1..] {
            if s <= cur_e {
                cur_e = cur_e.max(e);
            } else {
                covered_y += (cur_e - cur_s) as f64;
                cur_s = s;
                cur_e = e;
            }
        }
        covered_y += (cur_e - cur_s) as f64;
        total += dx * covered_y;
    }
    total as f32
}

#[inline]
fn round2(v: f32) -> f32 {
    (v * 100.0).round() / 100.0
}

/// Generate the JSON Schema (Draft 2020-12) for `Deck` (`Layout IR`).
pub fn layout_ir_json_schema() -> serde_json::Value {
    serde_json::to_value(schema_for!(Deck)).unwrap_or(serde_json::Value::Null)
}

/// Generate the JSON Schema (Draft 2020-12) for `CritiqueReport`.
pub fn critique_json_schema() -> serde_json::Value {
    serde_json::to_value(schema_for!(CritiqueReport)).unwrap_or(serde_json::Value::Null)
}

/// Generate the JSON Schema (Draft 2020-12) for single-artboard `Figure` JSON.
pub fn figure_json_schema() -> serde_json::Value {
    serde_json::to_value(schema_for!(crate::ir::Figure)).unwrap_or(serde_json::Value::Null)
}
