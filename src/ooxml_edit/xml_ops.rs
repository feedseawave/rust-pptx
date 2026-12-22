//! Surgical XML shape selection (including nested `<p:grpSp>`), text/bounds/style patching,
//! `<p:timing>`-safe shape deletion, and speaker notes updates.

use super::{
    CT_NOTES, CT_NOTES_MASTER, CT_THEME, EditCounters, EditError, NotesUpdateMode, OpcDraft,
    OperationOutcome, REL_HYPERLINK, REL_NOTES, REL_NOTES_MASTER, REL_SLIDE, REL_THEME,
    RichParagraphPatch, RichRunPatch, ShapeKindFilter, ShapeSelector, StyleFillPatch,
    StyleShadowPatch, StyleStrokePatch, ZOrderAction, apply_splices, escape_xml_attr,
    escape_xml_text, frag_root, resolve_slide_order, unwrap_frag_range, wrap_xml_frag,
};
use crate::export_pptx::{
    SlideRelBuilder, inspect_presentation_rels, max_numbered_part,
    minimal_notes_master_xml_for_edit, minimal_theme_xml_for_edit, render_notes_xml_for_edit,
    write_fill_fragment, write_line_fragment, write_shadow_effect_fragment,
};
use crate::ir::{HexColor, TextAlign};
use crate::ooxml_ops::{add_content_type_overrides, rewrite_pres_rels};
use crate::ooxml_read::{parse_doc, parse_rels, read_pptx_bytes};
use crate::security::{rels_path_for_part, resolve_opc_target, validate_hyperlink_url};
use roxmltree::Node as XmlNode;
use std::collections::{BTreeMap, HashSet};
use std::ops::Range;

#[derive(Debug, Clone)]
pub(crate) struct MatchedShape {
    pub(crate) shape_id: u32,
    pub(crate) shape_name: String,
    pub(crate) tag_name: String,
    pub(crate) range: Range<usize>,
    pub(crate) parent_range: Range<usize>,
}

/// Resolve slide part for `slide_index` with bounds check.
pub(crate) fn slide_part_at(
    draft: &OpcDraft,
    op_index: usize,
    slide_index: usize,
) -> Result<String, EditError> {
    let order = resolve_slide_order(draft)?;
    order
        .get(slide_index)
        .map(|s| s.part.clone())
        .ok_or(EditError::SlideOutOfBounds {
            op_index,
            slide_index,
            slide_count: order.len(),
        })
}

/// Find the target shape on a slide XML matching [`ShapeSelector`] (including nested `<p:grpSp>`).
pub(crate) fn find_target_shape(
    xml: &str,
    part: &str,
    op_index: usize,
    sel: &ShapeSelector,
) -> Result<MatchedShape, EditError> {
    if sel.shape_id.is_none()
        && sel.shape_name.is_none()
        && sel.placeholder_type.is_none()
        && sel.text_contains.is_none()
        && sel.kind.is_none()
        && sel.group_path.is_empty()
    {
        return Err(EditError::invalid(
            op_index,
            "selector must specify at least one of shape_id, shape_name, placeholder_type, text_contains, kind, or group_path",
        ));
    }
    let doc = parse_doc(xml, part)?;
    let Some(sp_tree) = doc.descendants().find(|n| n.tag_name().name() == "spTree") else {
        return Err(EditError::TargetNotFound {
            op_index,
            slide_index: sel.slide_index,
            reason: "slide has no <p:spTree>".to_string(),
        });
    };

    let mut matches: Vec<MatchedShape> = Vec::new();
    let mut group_stack: Vec<(u32, String)> = Vec::new();
    collect_matching_shapes(sp_tree, sel, &mut group_stack, &mut matches);

    // Fallback: if exact placeholder_type="title" found 0 matches, allow "ctrTitle".
    if matches.is_empty()
        && sel
            .placeholder_type
            .as_deref()
            .is_some_and(|p| p.eq_ignore_ascii_case("title"))
    {
        let mut alt = sel.clone();
        alt.placeholder_type = Some("ctrTitle".to_string());
        collect_matching_shapes(sp_tree, &alt, &mut group_stack, &mut matches);
    }

    matches
        .into_iter()
        .nth(sel.occurrence)
        .ok_or_else(|| EditError::TargetNotFound {
            op_index,
            slide_index: sel.slide_index,
            reason: format!(
                "no shape matched id={:?} name={:?} ph={:?} kind={:?} text={:?} group_path={:?} occ={}",
                sel.shape_id,
                sel.shape_name,
                sel.placeholder_type,
                sel.kind,
                sel.text_contains,
                sel.group_path,
                sel.occurrence
            ),
        })
}

fn collect_matching_shapes(
    container: XmlNode<'_, '_>,
    sel: &ShapeSelector,
    group_stack: &mut Vec<(u32, String)>,
    out: &mut Vec<MatchedShape>,
) {
    for child in container.children().filter(|n| n.is_element()) {
        let tag = child.tag_name().name();
        if !matches!(tag, "sp" | "pic" | "graphicFrame" | "cxnSp" | "grpSp") {
            continue;
        }
        let (sid, sname, ph) = extract_nv_info(child);
        if group_path_matches(group_stack, &sel.group_path)
            && shape_matches_selector(child, tag, sid, &sname, ph.as_deref(), sel)
        {
            out.push(MatchedShape {
                shape_id: sid,
                shape_name: sname.clone(),
                tag_name: tag.to_string(),
                range: child.range(),
                parent_range: container.range(),
            });
        }
        if tag == "grpSp" {
            group_stack.push((sid, sname));
            collect_matching_shapes(child, sel, group_stack, out);
            group_stack.pop();
        }
    }
}

fn group_path_matches(stack: &[(u32, String)], wanted: &[String]) -> bool {
    if wanted.is_empty() {
        return true;
    }
    if stack.len() < wanted.len() {
        return false;
    }
    let tail = &stack[stack.len() - wanted.len()..];
    tail.iter().zip(wanted.iter()).all(|((gid, gname), w)| {
        gname.eq_ignore_ascii_case(w.trim()) || gid.to_string() == w.trim()
    })
}

fn shape_matches_selector(
    node: XmlNode<'_, '_>,
    tag: &str,
    sid: u32,
    sname: &str,
    ph: Option<&str>,
    sel: &ShapeSelector,
) -> bool {
    if let Some(want_id) = sel.shape_id
        && sid != want_id
    {
        return false;
    }
    if let Some(ref want_name) = sel.shape_name
        && sname != want_name
        && !sname.trim().eq_ignore_ascii_case(want_name.trim())
    {
        return false;
    }
    if let Some(ref want_ph) = sel.placeholder_type {
        let Some(actual) = ph else {
            return false;
        };
        if !actual.eq_ignore_ascii_case(want_ph) {
            return false;
        }
    }
    if let Some(kind) = sel.kind {
        let ok = match kind {
            ShapeKindFilter::Shape => tag == "sp",
            ShapeKindFilter::Text => {
                tag == "sp" && node.children().any(|c| c.tag_name().name() == "txBody")
            }
            ShapeKindFilter::Image => tag == "pic",
            ShapeKindFilter::Table => {
                tag == "graphicFrame" && node.descendants().any(|d| d.tag_name().name() == "tbl")
            }
            ShapeKindFilter::Chart => {
                tag == "graphicFrame" && node.descendants().any(|d| d.tag_name().name() == "chart")
            }
            ShapeKindFilter::Group => tag == "grpSp",
            ShapeKindFilter::Connector => tag == "cxnSp",
        };
        if !ok {
            return false;
        }
    }
    if let Some(ref needle) = sel.text_contains {
        let combined = collect_direct_text(node);
        if !combined.contains(needle.as_str()) {
            return false;
        }
    }
    true
}

