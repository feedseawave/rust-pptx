//! In-place data-layer mutations for existing `.pptx` packages (`v0.5.0` / `v1.0.0`):
//! - [`apply_update_table`]: cell edits, style-cloned row append/insert, vertical-merge-safe row deletion, column resizing.
//! - [`apply_update_chart`]: native chart XML cache/formula/series/title updates + **embedded `.xlsx` workbook dual sync**.
//! - [`apply_replace_image`]: multi-format image replacement (PNG/JPEG/SVG/WebP/GIF) with aspect-safe `<a:srcRect>` recalculation and shared-media safety.

use super::xml_ops::{
    collect_paragraphs_text, find_target_shape, patch_shape_xfrm, read_xfrm_dims_pt,
    rebuild_tx_body_preserving_style, remove_xml_attr_on_root, replace_or_insert_child_element,
    set_xml_attr_on_root, slide_part_at, text_to_para_patches,
};
use super::{
    ChartSeriesPatch, EditCounters, EditError, EditOptions, OpcDraft, OperationOutcome, REL_IMAGE,
    RichParagraphPatch, RichRunPatch, ShapeSelector, TableCellPatch, TableRowAppend,
    TableRowInsert, apply_splices, escape_xml_attr, escape_xml_text, frag_root, unwrap_frag_range,
    wrap_xml_frag,
};
use crate::assets::{ImageOptimizeOptions, load_asset_from_bytes, prepare_asset_for_rect};
use crate::charts::build_chart_xlsx_with_sheet;
use crate::export_pptx::{SlideRelBuilder, write_fill_fragment};
use crate::ir::{
    ChartData, ChartKind, ChartSeries, Fill, HexColor, ImageFit, Rect, emu_to_pt, pt_to_emu,
};
use crate::ooxml_ops::add_content_type_defaults;
use crate::ooxml_read::{parse_doc, parse_rels};
use crate::security::{
    MAX_ASSET_BYTES, read_file_bounded, rels_path_for_part, resolve_asset_path, resolve_opc_target,
};
use roxmltree::Node as XmlNode;
use std::collections::BTreeMap;
use std::ops::Range;

// ============================================================================
// 1. UpdateTable (Cell edits + style-cloned row append/insert + merge-safe delete)
// ============================================================================

