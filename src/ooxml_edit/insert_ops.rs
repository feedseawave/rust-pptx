//! Layout-IR node insertion (with corporate theme inheritance + automatic free-space placement),
//! IR slide insertion reusing master/layout/theme, and safe slide deletion.

use super::xml_ops::{ensure_notes_master, max_shape_id_in_slide, slide_part_at};
use super::{
    CT_CHART, CT_NOTES, CT_SLIDE, EditCounters, EditError, EditOptions, InsertZOrder, OpcDraft,
    OperationOutcome, REL_NOTES, REL_NOTES_MASTER, REL_SLIDE, apply_splices, resolve_slide_order,
};
use crate::assets::{AssetStore, ImageOptimizeOptions};
use crate::export_pptx::{
    PackageEmitter, SlideRelBuilder, inspect_max_slide_id, inspect_presentation_rels,
    max_numbered_part, render_nodes_fragment_ooxml, render_notes_xml_for_edit,
    render_slide_xml_for_edit,
};
use crate::ir::{
    ContainerLayout, Deck, DeckConstraints, DeckMeta, Dim, Edges, Fill, HexColor, LayoutMode, Node,
    Placement, Rect, Slide, TextStyle, Theme,
};
use crate::layout::{LayoutOptions, layout_deck_with_assets};
use crate::measure::{
    EffectiveFontUsage, LoadedFontSummary, MissingGlyphRecord, TextMeasurer, TextMetrics,
};
use crate::ooxml_ops::{
    add_content_type_defaults, add_content_type_overrides, rewrite_pres_rels,
    rewrite_presentation_slide_list, strip_content_type_overrides,
};
use crate::ooxml_read::{parse_doc, read_pptx_bytes};
use crate::security::rels_path_for_part;
use std::collections::HashSet;

/// Deterministic zero-font fallback measurer used only if `edit_pptx` is called with `measurer: None`.
struct FallbackMeasurer {
    summary: LoadedFontSummary,
}

impl FallbackMeasurer {
    fn new() -> Self {
        Self {
            summary: LoadedFontSummary::default(),
        }
    }
}

impl TextMeasurer for FallbackMeasurer {
    fn measure_text(
        &mut self,
        text: &str,
        style: &TextStyle,
        _theme: &Theme,
        max_width_pt: Option<f32>,
        _record_usage: bool,
        _context: Option<(&str, &str)>,
    ) -> TextMetrics {
        let sz = style.size_pt.max(6.0);
        let lh = sz * style.line_height.max(1.0);
        let max_w = max_width_pt.unwrap_or(10_000.0).max(sz);
        let mut total_lines = 0usize;
        let mut widest = 0.0f32;
        for para in text.split('\n') {
            let mut para_w = 0.0f32;
            for ch in para.chars() {
                let cw = if ch.is_ascii() { sz * 0.54 } else { sz * 1.0 };
                para_w += cw;
            }
            let lines = ((para_w / max_w).ceil() as usize).max(1);
            total_lines += lines;
            widest = widest.max(para_w.min(max_w));
        }
        let line_count = total_lines.max(1);
        let (resolved_latin, resolved_ea) = self.resolve_typefaces(style, _theme);
        TextMetrics {
            width_pt: widest,
            height_pt: line_count as f32 * lh,
            line_count,
            max_line_width_pt: widest,
            resolved_latin,
            resolved_ea,
        }
    }

    fn resolve_typefaces(&self, style: &TextStyle, theme: &Theme) -> (String, String) {
        (
            style
                .font_family
                .clone()
                .unwrap_or_else(|| theme.latin_font.clone()),
            style
                .ea_font_family
                .clone()
                .unwrap_or_else(|| theme.ea_font.clone()),
        )
    }

    fn reset_usage(&mut self) {}
    fn effective_fonts(&self) -> Vec<EffectiveFontUsage> {
        Vec::new()
    }
    fn missing_glyphs(&self) -> Vec<MissingGlyphRecord> {
        Vec::new()
    }
    fn loaded_summary(&self) -> &LoadedFontSummary {
        &self.summary
    }
    fn is_real_font_engine(&self) -> bool {
        false
    }
}

