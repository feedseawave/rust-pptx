mod common;

use rust_pptx::critique::{
    ClipBoundary, IssueDetail, SlideEdge, critique_deck, critique_json_schema,
    layout_ir_json_schema, rect_union_area,
};
use rust_pptx::export_pptx::{ExportOptions, export_pptx_to_bytes};
use rust_pptx::ir::{
    Anchor, BoxStyle, BulletItem, BulletMarker, Canvas, ContainerLayout, Deck, DeckConstraints,
    DeckMeta, DecorRole, DecorShape, Dim, Edges, Fill, HexColor, LineSpacingMode, Node,
    NodeConstraints, NodeKind, Placement, Rect, Slide, TextRole, TextStyleOverride, Theme,
};
use rust_pptx::layout::layout_deck;
use rust_pptx::measure::{ApproximateMeasurer, CosmicMeasurer, FontConfig};
use rust_pptx::ooxml_ops::validate_pptx_bytes;
use rust_pptx::patch::{PatchOp, apply_patches};
use rust_pptx::pipeline::{LoopOptions, run_pipeline};
use rust_pptx::render_png::{RenderOptions, render_slide_png};
use std::fs;
use std::io::{Cursor, Read, Write};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

fn sample_deck() -> Deck {
    let raw = include_str!("../examples/sample_deck.json");
    serde_json::from_str(raw).expect("sample_deck.json must deserialize cleanly")
}

fn empty_deck(nodes: Vec<Node>) -> Deck {
    Deck {
        schema_version: "0.2.0".to_string(),
        meta: DeckMeta::default(),
        canvas: Canvas::widescreen_16_9(),
        theme: Theme::default(),
        constraints: DeckConstraints::default(),
        line_spacing_mode: LineSpacingMode::ExactPt,
        slides: vec![Slide {
            id: "s1".to_string(),
            title: Some("Test".to_string()),
            background: None,
            pattern: None,
            safe_margin: None,
            layout_name: None,
            layout: ContainerLayout::default(),
            nodes,
            connectors: Vec::new(),
            notes: None,
            footer: None,
            show_slide_number: false,
            transition: None,
            hidden: false,
        }],
    }
}

#[test]
fn sample_deck_detects_overflow_on_slide_two() {
    let deck = sample_deck();
    let mut measurer = ApproximateMeasurer::new();
    let resolved = layout_deck(&deck, &mut measurer).expect("layout succeeds");
    let report = critique_deck(&deck, &resolved);

    assert_eq!(report.summary.total_slides, 2);
    assert_eq!(
        report.slide_metrics[0].error_count, 0,
        "slide 1 should have 0 errors"
    );
    assert!(
        !report.summary.passed,
        "slide 2 should fail critique due to overflow"
    );

    let overflow = report.issues.iter().find_map(|i| match &i.detail {
        IssueDetail::TextOverflow { overflow_pt, .. }
            if i.slide_id == "slide-02-overflow" && i.node_id.as_deref() == Some("s2-ov-list") =>
        {
            Some(*overflow_pt)
        }
        _ => None,
    });
    assert!(
        overflow.is_some_and(|v| v > 20.0),
        "expected significant TEXT_OVERFLOW on s2-ov-list, got {overflow:?}"
    );

    // Spilled-text visual overlap with s2-tiny-footnote must also be flagged as caused_by_overflow.
    assert!(report.issues.iter().any(|i| matches!(
        &i.detail,
        IssueDetail::ElementOverlap { caused_by_overflow: true, .. }
            if i.slide_id == "slide-02-overflow"
    )));

    assert!(report.issues.iter().any(|i| matches!(
        &i.detail,
        IssueDetail::LowContrast { ratio, .. } if *ratio < 2.0 && i.node_id.as_deref() == Some("s2-low-contrast-pill")
    )));
    assert!(report.issues.iter().any(|i| matches!(
        &i.detail,
        IssueDetail::FontTooSmall { actual_pt, min_pt, .. }
            if (*actual_pt - 8.0).abs() < 0.01 && (*min_pt - 10.0).abs() < 0.01
    )));
}