#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_update_table(
    draft: &mut OpcDraft,
    op_index: usize,
    target: &ShapeSelector,
    cells: &[TableCellPatch],
    append_rows: &[TableRowAppend],
    insert_rows: &[TableRowInsert],
    delete_rows: &[usize],
    col_widths_pt: Option<&[f32]>,
    counters: &mut EditCounters,
) -> Result<OperationOutcome, EditError> {
    let part = slide_part_at(draft, op_index, target.slide_index)?;
    let xml = draft.read_xml(&part)?;
    let matched = find_target_shape(&xml, &part, op_index, target)?;
    let mut frame_xml = xml[matched.range.clone()].to_string();

    {
        let fw = wrap_xml_frag(&frame_xml);
        let fdoc = parse_doc(&fw, &part)?;
        if !fdoc.descendants().any(|n| n.tag_name().name() == "tbl") {
            return Err(EditError::invalid(
                op_index,
                format!(
                    "shape '{}' is not a table (<a:tbl> not found)",
                    matched.shape_name
                ),
            ));
        }
    }

    // 1. Optional column width updates.
    if let Some(widths) = col_widths_pt {
        if widths.is_empty() || widths.iter().any(|w| !w.is_finite() || *w <= 0.0) {
            return Err(EditError::invalid(
                op_index,
                "col_widths_pt must contain positive finite numbers",
            ));
        }
        let fw = wrap_xml_frag(&frame_xml);
        let fdoc = parse_doc(&fw, &part)?;
        if let Some(grid) = fdoc
            .descendants()
            .find(|n| n.tag_name().name() == "tblGrid")
        {
            let mut g_xml = String::from("<a:tblGrid>");
            for &w in widths {
                g_xml.push_str(&format!(r#"<a:gridCol w="{}"/>"#, pt_to_emu(w)));
            }
            g_xml.push_str("</a:tblGrid>");
            frame_xml = apply_splices(
                &frame_xml,
                vec![(unwrap_frag_range(grid.range()), g_xml)],
                &part,
            )?;
            let total_w: f32 = widths.iter().sum();
            frame_xml = patch_shape_xfrm(&frame_xml, &part, None, None, Some(total_w), None, None)?;
        }
    }

    // 2. Patch individual cells in place (preserving borders, margins, fonts).
    if !cells.is_empty() {
        frame_xml = apply_table_cell_patches(&frame_xml, &part, cells, op_index)?;
    }

    // 3. Insert rows at specific indices (sorted descending so earlier indices stay valid).
    if !insert_rows.is_empty() {
        let mut sorted: Vec<&TableRowInsert> = insert_rows.iter().collect();
        sorted.sort_by_key(|b| std::cmp::Reverse(b.index));
        for ins in sorted {
            frame_xml = insert_table_row_xml(
                &frame_xml,
                &part,
                ins.index,
                &ins.cells,
                ins.fill.as_ref(),
                ins.height_pt,
                op_index,
            )?;
        }
    }

    // 4. Append rows to end (cloning last row's XML style/borders).
    for app in append_rows {
        let cur_row_count = count_table_rows(&frame_xml, &part)?;
        frame_xml = insert_table_row_xml(
            &frame_xml,
            &part,
            cur_row_count,
            &app.cells,
            app.fill.as_ref(),
            app.height_pt,
            op_index,
        )?;
    }

    // 5. Delete rows safely with vertical-merge (`rowSpan` / `vMerge`) repair.
    if !delete_rows.is_empty() {
        frame_xml = delete_table_rows_xml(&frame_xml, &part, delete_rows, op_index)?;
    }

    // 6. Synchronize `<p:xfrm><a:ext cy="..."/>` with summed row heights if rows changed.
    if !append_rows.is_empty() || !insert_rows.is_empty() || !delete_rows.is_empty() {
        let total_h_pt = sum_table_row_heights_pt(&frame_xml, &part)?;
        if total_h_pt > 1.0 {
            frame_xml =
                patch_shape_xfrm(&frame_xml, &part, None, None, None, Some(total_h_pt), None)?;
        }
    }

    let patched_xml = apply_splices(&xml, vec![(matched.range.clone(), frame_xml)], &part)?;
    draft.put(&part, patched_xml.into_bytes());
    counters.shapes_modified += 1;
    counters.tables_updated += 1;
    counters.mark_shape(&part, matched.shape_id);
    Ok(OperationOutcome {
        op_index,
        op: "update_table".to_string(),
        slide_index: target.slide_index,
        slide_part: Some(part),
        shape_ids: vec![matched.shape_id],
        summary: format!(
            "updated table '{}' (id={}): cells={}, +rows={}, -rows={}",
            matched.shape_name,
            matched.shape_id,
            cells.len(),
            append_rows.len() + insert_rows.len(),
            delete_rows.len()
        ),
    })
}

fn count_table_rows(frame_xml: &str, part: &str) -> Result<usize, EditError> {
    let fw = wrap_xml_frag(frame_xml);
    let doc = parse_doc(&fw, part)?;
    let Some(tbl) = doc.descendants().find(|n| n.tag_name().name() == "tbl") else {
        return Ok(0);
    };
    Ok(tbl
        .children()
        .filter(|n| n.tag_name().name() == "tr")
        .count())
}

fn sum_table_row_heights_pt(frame_xml: &str, part: &str) -> Result<f32, EditError> {
    let fw = wrap_xml_frag(frame_xml);
    let doc = parse_doc(&fw, part)?;
    let Some(tbl) = doc.descendants().find(|n| n.tag_name().name() == "tbl") else {
        return Ok(0.0);
    };
    let sum_emu: i64 = tbl
        .children()
        .filter(|n| n.tag_name().name() == "tr")
        .filter_map(|tr| tr.attribute("h")?.parse::<i64>().ok())
        .sum();
    Ok(emu_to_pt(sum_emu))
}

fn apply_table_cell_patches(
    frame_xml: &str,
    part: &str,
    patches: &[TableCellPatch],
    op_index: usize,
) -> Result<String, EditError> {
    let mut cur = frame_xml.to_string();
    for patch in patches {
        let cur_w = wrap_xml_frag(&cur);
        let doc = parse_doc(&cur_w, part)?;
        let Some(tbl) = doc.descendants().find(|n| n.tag_name().name() == "tbl") else {
            return Err(EditError::invalid(op_index, "missing <a:tbl>"));
        };
        let rows: Vec<XmlNode<'_, '_>> = tbl
            .children()
            .filter(|n| n.tag_name().name() == "tr")
            .collect();
        let Some(tr) = rows.get(patch.row) else {
            return Err(EditError::invalid(
                op_index,
                format!(
                    "table row {} out of bounds (rows={})",
                    patch.row,
                    rows.len()
                ),
            ));
        };
        let tcs: Vec<XmlNode<'_, '_>> = tr
            .children()
            .filter(|n| n.tag_name().name() == "tc")
            .collect();
        let Some(tc) = tcs.get(patch.col) else {
            return Err(EditError::invalid(
                op_index,
                format!("table col {} out of bounds (cols={})", patch.col, tcs.len()),
            ));
        };

        let tc_range = unwrap_frag_range(tc.range());
        let mut tc_str = cur[tc_range.clone()].to_string();
        if patch.text.is_some()
            || patch.text_color.is_some()
            || patch.bold.is_some()
            || patch.font_size_pt.is_some()
            || patch.align.is_some()
        {
            let tcw = wrap_xml_frag(&tc_str);
            let tcdoc = parse_doc(&tcw, part)?;
            let tcroot = frag_root(&tcdoc, part)?;
            if let Some(tx_body) = tcroot.children().find(|n| n.tag_name().name() == "txBody") {
                let effective_text = patch
                    .text
                    .clone()
                    .unwrap_or_else(|| collect_paragraphs_text(tx_body));
                let paras: Vec<RichParagraphPatch> = effective_text
                    .split('\n')
                    .map(|line| RichParagraphPatch {
                        text: None,
                        runs: if line.is_empty() {
                            Vec::new()
                        } else {
                            vec![RichRunPatch {
                                text: line.to_string(),
                                bold: patch.bold,
                                size_pt: patch.font_size_pt,
                                color: patch.text_color.clone(),
                                ..Default::default()
                            }]
                        },
                        align: patch.align,
                    })
                    .collect();
                let mut no_rels = None;
                let mut dirty = false;
                let new_tx = rebuild_tx_body_preserving_style(
                    &tcw,
                    tx_body,
                    &paras,
                    true,
                    &mut no_rels,
                    &mut dirty,
                    op_index,
                )?;
                let tx_r = unwrap_frag_range(tx_body.range());
                tc_str = apply_splices(&tc_str, vec![(tx_r, new_tx)], part)?;
            }
        }

        if let Some(ref fill_hex) = patch.fill {
            let rgba = fill_hex
                .parse_rgba()
                .map_err(|e| EditError::invalid(op_index, e.to_string()))?;
            let fill_frag =
                write_fill_fragment(&Fill::Solid(fill_hex.clone()), rgba.a as f32 / 255.0)?;
            tc_str = patch_tc_pr_fill(&tc_str, &fill_frag, part)?;
        }

        cur = apply_splices(&cur, vec![(tc_range, tc_str)], part)?;
    }
    Ok(cur)
}

fn patch_tc_pr_fill(tc_str: &str, fill_frag: &str, part: &str) -> Result<String, EditError> {
    let tcw = wrap_xml_frag(tc_str);
    let tcdoc = parse_doc(&tcw, part)?;
    let tcroot = frag_root(&tcdoc, part)?;
    if let Some(tc_pr) = tcroot.children().find(|n| n.tag_name().name() == "tcPr") {
        let tcpr_r = unwrap_frag_range(tc_pr.range());
        let new_tcpr = replace_or_insert_child_element(
            &tc_str[tcpr_r.clone()],
            &[
                "noFill",
                "solidFill",
                "gradFill",
                "blipFill",
                "pattFill",
                "grpFill",
            ],
            fill_frag,
            &["lnL", "lnR", "lnT", "lnB", "lnTlToBr", "lnBlToTr", "cell3D"],
            "a:tcPr",
        );
        apply_splices(tc_str, vec![(tcpr_r, new_tcpr)], part)
    } else if let Some(pos) = tc_str.rfind("</") {
        let new_tcpr = format!("<a:tcPr>{fill_frag}</a:tcPr>");
        apply_splices(tc_str, vec![(pos..pos, new_tcpr)], part)
    } else {
        Ok(tc_str.to_string())
    }
}

fn insert_table_row_xml(
    frame_xml: &str,
    part: &str,
    insert_idx: usize,
    cell_texts: &[String],
    row_fill: Option<&HexColor>,
    height_pt: Option<f32>,
    op_index: usize,
) -> Result<String, EditError> {
    let mut cur = frame_xml.to_string();
    let cur_w = wrap_xml_frag(&cur);
    let doc = parse_doc(&cur_w, part)?;
    let Some(tbl) = doc.descendants().find(|n| n.tag_name().name() == "tbl") else {
        return Err(EditError::invalid(op_index, "missing <a:tbl>"));
    };
    let rows: Vec<XmlNode<'_, '_>> = tbl
        .children()
        .filter(|n| n.tag_name().name() == "tr")
        .collect();
    if rows.is_empty() {
        return Err(EditError::invalid(
            op_index,
            "cannot insert row into empty table",
        ));
    }
    let idx = insert_idx.min(rows.len());

    // Detect any active vertical merges (`rowSpan`) spanning across `idx` so we keep merge topology valid.
    let mut active_vmerge_cols: Vec<usize> = Vec::new();
    let mut anchor_bumps: Vec<(Range<usize>, u32)> = Vec::new();
    if idx > 0 && idx < rows.len() {
        for (ri, rnode) in rows.iter().enumerate().take(idx) {
            for (ci, tc) in rnode
                .children()
                .filter(|n| n.tag_name().name() == "tc")
                .enumerate()
            {
                if let Some(rs) = tc
                    .attribute("rowSpan")
                    .and_then(|v| v.parse::<usize>().ok())
                    && rs > 1
                    && ri + rs > idx
                {
                    active_vmerge_cols.push(ci);
                    anchor_bumps.push((unwrap_frag_range(tc.range()), (rs + 1) as u32));
                }
            }
        }
    }

    // Clone the nearest normal data row (avoiding horizontal-merged summary/total footer rows
    // when an unmerged data row exists) to preserve borders, margins, and body typography.
    let row_has_hmerge = |r: XmlNode<'_, '_>| -> bool {
        r.children()
            .filter(|n| n.tag_name().name() == "tc")
            .any(|tc| tc.attribute("gridSpan").is_some() || tc.attribute("hMerge").is_some())
    };
    let candidate = if idx > 0 { rows[idx - 1] } else { rows[0] };
    let tmpl_row = if row_has_hmerge(candidate) && rows.len() > 1 {
        rows.iter()
            .skip(1)
            .rev()
            .copied()
            .find(|r| !row_has_hmerge(*r))
            .unwrap_or(candidate)
    } else {
        candidate
    };
    let mut new_row = clone_and_populate_row(
        &cur[unwrap_frag_range(tmpl_row.range())],
        part,
        cell_texts,
        row_fill,
        height_pt,
        &active_vmerge_cols,
        op_index,
    )?;

    let insert_pos = if idx < rows.len() {
        unwrap_frag_range(rows[idx].range()).start
    } else {
        unwrap_frag_range(rows[rows.len() - 1].range()).end
    };

    let mut splices: Vec<(Range<usize>, String)> = Vec::new();
    for (range, new_rs) in anchor_bumps {
        let patched_tc = set_xml_attr_on_root(&cur[range.clone()], "rowSpan", &new_rs.to_string());
        splices.push((range, patched_tc));
    }
    splices.push((insert_pos..insert_pos, std::mem::take(&mut new_row)));
    cur = apply_splices(&cur, splices, part)?;
    Ok(cur)
}

fn clone_and_populate_row(
    tmpl_tr_xml: &str,
    part: &str,
    cell_texts: &[String],
    row_fill: Option<&HexColor>,
    height_pt: Option<f32>,
    vmerge_cols: &[usize],
    op_index: usize,
) -> Result<String, EditError> {
    let mut tr_str = tmpl_tr_xml.to_string();
    if let Some(h) = height_pt {
        if !h.is_finite() || h <= 0.0 {
            return Err(EditError::invalid(op_index, "row height_pt must be > 0"));
        }
        tr_str = set_xml_attr_on_root(&tr_str, "h", &pt_to_emu(h).to_string());
    }
    let fill_frag = if let Some(fh) = row_fill {
        let rgba = fh
            .parse_rgba()
            .map_err(|e| EditError::invalid(op_index, e.to_string()))?;
        Some(write_fill_fragment(
            &Fill::Solid(fh.clone()),
            rgba.a as f32 / 255.0,
        )?)
    } else {
        None
    };

    let trw = wrap_xml_frag(&tr_str);
    let doc = parse_doc(&trw, part)?;
    let tr_root = frag_root(&doc, part)?;

    // Capture a styled `<a:txBody>` (and optional cell fill) from the first unmerged cell in the
    // template row that actually has a styled `<a:r>`, so columns that were empty `vMerge`/`hMerge`
    // continuation cells in the template row still inherit the table's font size, color, and fill
    // instead of falling back to PowerPoint's default 18pt black text!
    let mut fallback_tx_xml: Option<String> = None;
    let mut fallback_fill_xml: Option<String> = None;
    for stc in tr_root.children().filter(|n| n.tag_name().name() == "tc") {
        let was_covered = stc.attribute("vMerge").is_some() || stc.attribute("hMerge").is_some();
        if was_covered {
            continue;
        }
        if let Some(stb) = stc.children().find(|n| n.tag_name().name() == "txBody")
            && stb.descendants().any(|n| n.tag_name().name() == "r")
        {
            fallback_tx_xml = Some(tr_str[unwrap_frag_range(stb.range())].to_string());
            if let Some(stc_pr) = stc.children().find(|n| n.tag_name().name() == "tcPr")
                && let Some(sf) = stc_pr
                    .children()
                    .find(|n| matches!(n.tag_name().name(), "solidFill" | "noFill" | "gradFill"))
            {
                fallback_fill_xml = Some(tr_str[unwrap_frag_range(sf.range())].to_string());
            }
            break;
        }
    }

    let mut splices = Vec::new();
    for (ci, tc) in tr_root
        .children()
        .filter(|n| n.tag_name().name() == "tc")
        .enumerate()
    {
        let tc_was_covered = tc.attribute("vMerge").is_some() || tc.attribute("hMerge").is_some();
        let tc_range = unwrap_frag_range(tc.range());
        let mut tc_str = tr_str[tc_range.clone()].to_string();
        // Reset merge attributes from template row; apply vMerge only for spans crossing this row.
        tc_str = remove_xml_attr_on_root(&tc_str, "rowSpan");
        tc_str = remove_xml_attr_on_root(&tc_str, "vMerge");
        tc_str = remove_xml_attr_on_root(&tc_str, "gridSpan");
        tc_str = remove_xml_attr_on_root(&tc_str, "hMerge");
        if vmerge_cols.contains(&ci) {
            tc_str = set_xml_attr_on_root(&tc_str, "vMerge", "1");
        }
        let text_val = if vmerge_cols.contains(&ci) {
            ""
        } else {
            cell_texts.get(ci).map(String::as_str).unwrap_or("")
        };
        let tcw = wrap_xml_frag(&tc_str);
        let tcdoc = parse_doc(&tcw, part)?;
        let tcroot = frag_root(&tcdoc, part)?;
        if let Some(tx_body) = tcroot.children().find(|n| n.tag_name().name() == "txBody") {
            let has_run = tx_body.descendants().any(|n| n.tag_name().name() == "r");
            let paras = text_to_para_patches(text_val);
            let mut no_rels = None;
            let mut dirty = false;
            let new_tx = if (tc_was_covered || !has_run)
                && !vmerge_cols.contains(&ci)
                && let Some(ref fb_tx) = fallback_tx_xml
            {
                let fbw = wrap_xml_frag(fb_tx);
                let fbdoc = parse_doc(&fbw, part)?;
                let fbroot = frag_root(&fbdoc, part)?;
                rebuild_tx_body_preserving_style(
                    &fbw,
                    fbroot,
                    &paras,
                    true,
                    &mut no_rels,
                    &mut dirty,
                    op_index,
                )?
            } else {
                rebuild_tx_body_preserving_style(
                    &tcw,
                    tx_body,
                    &paras,
                    true,
                    &mut no_rels,
                    &mut dirty,
                    op_index,
                )?
            };
            let tx_r = unwrap_frag_range(tx_body.range());
            tc_str = apply_splices(&tc_str, vec![(tx_r, new_tx)], part)?;
        }
        let eff_fill = fill_frag
            .as_ref()
            .or(if tc_was_covered && !vmerge_cols.contains(&ci) {
                fallback_fill_xml.as_ref()
            } else {
                None
            });
        if let Some(ff) = eff_fill {
            tc_str = patch_tc_pr_fill(&tc_str, ff, part)?;
        }
        splices.push((tc_range, tc_str));
    }
    apply_splices(&tr_str, splices, part)
}

fn delete_table_rows_xml(
    frame_xml: &str,
    part: &str,
    delete_indices: &[usize],
    op_index: usize,
) -> Result<String, EditError> {
    let mut indices = delete_indices.to_vec();
    indices.sort_unstable();
    indices.dedup();
    indices.reverse();

    let mut cur = frame_xml.to_string();
    for del_r in indices {
        let cur_w = wrap_xml_frag(&cur);
        let doc = parse_doc(&cur_w, part)?;
        let Some(tbl) = doc.descendants().find(|n| n.tag_name().name() == "tbl") else {
            return Err(EditError::invalid(op_index, "missing <a:tbl>"));
        };
        let rows: Vec<XmlNode<'_, '_>> = tbl
            .children()
            .filter(|n| n.tag_name().name() == "tr")
            .collect();
        if rows.len() <= 1 {
            return Err(EditError::invalid(
                op_index,
                "cannot delete the only remaining row of a table",
            ));
        }
        if del_r >= rows.len() {
            return Err(EditError::invalid(
                op_index,
                format!(
                    "delete_rows index {del_r} out of bounds (rows={})",
                    rows.len()
                ),
            ));
        }

        let mut splices: Vec<(Range<usize>, String)> = Vec::new();
        let del_tcs: Vec<XmlNode<'_, '_>> = rows[del_r]
            .children()
            .filter(|n| n.tag_name().name() == "tc")
            .collect();

        for (ci, tc) in del_tcs.iter().enumerate() {
            // Case A: deleted cell is the anchor of a vertical merge (`rowSpan > 1`).
            // Promote `(del_r + 1, ci)` to be the new anchor with `rowSpan - 1`, transferring the
            // deleted anchor cell's label/fill/style when `next_tc` was an empty `vMerge` continuation!
            if let Some(rs) = tc
                .attribute("rowSpan")
                .and_then(|v| v.parse::<usize>().ok())
                && rs > 1
                && let Some(next_row) = rows.get(del_r + 1)
                && let Some(next_tc) = next_row
                    .children()
                    .filter(|n| n.tag_name().name() == "tc")
                    .nth(ci)
            {
                let tc_r = unwrap_frag_range(tc.range());
                let next_r = unwrap_frag_range(next_tc.range());
                let next_has_text = next_tc
                    .descendants()
                    .filter(|d| d.tag_name().name() == "t")
                    .any(|t| t.text().is_some_and(|s| !s.trim().is_empty()));
                let base_xml = if !next_has_text {
                    &cur[tc_r]
                } else {
                    &cur[next_r.clone()]
                };
                let mut promoted = remove_xml_attr_on_root(base_xml, "vMerge");
                if rs - 1 > 1 {
                    promoted = set_xml_attr_on_root(&promoted, "rowSpan", &(rs - 1).to_string());
                } else {
                    promoted = remove_xml_attr_on_root(&promoted, "rowSpan");
                }
                splices.push((next_r, promoted));
            }
            // Case B: deleted cell is a continuation (`vMerge="1"`).
            // Walk up to its anchor `(a, ci)` and decrement its `rowSpan`.
            else if tc.attribute("vMerge") == Some("1") {
                for anc_r in (0..del_r).rev() {
                    if let Some(anc_tc) = rows[anc_r]
                        .children()
                        .filter(|n| n.tag_name().name() == "tc")
                        .nth(ci)
                        && let Some(rs) = anc_tc
                            .attribute("rowSpan")
                            .and_then(|v| v.parse::<usize>().ok())
                        && rs > 1
                    {
                        let anc_range = unwrap_frag_range(anc_tc.range());
                        let updated = if rs - 1 > 1 {
                            set_xml_attr_on_root(
                                &cur[anc_range.clone()],
                                "rowSpan",
                                &(rs - 1).to_string(),
                            )
                        } else {
                            remove_xml_attr_on_root(&cur[anc_range.clone()], "rowSpan")
                        };
                        splices.push((anc_range, updated));
                        break;
                    }
                }
            }
        }

        splices.push((unwrap_frag_range(rows[del_r].range()), String::new()));
        cur = apply_splices(&cur, splices, part)?;
    }
    Ok(cur)
}

// ============================================================================
// 2. UpdateChart (Chart XML cache/formula/series + embedded `.xlsx` dual sync!)
// ============================================================================

#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_update_chart(
    draft: &mut OpcDraft,
    op_index: usize,
    target: &ShapeSelector,
    title: Option<&str>,
    categories: Option<&[String]>,
    series_patches: &[ChartSeriesPatch],
    replace_all_series: Option<&[ChartSeries]>,
    counters: &mut EditCounters,
) -> Result<OperationOutcome, EditError> {
    let slide_part = slide_part_at(draft, op_index, target.slide_index)?;
    let slide_xml = draft.read_xml(&slide_part)?;
    let matched = find_target_shape(&slide_xml, &slide_part, op_index, target)?;
    let frame_xml = &slide_xml[matched.range.clone()];

    // Locate `<c:chart r:id="..."/>` inside the graphicFrame.
    let fw = wrap_xml_frag(frame_xml);
    let fdoc = parse_doc(&fw, &slide_part)?;
    let chart_rid = fdoc
        .descendants()
        .find(|n| n.tag_name().name() == "chart")
        .and_then(|n| {
            n.attributes()
                .find(|a| a.name() == "id" && a.namespace().is_some())
                .map(|a| a.value().to_string())
        })
        .ok_or_else(|| {
            EditError::invalid(
                op_index,
                format!(
                    "shape '{}' is not a chart (<c:chart r:id> missing)",
                    matched.shape_name
                ),
            )
        })?;

    let srels_part = rels_path_for_part(&slide_part);
    let srels_xml = draft.read_xml(&srels_part)?;
    let srels = parse_rels(&srels_xml, &srels_part)?;
    let chart_part = srels
        .iter()
        .find(|r| r.id == chart_rid && !r.external)
        .ok_or_else(|| EditError::MissingPart(format!("chart rel {chart_rid} in {srels_part}")))
        .and_then(|r| Ok(resolve_opc_target(&slide_part, &r.target)?))?;

    let mut chart_xml = draft.read_xml(&chart_part)?;

    // Parse existing chart kind, sheet name, categories, and series so unpatched data is preserved.
    let (chart_kind, sheet_name, mut cur_categories, mut cur_series) =
        extract_chart_snapshot(&chart_xml, &chart_part)?;

    if let Some(new_cats) = categories {
        cur_categories = new_cats.to_vec();
    }

    let mut explicit_colors: BTreeMap<usize, HexColor> = BTreeMap::new();
    if let Some(all_s) = replace_all_series {
        if all_s.is_empty() {
            return Err(EditError::invalid(
                op_index,
                "replace_all_series must contain at least one series",
            ));
        }
        for (i, s) in all_s.iter().enumerate() {
            if s.values.iter().any(|v| !v.is_finite()) {
                return Err(EditError::invalid(
                    op_index,
                    format!("series '{}' contains non-finite value", s.name),
                ));
            }
            if let Some(ref c) = s.color {
                c.parse_rgba()
                    .map_err(|e| EditError::invalid(op_index, e.to_string()))?;
                explicit_colors.insert(i, c.clone());
            }
        }
        cur_series = all_s.to_vec();
    } else {
        for sp in series_patches {
            let s_idx = if let Some(i) = sp.index {
                if i >= cur_series.len() {
                    return Err(EditError::invalid(
                        op_index,
                        format!(
                            "series index {i} out of bounds (series={})",
                            cur_series.len()
                        ),
                    ));
                }
                i
            } else if let Some(ref mname) = sp.match_name {
                cur_series
                    .iter()
                    .position(|s| s.name == *mname || s.name.eq_ignore_ascii_case(mname))
                    .ok_or_else(|| {
                        EditError::invalid(op_index, format!("chart series '{mname}' not found"))
                    })?
            } else if cur_series.len() == 1 {
                0
            } else {
                return Err(EditError::invalid(
                    op_index,
                    "chart series patch requires `index` or `match_name` when chart has multiple series",
                ));
            };
            if let Some(ref new_name) = sp.name {
                cur_series[s_idx].name = new_name.clone();
            }
            if let Some(ref new_vals) = sp.values {
                if new_vals.iter().any(|v| !v.is_finite()) {
                    return Err(EditError::invalid(
                        op_index,
                        "chart series values must all be finite",
                    ));
                }
                cur_series[s_idx].values = new_vals.clone();
            }
            if let Some(ref col) = sp.color {
                col.parse_rgba()
                    .map_err(|e| EditError::invalid(op_index, e.to_string()))?;
                cur_series[s_idx].color = Some(col.clone());
                explicit_colors.insert(s_idx, col.clone());
            }
        }
    }

    // Detect whether this chart has an embedded `.xlsx` workbook before rewriting series caches
    // so inline-only charts (`--inline-chart-data`) stay self-contained `<c:strLit>`/`<c:numLit>`.
    let crels_part = rels_path_for_part(&chart_part);
    let xlsx_part_opt: Option<String> = if draft.has_part(&crels_part) {
        let crels_xml = draft.read_xml(&crels_part)?;
        let crels = parse_rels(&crels_xml, &crels_part)?;
        crels
            .iter()
            .find(|r| {
                !r.external
                    && (r.rel_type.ends_with("/package")
                        || r.target.to_ascii_lowercase().ends_with(".xlsx"))
            })
            .map(|pkg_rel| resolve_opc_target(&chart_part, &pkg_rel.target))
            .transpose()?
    } else {
        None
    };

    // 1. Surgically patch `<c:title>` if requested.
    if let Some(new_title) = title {
        chart_xml = patch_chart_title_xml(&chart_xml, &chart_part, new_title, op_index)?;
    }

    // 2. Surgically patch `<c:ser>` caches, `<c:f>` formulas, and optional series colors
    //    while preserving axes, legend, gridlines, `<c:dLbls>`, `<c:smooth>`, `<c:errBars>`, `<c:manualLayout>`.
    chart_xml = patch_chart_series_xml(
        &chart_xml,
        &chart_part,
        chart_kind,
        &sheet_name,
        &cur_categories,
        &cur_series,
        &explicit_colors,
        xlsx_part_opt.is_some(),
        op_index,
    )?;
    draft.put(&chart_part, chart_xml.into_bytes());

    // 3. Dual-sync embedded `.xlsx` workbook if present so PowerPoint "Edit Data" matches 100%!
    let mut xlsx_synced = false;
    if let Some(xlsx_part) = xlsx_part_opt {
        let updated_data = ChartData {
            categories: cur_categories.clone(),
            series: cur_series.clone(),
            ..ChartData::default()
        };
        let xlsx_bytes = build_chart_xlsx_with_sheet(chart_kind, &updated_data, &sheet_name)?;
        draft.put(xlsx_part, xlsx_bytes);
        xlsx_synced = true;
    }

    counters.shapes_modified += 1;
    counters.charts_synced += 1;
    counters.mark_shape(&slide_part, matched.shape_id);
    Ok(OperationOutcome {
        op_index,
        op: "update_chart".to_string(),
        slide_index: target.slide_index,
        slide_part: Some(slide_part),
        shape_ids: vec![matched.shape_id],
        summary: format!(
            "updated chart '{}' ({} series, {} categories, embedded_xlsx_synced={})",
            matched.shape_name,
            cur_series.len(),
            cur_categories.len(),
            xlsx_synced
        ),
    })
}

fn extract_chart_snapshot(
    chart_xml: &str,
    part: &str,
) -> Result<(ChartKind, String, Vec<String>, Vec<ChartSeries>), EditError> {
    let doc = parse_doc(chart_xml, part)?;
    let plot_area = doc
        .descendants()
        .find(|n| n.tag_name().name() == "plotArea");

    let mut plot_tags: Vec<&str> = Vec::new();
    let mut bar_dir = "col";
    if let Some(pa) = plot_area {
        for ch in pa.children().filter(|n| n.is_element()) {
            let name = ch.tag_name().name();
            if matches!(
                name,
                "barChart"
                    | "bar3DChart"
                    | "lineChart"
                    | "line3DChart"
                    | "areaChart"
                    | "area3DChart"
                    | "pieChart"
                    | "pie3DChart"
                    | "doughnutChart"
                    | "scatterChart"
            ) {
                plot_tags.push(name);
                if name.starts_with("bar")
                    && let Some(bd) = ch
                        .children()
                        .find(|n| n.tag_name().name() == "barDir")
                        .and_then(|n| n.attribute("val"))
                {
                    bar_dir = bd;
                }
            }
        }
    }
    let kind = if plot_tags.len() >= 2 {
        ChartKind::Combo
    } else {
        match plot_tags.first().copied().unwrap_or("barChart") {
            "barChart" | "bar3DChart" if bar_dir == "bar" => ChartKind::HorizontalBar,
            "barChart" | "bar3DChart" => ChartKind::Bar,
            "lineChart" | "line3DChart" => ChartKind::Line,
            "areaChart" | "area3DChart" => ChartKind::Area,
            "pieChart" | "pie3DChart" => ChartKind::Pie,
            "doughnutChart" => ChartKind::Doughnut,
            "scatterChart" => ChartKind::Scatter,
            _ => ChartKind::Bar,
        }
    };

    // Extract original worksheet name from the first `<c:f>` formula (e.g., `'Q3 Data'!$A$2:$A$5` -> `Q3 Data`).
    let sheet_name = doc
        .descendants()
        .find(|n| n.tag_name().name() == "f")
        .and_then(|n| n.text())
        .and_then(parse_sheet_name_from_formula)
        .unwrap_or_else(|| "Sheet1".to_string());

    let mut categories: Vec<String> = Vec::new();
    let mut series: Vec<ChartSeries> = Vec::new();
    for ser in doc.descendants().filter(|n| n.tag_name().name() == "ser") {
        let name = ser
            .children()
            .find(|n| n.tag_name().name() == "tx")
            .and_then(|tx| {
                tx.descendants()
                    .find(|d| d.tag_name().name() == "v")
                    .and_then(|v| v.text())
            })
            .unwrap_or("")
            .to_string();

        if categories.is_empty()
            && let Some(cat) = ser
                .children()
                .find(|n| matches!(n.tag_name().name(), "cat" | "xVal"))
        {
            categories = extract_str_pts(cat);
        }

        let values = ser
            .children()
            .find(|n| matches!(n.tag_name().name(), "val" | "yVal"))
            .map(extract_num_pts)
            .unwrap_or_default();

        series.push(ChartSeries {
            name,
            values,
            ..ChartSeries::default()
        });
    }

    Ok((kind, sheet_name, categories, series))
}

fn parse_sheet_name_from_formula(formula: &str) -> Option<String> {
    let bang = formula.find('!')?;
    let raw = formula[..bang].trim();
    if raw.is_empty() {
        return None;
    }
    if raw.starts_with('\'') && raw.ends_with('\'') && raw.len() >= 2 {
        Some(raw[1..raw.len() - 1].replace("''", "'"))
    } else {
        Some(raw.to_string())
    }
}

fn format_excel_sheet_prefix(sheet_name: &str) -> String {
    let needs_quotes = sheet_name.is_empty()
        || !sheet_name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_');
    if needs_quotes {
        format!("'{}'", sheet_name.replace('\'', "''"))
    } else {
        sheet_name.to_string()
    }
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

fn extract_str_pts(container: XmlNode<'_, '_>) -> Vec<String> {
    let mut map: BTreeMap<usize, String> = BTreeMap::new();
    for pt in container
        .descendants()
        .filter(|n| n.tag_name().name() == "pt")
    {
        let Some(idx) = pt.attribute("idx").and_then(|v| v.parse::<usize>().ok()) else {
            continue;
        };
        let txt = pt
            .children()
            .find(|n| n.tag_name().name() == "v")
            .and_then(|n| n.text())
            .unwrap_or("")
            .to_string();
        map.insert(idx, txt);
    }
    let max_len = map.keys().last().map(|&k| k + 1).unwrap_or(0);
    (0..max_len)
        .map(|i| map.remove(&i).unwrap_or_default())
        .collect()
}

fn extract_num_pts(container: XmlNode<'_, '_>) -> Vec<f64> {
    let mut map: BTreeMap<usize, f64> = BTreeMap::new();
    for pt in container
        .descendants()
        .filter(|n| n.tag_name().name() == "pt")
    {
        let Some(idx) = pt.attribute("idx").and_then(|v| v.parse::<usize>().ok()) else {
            continue;
        };
        let val = pt
            .children()
            .find(|n| n.tag_name().name() == "v")
            .and_then(|n| n.text())
            .and_then(|s| s.trim().parse::<f64>().ok())
            .unwrap_or(0.0);
        map.insert(idx, val);
    }
    let max_len = map.keys().last().map(|&k| k + 1).unwrap_or(0);
    (0..max_len)
        .map(|i| map.get(&i).copied().unwrap_or(0.0))
        .collect()
}

fn patch_chart_title_xml(
    chart_xml: &str,
    part: &str,
    new_title: &str,
    op_index: usize,
) -> Result<String, EditError> {
    let doc = parse_doc(chart_xml, part)?;
    let chart_node = doc.descendants().find(|n| n.tag_name().name() == "chart");
    // Only match the direct `<c:chart>/<c:title>` element (never an axis `<c:valAx>/<c:title>`).
    if let Some(title_node) =
        chart_node.and_then(|cn| cn.children().find(|n| n.tag_name().name() == "title"))
    {
        if let Some(rich) = title_node
            .descendants()
            .find(|n| n.tag_name().name() == "rich")
        {
            let paras = text_to_para_patches(new_title);
            let mut no_rels = None;
            let mut dirty = false;
            let new_rich = rebuild_tx_body_preserving_style(
                chart_xml,
                rich,
                &paras,
                true,
                &mut no_rels,
                &mut dirty,
                op_index,
            )?;
            return apply_splices(chart_xml, vec![(rich.range(), new_rich)], part);
        }
        let esc = escape_xml_text(new_title);
        let title_frag = format!(
            r#"<c:title><c:tx><c:rich><a:bodyPr/><a:lstStyle/><a:p><a:r><a:rPr lang="en-US" b="1"/><a:t>{esc}</a:t></a:r></a:p></c:rich></c:tx><c:overlay val="0"/></c:title>"#
        );
        return apply_splices(chart_xml, vec![(title_node.range(), title_frag)], part);
    }
    // Insert `<c:title>` right inside `<c:chart>` and flip `<c:autoTitleDeleted>` to `0` if present.
    if let Some(cn) = chart_node {
        let slice = &chart_xml[cn.range()];
        if let Some(gt) = slice.find('>') {
            let pos = cn.range().start + gt + 1;
            let esc = escape_xml_text(new_title);
            let title_frag = format!(
                r#"<c:title><c:tx><c:rich><a:bodyPr/><a:lstStyle/><a:p><a:r><a:rPr lang="en-US" b="1"/><a:t>{esc}</a:t></a:r></a:p></c:rich></c:tx><c:overlay val="0"/></c:title>"#
            );
            let mut splices = vec![(pos..pos, title_frag)];
            if let Some(atd) = cn
                .children()
                .find(|n| n.tag_name().name() == "autoTitleDeleted")
            {
                splices.push((atd.range(), r#"<c:autoTitleDeleted val="0"/>"#.to_string()));
            }
            return apply_splices(chart_xml, splices, part);
        }
    }
    Ok(chart_xml.to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SerPlotKind {
    Fill,
    Line,
    Scatter,
}

fn ser_plot_kind(ser_node: XmlNode<'_, '_>, fallback_chart_kind: ChartKind) -> SerPlotKind {
    match ser_node.parent().map(|p| p.tag_name().name()) {
        Some("lineChart" | "line3DChart") => SerPlotKind::Line,
        Some("scatterChart") => SerPlotKind::Scatter,
        Some(
            "barChart" | "bar3DChart" | "areaChart" | "area3DChart" | "pieChart" | "pie3DChart"
            | "doughnutChart",
        ) => SerPlotKind::Fill,
        _ => match fallback_chart_kind {
            ChartKind::Line => SerPlotKind::Line,
            ChartKind::Scatter => SerPlotKind::Scatter,
            _ => SerPlotKind::Fill,
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn patch_chart_series_xml(
    chart_xml: &str,
    part: &str,
    kind: ChartKind,
    sheet_name: &str,
    categories: &[String],
    series: &[ChartSeries],
    explicit_colors: &BTreeMap<usize, HexColor>,
    use_external_refs: bool,
    op_index: usize,
) -> Result<String, EditError> {
    let doc = parse_doc(chart_xml, part)?;
    let ser_nodes: Vec<XmlNode<'_, '_>> = doc
        .descendants()
        .filter(|n| n.tag_name().name() == "ser")
        .collect();
    if ser_nodes.is_empty() {
        return Err(EditError::invalid(
            op_index,
            "chart contains no <c:ser> elements",
        ));
    }

    let sheet_prefix = format_excel_sheet_prefix(sheet_name);
    let mut splices: Vec<(Range<usize>, String)> = Vec::new();

    let existing_count = ser_nodes.len();
    let target_count = series.len();

    // Update overlapping series slots `0..min(existing_count, target_count)`.
    for (si, ser_node) in ser_nodes.iter().enumerate().take(target_count) {
        let pkind = ser_plot_kind(*ser_node, kind);
        let patched = rewrite_single_chart_ser(
            &chart_xml[ser_node.range()],
            part,
            si,
            pkind,
            use_external_refs,
            &sheet_prefix,
            categories,
            &series[si],
            explicit_colors.get(&si),
            op_index,
        )?;
        splices.push((ser_node.range(), patched));
    }

    // If `replace_all` removed trailing series, delete excess `<c:ser>` elements.
    if target_count < existing_count {
        for ser_node in ser_nodes.iter().skip(target_count) {
            splices.push((ser_node.range(), String::new()));
        }
    }

    // If `replace_all` added new series beyond existing count, clone the last `<c:ser>` template.
    if target_count > existing_count {
        let last_ser = ser_nodes[existing_count - 1];
        let pkind = ser_plot_kind(last_ser, kind);
        let tmpl = &chart_xml[last_ser.range()];
        let mut extra = String::new();
        for (si, s) in series.iter().enumerate().skip(existing_count) {
            let cloned = rewrite_single_chart_ser(
                tmpl,
                part,
                si,
                pkind,
                use_external_refs,
                &sheet_prefix,
                categories,
                s,
                explicit_colors.get(&si),
                op_index,
            )?;
            extra.push_str(&cloned);
        }
        let pos = last_ser.range().end;
        splices.push((pos..pos, extra));
    }

    // Auto-expand hardcoded `<c:valAx><c:scaling><c:max>` / `<c:min>` if updated series data exceeds
    // the old locked axis range so updated lines/bars are never clipped off the plot area.
    let mut data_min = f64::INFINITY;
    let mut data_max = f64::NEG_INFINITY;
    if matches!(
        kind,
        ChartKind::Bar | ChartKind::HorizontalBar | ChartKind::Area
    ) && doc
        .descendants()
        .any(|n| n.tag_name().name() == "grouping" && n.attribute("val") == Some("stacked"))
    {
        let max_len = series.iter().map(|s| s.values.len()).max().unwrap_or(0);
        for idx in 0..max_len {
            let mut pos_sum = 0.0f64;
            let mut neg_sum = 0.0f64;
            for s in series {
                if let Some(&v) = s.values.get(idx) {
                    if v >= 0.0 {
                        pos_sum += v;
                    } else {
                        neg_sum += v;
                    }
                }
            }
            data_max = data_max.max(pos_sum);
            data_min = data_min.min(neg_sum);
        }
    } else {
        for s in series {
            for &v in &s.values {
                data_min = data_min.min(v);
                data_max = data_max.max(v);
            }
        }
    }
    if data_min.is_finite() && data_max.is_finite() {
        for val_ax in doc.descendants().filter(|n| n.tag_name().name() == "valAx") {
            if let Some(scaling) = val_ax.children().find(|n| n.tag_name().name() == "scaling") {
                if let Some(max_el) = scaling.children().find(|n| n.tag_name().name() == "max")
                    && let Some(cur_max) =
                        max_el.attribute("val").and_then(|v| v.parse::<f64>().ok())
                    && data_max > cur_max
                {
                    let headroom = if data_max >= 0.0 {
                        (data_max * 1.08).ceil()
                    } else {
                        (data_max * 0.92).ceil()
                    };
                    splices.push((
                        max_el.range(),
                        format!(r#"<c:max val="{}"/>"#, format_num(headroom)),
                    ));
                }
                if let Some(min_el) = scaling.children().find(|n| n.tag_name().name() == "min")
                    && let Some(cur_min) =
                        min_el.attribute("val").and_then(|v| v.parse::<f64>().ok())
                    && data_min < cur_min
                {
                    let floor = if data_min <= 0.0 {
                        (data_min * 1.08).floor()
                    } else {
                        (data_min * 0.92).floor()
                    };
                    splices.push((
                        min_el.range(),
                        format!(r#"<c:min val="{}"/>"#, format_num(floor)),
                    ));
                }
            }
        }
    }

    apply_splices(chart_xml, splices, part)
}

#[allow(clippy::too_many_arguments)]
fn rewrite_single_chart_ser(
    ser_xml: &str,
    part: &str,
    ser_idx: usize,
    plot_kind: SerPlotKind,
    use_external_refs: bool,
    sheet_prefix: &str,
    categories: &[String],
    ser: &ChartSeries,
    color_override: Option<&HexColor>,
    op_index: usize,
) -> Result<String, EditError> {
    let mut cur = ser_xml.to_string();
    let is_scatter = plot_kind == SerPlotKind::Scatter;
    let col_letter = excel_col_name(ser_idx + 1);
    let n_rows = categories.len().max(ser.values.len());
    let last_row = n_rows + 1;

    // 1. Update `<c:idx>` & `<c:order>` so cloned series have valid unique indices.
    {
        let cw = wrap_xml_frag(&cur);
        let doc = parse_doc(&cw, part)?;
        let root = frag_root(&doc, part)?;
        let mut splices = Vec::new();
        if let Some(idx_el) = root.children().find(|n| n.tag_name().name() == "idx") {
            splices.push((
                unwrap_frag_range(idx_el.range()),
                format!(r#"<c:idx val="{ser_idx}"/>"#),
            ));
        }
        if let Some(ord_el) = root.children().find(|n| n.tag_name().name() == "order") {
            splices.push((
                unwrap_frag_range(ord_el.range()),
                format!(r#"<c:order val="{ser_idx}"/>"#),
            ));
        }

        // 2. Update `<c:tx>` (series name).
        let tx_xml = if use_external_refs {
            let tx_formula = format!("{sheet_prefix}!${col_letter}$1");
            format!(
                r#"<c:tx><c:strRef><c:f>{}</c:f><c:strCache><c:ptCount val="1"/><c:pt idx="0"><c:v>{}</c:v></c:pt></c:strCache></c:strRef></c:tx>"#,
                escape_xml_text(&tx_formula),
                escape_xml_text(&ser.name)
            )
        } else {
            format!(r#"<c:tx><c:v>{}</c:v></c:tx>"#, escape_xml_text(&ser.name))
        };
        if let Some(tx_el) = root.children().find(|n| n.tag_name().name() == "tx") {
            splices.push((unwrap_frag_range(tx_el.range()), tx_xml));
        }

        // 3. Update `<c:cat>` or `<c:xVal>`.
        let cat_formula = format!("{sheet_prefix}!$A$2:$A${last_row}");
        if let Some(cat_el) = root
            .children()
            .find(|n| matches!(n.tag_name().name(), "cat" | "xVal"))
        {
            let tag = if cat_el.tag_name().name() == "xVal" || is_scatter {
                "c:xVal"
            } else {
                "c:cat"
            };
            let existing_is_num = cat_el
                .children()
                .any(|c| matches!(c.tag_name().name(), "numRef" | "numLit"));
            let all_numeric = !categories.is_empty()
                && categories
                    .iter()
                    .all(|c| c.trim().parse::<f64>().is_ok_and(f64::is_finite));
            let cat_xml = if tag == "c:xVal" || (existing_is_num && all_numeric) {
                let mut pts = String::new();
                for i in 0..n_rows {
                    let num_s = categories
                        .get(i)
                        .and_then(|s| s.trim().parse::<f64>().ok())
                        .map(format_num)
                        .unwrap_or_else(|| (i + 1).to_string());
                    pts.push_str(&format!(r#"<c:pt idx="{i}"><c:v>{num_s}</c:v></c:pt>"#));
                }
                if use_external_refs {
                    format!(
                        r#"<{tag}><c:numRef><c:f>{}</c:f><c:numCache><c:formatCode>General</c:formatCode><c:ptCount val="{n_rows}"/>{pts}</c:numCache></c:numRef></{tag}>"#,
                        escape_xml_text(&cat_formula)
                    )
                } else {
                    format!(
                        r#"<{tag}><c:numLit><c:formatCode>General</c:formatCode><c:ptCount val="{n_rows}"/>{pts}</c:numLit></{tag}>"#
                    )
                }
            } else {
                let mut pts = String::new();
                for i in 0..n_rows {
                    let fallback = (i + 1).to_string();
                    let label = categories.get(i).map(String::as_str).unwrap_or(&fallback);
                    pts.push_str(&format!(
                        r#"<c:pt idx="{i}"><c:v>{}</c:v></c:pt>"#,
                        escape_xml_text(label)
                    ));
                }
                if use_external_refs {
                    format!(
                        r#"<{tag}><c:strRef><c:f>{}</c:f><c:strCache><c:ptCount val="{n_rows}"/>{pts}</c:strCache></c:strRef></{tag}>"#,
                        escape_xml_text(&cat_formula)
                    )
                } else {
                    format!(
                        r#"<{tag}><c:strLit><c:ptCount val="{n_rows}"/>{pts}</c:strLit></{tag}>"#
                    )
                }
            };
            splices.push((unwrap_frag_range(cat_el.range()), cat_xml));
        }

        // 4. Update `<c:val>` or `<c:yVal>`.
        let val_formula = format!("{sheet_prefix}!${col_letter}$2:${col_letter}${last_row}");
        if let Some(val_el) = root
            .children()
            .find(|n| matches!(n.tag_name().name(), "val" | "yVal"))
        {
            let tag = if val_el.tag_name().name() == "yVal" || is_scatter {
                "c:yVal"
            } else {
                "c:val"
            };
            let fmt_code = val_el
                .descendants()
                .find(|n| n.tag_name().name() == "formatCode")
                .and_then(|n| n.text())
                .unwrap_or("General");
            let mut pts = String::new();
            for (i, &v) in ser.values.iter().enumerate() {
                pts.push_str(&format!(
                    r#"<c:pt idx="{i}"><c:v>{}</c:v></c:pt>"#,
                    format_num(v)
                ));
            }
            let val_xml = if use_external_refs {
                format!(
                    r#"<{tag}><c:numRef><c:f>{}</c:f><c:numCache><c:formatCode>{}</c:formatCode><c:ptCount val="{}"/>{pts}</c:numCache></c:numRef></{tag}>"#,
                    escape_xml_text(&val_formula),
                    escape_xml_text(fmt_code),
                    ser.values.len()
                )
            } else {
                format!(
                    r#"<{tag}><c:numLit><c:formatCode>{}</c:formatCode><c:ptCount val="{}"/>{pts}</c:numLit></{tag}>"#,
                    escape_xml_text(fmt_code),
                    ser.values.len()
                )
            };
            splices.push((unwrap_frag_range(val_el.range()), val_xml));
        }

        // If `<c:ser>` carried `<c:errBars>` whose point count no longer matches `ser.values.len()`,
        // drop the stale error-bar cache so PowerPoint never encounters mismatched series lengths.
        for eb in root.children().filter(|n| n.tag_name().name() == "errBars") {
            let mismatch = eb
                .descendants()
                .filter(|n| n.tag_name().name() == "ptCount")
                .any(|pc| {
                    pc.attribute("val")
                        .and_then(|v| v.parse::<usize>().ok())
                        .is_some_and(|cnt| cnt != ser.values.len())
                });
            if mismatch {
                splices.push((unwrap_frag_range(eb.range()), String::new()));
            }
        }

        if !splices.is_empty() {
            cur = apply_splices(&cur, splices, part)?;
        }
    }

    // 5. Optional series color override:
    //    - Bar / Area / Pie / Doughnut: `<c:spPr><a:solidFill>`
    //    - Line: `<c:spPr><a:ln><a:solidFill>` (preserving width & dash!) + `<c:marker><c:spPr>`
    //    - Scatter: `<c:marker><c:spPr>` (`<a:solidFill>` + `<a:ln><a:solidFill>`) + optional `<c:spPr><a:ln>`
    if let Some(col) = color_override {
        let rgba = col
            .parse_rgba()
            .map_err(|e| EditError::invalid(op_index, e.to_string()))?;
        let fill_frag = write_fill_fragment(&Fill::Solid(col.clone()), rgba.a as f32 / 255.0)?;
        cur = apply_chart_series_color(&cur, part, plot_kind, &fill_frag)?;
    }

    Ok(cur)
}

fn patch_ln_fill(ln_xml: &str, fill_frag: &str) -> String {
    replace_or_insert_child_element(
        ln_xml,
        &["noFill", "solidFill", "gradFill", "pattFill"],
        fill_frag,
        &[],
        "a:ln",
    )
}

fn apply_chart_series_color(
    ser_xml: &str,
    part: &str,
    plot_kind: SerPlotKind,
    fill_frag: &str,
) -> Result<String, EditError> {
    let mut cur = ser_xml.to_string();
    match plot_kind {
        SerPlotKind::Fill => {
            let cw = wrap_xml_frag(&cur);
            let doc = parse_doc(&cw, part)?;
            let root = frag_root(&doc, part)?;
            if let Some(sp_pr) = root.children().find(|n| n.tag_name().name() == "spPr") {
                let sp_r = unwrap_frag_range(sp_pr.range());
                let new_sp = replace_or_insert_child_element(
                    &cur[sp_r.clone()],
                    &["noFill", "solidFill", "gradFill", "pattFill"],
                    fill_frag,
                    &[],
                    "c:spPr",
                );
                cur = apply_splices(&cur, vec![(sp_r, new_sp)], part)?;
            } else {
                let sp_frag = format!("<c:spPr>{fill_frag}</c:spPr>");
                cur = replace_or_insert_child_element(
                    &cur,
                    &["spPr"],
                    &sp_frag,
                    &["idx", "order", "tx"],
                    "c:ser",
                );
            }
        }
        SerPlotKind::Line => {
            // 1. Update `<c:spPr><a:ln>` stroke color while preserving width & dash style.
            let cw = wrap_xml_frag(&cur);
            let doc = parse_doc(&cw, part)?;
            let root = frag_root(&doc, part)?;
            if let Some(sp_pr) = root.children().find(|n| n.tag_name().name() == "spPr") {
                let sp_r = unwrap_frag_range(sp_pr.range());
                let sp_slice = &cur[sp_r.clone()];
                let new_ln =
                    if let Some(ln) = sp_pr.children().find(|n| n.tag_name().name() == "ln") {
                        let ln_r = unwrap_frag_range(ln.range());
                        patch_ln_fill(&cur[ln_r], fill_frag)
                    } else {
                        format!(r#"<a:ln w="25400">{fill_frag}</a:ln>"#)
                    };
                let new_sp = replace_or_insert_child_element(
                    sp_slice,
                    &["ln"],
                    &new_ln,
                    &["noFill", "solidFill", "gradFill", "pattFill"],
                    "c:spPr",
                );
                cur = apply_splices(&cur, vec![(sp_r, new_sp)], part)?;
            } else {
                let sp_frag = format!(r#"<c:spPr><a:ln w="25400">{fill_frag}</a:ln></c:spPr>"#);
                cur = replace_or_insert_child_element(
                    &cur,
                    &["spPr"],
                    &sp_frag,
                    &["idx", "order", "tx"],
                    "c:ser",
                );
            }
            // 2. Also update `<c:marker><c:spPr>` if visible markers exist on this line series.
            cur = patch_marker_color(&cur, part, fill_frag)?;
        }
        SerPlotKind::Scatter => {
            // 1. Update `<c:marker><c:spPr>` (fill + stroke of scatter dots).
            cur = patch_marker_color(&cur, part, fill_frag)?;
            // 2. If `<c:spPr><a:ln>` exists and is NOT `<a:noFill/>`, update connecting line color too.
            let cw = wrap_xml_frag(&cur);
            let doc = parse_doc(&cw, part)?;
            let root = frag_root(&doc, part)?;
            if let Some(sp_pr) = root.children().find(|n| n.tag_name().name() == "spPr")
                && let Some(ln) = sp_pr.children().find(|n| n.tag_name().name() == "ln")
                && !ln.children().any(|n| n.tag_name().name() == "noFill")
            {
                let ln_r = unwrap_frag_range(ln.range());
                let new_ln = patch_ln_fill(&cur[ln_r.clone()], fill_frag);
                cur = apply_splices(&cur, vec![(ln_r, new_ln)], part)?;
            }
        }
    }
    Ok(cur)
}

fn patch_marker_color(ser_xml: &str, part: &str, fill_frag: &str) -> Result<String, EditError> {
    let cw = wrap_xml_frag(ser_xml);
    let doc = parse_doc(&cw, part)?;
    let root = frag_root(&doc, part)?;
    let Some(marker) = root.children().find(|n| n.tag_name().name() == "marker") else {
        return Ok(ser_xml.to_string());
    };
    let hidden = marker
        .children()
        .find(|n| n.tag_name().name() == "symbol")
        .and_then(|n| n.attribute("val"))
        == Some("none");
    if hidden {
        return Ok(ser_xml.to_string());
    }
    if let Some(msp) = marker.children().find(|n| n.tag_name().name() == "spPr") {
        let msp_r = unwrap_frag_range(msp.range());
        let mut new_msp = replace_or_insert_child_element(
            &ser_xml[msp_r.clone()],
            &["noFill", "solidFill", "gradFill", "pattFill"],
            fill_frag,
            &[],
            "c:spPr",
        );
        if let Some(mln) = msp.children().find(|n| n.tag_name().name() == "ln")
            && !mln.children().any(|n| n.tag_name().name() == "noFill")
        {
            let mw = wrap_xml_frag(&new_msp);
            let mdoc = parse_doc(&mw, part)?;
            if let Some(mroot) = mdoc.root_element().first_element_child()
                && let Some(cur_ln) = mroot.children().find(|n| n.tag_name().name() == "ln")
            {
                let cur_ln_r = unwrap_frag_range(cur_ln.range());
                let patched_ln = patch_ln_fill(&new_msp[cur_ln_r.clone()], fill_frag);
                new_msp = apply_splices(&new_msp, vec![(cur_ln_r, patched_ln)], part)?;
            }
        }
        apply_splices(ser_xml, vec![(msp_r, new_msp)], part)
    } else {
        let mr = unwrap_frag_range(marker.range());
        let sp_frag = format!("<c:spPr>{fill_frag}<a:ln>{fill_frag}</a:ln></c:spPr>");
        let new_m = replace_or_insert_child_element(
            &ser_xml[mr.clone()],
            &["spPr"],
            &sp_frag,
            &["symbol", "size"],
            "c:marker",
        );
        apply_splices(ser_xml, vec![(mr, new_m)], part)
    }
}

fn format_num(v: f64) -> String {
    if (v - v.round()).abs() < 1e-9 && v.abs() < 1e15 {
        format!("{}", v.round() as i64)
    } else {
        let s = format!("{v:.6}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

// ============================================================================
// 3. ReplaceImage (WebP/GIF/PNG/JPEG/SVG + aspect-safe srcRect + shared-media safe)
// ============================================================================

#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_replace_image(
    draft: &mut OpcDraft,
    op_index: usize,
    target: &ShapeSelector,
    src: &str,
    fit: ImageFit,
    alt: Option<&str>,
    max_image_dpi: Option<f32>,
    image_quality: u8,
    opts: &EditOptions,
    counters: &mut EditCounters,
) -> Result<OperationOutcome, EditError> {
    let resolved_path = resolve_asset_path(src, &opts.base_dir, opts.asset_root.as_deref())?;
    let raw_bytes = read_file_bounded(&resolved_path, MAX_ASSET_BYTES)?;
    let asset = load_asset_from_bytes(raw_bytes)?;

    let slide_part = slide_part_at(draft, op_index, target.slide_index)?;
    let slide_xml = draft.read_xml(&slide_part)?;
    let matched = find_target_shape(&slide_xml, &slide_part, op_index, target)?;
    if matched.tag_name != "pic" {
        return Err(EditError::invalid(
            op_index,
            format!(
                "target shape '{}' is <p:{}>, expected <p:pic>",
                matched.shape_name, matched.tag_name
            ),
        ));
    }

    let mut pic_xml = slide_xml[matched.range.clone()].to_string();

    // Read target frame geometry (x, y, w, h in pt).
    let (orig_x_pt, orig_y_pt, box_w_pt, box_h_pt) = {
        let pw = wrap_xml_frag(&pic_xml);
        let pdoc = parse_doc(&pw, &slide_part)?;
        let proot = frag_root(&pdoc, &slide_part)?;
        let sp_pr = proot.children().find(|n| n.tag_name().name() == "spPr");
        let (w, h) = sp_pr.and_then(read_xfrm_dims_pt).unwrap_or((240.0, 160.0));
        let (x, y) = sp_pr
            .and_then(|sp| sp.children().find(|n| n.tag_name().name() == "xfrm"))
            .and_then(|xf| xf.children().find(|n| n.tag_name().name() == "off"))
            .and_then(|o| {
                Some((
                    emu_to_pt(o.attribute("x")?.parse::<i64>().ok()?),
                    emu_to_pt(o.attribute("y")?.parse::<i64>().ok()?),
                ))
            })
            .unwrap_or((0.0, 0.0));
        (x, y, w.max(1.0), h.max(1.0))
    };

    // Transcode WebP/GIF/SVG and optionally downsample via `--max-image-dpi`.
    let img_opt = ImageOptimizeOptions {
        max_dpi: max_image_dpi,
        jpeg_quality: image_quality,
    };
    let prepared = prepare_asset_for_rect(
        &asset,
        Rect::new(orig_x_pt, orig_y_pt, box_w_pt, box_h_pt),
        None,
        img_opt,
    )?;

    // Allocate a brand-new `ppt/media/imageN.{ext}` so any other slide sharing the old media is untouched!
    let all_parts = draft.all_parts();
    let next_media_num = max_media_num(&all_parts) + 1;
    let media_file = format!("image{next_media_num}.{}", prepared.ext);
    let media_part = format!("ppt/media/{media_file}");
    draft.put(&media_part, prepared.bytes);

    // Ensure [Content_Types].xml has Default for the new extension.
    let ct_xml = draft.read_xml("[Content_Types].xml")?;
    let mut defs = BTreeMap::new();
    defs.insert(
        prepared.ext.to_ascii_lowercase(),
        prepared.content_type.to_string(),
    );
    let patched_ct = add_content_type_defaults(&ct_xml, &defs)?;
    draft.put("[Content_Types].xml", patched_ct.into_bytes());

    // Add new slide relationship pointing to `../media/imageN.ext`.
    let srels_part = rels_path_for_part(&slide_part);
    let srels_xml = draft.read_xml(&srels_part)?;
    let mut rb = SlideRelBuilder::from_existing_xml(&srels_xml)?;
    let new_rid = rb.add(REL_IMAGE, format!("../media/{media_file}"), false);
    draft.put(srels_part, rb.to_xml()?);

    // Compute aspect-ratio-safe `<a:srcRect>` or centered `<a:xfrm>` so images are never stretched.
    let img_w = prepared.width_px.max(1) as f32;
    let img_h = prepared.height_px.max(1) as f32;
    let img_aspect = img_w / img_h;
    let box_aspect = box_w_pt / box_h_pt;

    let (src_rect_xml, contain_bounds): (String, Option<(f32, f32, f32, f32)>) = match fit {
        ImageFit::Cover => {
            if (img_aspect - box_aspect).abs() < 1e-4 {
                ("<a:srcRect/>".to_string(), None)
            } else if img_aspect > box_aspect {
                // Image is wider than frame: crop left and right equally.
                let keep_frac = (box_aspect / img_aspect).clamp(0.01, 1.0);
                let crop_each = ((1.0 - keep_frac) * 0.5 * 100_000.0).round() as i64;
                (
                    format!(r#"<a:srcRect l="{crop_each}" r="{crop_each}"/>"#),
                    None,
                )
            } else {
                // Image is taller than frame: crop top and bottom equally.
                let keep_frac = (img_aspect / box_aspect).clamp(0.01, 1.0);
                let crop_each = ((1.0 - keep_frac) * 0.5 * 100_000.0).round() as i64;
                (
                    format!(r#"<a:srcRect t="{crop_each}" b="{crop_each}"/>"#),
                    None,
                )
            }
        }
        ImageFit::Contain => {
            let (nw, nh) = if img_aspect > box_aspect {
                (box_w_pt, box_w_pt / img_aspect)
            } else {
                (box_h_pt * img_aspect, box_h_pt)
            };
            let nx = orig_x_pt + (box_w_pt - nw) * 0.5;
            let ny = orig_y_pt + (box_h_pt - nh) * 0.5;
            ("<a:srcRect/>".to_string(), Some((nx, ny, nw, nh)))
        }
        ImageFit::Stretch => ("<a:srcRect/>".to_string(), None),
    };

    // Update `<p:blipFill>`: replace `<a:blip r:embed="..."/>` (stripping stale `r:link` and
    // Office 365 `<asvg:svgBlip>` extensions so PowerPoint renders the new image), update
    // `<a:srcRect .../>`, and normalize `<a:tile>` to `<a:stretch><a:fillRect/></a:stretch>`.
    {
        let pw = wrap_xml_frag(&pic_xml);
        let pdoc = parse_doc(&pw, &slide_part)?;
        let proot = frag_root(&pdoc, &slide_part)?;
        let Some(blip_fill) = proot.children().find(|n| n.tag_name().name() == "blipFill") else {
            return Err(EditError::invalid(
                op_index,
                "target <p:pic> missing <p:blipFill>",
            ));
        };
        let bf_range = unwrap_frag_range(blip_fill.range());
        let mut bf_str = pic_xml[bf_range.clone()].to_string();
        if let Some(blip) = blip_fill.children().find(|n| n.tag_name().name() == "blip") {
            let rel_start = blip.range().start - blip_fill.range().start;
            let rel_end = blip.range().end - blip_fill.range().start;
            let mut patched_blip = remove_xml_attr_on_root(&bf_str[rel_start..rel_end], "r:link");
            patched_blip = set_xml_attr_on_root(&patched_blip, "r:embed", &new_rid);
            patched_blip = strip_svg_blip_extension(&patched_blip, &slide_part)?;
            bf_str = apply_splices(
                &bf_str,
                vec![(rel_start..rel_end, patched_blip)],
                &slide_part,
            )?;
        }
        bf_str = replace_or_insert_child_element(
            &bf_str,
            &["srcRect"],
            &src_rect_xml,
            &["blip"],
            "p:blipFill",
        );
        if blip_fill.children().any(|n| n.tag_name().name() == "tile") {
            bf_str = replace_or_insert_child_element(
                &bf_str,
                &["tile", "stretch"],
                "<a:stretch><a:fillRect/></a:stretch>",
                &["blip", "srcRect"],
                "p:blipFill",
            );
        }
        pic_xml = apply_splices(&pic_xml, vec![(bf_range, bf_str)], &slide_part)?;
    }

    // For `ImageFit::Contain`, center the adjusted frame inside original bounds.
    if let Some((nx, ny, nw, nh)) = contain_bounds {
        pic_xml = patch_shape_xfrm(
            &pic_xml,
            &slide_part,
            Some(nx),
            Some(ny),
            Some(nw),
            Some(nh),
            None,
        )?;
    }

    // Optional alt text update on `<p:cNvPr descr="..."/>`.
    if let Some(alt_text) = alt {
        let pw = wrap_xml_frag(&pic_xml);
        let pdoc = parse_doc(&pw, &slide_part)?;
        if let Some(cnv) = pdoc.descendants().find(|n| n.tag_name().name() == "cNvPr") {
            let cnv_r = unwrap_frag_range(cnv.range());
            let updated_cnv =
                set_xml_attr_on_root(&pic_xml[cnv_r.clone()], "descr", &escape_xml_attr(alt_text));
            pic_xml = apply_splices(&pic_xml, vec![(cnv_r, updated_cnv)], &slide_part)?;
        }
    }

    let patched_slide = apply_splices(
        &slide_xml,
        vec![(matched.range.clone(), pic_xml)],
        &slide_part,
    )?;
    draft.put(&slide_part, patched_slide.into_bytes());

    counters.shapes_modified += 1;
    counters.images_replaced += 1;
    counters.mark_shape(&slide_part, matched.shape_id);
    Ok(OperationOutcome {
        op_index,
        op: "replace_image".to_string(),
        slide_index: target.slide_index,
        slide_part: Some(slide_part),
        shape_ids: vec![matched.shape_id],
        summary: format!(
            "replaced image '{}' (id={}) with {} ({}x{} px, fit={:?}) -> {}",
            matched.shape_name,
            matched.shape_id,
            src,
            prepared.width_px,
            prepared.height_px,
            fit,
            media_part
        ),
    })
}

fn strip_svg_blip_extension(blip_xml: &str, part: &str) -> Result<String, EditError> {
    if !blip_xml.contains("svgBlip") && !blip_xml.contains("96DAC541-7B7A-43D3-8B79-37D633B846F1") {
        return Ok(blip_xml.to_string());
    }
    let bw = wrap_xml_frag(blip_xml);
    let doc = parse_doc(&bw, part)?;
    let root = frag_root(&doc, part)?;
    let Some(ext_lst) = root.children().find(|n| n.tag_name().name() == "extLst") else {
        return Ok(blip_xml.to_string());
    };
    let exts: Vec<XmlNode<'_, '_>> = ext_lst
        .children()
        .filter(|n| n.tag_name().name() == "ext")
        .collect();
    let mut svg_ranges: Vec<Range<usize>> = Vec::new();
    for ext in &exts {
        let is_svg = ext
            .attribute("uri")
            .is_some_and(|u| u.eq_ignore_ascii_case("{96DAC541-7B7A-43D3-8B79-37D633B846F1}"))
            || ext.descendants().any(|d| d.tag_name().name() == "svgBlip");
        if is_svg {
            svg_ranges.push(unwrap_frag_range(ext.range()));
        }
    }
    if svg_ranges.is_empty() {
        return Ok(blip_xml.to_string());
    }
    if svg_ranges.len() == exts.len() {
        apply_splices(
            blip_xml,
            vec![(unwrap_frag_range(ext_lst.range()), String::new())],
            part,
        )
    } else {
        let splices = svg_ranges.into_iter().map(|r| (r, String::new())).collect();
        apply_splices(blip_xml, splices, part)
    }
}

fn max_media_num(parts: &[String]) -> u32 {
    parts
        .iter()
        .filter_map(|p| {
            let stem = p.strip_prefix("ppt/media/image")?;
            let digits = stem.split('.').next()?;
            digits.parse::<u32>().ok()
        })
        .max()
        .unwrap_or(0)
}