/// `EditOp::InsertNode` — lays out any Layout IR `Node` (inheriting deck theme + auto free-space
/// when `bounds_pt` is omitted on flow nodes) and splices its native DrawingML XML into `<p:spTree>`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_insert_node(
    draft: &mut OpcDraft,
    op_index: usize,
    slide_index: usize,
    node: &Node,
    bounds_pt: Option<Rect>,
    inherit_theme: bool,
    z_order: InsertZOrder,
    max_image_dpi: Option<f32>,
    image_quality: u8,
    measurer: Option<&mut dyn TextMeasurer>,
    opts: &EditOptions,
    counters: &mut EditCounters,
) -> Result<OperationOutcome, EditError> {
    let slide_part = slide_part_at(draft, op_index, slide_index)?;
    let cur_bytes = draft.serialize()?;
    let loaded = read_pptx_bytes(&cur_bytes, None)?;
    let canvas = loaded.resolved.canvas;
    let theme = if inherit_theme {
        loaded.resolved.theme.clone()
    } else {
        Theme::default()
    };

    // Resolve placement: explicit bounds > node absolute placement > largest free region on slide.
    let mut placed_node = node.clone();
    let placed_rect = if let Some(b) = bounds_pt {
        if !b.x.is_finite()
            || !b.y.is_finite()
            || !b.width.is_finite()
            || !b.height.is_finite()
            || b.width <= 0.0
            || b.height <= 0.0
        {
            return Err(EditError::invalid(
                op_index,
                "insert_node bounds_pt must have finite positive width/height",
            ));
        }
        placed_node.placement = Placement::Absolute {
            anchor: crate::ir::Anchor::Slide,
            x_pt: b.x,
            y_pt: b.y,
        };
        placed_node.width = Dim::Pt(b.width);
        placed_node.height = Dim::Pt(b.height);
        Some(b)
    } else if matches!(placed_node.placement, Placement::Flow) {
        let occupied: Vec<Rect> = loaded
            .resolved
            .slides
            .get(slide_index)
            .map(|s| {
                s.nodes
                    .iter()
                    .filter(|n| !n.is_background())
                    .map(|n| n.visual_rect)
                    .collect()
            })
            .unwrap_or_default();
        let safe = Rect::new(
            36.0,
            36.0,
            (canvas.width_pt - 72.0).max(80.0),
            (canvas.height_pt - 72.0).max(60.0),
        );
        let free = find_largest_free_rect(safe, &occupied, 12.0);
        let w = match placed_node.width {
            Dim::Pt(v) if v > 0.0 => v.min(free.width),
            _ => free.width,
        };
        let h = match placed_node.height {
            Dim::Pt(v) if v > 0.0 => v.min(free.height),
            _ => free.height,
        };
        placed_node.placement = Placement::Absolute {
            anchor: crate::ir::Anchor::Slide,
            x_pt: free.x,
            y_pt: free.y,
        };
        placed_node.width = Dim::Pt(w);
        placed_node.height = Dim::Pt(h);
        Some(Rect::new(free.x, free.y, w, h))
    } else {
        None
    };

    let synth_deck = Deck {
        schema_version: crate::ir::IR_SCHEMA_VERSION.to_string(),
        meta: DeckMeta::default(),
        canvas,
        theme,
        constraints: DeckConstraints::default(),
        line_spacing_mode: crate::ir::LineSpacingMode::ExactPt,
        slides: vec![Slide {
            id: format!("edit-insert-{op_index}"),
            title: None,
            background: Some(Fill::Solid(HexColor::from("#FFFFFF"))),
            pattern: None,
            safe_margin: Some(Edges::uniform(0.0)),
            layout_name: None,
            layout: ContainerLayout {
                mode: LayoutMode::Column,
                gap_pt: 0.0,
                ..ContainerLayout::default()
            },
            nodes: vec![placed_node],
            connectors: Vec::new(),
            notes: None,
            footer: None,
            show_slide_number: false,
            transition: None,
            hidden: false,
        }],
    };

    let lopts = LayoutOptions {
        base_dir: opts.base_dir.clone(),
        asset_root: opts.asset_root.clone(),
    };
    let mut fallback = FallbackMeasurer::new();
    let m: &mut dyn TextMeasurer = match measurer {
        Some(real) => real,
        None => &mut fallback,
    };
    let mut assets = AssetStore::new();
    let resolved_deck = layout_deck_with_assets(&synth_deck, m, &mut assets, &lopts)?;

    let slide_xml = draft.read_xml(&slide_part)?;
    let srels_part = rels_path_for_part(&slide_part);
    let srels_xml = if draft.has_part(&srels_part) {
        draft.read_xml(&srels_part)?
    } else {
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"/>"#.to_string()
    };

    let all_parts = draft.all_parts();
    let mut emitter = PackageEmitter::new_for_edit(
        &all_parts,
        true,
        ImageOptimizeOptions {
            max_dpi: max_image_dpi,
            jpeg_quality: image_quality,
        },
    );
    let mut rels = SlideRelBuilder::from_existing_xml(&srels_xml)?;
    let mut next_id = max_shape_id_in_slide(&slide_xml, &slide_part)? + 1;

    let (frag, created_ids) = render_nodes_fragment_ooxml(
        &resolved_deck.slides[0].nodes,
        &resolved_deck.slides[0].connectors,
        &resolved_deck,
        &assets,
        &mut emitter,
        &mut rels,
        &mut next_id,
    )?;

    // Splice XML fragment into `<p:spTree>`.
    let insert_pos = match z_order {
        InsertZOrder::Top => slide_xml
            .rfind("</p:spTree>")
            .ok_or_else(|| EditError::XmlParse {
                part: slide_part.clone(),
                message: "missing </p:spTree>".to_string(),
            })?,
        InsertZOrder::Bottom => {
            let doc = parse_doc(&slide_xml, &slide_part)?;
            let sp_tree = doc
                .descendants()
                .find(|n| n.tag_name().name() == "spTree")
                .ok_or_else(|| EditError::XmlParse {
                    part: slide_part.clone(),
                    message: "missing <p:spTree>".to_string(),
                })?;
            sp_tree
                .children()
                .find(|n| n.tag_name().name() == "grpSpPr")
                .map(|n| n.range().end)
                .ok_or_else(|| EditError::XmlParse {
                    part: slide_part.clone(),
                    message: "missing <p:grpSpPr> in <p:spTree>".to_string(),
                })?
        }
    };

    let patched_slide = apply_splices(
        &slide_xml,
        vec![(insert_pos..insert_pos, frag)],
        &slide_part,
    )?;
    draft.put(&slide_part, patched_slide.into_bytes());
    draft.put(srels_part, rels.to_xml()?);
    flush_emitter_into_draft(draft, &emitter)?;

    counters.shapes_inserted += created_ids.len().max(1);
    for &cid in &created_ids {
        counters.mark_shape(&slide_part, cid);
    }
    counters.mark_slide(&slide_part);
    Ok(OperationOutcome {
        op_index,
        op: "insert_node".to_string(),
        slide_index,
        slide_part: Some(slide_part),
        shape_ids: created_ids.clone(),
        summary: format!(
            "inserted IR node '{}' as {} shape(s) {:?}{}",
            node.id,
            created_ids.len(),
            created_ids,
            placed_rect
                .map(|r| format!(
                    " at ({:.0},{:.0} {:.0}x{:.0}pt)",
                    r.x, r.y, r.width, r.height
                ))
                .unwrap_or_default()
        ),
    })
}