#[test]
fn all_six_critique_rules_trigger_with_expected_fields() {
    let deck = empty_deck(vec![
        Node {
            id: "bg-strip".into(),
            z_index: -10,
            placement: Placement::Absolute {
                anchor: Anchor::Slide,
                x_pt: 0.0,
                y_pt: 0.0,
            },
            width: Dim::Pt(960.0),
            height: Dim::Pt(20.0),
            flex_grow: 0.0,
            flex_shrink: 1.0,
            margin: Edges::default(),
            style: BoxStyle {
                fill: Some(Fill::from("#1E293B")),
                ..Default::default()
            },
            constraints: NodeConstraints {
                bleed: true,
                allow_overlap: true,
                ..Default::default()
            },
            kind: NodeKind::Decor {
                role: DecorRole::Background,
                shape: DecorShape::Rect,
                label: None,
                text_style: None,
                svg_path: None,
            },
        },
        Node {
            id: "box-a".into(),
            z_index: 1,
            placement: Placement::Absolute {
                anchor: Anchor::Slide,
                x_pt: 100.0,
                y_pt: 100.0,
            },
            width: Dim::Pt(100.0),
            height: Dim::Pt(80.0),
            flex_grow: 0.0,
            flex_shrink: 1.0,
            margin: Edges::default(),
            style: BoxStyle {
                fill: Some(Fill::from("#FFFFFF")),
                ..Default::default()
            },
            constraints: NodeConstraints::default(),
            kind: NodeKind::Body {
                text: "Low contrast tiny".into(),
                runs: Vec::new(),
                role: TextRole::Body,
                text_style: Some(TextStyleOverride {
                    size_pt: Some(9.0),
                    color: Some(HexColor::from("#E2E8F0")),
                    ..Default::default()
                }),
            },
        },
        Node {
            id: "box-b".into(),
            z_index: 2,
            placement: Placement::Absolute {
                anchor: Anchor::Slide,
                x_pt: 150.0,
                y_pt: 140.0,
            },
            width: Dim::Pt(100.0),
            height: Dim::Pt(80.0),
            flex_grow: 0.0,
            flex_shrink: 1.0,
            margin: Edges::default(),
            style: BoxStyle {
                fill: Some(Fill::from("#DBEAFE")),
                ..Default::default()
            },
            constraints: NodeConstraints::default(),
            kind: NodeKind::Decor {
                role: DecorRole::Accent,
                shape: DecorShape::Rect,
                label: None,
                text_style: None,
                svg_path: None,
            },
        },
        Node {
            id: "clipped".into(),
            z_index: 3,
            placement: Placement::Absolute {
                anchor: Anchor::Slide,
                x_pt: 890.0,
                y_pt: 250.0,
            },
            width: Dim::Pt(100.0),
            height: Dim::Pt(40.0),
            flex_grow: 0.0,
            flex_shrink: 1.0,
            margin: Edges::default(),
            style: BoxStyle {
                fill: Some(Fill::from("#2563EB")),
                ..Default::default()
            },
            constraints: NodeConstraints::default(),
            kind: NodeKind::Decor {
                role: DecorRole::Accent,
                shape: DecorShape::Rect,
                label: None,
                text_style: None,
                svg_path: None,
            },
        },
        Node {
            id: "dense".into(),
            z_index: 0,
            placement: Placement::Absolute {
                anchor: Anchor::SafeArea,
                x_pt: 0.0,
                y_pt: 0.0,
            },
            width: Dim::Pt(820.0),
            height: Dim::Pt(420.0),
            flex_grow: 0.0,
            flex_shrink: 1.0,
            margin: Edges::default(),
            style: BoxStyle::default(),
            constraints: NodeConstraints {
                allow_overlap: true,
                ..Default::default()
            },
            kind: NodeKind::ChartSlot {
                title: "Dense".into(),
                chart_kind: rust_pptx::ir::ChartKind::Bar,
                data_ref: "d".into(),
                data: None,
                caption: None,
                preview_svg: None,
            },
        },
    ]);

    let mut measurer = ApproximateMeasurer::new();
    let resolved = layout_deck(&deck, &mut measurer).unwrap();
    let report = critique_deck(&deck, &resolved);

    assert!(
        !report
            .issues
            .iter()
            .any(|i| i.node_id.as_deref() == Some("bg-strip"))
    );

    assert!(report.issues.iter().any(|i| matches!(
        &i.detail,
        IssueDetail::ElementOverlap { pair, overlap_area_pt2, caused_by_overflow: false, .. }
            if pair == &["box-a".to_string(), "box-b".to_string()]
                && (*overlap_area_pt2 - 2000.0).abs() < 1.0
    )));

    assert!(report.issues.iter().any(|i| matches!(
        &i.detail,
        IssueDetail::ClippedSlide {
            edge: SlideEdge::Right,
            clip_pt,
            boundary: ClipBoundary::Canvas,
        } if i.node_id.as_deref() == Some("clipped") && (*clip_pt - 30.0).abs() < 0.5
    )));

    assert!(report.issues.iter().any(|i| matches!(
        &i.detail,
        IssueDetail::FontTooSmall {
            actual_pt: 9.0,
            min_pt: 12.0,
            ..
        }
    )));
    assert!(report.issues.iter().any(|i| matches!(
        &i.detail,
        IssueDetail::LowContrast { fg, bg, ratio, .. } if fg == "#E2E8F0" && bg == "#FFFFFF" && *ratio < 2.0
    )));

    assert!(report.issues.iter().any(|i| matches!(
        &i.detail,
        IssueDetail::DensityTooHigh { coverage_pct, target_range, .. }
            if *coverage_pct > target_range[1] && *coverage_pct <= 100.0
    )));

    let area = rect_union_area(&[
        Rect::new(0.0, 0.0, 10.0, 10.0),
        Rect::new(5.0, 0.0, 10.0, 10.0),
    ]);
    assert!((area - 150.0).abs() < 1e-3);
}