pub(crate) fn extract_nv_info(node: XmlNode<'_, '_>) -> (u32, String, Option<String>) {
    let mut sid = 0u32;
    let mut sname = String::new();
    let mut ph = None;
    for child in node.children().filter(|c| c.is_element()) {
        if matches!(
            child.tag_name().name(),
            "nvSpPr" | "nvPicPr" | "nvGraphicFramePr" | "nvCxnSpPr" | "nvGrpSpPr"
        ) {
            for sub in child.children().filter(|c| c.is_element()) {
                match sub.tag_name().name() {
                    "cNvPr" => {
                        sid = sub
                            .attribute("id")
                            .and_then(|v| v.parse::<u32>().ok())
                            .unwrap_or(0);
                        sname = sub.attribute("name").unwrap_or("").to_string();
                    }
                    "nvPr" => {
                        if let Some(ph_el) = sub.children().find(|c| c.tag_name().name() == "ph") {
                            ph = Some(ph_el.attribute("type").unwrap_or("body").to_string());
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    (sid, sname, ph)
}

fn collect_direct_text(node: XmlNode<'_, '_>) -> String {
    let mut out = String::new();
    for d in node.descendants() {
        if d.tag_name().name() == "t"
            && let Some(txt) = d.text()
        {
            out.push_str(txt);
        }
    }
    out
}

/// Extract text across `<a:p>` paragraphs in a `<a:txBody>`, joining paragraphs with `\n`.
pub(crate) fn collect_paragraphs_text(tx_body: XmlNode<'_, '_>) -> String {
    let mut joined = String::new();
    for (pi, p) in tx_body
        .children()
        .filter(|n| n.tag_name().name() == "p")
        .enumerate()
    {
        if pi > 0 {
            joined.push('\n');
        }
        joined.push_str(&collect_direct_text(p));
    }
    joined
}

/// Split plain multi-line text into plain [`RichParagraphPatch`] items.
pub(crate) fn text_to_para_patches(text: &str) -> Vec<RichParagraphPatch> {
    text.split('\n')
        .map(|line| RichParagraphPatch {
            text: Some(line.to_string()),
            runs: Vec::new(),
            align: None,
        })
        .collect()
}

/// Find maximum `p:cNvPr/@id` on a slide XML.
pub(crate) fn max_shape_id_in_slide(xml: &str, part: &str) -> Result<u32, EditError> {
    let doc = parse_doc(xml, part)?;
    let max_id = doc
        .descendants()
        .filter(|n| n.tag_name().name() == "cNvPr")
        .filter_map(|n| n.attribute("id")?.parse::<u32>().ok())
        .max()
        .unwrap_or(1);
    Ok(max_id)
}

/// `EditOp::UpdateText` — preserves existing `<a:bodyPr>`, `<a:lstStyle>`, `<a:pPr>`, `<a:rPr>`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_update_text(
    draft: &mut OpcDraft,
    op_index: usize,
    target: &ShapeSelector,
    text: Option<&str>,
    paragraphs: Option<&[RichParagraphPatch]>,
    variables: Option<&BTreeMap<String, String>>,
    preserve_style: bool,
    counters: &mut EditCounters,
) -> Result<OperationOutcome, EditError> {
    if text.is_none() && paragraphs.is_none() && variables.is_none() {
        return Err(EditError::invalid(
            op_index,
            "update_text requires at least one of text, paragraphs, or variables",
        ));
    }
    let part = slide_part_at(draft, op_index, target.slide_index)?;
    let xml = draft.read_xml(&part)?;
    let matched = find_target_shape(&xml, &part, op_index, target)?;
    let shape_xml = &xml[matched.range.clone()];
    let wrapped_shape = wrap_xml_frag(shape_xml);
    let sdoc = parse_doc(&wrapped_shape, &part)?;
    let sroot = frag_root(&sdoc, &part)?;
    let Some(tx_body) = sroot.children().find(|n| n.tag_name().name() == "txBody") else {
        return Err(EditError::invalid(
            op_index,
            format!("target shape '{}' has no <p:txBody>", matched.shape_name),
        ));
    };

    let rels_part = rels_path_for_part(&part);
    let mut rel_builder = if draft.has_part(&rels_part) {
        Some(SlideRelBuilder::from_existing_xml(
            &draft.read_xml(&rels_part)?,
        )?)
    } else {
        None
    };
    let mut rels_dirty = false;

    let tx_rel_range = unwrap_frag_range(tx_body.range());
    let new_tx_body = if let Some(vars) = variables
        && text.is_none()
        && paragraphs.is_none()
    {
        replace_vars_in_txbody(&shape_xml[tx_rel_range.clone()], vars, &part)?
    } else {
        let p_specs: Vec<RichParagraphPatch> = if let Some(ps) = paragraphs {
            if let Some(vars) = variables {
                ps.iter()
                    .map(|p| RichParagraphPatch {
                        text: p.text.as_deref().map(|t| apply_var_map(t, vars)),
                        runs: p
                            .runs
                            .iter()
                            .map(|r| {
                                let mut rr = r.clone();
                                rr.text = apply_var_map(&r.text, vars);
                                rr
                            })
                            .collect(),
                        align: p.align,
                    })
                    .collect()
            } else {
                ps.to_vec()
            }
        } else {
            let raw = text.unwrap_or("");
            let substituted = if let Some(vars) = variables {
                apply_var_map(raw, vars)
            } else {
                raw.to_string()
            };
            text_to_para_patches(&substituted)
        };
        rebuild_tx_body_preserving_style(
            &wrapped_shape,
            tx_body,
            &p_specs,
            preserve_style,
            &mut rel_builder,
            &mut rels_dirty,
            op_index,
        )?
    };

    let abs_start = matched.range.start + tx_rel_range.start;
    let abs_end = matched.range.start + tx_rel_range.end;
    let patched_xml = apply_splices(&xml, vec![(abs_start..abs_end, new_tx_body)], &part)?;
    draft.put(&part, patched_xml.into_bytes());
    if rels_dirty && let Some(rb) = rel_builder {
        draft.put(rels_part, rb.to_xml()?);
    }

    counters.shapes_modified += 1;
    counters.mark_shape(&part, matched.shape_id);
    Ok(OperationOutcome {
        op_index,
        op: "update_text".to_string(),
        slide_index: target.slide_index,
        slide_part: Some(part),
        shape_ids: vec![matched.shape_id],
        summary: format!(
            "updated text on shape '{}' (id={})",
            matched.shape_name, matched.shape_id
        ),
    })
}

fn apply_var_map(s: &str, vars: &BTreeMap<String, String>) -> String {
    let mut out = s.to_string();
    for (k, v) in vars {
        let token = format!("{{{{{k}}}}}");
        if out.contains(&token) {
            out = out.replace(&token, v);
        }
    }
    out
}

fn replace_vars_in_txbody(
    tx_xml: &str,
    vars: &BTreeMap<String, String>,
    part: &str,
) -> Result<String, EditError> {
    let wrapped = wrap_xml_frag(tx_xml);
    let doc = parse_doc(&wrapped, part)?;
    let root = frag_root(&doc, part)?;
    let mut splices = Vec::new();
    for p in root.children().filter(|n| n.tag_name().name() == "p") {
        let mut full = String::new();
        let mut runs: Vec<(Range<usize>, String)> = Vec::new();
        for r in p.children().filter(|n| n.tag_name().name() == "r") {
            if let Some(t_node) = r.children().find(|n| n.tag_name().name() == "t") {
                let txt = t_node.text().unwrap_or("").to_string();
                full.push_str(&txt);
                runs.push((unwrap_frag_range(t_node.range()), txt));
            }
        }
        let replaced = apply_var_map(&full, vars);
        if replaced != full && !runs.is_empty() {
            // Put updated text in first <a:t> (keeping its <a:rPr>) and clear trailing <a:t> spans.
            let first_range = runs[0].0.clone();
            let esc = escape_xml_text(&replaced);
            let t_tag = if replaced.starts_with(char::is_whitespace)
                || replaced.ends_with(char::is_whitespace)
            {
                format!(r#"<a:t xml:space="preserve">{esc}</a:t>"#)
            } else {
                format!("<a:t>{esc}</a:t>")
            };
            splices.push((first_range, t_tag));
            for (r_range, _) in runs.into_iter().skip(1) {
                splices.push((r_range, "<a:t/>".to_string()));
            }
        }
    }
    if splices.is_empty() {
        Ok(tx_xml.to_string())
    } else {
        apply_splices(tx_xml, splices, part)
    }
}

pub(crate) fn rebuild_tx_body_preserving_style(
    owner_xml: &str,
    tx_body: XmlNode<'_, '_>,
    paragraphs: &[RichParagraphPatch],
    preserve_style: bool,
    rel_builder: &mut Option<SlideRelBuilder>,
    rels_dirty: &mut bool,
    op_index: usize,
) -> Result<String, EditError> {
    let tx_slice = &owner_xml[tx_body.range()];
    let open_end = tx_slice.find('>').map(|i| i + 1).unwrap_or(tx_slice.len());
    let close_start = tx_slice.rfind("</").unwrap_or(tx_slice.len());
    let open_tag = &tx_slice[..open_end];
    let close_tag = &tx_slice[close_start..];

    let body_pr = tx_body
        .children()
        .find(|n| n.tag_name().name() == "bodyPr")
        .map(|n| owner_xml[n.range()].to_string())
        .unwrap_or_else(|| "<a:bodyPr/>".to_string());
    let lst_style = tx_body
        .children()
        .find(|n| n.tag_name().name() == "lstStyle")
        .map(|n| owner_xml[n.range()].to_string())
        .unwrap_or_else(|| "<a:lstStyle/>".to_string());

    let orig_paras: Vec<XmlNode<'_, '_>> = tx_body
        .children()
        .filter(|n| n.tag_name().name() == "p")
        .collect();
    let sample_ppr = if preserve_style {
        orig_paras.iter().find_map(|p| {
            p.children()
                .find(|n| n.tag_name().name() == "pPr")
                .map(|n| owner_xml[n.range()].to_string())
        })
    } else {
        None
    };
    let sample_rpr = if preserve_style {
        orig_paras.iter().find_map(|p| {
            p.children()
                .filter(|n| n.tag_name().name() == "r")
                .find_map(|r| {
                    r.children()
                        .find(|n| n.tag_name().name() == "rPr")
                        .map(|n| owner_xml[n.range()].to_string())
                })
        })
    } else {
        None
    };
    let sample_end_rpr = orig_paras
        .iter()
        .find_map(|p| {
            p.children()
                .find(|n| n.tag_name().name() == "endParaRPr")
                .map(|n| owner_xml[n.range()].to_string())
        })
        .unwrap_or_else(|| r#"<a:endParaRPr lang="en-US" dirty="0"/>"#.to_string());

    let mut out = String::with_capacity(tx_slice.len() + 128);
    out.push_str(open_tag);
    out.push_str(&body_pr);
    out.push_str(&lst_style);

    let effective_paras: Vec<RichParagraphPatch> = if paragraphs.is_empty() {
        vec![RichParagraphPatch::default()]
    } else {
        paragraphs.to_vec()
    };

    for (pi, pspec) in effective_paras.iter().enumerate() {
        let template_p = orig_paras.get(pi).or_else(|| orig_paras.first());
        let base_ppr = if preserve_style {
            template_p
                .and_then(|tp| {
                    tp.children()
                        .find(|n| n.tag_name().name() == "pPr")
                        .map(|n| owner_xml[n.range()].to_string())
                })
                .or_else(|| sample_ppr.clone())
        } else {
            None
        };
        let base_rpr = if preserve_style {
            template_p
                .and_then(|tp| {
                    tp.children()
                        .filter(|n| n.tag_name().name() == "r")
                        .find_map(|r| {
                            r.children()
                                .find(|n| n.tag_name().name() == "rPr")
                                .map(|n| owner_xml[n.range()].to_string())
                        })
                })
                .or_else(|| sample_rpr.clone())
        } else {
            None
        };

        out.push_str("<a:p>");
        if let Some(ppr_xml) = apply_ppr_align(base_ppr.as_deref(), pspec.align) {
            out.push_str(&ppr_xml);
        }

        let runs: Vec<RichRunPatch> = if !pspec.runs.is_empty() {
            pspec.runs.clone()
        } else if let Some(ref t) = pspec.text {
            if t.is_empty() {
                Vec::new()
            } else {
                vec![RichRunPatch {
                    text: t.clone(),
                    ..Default::default()
                }]
            }
        } else {
            Vec::new()
        };

        for run in &runs {
            let hlink_rid = if let Some(ref link) = run.link {
                validate_hyperlink_url(link)?;
                if let Some(rb) = rel_builder.as_mut() {
                    let rid = rb.add(REL_HYPERLINK, link.clone(), true);
                    *rels_dirty = true;
                    Some(rid)
                } else {
                    None
                }
            } else {
                None
            };
            let rpr_xml = build_patched_rpr(
                base_rpr.as_deref(),
                run.bold,
                run.italic,
                run.underline,
                run.size_pt,
                run.color.as_ref(),
                run.latin_font.as_deref(),
                run.ea_font.as_deref(),
                hlink_rid.as_deref(),
                op_index,
            )?;
            let esc = escape_xml_text(&run.text);
            out.push_str("<a:r>");
            out.push_str(&rpr_xml);
            if run.text.starts_with(char::is_whitespace) || run.text.ends_with(char::is_whitespace)
            {
                out.push_str(r#"<a:t xml:space="preserve">"#);
            } else {
                out.push_str("<a:t>");
            }
            out.push_str(&esc);
            out.push_str("</a:t></a:r>");
        }
        out.push_str(&sample_end_rpr);
        out.push_str("</a:p>");
    }

    out.push_str(close_tag);
    Ok(out)
}

fn align_to_ooxml(a: TextAlign) -> &'static str {
    match a {
        TextAlign::Left => "l",
        TextAlign::Center => "ctr",
        TextAlign::Right => "r",
    }
}

fn apply_ppr_align(base_ppr: Option<&str>, align: Option<TextAlign>) -> Option<String> {
    match (base_ppr, align) {
        (None, None) => None,
        (Some(p), None) => Some(p.to_string()),
        (None, Some(a)) => Some(format!(r#"<a:pPr algn="{}"/>"#, align_to_ooxml(a))),
        (Some(p), Some(a)) => Some(set_xml_attr_on_root(p, "algn", align_to_ooxml(a))),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_patched_rpr(
    base_rpr: Option<&str>,
    bold: Option<bool>,
    italic: Option<bool>,
    underline: Option<bool>,
    size_pt: Option<f32>,
    color: Option<&HexColor>,
    latin_font: Option<&str>,
    ea_font: Option<&str>,
    hlink_rid: Option<&str>,
    op_index: usize,
) -> Result<String, EditError> {
    let mut rpr = base_rpr
        .map(str::to_string)
        .unwrap_or_else(|| r#"<a:rPr lang="en-US" dirty="0"/>"#.to_string());
    if let Some(b) = bold {
        rpr = set_xml_attr_on_root(&rpr, "b", if b { "1" } else { "0" });
    }
    if let Some(i) = italic {
        rpr = set_xml_attr_on_root(&rpr, "i", if i { "1" } else { "0" });
    }
    if let Some(u) = underline {
        rpr = set_xml_attr_on_root(&rpr, "u", if u { "sng" } else { "none" });
    }
    if let Some(sz) = size_pt {
        if !sz.is_finite() || sz <= 0.0 || sz > 400.0 {
            return Err(EditError::invalid(
                op_index,
                format!("font_size_pt out of range: {sz}"),
            ));
        }
        let hundredths = (sz * 100.0).round() as i64;
        rpr = set_xml_attr_on_root(&rpr, "sz", &hundredths.to_string());
    }
    if let Some(c) = color {
        let rgba = c
            .parse_rgba()
            .map_err(|e| EditError::invalid(op_index, e.to_string()))?;
        let fill_frag =
            write_fill_fragment(&crate::ir::Fill::Solid(c.clone()), rgba.a as f32 / 255.0)?;
        rpr = replace_or_insert_child_element(
            &rpr,
            &["solidFill", "gradFill", "noFill"],
            &fill_frag,
            &[],
            "a:rPr",
        );
    }
    if let Some(lf) = latin_font {
        let frag = format!(r#"<a:latin typeface="{}"/>"#, escape_xml_attr(lf));
        rpr = replace_or_insert_child_element(
            &rpr,
            &["latin"],
            &frag,
            &[
                "solidFill",
                "gradFill",
                "noFill",
                "effectLst",
                "highlight",
                "uLnTx",
                "uLn",
                "uFillTx",
                "uFill",
            ],
            "a:rPr",
        );
    }
    if let Some(ef) = ea_font {
        let frag = format!(r#"<a:ea typeface="{}"/>"#, escape_xml_attr(ef));
        rpr = replace_or_insert_child_element(
            &rpr,
            &["ea"],
            &frag,
            &["solidFill", "gradFill", "noFill", "effectLst", "latin"],
            "a:rPr",
        );
    }
    if let Some(rid) = hlink_rid {
        let frag = format!(r#"<a:hlinkClick r:id="{}"/>"#, escape_xml_attr(rid));
        rpr = replace_or_insert_child_element(
            &rpr,
            &["hlinkClick"],
            &frag,
            &[
                "solidFill",
                "gradFill",
                "noFill",
                "effectLst",
                "latin",
                "ea",
                "cs",
                "sym",
            ],
            "a:rPr",
        );
    }
    Ok(rpr)
}

/// Locate an XML attribute (`<ws>attr=...`) inside an opening-tag header (`<tag ...`).
fn find_attr_in_tag_head(head: &str, attr: &str) -> Option<(usize, usize)> {
    let needle = format!("{attr}=");
    let bytes = head.as_bytes();
    let mut search_from = 0usize;
    while let Some(rel) = head[search_from..].find(&needle) {
        let attr_start = search_from + rel;
        if attr_start > 0 && bytes[attr_start - 1].is_ascii_whitespace() {
            let ws_start = attr_start - 1;
            let val_start = attr_start + needle.len();
            if let Some(quote) = bytes.get(val_start).copied()
                && (quote == b'"' || quote == b'\'')
                && let Some(rel_end) = head[val_start + 1..].find(quote as char)
            {
                let val_end = val_start + 1 + rel_end + 1;
                return Some((ws_start, val_end));
            }
        }
        search_from = attr_start + needle.len();
    }
    None
}

/// Set or replace an attribute on the root opening tag of an XML fragment.
pub(crate) fn set_xml_attr_on_root(fragment: &str, attr: &str, value: &str) -> String {
    let Some(gt) = fragment.find('>') else {
        return fragment.to_string();
    };
    let self_closing = gt > 0 && fragment.as_bytes()[gt - 1] == b'/';
    let head_end = if self_closing { gt - 1 } else { gt };
    let head = &fragment[..head_end];
    let tail = &fragment[head_end..];
    let esc_val = escape_xml_attr(value);

    if let Some((ws_start, val_end)) = find_attr_in_tag_head(head, attr) {
        let mut out = String::with_capacity(fragment.len() + esc_val.len());
        out.push_str(&head[..ws_start]);
        out.push(' ');
        out.push_str(attr);
        out.push_str("=\"");
        out.push_str(&esc_val);
        out.push('"');
        out.push_str(&head[val_end..]);
        out.push_str(tail);
        return out;
    }
    let mut out = String::with_capacity(fragment.len() + attr.len() + esc_val.len() + 4);
    out.push_str(head);
    out.push(' ');
    out.push_str(attr);
    out.push_str("=\"");
    out.push_str(&esc_val);
    out.push('"');
    out.push_str(tail);
    out
}

/// Remove an attribute from the root opening tag of an XML fragment.
pub(crate) fn remove_xml_attr_on_root(fragment: &str, attr: &str) -> String {
    let Some(gt) = fragment.find('>') else {
        return fragment.to_string();
    };
    let head = &fragment[..gt];
    if let Some((ws_start, val_end)) = find_attr_in_tag_head(head, attr) {
        let mut out = String::with_capacity(fragment.len());
        out.push_str(&fragment[..ws_start]);
        out.push_str(&fragment[val_end..]);
        return out;
    }
    fragment.to_string()
}

/// Replace any existing child whose local name is in `remove_local_names`, and insert `new_child`
/// immediately after the last existing child whose local name is in `insert_after_names`
/// (preserving OOXML XSD child order!). Expands self-closing root tags cleanly.
pub(crate) fn replace_or_insert_child_element(
    fragment: &str,
    remove_local_names: &[&str],
    new_child: &str,
    insert_after_names: &[&str],
    close_tag_name: &str,
) -> String {
    // Wrap in full Office namespace wrapper (`FRAG_WRAP_OPEN`) so Office 2010-2024 extension tags
    // (`a14:`, `a16:`, `p14:`, `asvg:`, `mc:`, etc.) parse cleanly instead of silently failing.
    let wrapped = wrap_xml_frag(fragment);
    let Ok(doc) = roxmltree::Document::parse(&wrapped) else {
        return fragment.to_string();
    };
    let Some(root) = doc.root_element().children().find(|n| n.is_element()) else {
        return fragment.to_string();
    };

    // Handle self-closing root tag (e.g. `<a:rPr lang="en-US"/>`).
    if let Some(gt) = fragment.find('>')
        && gt > 0
        && fragment.as_bytes()[gt - 1] == b'/'
        && gt + 1 == fragment.trim_end().len()
    {
        if new_child.is_empty() {
            return fragment.to_string();
        }
        let open_head = &fragment[..gt - 1];
        return format!("{open_head}>{new_child}</{close_tag_name}>");
    }

    let mut splices: Vec<(Range<usize>, String)> = Vec::new();
    let mut anchor_pos: Option<usize> = None;

    for child in root.children().filter(|n| n.is_element()) {
        let local = child.tag_name().name();
        let rel = unwrap_frag_range(child.range());
        if remove_local_names.contains(&local) {
            splices.push((rel, String::new()));
        } else if insert_after_names.contains(&local) {
            anchor_pos = Some(rel.end);
        }
    }

    let insert_pos =
        anchor_pos.unwrap_or_else(|| fragment.find('>').map(|i| i + 1).unwrap_or(fragment.len()));

    if !new_child.is_empty() {
        splices.push((insert_pos..insert_pos, new_child.to_string()));
    }
    apply_splices(fragment, splices, close_tag_name).unwrap_or_else(|_| fragment.to_string())
}

/// `EditOp::SetBounds` — updates `x_pt`, `y_pt`, `width_pt`, `height_pt`, `rotation_deg`, and `z_order`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_set_bounds(
    draft: &mut OpcDraft,
    op_index: usize,
    target: &ShapeSelector,
    x_pt: Option<f32>,
    y_pt: Option<f32>,
    width_pt: Option<f32>,
    height_pt: Option<f32>,
    rotation_deg: Option<f32>,
    z_order: Option<ZOrderAction>,
    counters: &mut EditCounters,
) -> Result<OperationOutcome, EditError> {
    for (val, name) in [
        (x_pt, "x_pt"),
        (y_pt, "y_pt"),
        (width_pt, "width_pt"),
        (height_pt, "height_pt"),
        (rotation_deg, "rotation_deg"),
    ] {
        if let Some(v) = val
            && !v.is_finite()
        {
            return Err(EditError::invalid(
                op_index,
                format!("{name} must be finite"),
            ));
        }
    }
    if width_pt.is_some_and(|w| w <= 0.0) || height_pt.is_some_and(|h| h <= 0.0) {
        return Err(EditError::invalid(
            op_index,
            "width_pt and height_pt must be strictly positive",
        ));
    }

    let part = slide_part_at(draft, op_index, target.slide_index)?;
    let mut xml = draft.read_xml(&part)?;
    let matched = find_target_shape(&xml, &part, op_index, target)?;

    if x_pt.is_some()
        || y_pt.is_some()
        || width_pt.is_some()
        || height_pt.is_some()
        || rotation_deg.is_some()
    {
        let shape_slice = &xml[matched.range.clone()];
        let patched_shape = patch_shape_xfrm(
            shape_slice,
            &part,
            x_pt,
            y_pt,
            width_pt,
            height_pt,
            rotation_deg,
        )?;
        xml = apply_splices(&xml, vec![(matched.range.clone(), patched_shape)], &part)?;
    }

    if let Some(action) = z_order {
        let re_matched = find_target_shape(&xml, &part, op_index, target)?;
        xml = reorder_shape_in_parent(&xml, &part, &re_matched, action)?;
    }

    draft.put(&part, xml.into_bytes());
    counters.shapes_modified += 1;
    counters.mark_shape(&part, matched.shape_id);
    Ok(OperationOutcome {
        op_index,
        op: "set_bounds".to_string(),
        slide_index: target.slide_index,
        slide_part: Some(part),
        shape_ids: vec![matched.shape_id],
        summary: format!(
            "updated bounds/z-order on shape '{}' (id={})",
            matched.shape_name, matched.shape_id
        ),
    })
}

pub(crate) fn patch_shape_xfrm(
    shape_xml: &str,
    part: &str,
    x_pt: Option<f32>,
    y_pt: Option<f32>,
    width_pt: Option<f32>,
    height_pt: Option<f32>,
    rotation_deg: Option<f32>,
) -> Result<String, EditError> {
    let wrapped = wrap_xml_frag(shape_xml);
    let doc = parse_doc(&wrapped, part)?;
    let root = frag_root(&doc, part)?;
    // Locate direct <p:xfrm> (graphicFrame) or <p:spPr>/<a:xfrm> or <p:grpSpPr>/<a:xfrm>.
    let xfrm_opt = root
        .children()
        .find(|n| n.tag_name().name() == "xfrm")
        .or_else(|| {
            root.children()
                .find(|n| matches!(n.tag_name().name(), "spPr" | "grpSpPr"))
                .and_then(|sp| sp.children().find(|n| n.tag_name().name() == "xfrm"))
        });

    if let Some(xfrm) = xfrm_opt {
        let xfrm_range = unwrap_frag_range(xfrm.range());
        let mut xfrm_str = shape_xml[xfrm_range.clone()].to_string();
        if let Some(deg) = rotation_deg {
            let rot_60k = (deg.rem_euclid(360.0) * 60_000.0).round() as i64;
            xfrm_str = set_xml_attr_on_root(&xfrm_str, "rot", &rot_60k.to_string());
        }
        let mut inner_splices = Vec::new();
        let xwrapped = wrap_xml_frag(&xfrm_str);
        let xdoc = parse_doc(&xwrapped, part)?;
        let xroot = frag_root(&xdoc, part)?;
        if let Some(off) = xroot.children().find(|n| n.tag_name().name() == "off") {
            let r = unwrap_frag_range(off.range());
            let mut s = xfrm_str[r.clone()].to_string();
            if let Some(x) = x_pt {
                s = set_xml_attr_on_root(&s, "x", &crate::ir::pt_to_emu(x).to_string());
            }
            if let Some(y) = y_pt {
                s = set_xml_attr_on_root(&s, "y", &crate::ir::pt_to_emu(y).to_string());
            }
            inner_splices.push((r, s));
        }
        if let Some(ext) = xroot.children().find(|n| n.tag_name().name() == "ext") {
            let r = unwrap_frag_range(ext.range());
            let mut s = xfrm_str[r.clone()].to_string();
            if let Some(w) = width_pt {
                s = set_xml_attr_on_root(&s, "cx", &crate::ir::pt_to_emu(w).to_string());
            }
            if let Some(h) = height_pt {
                s = set_xml_attr_on_root(&s, "cy", &crate::ir::pt_to_emu(h).to_string());
            }
            inner_splices.push((r, s));
        }
        if !inner_splices.is_empty() {
            xfrm_str = apply_splices(&xfrm_str, inner_splices, part)?;
        }
        apply_splices(shape_xml, vec![(xfrm_range, xfrm_str)], part)
    } else if let Some(sp_pr) = root.children().find(|n| n.tag_name().name() == "spPr") {
        let sp_range = unwrap_frag_range(sp_pr.range());
        let x = crate::ir::pt_to_emu(x_pt.unwrap_or(0.0));
        let y = crate::ir::pt_to_emu(y_pt.unwrap_or(0.0));
        let cx = crate::ir::pt_to_emu(width_pt.unwrap_or(200.0));
        let cy = crate::ir::pt_to_emu(height_pt.unwrap_or(60.0));
        let rot_attr = rotation_deg
            .map(|d| {
                format!(
                    r#" rot="{}""#,
                    (d.rem_euclid(360.0) * 60_000.0).round() as i64
                )
            })
            .unwrap_or_default();
        let xfrm_xml = format!(
            r#"<a:xfrm{rot_attr}><a:off x="{x}" y="{y}"/><a:ext cx="{cx}" cy="{cy}"/></a:xfrm>"#
        );
        let new_sp_pr = replace_or_insert_child_element(
            &shape_xml[sp_range.clone()],
            &["xfrm"],
            &xfrm_xml,
            &[],
            "p:spPr",
        );
        apply_splices(shape_xml, vec![(sp_range, new_sp_pr)], part)
    } else {
        Ok(shape_xml.to_string())
    }
}

fn reorder_shape_in_parent(
    xml: &str,
    part: &str,
    matched: &MatchedShape,
    action: ZOrderAction,
) -> Result<String, EditError> {
    let parent_xml = &xml[matched.parent_range.clone()];
    let pwrapped = wrap_xml_frag(parent_xml);
    let pdoc = parse_doc(&pwrapped, part)?;
    let root = frag_root(&pdoc, part)?;
    let siblings: Vec<Range<usize>> = root
        .children()
        .filter(|n| {
            n.is_element()
                && matches!(
                    n.tag_name().name(),
                    "sp" | "pic" | "graphicFrame" | "cxnSp" | "grpSp"
                )
        })
        .map(|n| unwrap_frag_range(n.range()))
        .collect();
    if siblings.len() <= 1 {
        return Ok(xml.to_string());
    }
    let rel_target = (matched.range.start - matched.parent_range.start)
        ..(matched.range.end - matched.parent_range.start);
    let Some(cur_idx) = siblings.iter().position(|r| *r == rel_target) else {
        return Ok(xml.to_string());
    };
    let target_idx = match action {
        ZOrderAction::BringToFront => siblings.len() - 1,
        ZOrderAction::SendToBack => 0,
        ZOrderAction::BringForward => (cur_idx + 1).min(siblings.len() - 1),
        ZOrderAction::SendBackward => cur_idx.saturating_sub(1),
    };
    if target_idx == cur_idx {
        return Ok(xml.to_string());
    }

    let first_start = siblings[0].start;
    let last_end = siblings[siblings.len() - 1].end;
    let mut chunks: Vec<String> = siblings
        .iter()
        .map(|r| parent_xml[r.clone()].to_string())
        .collect();
    let item = chunks.remove(cur_idx);
    chunks.insert(target_idx, item);

    let abs_start = matched.parent_range.start + first_start;
    let abs_end = matched.parent_range.start + last_end;
    apply_splices(xml, vec![(abs_start..abs_end, chunks.concat())], part)
}

/// `EditOp::SetStyle` — patches `<p:spPr>` (fill/stroke/radius/shadow) and/or run text styles.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_set_style(
    draft: &mut OpcDraft,
    op_index: usize,
    target: &ShapeSelector,
    fill: Option<&StyleFillPatch>,
    stroke: Option<&StyleStrokePatch>,
    radius_pt: Option<f32>,
    shadow: Option<&StyleShadowPatch>,
    text_color: Option<&HexColor>,
    font_size_pt: Option<f32>,
    bold: Option<bool>,
    italic: Option<bool>,
    opacity: Option<f32>,
    counters: &mut EditCounters,
) -> Result<OperationOutcome, EditError> {
    let part = slide_part_at(draft, op_index, target.slide_index)?;
    let xml = draft.read_xml(&part)?;
    let matched = find_target_shape(&xml, &part, op_index, target)?;
    let mut shape_xml = xml[matched.range.clone()].to_string();
    let eff_opacity = opacity.unwrap_or(1.0).clamp(0.0, 1.0);

    // 1. Patch <p:spPr> if any geometry/surface style was requested.
    if fill.is_some() || stroke.is_some() || radius_pt.is_some() || shadow.is_some() {
        let swrapped = wrap_xml_frag(&shape_xml);
        let sdoc = parse_doc(&swrapped, &part)?;
        let sroot = frag_root(&sdoc, &part)?;
        let Some(sp_pr) = sroot.children().find(|n| n.tag_name().name() == "spPr") else {
            return Err(EditError::invalid(
                op_index,
                format!("shape '{}' has no <p:spPr>", matched.shape_name),
            ));
        };
        let sp_range = unwrap_frag_range(sp_pr.range());
        let mut sp_str = shape_xml[sp_range.clone()].to_string();

        if let Some(rad) = radius_pt {
            if !rad.is_finite() || rad < 0.0 {
                return Err(EditError::invalid(op_index, "radius_pt must be >= 0"));
            }
            let (w_pt, h_pt) = read_xfrm_dims_pt(sp_pr).unwrap_or((100.0, 100.0));
            let geom_xml = if rad > 0.0 {
                let min_side = w_pt.min(h_pt).max(1.0);
                let adj = ((rad / min_side).clamp(0.0, 0.5) * 100_000.0).round() as i64;
                format!(
                    r#"<a:prstGeom prst="roundRect"><a:avLst><a:gd name="adj" fmla="val {adj}"/></a:avLst></a:prstGeom>"#
                )
            } else {
                r#"<a:prstGeom prst="rect"><a:avLst/></a:prstGeom>"#.to_string()
            };
            sp_str = replace_or_insert_child_element(
                &sp_str,
                &["prstGeom", "custGeom"],
                &geom_xml,
                &["xfrm"],
                "p:spPr",
            );
        }

        if let Some(fpatch) = fill {
            let fill_xml = match fpatch {
                StyleFillPatch::None => "<a:noFill/>".to_string(),
                StyleFillPatch::Solid { color } => {
                    color
                        .parse_rgba()
                        .map_err(|e| EditError::invalid(op_index, e.to_string()))?;
                    write_fill_fragment(&crate::ir::Fill::Solid(color.clone()), eff_opacity)?
                }
                StyleFillPatch::Fill { fill: f } => {
                    f.validate("fill")
                        .map_err(|e| EditError::invalid(op_index, e.to_string()))?;
                    write_fill_fragment(f, eff_opacity)?
                }
            };
            sp_str = replace_or_insert_child_element(
                &sp_str,
                &[
                    "noFill",
                    "solidFill",
                    "gradFill",
                    "blipFill",
                    "pattFill",
                    "grpFill",
                ],
                &fill_xml,
                &["xfrm", "prstGeom", "custGeom"],
                "p:spPr",
            );
        }

        if let Some(spatch) = stroke {
            let ln_xml = match spatch {
                StyleStrokePatch::None => "<a:ln><a:noFill/></a:ln>".to_string(),
                StyleStrokePatch::Stroke { stroke: st } => {
                    let rgba = st
                        .color
                        .parse_rgba()
                        .map_err(|e| EditError::invalid(op_index, e.to_string()))?
                        .with_opacity(eff_opacity);
                    write_line_fragment(rgba, st.width_pt, st.dashed)?
                }
            };
            sp_str = replace_or_insert_child_element(
                &sp_str,
                &["ln"],
                &ln_xml,
                &[
                    "xfrm",
                    "prstGeom",
                    "custGeom",
                    "noFill",
                    "solidFill",
                    "gradFill",
                    "blipFill",
                    "pattFill",
                    "grpFill",
                ],
                "p:spPr",
            );
        }

        if let Some(shpatch) = shadow {
            let eff_xml = match shpatch {
                StyleShadowPatch::None => "<a:effectLst/>".to_string(),
                StyleShadowPatch::Shadow { shadow: sh } => {
                    sh.color
                        .parse_rgba()
                        .map_err(|e| EditError::invalid(op_index, e.to_string()))?;
                    write_shadow_effect_fragment(sh, eff_opacity)?
                }
            };
            sp_str = replace_or_insert_child_element(
                &sp_str,
                &["effectLst", "effectDag"],
                &eff_xml,
                &[
                    "xfrm",
                    "prstGeom",
                    "custGeom",
                    "noFill",
                    "solidFill",
                    "gradFill",
                    "blipFill",
                    "pattFill",
                    "grpFill",
                    "ln",
                ],
                "p:spPr",
            );
        }

        shape_xml = apply_splices(&shape_xml, vec![(sp_range, sp_str)], &part)?;
    }

    // 2. Patch run-level text formatting if requested.
    if text_color.is_some() || font_size_pt.is_some() || bold.is_some() || italic.is_some() {
        let swrapped = wrap_xml_frag(&shape_xml);
        let sdoc = parse_doc(&swrapped, &part)?;
        let mut splices = Vec::new();
        for r in sdoc.descendants().filter(|n| n.tag_name().name() == "r") {
            let r_range = unwrap_frag_range(r.range());
            if let Some(rpr) = r.children().find(|n| n.tag_name().name() == "rPr") {
                let rpr_range = unwrap_frag_range(rpr.range());
                let patched = build_patched_rpr(
                    Some(&shape_xml[rpr_range.clone()]),
                    bold,
                    italic,
                    None,
                    font_size_pt,
                    text_color,
                    None,
                    None,
                    None,
                    op_index,
                )?;
                splices.push((rpr_range, patched));
            } else if let Some(gt) = shape_xml[r_range.clone()].find('>') {
                let pos = r_range.start + gt + 1;
                let patched = build_patched_rpr(
                    None,
                    bold,
                    italic,
                    None,
                    font_size_pt,
                    text_color,
                    None,
                    None,
                    None,
                    op_index,
                )?;
                splices.push((pos..pos, patched));
            }
        }
        if !splices.is_empty() {
            shape_xml = apply_splices(&shape_xml, splices, &part)?;
        }
    }

    let patched_xml = apply_splices(&xml, vec![(matched.range.clone(), shape_xml)], &part)?;
    draft.put(&part, patched_xml.into_bytes());
    counters.shapes_modified += 1;
    counters.mark_shape(&part, matched.shape_id);
    Ok(OperationOutcome {
        op_index,
        op: "set_style".to_string(),
        slide_index: target.slide_index,
        slide_part: Some(part),
        shape_ids: vec![matched.shape_id],
        summary: format!(
            "updated style on shape '{}' (id={})",
            matched.shape_name, matched.shape_id
        ),
    })
}

pub(crate) fn read_xfrm_dims_pt(sp_pr: XmlNode<'_, '_>) -> Option<(f32, f32)> {
    let xfrm = sp_pr.children().find(|n| n.tag_name().name() == "xfrm")?;
    let ext = xfrm.children().find(|n| n.tag_name().name() == "ext")?;
    let cx = ext.attribute("cx")?.parse::<i64>().ok()?;
    let cy = ext.attribute("cy")?.parse::<i64>().ok()?;
    Some((crate::ir::emu_to_pt(cx), crate::ir::emu_to_pt(cy)))
}

/// `EditOp::DeleteShape` — removes shape cleanly and prunes dangling `<p:timing>` `<p:spTgt>` references.
pub(crate) fn apply_delete_shape(
    draft: &mut OpcDraft,
    op_index: usize,
    target: &ShapeSelector,
    counters: &mut EditCounters,
) -> Result<OperationOutcome, EditError> {
    let part = slide_part_at(draft, op_index, target.slide_index)?;
    let xml = draft.read_xml(&part)?;
    let matched = find_target_shape(&xml, &part, op_index, target)?;

    // Collect all shape IDs inside the removed subtree (matters when deleting a `<p:grpSp>`).
    let mut removed_ids: HashSet<u32> = HashSet::new();
    removed_ids.insert(matched.shape_id);
    let sub_wrapped = wrap_xml_frag(&xml[matched.range.clone()]);
    if let Ok(subdoc) = parse_doc(&sub_wrapped, &part) {
        for n in subdoc
            .descendants()
            .filter(|d| d.tag_name().name() == "cNvPr")
        {
            if let Some(id) = n.attribute("id").and_then(|v| v.parse::<u32>().ok()) {
                removed_ids.insert(id);
            }
        }
    }

    // Remove target element range.
    let mut patched = apply_splices(&xml, vec![(matched.range.clone(), String::new())], &part)?;

    // Prune any `<p:timing>` animation behaviors targeting the deleted shape ID(s) so PowerPoint never prompts to repair.
    patched = prune_timing_for_shapes(&patched, &part, &removed_ids)?;
    draft.put(&part, patched.into_bytes());

    // Prune slide `.rels` entries exclusively referenced by the deleted shape (leaving slideLayout & notesSlide intact).
    let rels_part = rels_path_for_part(&part);
    if draft.has_part(&rels_part) {
        let srels_xml = draft.read_xml(&rels_part)?;
        let updated_xml = draft.read_xml(&part)?;
        let pruned_rels = prune_unreferenced_slide_rels(&updated_xml, &srels_xml, &rels_part)?;
        if pruned_rels != srels_xml {
            draft.put(rels_part, pruned_rels.into_bytes());
        }
    }

    counters.shapes_deleted += 1;
    counters.mark_slide(&part);
    Ok(OperationOutcome {
        op_index,
        op: "delete_shape".to_string(),
        slide_index: target.slide_index,
        slide_part: Some(part),
        shape_ids: vec![matched.shape_id],
        summary: format!(
            "deleted shape '{}' (id={}) and cleaned timing references",
            matched.shape_name, matched.shape_id
        ),
    })
}

fn prune_timing_for_shapes(
    slide_xml: &str,
    part: &str,
    removed_ids: &HashSet<u32>,
) -> Result<String, EditError> {
    if !slide_xml.contains(":timing") && !slide_xml.contains("<timing") {
        return Ok(slide_xml.to_string());
    }
    let doc = parse_doc(slide_xml, part)?;
    let Some(timing) = doc.descendants().find(|n| n.tag_name().name() == "timing") else {
        return Ok(slide_xml.to_string());
    };

    let mut drop_ranges: Vec<Range<usize>> = Vec::new();
    for sp_tgt in timing
        .descendants()
        .filter(|n| n.tag_name().name() == "spTgt")
    {
        let Some(spid) = sp_tgt.attribute("spid").and_then(|v| v.parse::<u32>().ok()) else {
            continue;
        };
        if !removed_ids.contains(&spid) {
            continue;
        }
        // Climb to the enclosing animation behavior (`set`, `anim`, `animEffect`, `animMotion`,
        // `animRot`, `animScale`, `animClr`, `cmd`) or `<p:tgtEl>` so no empty behavior remains.
        let mut kill = sp_tgt;
        for anc in sp_tgt.ancestors() {
            let name = anc.tag_name().name();
            if matches!(
                name,
                "set"
                    | "anim"
                    | "animEffect"
                    | "animMotion"
                    | "animRot"
                    | "animScale"
                    | "animClr"
                    | "cmd"
                    | "bldP"
            ) {
                kill = anc;
                break;
            }
            if name == "timing" {
                break;
            }
        }
        drop_ranges.push(kill.range());
    }
    if drop_ranges.is_empty() {
        return Ok(slide_xml.to_string());
    }
    // Deduplicate/coalesce nested ranges before splicing.
    drop_ranges.sort_by(|a, b| a.start.cmp(&b.start).then(b.end.cmp(&a.end)));
    let mut merged: Vec<(Range<usize>, String)> = Vec::new();
    for r in drop_ranges {
        if let Some((last, _)) = merged.last()
            && r.start >= last.start
            && r.end <= last.end
        {
            continue;
        }
        merged.push((r, String::new()));
    }
    apply_splices(slide_xml, merged, part)
}

fn prune_unreferenced_slide_rels(
    slide_xml: &str,
    rels_xml: &str,
    rels_part: &str,
) -> Result<String, EditError> {
    let doc = parse_doc(slide_xml, rels_part)?;
    let mut used_rids: HashSet<String> = HashSet::new();
    for n in doc.descendants() {
        for a in n.attributes() {
            if matches!(a.name(), "id" | "embed" | "link") && a.namespace().is_some() {
                used_rids.insert(a.value().to_string());
            }
        }
    }
    let rels = parse_rels(rels_xml, rels_part)?;
    let mut drop_ids: HashSet<String> = HashSet::new();
    for r in &rels {
        let keep_implicit = r.rel_type.ends_with("/slideLayout")
            || r.rel_type.ends_with("/notesSlide")
            || r.rel_type.ends_with("/comments")
            || r.rel_type.ends_with("/tags");
        if !keep_implicit && !used_rids.contains(&r.id) {
            drop_ids.insert(r.id.clone());
        }
    }
    if drop_ids.is_empty() {
        return Ok(rels_xml.to_string());
    }
    Ok(rewrite_pres_rels(rels_xml, &drop_ids, &[])?)
}

/// `EditOp::UpdateNotes` — updates existing speaker notes or creates valid `notesSlide` + `notesMaster` + dedicated `theme2.xml`.
pub(crate) fn apply_update_notes(
    draft: &mut OpcDraft,
    op_index: usize,
    slide_index: usize,
    text: &str,
    mode: NotesUpdateMode,
    counters: &mut EditCounters,
) -> Result<OperationOutcome, EditError> {
    let slide_part = slide_part_at(draft, op_index, slide_index)?;
    let srels_part = rels_path_for_part(&slide_part);
    let srels_xml = if draft.has_part(&srels_part) {
        draft.read_xml(&srels_part)?
    } else {
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"/>"#.to_string()
    };
    let srels = parse_rels(&srels_xml, &srels_part)?;

    let existing_notes = srels.iter().find_map(|r| {
        if !r.external && r.rel_type.ends_with("/notesSlide") {
            resolve_opc_target(&slide_part, &r.target).ok()
        } else {
            None
        }
    });

    if let Some(notes_part) = existing_notes
        && draft.has_part(&notes_part)
    {
        let nxml = draft.read_xml(&notes_part)?;
        let ndoc = parse_doc(&nxml, &notes_part)?;
        if let Some(body_sp) = ndoc.descendants().find(|n| {
            n.tag_name().name() == "sp"
                && n.descendants()
                    .any(|d| d.tag_name().name() == "ph" && d.attribute("type") == Some("body"))
        }) && let Some(tx_body) = body_sp.children().find(|n| n.tag_name().name() == "txBody")
        {
            let final_text = match mode {
                NotesUpdateMode::Replace => text.to_string(),
                NotesUpdateMode::Append => {
                    let existing = collect_paragraphs_text(tx_body);
                    if existing.trim().is_empty() {
                        text.to_string()
                    } else {
                        format!("{existing}\n{text}")
                    }
                }
            };
            let paras = text_to_para_patches(&final_text);
            let mut no_rels = None;
            let mut dirty = false;
            let new_tx = rebuild_tx_body_preserving_style(
                &nxml,
                tx_body,
                &paras,
                true,
                &mut no_rels,
                &mut dirty,
                op_index,
            )?;
            let patched = apply_splices(&nxml, vec![(tx_body.range(), new_tx)], &notes_part)?;
            draft.put(&notes_part, patched.into_bytes());
        } else {
            let fresh = render_notes_xml_for_edit(text, "en-US")?;
            draft.put(&notes_part, fresh);
        }
    } else {
        // Synthesize notesMaster (with dedicated theme2.xml to avoid PowerPoint 0x80070570) if absent.
        let all_parts = draft.all_parts();
        let notes_master_part = ensure_notes_master(draft, &all_parts)?;
        let next_n = max_numbered_part(&all_parts, "ppt/notesSlides/notesSlide", ".xml") + 1;
        let notes_file = format!("notesSlide{next_n}.xml");
        let notes_part = format!("ppt/notesSlides/{notes_file}");
        let notes_rels_part = format!("ppt/notesSlides/_rels/{notes_file}.rels");

        let notes_bytes = render_notes_xml_for_edit(text, "en-US")?;
        draft.put(&notes_part, notes_bytes);

        let nm_rel = format!(
            "../{}",
            notes_master_part
                .strip_prefix("ppt/")
                .unwrap_or(&notes_master_part)
        );
        let sld_rel = format!(
            "../{}",
            slide_part.strip_prefix("ppt/").unwrap_or(&slide_part)
        );
        let nrels = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="{REL_NOTES_MASTER}" Target="{nm_rel}"/><Relationship Id="rId2" Type="{REL_SLIDE}" Target="{sld_rel}"/></Relationships>"#
        );
        draft.put(notes_rels_part, nrels.into_bytes());

        // Link slide -> notesSlide.
        let mut rb = SlideRelBuilder::from_existing_xml(&srels_xml)?;
        rb.add(REL_NOTES, format!("../notesSlides/{notes_file}"), false);
        draft.put(srels_part, rb.to_xml()?);

        // Register notesSlide in [Content_Types].xml.
        let ct_xml = draft.read_xml("[Content_Types].xml")?;
        let patched_ct = add_content_type_overrides(
            &ct_xml,
            &[(format!("/{notes_part}"), CT_NOTES.to_string())],
        )?;
        draft.put("[Content_Types].xml", patched_ct.into_bytes());
    }

    counters.notes_updated += 1;
    counters.mark_slide(&slide_part);
    Ok(OperationOutcome {
        op_index,
        op: "update_notes".to_string(),
        slide_index,
        slide_part: Some(slide_part),
        shape_ids: Vec::new(),
        summary: format!("updated speaker notes on slide {}", slide_index + 1),
    })
}

pub(crate) fn ensure_notes_master(
    draft: &mut OpcDraft,
    all_parts: &[String],
) -> Result<String, EditError> {
    if let Some(existing) = all_parts
        .iter()
        .find(|p| p.starts_with("ppt/notesMasters/notesMaster") && p.ends_with(".xml"))
    {
        return Ok(existing.clone());
    }

    // Allocate a dedicated theme part (theme2.xml, etc.) so PowerPoint never rejects shared theme1.xml.
    let mut tidx = 2u32;
    let theme_part = loop {
        let cand = format!("ppt/theme/theme{tidx}.xml");
        if !draft.has_part(&cand) {
            break cand;
        }
        tidx += 1;
    };
    let theme_bytes = if let Some(src_t) = all_parts
        .iter()
        .find(|p| p.starts_with("ppt/theme/theme") && p.ends_with(".xml"))
    {
        draft.read_bytes(src_t)?
    } else {
        let cur_bytes = draft.serialize()?;
        let loaded = read_pptx_bytes(&cur_bytes, None)?;
        minimal_theme_xml_for_edit(&loaded.resolved).into_bytes()
    };
    draft.put(&theme_part, theme_bytes);

    let nm_part = "ppt/notesMasters/notesMaster1.xml".to_string();
    let nm_rels_part = "ppt/notesMasters/_rels/notesMaster1.xml.rels".to_string();
    draft.put(&nm_part, minimal_notes_master_xml_for_edit().into_bytes());
    let theme_rel = format!(
        "../{}",
        theme_part.strip_prefix("ppt/").unwrap_or(&theme_part)
    );
    let nm_rels = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="{REL_THEME}" Target="{theme_rel}"/></Relationships>"#
    );
    draft.put(nm_rels_part, nm_rels.into_bytes());

    // Register notesMaster in presentation.xml.rels, presentation.xml, and [Content_Types].xml.
    let pres_rels_xml = draft.read_xml("ppt/_rels/presentation.xml.rels")?;
    let (max_rid, _) = inspect_presentation_rels(&pres_rels_xml)?;
    let nm_rid = format!("rId{}", max_rid + 1);
    let patched_prels = rewrite_pres_rels(
        &pres_rels_xml,
        &HashSet::new(),
        &[(
            nm_rid.clone(),
            REL_NOTES_MASTER.to_string(),
            "notesMasters/notesMaster1.xml".to_string(),
        )],
    )?;
    draft.put(
        "ppt/_rels/presentation.xml.rels",
        patched_prels.into_bytes(),
    );

    let pres_xml = draft.read_xml("ppt/presentation.xml")?;
    let patched_pres = insert_notes_master_id_lst(&pres_xml, &nm_rid);
    draft.put("ppt/presentation.xml", patched_pres.into_bytes());

    let ct_xml = draft.read_xml("[Content_Types].xml")?;
    let patched_ct = add_content_type_overrides(
        &ct_xml,
        &[
            (format!("/{nm_part}"), CT_NOTES_MASTER.to_string()),
            (format!("/{theme_part}"), CT_THEME.to_string()),
        ],
    )?;
    draft.put("[Content_Types].xml", patched_ct.into_bytes());

    Ok(nm_part)
}

fn insert_notes_master_id_lst(pres_xml: &str, nm_rid: &str) -> String {
    if pres_xml.contains("notesMasterIdLst") {
        return pres_xml.to_string();
    }
    let frag =
        format!(r#"<p:notesMasterIdLst><p:notesMasterId r:id="{nm_rid}"/></p:notesMasterIdLst>"#);
    if let Some(pos) = pres_xml.find("</p:sldMasterIdLst>") {
        let insert_at = pos + "</p:sldMasterIdLst>".len();
        let mut out = String::with_capacity(pres_xml.len() + frag.len());
        out.push_str(&pres_xml[..insert_at]);
        out.push_str(&frag);
        out.push_str(&pres_xml[insert_at..]);
        out
    } else if let Some(pos) = pres_xml.find("<p:sldIdLst") {
        let mut out = String::with_capacity(pres_xml.len() + frag.len());
        out.push_str(&pres_xml[..pos]);
        out.push_str(&frag);
        out.push_str(&pres_xml[pos..]);
        out
    } else {
        pres_xml.to_string()
    }
}