/// Find the largest axis-aligned collision-free rectangle inside `bounds` avoiding `occupied` rects.
/// Uses exact coordinate-compressed candidate grid (O(K^3) where K <= ~40 shapes -> <0.1 ms).
fn find_largest_free_rect(bounds: Rect, occupied: &[Rect], pad: f32) -> Rect {
    let mut xs: Vec<f32> = vec![bounds.x, bounds.right()];
    let mut ys: Vec<f32> = vec![bounds.y, bounds.bottom()];
    let padded: Vec<Rect> = occupied
        .iter()
        .filter_map(|r| {
            let ex = Rect::new(
                (r.x - pad).max(bounds.x),
                (r.y - pad).max(bounds.y),
                ((r.right() + pad).min(bounds.right()) - (r.x - pad).max(bounds.x)).max(0.0),
                ((r.bottom() + pad).min(bounds.bottom()) - (r.y - pad).max(bounds.y)).max(0.0),
            );
            if ex.width > 1.0 && ex.height > 1.0 {
                xs.push(ex.x);
                xs.push(ex.right());
                ys.push(ex.y);
                ys.push(ex.bottom());
                Some(ex)
            } else {
                None
            }
        })
        .collect();

    xs.sort_by(|a, b| a.total_cmp(b));
    xs.dedup_by(|a, b| (*a - *b).abs() < 1.0);
    ys.sort_by(|a, b| a.total_cmp(b));
    ys.dedup_by(|a, b| (*a - *b).abs() < 1.0);

    let nx = xs.len().saturating_sub(1);
    let ny = ys.len().saturating_sub(1);
    if nx == 0 || ny == 0 {
        return bounds;
    }

    // Mark grid cells free if their center is not inside any padded occupied rectangle.
    let mut free = vec![vec![true; nx]; ny];
    for r in 0..ny {
        let cy = (ys[r] + ys[r + 1]) * 0.5;
        for c in 0..nx {
            let cx = (xs[c] + xs[c + 1]) * 0.5;
            if padded
                .iter()
                .any(|o| cx >= o.x && cx <= o.right() && cy >= o.y && cy <= o.bottom())
            {
                free[r][c] = false;
            }
        }
    }

    // Scan maximal free rectangles over the compressed coordinate grid.
    let mut best = Rect::new(bounds.x, bounds.y, 0.0, 0.0);
    let mut best_score = 0.0f32;
    for r1 in 0..ny {
        let mut col_ok = vec![true; nx];
        for r2 in r1..ny {
            for c in 0..nx {
                col_ok[c] = col_ok[c] && free[r2][c];
            }
            let h = ys[r2 + 1] - ys[r1];
            if h < 32.0 {
                continue;
            }
            let mut c1 = 0usize;
            while c1 < nx {
                if !col_ok[c1] {
                    c1 += 1;
                    continue;
                }
                let mut c2 = c1;
                while c2 + 1 < nx && col_ok[c2 + 1] {
                    c2 += 1;
                }
                let w = xs[c2 + 1] - xs[c1];
                if w >= 60.0 {
                    // Favor large usable rectangles while avoiding ultra-thin slivers.
                    let aspect_penalty = (w / h).max(h / w).min(6.0);
                    let score = (w * h) / (1.0 + 0.08 * (aspect_penalty - 1.0));
                    if score > best_score {
                        best_score = score;
                        best = Rect::new(xs[c1], ys[r1], w, h);
                    }
                }
                c1 = c2 + 1;
            }
        }
    }

    if best.width >= 60.0 && best.height >= 32.0 {
        best
    } else {
        // Fallback: comfortable inset box at bottom-right safe corner.
        let fw = (bounds.width * 0.45).max(120.0);
        let fh = (bounds.height * 0.35).max(80.0);
        Rect::new(bounds.right() - fw, bounds.bottom() - fh, fw, fh)
    }
}