#[test]
fn patch_loop_fixes_contrast_small_font_overlap_and_respects_locks() {
    let deck = empty_deck(vec![
        Node {
            id: "locked-list".into(),
            z_index: 0,
            placement: Placement::Absolute {
                anchor: Anchor::SafeArea,
                x_pt: 0.0,
                y_pt: 0.0,
            },
            width: Dim::Pt(200.0),
            height: Dim::Pt(30.0),
            flex_grow: 0.0,
            flex_shrink: 1.0,
            margin: Edges::default(),
            style: BoxStyle::default(),
            constraints: NodeConstraints {
                lock_size: true,
                lock_position: true,
                lock_text: true,
                min_font_pt: Some(12.0),
                clip_overflow: true,
                ..Default::default()
            },
            kind: NodeKind::BulletList {
                items: vec![
                    BulletItem::from("Very long line one that cannot possibly fit inside 30pt"),
                    BulletItem::from("Very long line two that cannot possibly fit inside 30pt"),
                ],
                marker: BulletMarker::Disc,
                item_gap_pt: 6.0,
                indent_pt: 14.0,
                text_style: Some(TextStyleOverride {
                    size_pt: Some(16.0),
                    color: Some(HexColor::from("#CBD5E1")),
                    ..Default::default()
                }),
            },
        },
        Node {
            id: "movable-box".into(),
            z_index: 1,
            placement: Placement::Absolute {
                anchor: Anchor::SafeArea,
                x_pt: 20.0,
                y_pt: 10.0,
            },
            width: Dim::Pt(120.0),
            height: Dim::Pt(40.0),
            flex_grow: 0.0,
            flex_shrink: 1.0,
            margin: Edges::default(),
            style: BoxStyle {
                fill: Some(Fill::from("#DBEAFE")),
                ..Default::default()
            },
            constraints: NodeConstraints::default(),
            kind: NodeKind::Decor {
                role: DecorRole::Accent,
                shape: DecorShape::Rect,
                label: None,
                text_style: None,
                svg_path: None,
            },
        },
    ]);

    assert!(
        apply_patches(
            &deck,
            &[PatchOp::SetHeight {
                slide_id: "s1".into(),
                node_id: "locked-list".into(),
                height: Dim::Pt(200.0),
            }]
        )
        .is_err()
    );

    assert!(
        apply_patches(
            &deck,
            &[PatchOp::SetPosition {
                slide_id: "s1".into(),
                node_id: "locked-list".into(),
                x_pt: 50.0,
                y_pt: 50.0,
            }]
        )
        .is_err()
    );

    assert!(
        apply_patches(
            &deck,
            &[PatchOp::SetBullets {
                slide_id: "s1".into(),
                node_id: "locked-list".into(),
                items: vec![BulletItem::from("short")],
            }]
        )
        .is_err()
    );

    let mut measurer = ApproximateMeasurer::new();
    let res = run_pipeline(
        deck,
        &mut measurer,
        &LoopOptions {
            auto_patch: true,
            max_iters: 6,
            stop_on_zero_errors: false,
        },
    )
    .unwrap();
    let locked = res.resolved.slides[0].find_node("locked-list").unwrap();
    assert!((locked.rect.height - 30.0).abs() < 0.01);
    assert!(locked.text_slots[0].style.size_pt >= 12.0);
    assert!(
        !res.report
            .issues
            .iter()
            .any(|i| matches!(i.detail, IssueDetail::LowContrast { .. }))
    );
    // MTV overlap solver must move `movable-box` clear of `locked-list`.
    assert!(
        !res.report
            .issues
            .iter()
            .any(|i| matches!(i.detail, IssueDetail::ElementOverlap { .. }))
    );
    // Overflow must remain reported because text and height are locked.
    assert!(
        res.report
            .issues
            .iter()
            .any(|i| matches!(i.detail, IssueDetail::TextOverflow { .. }))
    );
}

#[test]
fn pptx_export_exact_spc_pts_notes_master_and_template_cloning() {
    let deck = sample_deck();
    let mut measurer = ApproximateMeasurer::new();
    let resolved = layout_deck(&deck, &mut measurer).unwrap();

    let (bytes, rep) = export_pptx_to_bytes(&resolved, &ExportOptions::default()).unwrap();
    assert_eq!(rep.slide_count, 2);
    assert_eq!(rep.notes_written, 2, "both slides have speaker notes");
    assert!(!rep.used_template);

    let vrep = validate_pptx_bytes(&bytes).unwrap();
    assert!(vrep.valid, "validation errors: {:?}", vrep.errors);
    assert!(
        vrep.warnings.is_empty(),
        "validation warnings: {:?}",
        vrep.warnings
    );

    let mut z = ZipArchive::new(Cursor::new(&bytes)).unwrap();
    let mut s1_xml = String::new();
    z.by_name("ppt/slides/slide1.xml")
        .unwrap()
        .read_to_string(&mut s1_xml)
        .unwrap();
    assert!(s1_xml.contains("<a:noAutofit/>"));
    assert!(
        s1_xml.contains("<a:spcPts val="),
        "must default to exact spcPts line spacing"
    );
    assert!(
        !s1_xml.contains("<a:spcPct"),
        "must not emit spcPct in exact_pt mode"
    );
    assert!(s1_xml.contains("eaLnBrk=\"1\""));
    assert!(s1_xml.contains("<a:tbl>"));
    assert!(s1_xml.contains("<a:ea typeface="));
    // Verify z_index ordering: s1-left-bar (-10) < s1-title (0) < s1-badge (5).
    let p_bar = s1_xml.find("name=\"s1-left-bar\"").unwrap();
    let p_title = s1_xml.find("name=\"s1-title\"").unwrap();
    let p_badge = s1_xml.find("name=\"s1-badge\"").unwrap();
    assert!(p_bar < p_title && p_title < p_badge);

    // Verify bidirectional notesSlide relationships and synthesized notesMaster.
    assert!(z.by_name("ppt/notesMasters/notesMaster1.xml").is_ok());
    assert!(
        z.by_name("ppt/notesSlides/_rels/notesSlide1.xml.rels")
            .is_ok()
    );

    // Inject custom media + <p:extLst> marker into PPTX to simulate enterprise template.
    let mut tpl_cur = Cursor::new(Vec::new());
    {
        let mut tw = ZipWriter::new(&mut tpl_cur);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for i in 0..z.len() {
            let mut f = z.by_index(i).unwrap();
            let name = f.name().unwrap().into_owned();
            if name == "ppt/presentation.xml" {
                let mut xml = String::new();
                f.read_to_string(&mut xml).unwrap();
                let patched = xml.replace(
                    "</p:presentation>",
                    "<p:extLst><p:ext uri=\"{DEADBEEF}\"/></p:extLst></p:presentation>",
                );
                tw.start_file(&name, opts).unwrap();
                tw.write_all(patched.as_bytes()).unwrap();
            } else {
                tw.raw_copy_file(f).unwrap();
            }
        }
        tw.start_file("ppt/media/custom-brand-logo.bin", opts)
            .unwrap();
        tw.write_all(b"BRAND_LOGO_MAGIC_BYTES").unwrap();
        tw.finish().unwrap();
    }

    let tpl_path = std::env::temp_dir().join("rust_pptx_test_template.pptx");
    fs::write(&tpl_path, tpl_cur.into_inner()).unwrap();

    let single_slide_deck = empty_deck(vec![]);
    let single_resolved = layout_deck(&single_slide_deck, &mut measurer).unwrap();
    let (out_bytes, out_rep) = export_pptx_to_bytes(
        &single_resolved,
        &ExportOptions {
            template_pptx: Some(tpl_path.clone()),
            preserve_existing_slides: true,
            ..Default::default()
        },
    )
    .unwrap();
    let _ = fs::remove_file(&tpl_path);

    assert!(out_rep.used_template);
    assert_eq!(out_rep.slide_parts, vec!["ppt/slides/slide3.xml"]);

    let mut oz = ZipArchive::new(Cursor::new(out_bytes)).unwrap();
    let mut logo = Vec::new();
    oz.by_name("ppt/media/custom-brand-logo.bin")
        .unwrap()
        .read_to_end(&mut logo)
        .unwrap();
    assert_eq!(logo, b"BRAND_LOGO_MAGIC_BYTES");

    let mut pres = String::new();
    oz.by_name("ppt/presentation.xml")
        .unwrap()
        .read_to_string(&mut pres)
        .unwrap();
    assert!(
        pres.contains("{DEADBEEF}"),
        "template extLst must be preserved"
    );
    assert_eq!(pres.matches("<p:sldId ").count(), 3);
}