/// `EditOp::InsertSlideFromIr` — renders a full Layout IR `Slide` inheriting master/layout/theme
/// and splices it into `ppt/presentation.xml` at `at_index` without touching existing slides.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_insert_slide_from_ir(
    draft: &mut OpcDraft,
    op_index: usize,
    at_index: Option<usize>,
    slide: &Slide,
    layout_selector: Option<&str>,
    inherit_theme: bool,
    max_image_dpi: Option<f32>,
    image_quality: u8,
    measurer: Option<&mut dyn TextMeasurer>,
    opts: &EditOptions,
    counters: &mut EditCounters,
) -> Result<OperationOutcome, EditError> {
    let cur_bytes = draft.serialize()?;
    let loaded = read_pptx_bytes(&cur_bytes, None)?;
    let canvas = loaded.resolved.canvas;
    let theme = if inherit_theme {
        loaded.resolved.theme.clone()
    } else {
        Theme::default()
    };

    let all_parts = draft.all_parts();
    let chosen_layout = resolve_layout_part(draft, &all_parts, layout_selector, op_index)?;

    let deck = Deck {
        schema_version: crate::ir::IR_SCHEMA_VERSION.to_string(),
        meta: DeckMeta::default(),
        canvas,
        theme,
        constraints: DeckConstraints::default(),
        line_spacing_mode: crate::ir::LineSpacingMode::ExactPt,
        slides: vec![slide.clone()],
    };
    let lopts = LayoutOptions {
        base_dir: opts.base_dir.clone(),
        asset_root: opts.asset_root.clone(),
    };
    let mut fallback = FallbackMeasurer::new();
    let m: &mut dyn TextMeasurer = match measurer {
        Some(real) => real,
        None => &mut fallback,
    };
    let mut assets = AssetStore::new();
    let resolved_deck = layout_deck_with_assets(&deck, m, &mut assets, &lopts)?;
    let rslide = &resolved_deck.slides[0];

    let new_num = max_numbered_part(&all_parts, "ppt/slides/slide", ".xml") + 1;
    let new_file = format!("slide{new_num}.xml");
    let new_part = format!("ppt/slides/{new_file}");
    let new_rels_part = format!("ppt/slides/_rels/{new_file}.rels");

    let layout_rel = format!(
        "../{}",
        chosen_layout.strip_prefix("ppt/").unwrap_or(&chosen_layout)
    );
    let mut rels = SlideRelBuilder::new(&layout_rel);
    let mut emitter = PackageEmitter::new_for_edit(
        &all_parts,
        true,
        ImageOptimizeOptions {
            max_dpi: max_image_dpi,
            jpeg_quality: image_quality,
        },
    );

    let slide_bytes =
        render_slide_xml_for_edit(rslide, &resolved_deck, &assets, &mut emitter, &mut rels)?;

    // Optional speaker notes on the new slide (allocate notesMaster BEFORE computing slide rId!).
    let mut extra_ct_overrides: Vec<(String, String)> =
        vec![(format!("/{new_part}"), CT_SLIDE.to_string())];
    if let Some(ref notes_text) = rslide.notes
        && !notes_text.trim().is_empty()
    {
        let nm_part = ensure_notes_master(draft, &all_parts)?;
        let notes_num = max_numbered_part(&all_parts, "ppt/notesSlides/notesSlide", ".xml") + 1;
        let notes_file = format!("notesSlide{notes_num}.xml");
        let notes_part = format!("ppt/notesSlides/{notes_file}");
        let notes_rels_part = format!("ppt/notesSlides/_rels/{notes_file}.rels");
        let notes_bytes = render_notes_xml_for_edit(notes_text, &resolved_deck.locale)?;
        draft.put(&notes_part, notes_bytes);
        let nm_rel = format!("../{}", nm_part.strip_prefix("ppt/").unwrap_or(&nm_part));
        let nrels = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="{REL_NOTES_MASTER}" Target="{nm_rel}"/><Relationship Id="rId2" Type="{REL_SLIDE}" Target="../slides/{new_file}"/></Relationships>"#
        );
        draft.put(notes_rels_part, nrels.into_bytes());
        rels.add(REL_NOTES, format!("../notesSlides/{notes_file}"), false);
        extra_ct_overrides.push((format!("/{notes_part}"), CT_NOTES.to_string()));
    }

    draft.put(&new_part, slide_bytes);
    draft.put(new_rels_part, rels.to_xml()?);
    flush_emitter_into_draft(draft, &emitter)?;

    // Allocate slide `rId` and `sldId` AFTER any notesMaster mutation to `presentation.xml.rels`.
    let cur_pres_xml = draft.read_xml("ppt/presentation.xml")?;
    let cur_pres_rels = draft.read_xml("ppt/_rels/presentation.xml.rels")?;
    let mut order: Vec<(u32, String)> = resolve_slide_order(draft)?
        .into_iter()
        .map(|s| (s.sld_id, s.rid))
        .collect();
    let (max_rid, _) = inspect_presentation_rels(&cur_pres_rels)?;
    let new_rid = format!("rId{}", max_rid + 1);
    let new_sid = inspect_max_slide_id(&cur_pres_xml)?.max(255) + 1;

    let insert_pos = at_index.unwrap_or(order.len()).min(order.len());
    order.insert(insert_pos, (new_sid, new_rid.clone()));

    let patched_pres = rewrite_presentation_slide_list(&cur_pres_xml, &order)?;
    let patched_rels = rewrite_pres_rels(
        &cur_pres_rels,
        &HashSet::new(),
        &[(new_rid, REL_SLIDE.to_string(), format!("slides/{new_file}"))],
    )?;
    draft.put("ppt/presentation.xml", patched_pres.into_bytes());
    draft.put("ppt/_rels/presentation.xml.rels", patched_rels.into_bytes());

    let ct_xml = draft.read_xml("[Content_Types].xml")?;
    let patched_ct = add_content_type_overrides(&ct_xml, &extra_ct_overrides)?;
    draft.put("[Content_Types].xml", patched_ct.into_bytes());

    counters.slides_inserted += 1;
    counters.mark_slide(&new_part);
    Ok(OperationOutcome {
        op_index,
        op: "insert_slide_from_ir".to_string(),
        slide_index: insert_pos,
        slide_part: Some(new_part.clone()),
        shape_ids: Vec::new(),
        summary: format!(
            "inserted IR slide '{}' at index {} ({}) using layout {}",
            slide.id, insert_pos, new_part, chosen_layout
        ),
    })
}