#[test]
fn schemas_contain_required_ir_and_critique_keys() {
    let ir = serde_json::to_string(&layout_ir_json_schema()).unwrap();
    for key in [
        "safe_margin",
        "z_index",
        "constraints",
        "chart_slot",
        "bullet_list",
        "decor",
        "image",
        "line_spacing_mode",
    ] {
        assert!(ir.contains(key), "Layout IR schema missing '{key}'");
    }

    let cr = serde_json::to_string(&critique_json_schema()).unwrap();
    for key in [
        "TEXT_OVERFLOW",
        "overflow_pt",
        "ELEMENT_OVERLAP",
        "overlap_area_pt2",
        "pair",
        "CLIPPED_SLIDE",
        "clip_pt",
        "edge",
        "FONT_TOO_SMALL",
        "actual_pt",
        "min_pt",
        "LOW_CONTRAST",
        "ratio",
        "DENSITY_TOO_HIGH",
        "coverage_pct",
        "target_range",
    ] {
        assert!(cr.contains(key), "Critique schema missing '{key}'");
    }
}

#[test]
fn cosmic_measurer_and_png_preview_smoke_with_mounted_fonts() {
    let existing = common::discover_basic_font_paths();
    if existing.is_empty() {
        return;
    }

    let mut measurer = CosmicMeasurer::new(FontConfig {
        font_dirs: existing,
        allow_system_fonts: false,
        locale: "zh-CN".into(),
        ..Default::default()
    })
    .expect("mounted fonts load");

    let deck = sample_deck();
    let resolved = layout_deck(&deck, &mut measurer).unwrap();
    assert!(!resolved.effective_fonts.is_empty());

    let report = critique_deck(&deck, &resolved);
    let s2_issues: Vec<_> = report
        .issues
        .iter()
        .filter(|i| i.slide_id == "slide-02-overflow")
        .collect();
    let png = render_slide_png(
        &resolved.slides[1],
        &resolved.canvas,
        &resolved.theme,
        &mut measurer,
        Some(&s2_issues),
        &RenderOptions {
            scale: 1.0,
            draw_safe_margin: true,
            draw_critique_overlay: true,
            fast_png: true,
            quantize_png: false,
        },
    )
    .unwrap();
    assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
}