fn resolve_layout_part(
    draft: &OpcDraft,
    all_parts: &[String],
    selector: Option<&str>,
    op_index: usize,
) -> Result<String, EditError> {
    let mut layouts: Vec<(String, String)> = Vec::new();
    for p in all_parts {
        if p.starts_with("ppt/slideLayouts/slideLayout")
            && p.ends_with(".xml")
            && let Ok(xml) = draft.read_xml(p)
            && let Ok(doc) = parse_doc(&xml, p)
        {
            let name = doc
                .descendants()
                .find(|n| n.tag_name().name() == "cSld")
                .and_then(|n| n.attribute("name"))
                .unwrap_or("")
                .to_string();
            layouts.push((p.clone(), name));
        }
    }
    layouts.sort_by(|a, b| a.0.cmp(&b.0));

    if let Some(sel) = selector {
        if let Ok(idx) = sel.parse::<usize>()
            && let Some((p, _)) = layouts.get(idx)
        {
            return Ok(p.clone());
        }
        let lc = sel.to_ascii_lowercase();
        if let Some((p, _)) = layouts
            .iter()
            .find(|(p, n)| p.to_ascii_lowercase() == lc || n.to_ascii_lowercase() == lc)
        {
            return Ok(p.clone());
        }
        return Err(EditError::invalid(
            op_index,
            format!("slide layout '{sel}' not found"),
        ));
    }

    // Prefer a "Blank" layout when inserting freeform IR slides; fallback to first layout.
    if let Some((p, _)) = layouts
        .iter()
        .find(|(_, n)| n.eq_ignore_ascii_case("blank"))
    {
        return Ok(p.clone());
    }
    layouts
        .first()
        .map(|(p, _)| p.clone())
        .ok_or_else(|| EditError::MissingPart("ppt/slideLayouts/slideLayout1.xml".to_string()))
}

fn flush_emitter_into_draft(
    draft: &mut OpcDraft,
    emitter: &PackageEmitter,
) -> Result<(), EditError> {
    let mut overrides: Vec<(String, String)> = Vec::new();
    for (p, bytes) in &emitter.media_parts {
        draft.put(p, bytes.clone());
    }
    for (p, bytes) in &emitter.chart_parts {
        draft.put(p, bytes.clone());
        overrides.push((format!("/{p}"), CT_CHART.to_string()));
    }
    for (p, bytes) in &emitter.chart_rels_parts {
        draft.put(p, bytes.clone());
    }
    for (p, bytes) in &emitter.embed_parts {
        draft.put(p, bytes.clone());
    }
    if !emitter.media_exts.is_empty() || !overrides.is_empty() {
        let mut ct_xml = draft.read_xml("[Content_Types].xml")?;
        if !emitter.media_exts.is_empty() {
            ct_xml = add_content_type_defaults(&ct_xml, &emitter.media_exts)?;
        }
        if !overrides.is_empty() {
            ct_xml = add_content_type_overrides(&ct_xml, &overrides)?;
        }
        draft.put("[Content_Types].xml", ct_xml.into_bytes());
    }
    Ok(())
}

/// `EditOp::DeleteSlide` — removes slide from `presentation.xml` + `.rels` and deletes slide part
/// (orphan cleanup reclaims exclusive notes/charts/xlsx/comments while preserving shared parts).
pub(crate) fn apply_delete_slide(
    draft: &mut OpcDraft,
    op_index: usize,
    slide_index: usize,
    counters: &mut EditCounters,
) -> Result<OperationOutcome, EditError> {
    let slides = resolve_slide_order(draft)?;
    if slide_index >= slides.len() {
        return Err(EditError::SlideOutOfBounds {
            op_index,
            slide_index,
            slide_count: slides.len(),
        });
    }
    if slides.len() <= 1 {
        return Err(EditError::invalid(
            op_index,
            "cannot delete the only remaining slide in a presentation",
        ));
    }

    let removed = &slides[slide_index];
    let remaining_order: Vec<(u32, String)> = slides
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != slide_index)
        .map(|(_, s)| (s.sld_id, s.rid.clone()))
        .collect();

    let pres_xml = draft.read_xml("ppt/presentation.xml")?;
    let patched_pres = rewrite_presentation_slide_list(&pres_xml, &remaining_order)?;
    draft.put("ppt/presentation.xml", patched_pres.into_bytes());

    let pres_rels_xml = draft.read_xml("ppt/_rels/presentation.xml.rels")?;
    let mut drop_rids = HashSet::new();
    drop_rids.insert(removed.rid.clone());
    let patched_rels = rewrite_pres_rels(&pres_rels_xml, &drop_rids, &[])?;
    draft.put("ppt/_rels/presentation.xml.rels", patched_rels.into_bytes());

    // Remove the slide part, its `.rels`, and its `[Content_Types].xml` Override directly
    // so the package stays 100% valid even when `cleanup_orphans: false`.
    draft.remove(&removed.part);
    let srels = rels_path_for_part(&removed.part);
    draft.remove(&srels);
    let ct_xml = draft.read_xml("[Content_Types].xml")?;
    let mut drop_ct = HashSet::new();
    drop_ct.insert(format!("/{}", removed.part));
    let patched_ct = strip_content_type_overrides(&ct_xml, &drop_ct)?;
    draft.put("[Content_Types].xml", patched_ct.into_bytes());

    counters.slides_deleted += 1;
    Ok(OperationOutcome {
        op_index,
        op: "delete_slide".to_string(),
        slide_index,
        slide_part: Some(removed.part.clone()),
        shape_ids: Vec::new(),
        summary: format!("deleted slide {} ({})", slide_index + 1, removed.part),
    })
}
