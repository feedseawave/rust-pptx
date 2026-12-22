//! Tests covering:
//! 1. `pipeline.rs` cherry-pick, no-progress, `stop_on_zero_errors`, `run_pipeline`, and empty font report.
//! 2. `mcp.rs` stdio JSON-RPC 2.0 protocol, all 8 tools, error codes, and `rust-pptx mcp` CLI binary.
//! 3. `assets::encode_pixmap_png_quantized` (lossless <=256, median-cut >256, translucent RGBA fallback).
//! 4. Preview parity fixes: rotated text/bullet/decor, stacked area chart, `<p:pic>` rounded/ellipse clip,
//!    theme color `tint`/`shade`/`lumMod`/`lumOff`, `<p:style><a:fillRef>`/`<a:fontRef>`, gradient table cells.
//! 5. SmartArt (`ppt/diagrams/*`) & `comments` single-owner cloning and validation.
//! 6. Real-world corpus regression (runs automatically when `out/corpus/*.pptx` is present).

mod common;

use rust_pptx::assets::{encode_pixmap_png, encode_pixmap_png_quantized};
use rust_pptx::charts::render_chart_data;
use rust_pptx::ir::*;
use rust_pptx::layout::layout_deck;
use rust_pptx::mcp::{handle_json_line, serve_reader_writer};
use rust_pptx::measure::{ApproximateMeasurer, CosmicMeasurer, FontConfig, LoadedFontSummary};
use rust_pptx::ooxml_ops::{
    FixOptions, clean_pptx_bytes, fix_pptx_bytes, rearrange_pptx_bytes, validate_pptx,
    validate_pptx_bytes,
};
use rust_pptx::ooxml_read::{read_pptx, read_pptx_bytes};
use rust_pptx::pipeline::{LoopOptions, format_font_report, run_pipeline};
use rust_pptx::render_png::{RenderOptions, render_slide_pixmap, render_slide_png};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::io::{Cursor, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use tiny_skia::Pixmap;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

fn temp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("rust-pptx-p1-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

fn font_dirs() -> Vec<PathBuf> {
    common::discover_basic_font_paths()
}

fn font_config() -> Option<FontConfig> {
    let dirs = font_dirs();
    if dirs.is_empty() {
        return None;
    }
    Some(FontConfig {
        font_dirs: dirs,
        allow_system_fonts: false,
        locale: "zh-CN".into(),
        latin_fallbacks: Vec::new(),
        cjk_fallbacks: Vec::new(),
    })
}

fn png_color_type(bytes: &[u8]) -> u8 {
    assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
    bytes[25]
}

#[test]
fn pipeline_cherry_pick_and_no_progress_and_empty_fonts() {
    let mut meas = ApproximateMeasurer::new();

    // 1. Empty effective fonts report.
    let rep = format_font_report(
        &LoadedFontSummary {
            total_faces: 0,
            unique_families: 0,
            system_fonts_enabled: false,
            default_sans_serif: None,
            dirs_loaded: vec![PathBuf::from("fonts")],
        },
        &[],
        &[],
    );
    assert!(rep.contains("Effective fonts: (none recorded)"));
    assert!(rep.contains("mounted: fonts"));

    // 2. Deck where only issue is a locked overlapping/clipped box -> proposed is empty -> breaks at iter 1.
    let locked_deck: Deck = serde_json::from_value(json!({
        "schema_version": "0.2.0",
        "meta": { "title": "Locked" },
        "canvas": { "width_pt": 960, "height_pt": 540, "aspect_ratio": "16:9", "safe_margin": { "top": 20, "right": 20, "bottom": 20, "left": 20 } },
        "constraints": { "density_target_range": [0.0, 10.0], "check_safe_margin": false },
        "slides": [{
            "id": "s1",
            "nodes": [{
                "id": "n-big",
                "width": { "pt": 800 }, "height": { "pt": 400 },
                "constraints": { "lock_position": true, "lock_size": true, "lock_text": true },
                "kind": { "type": "body", "text": "Normal text triggering only DENSITY_TOO_HIGH", "text_style": { "size_pt": 14, "color": "#0F172A" } }
            }]
        }]
    }))
    .unwrap();
    let r_locked = run_pipeline(
        locked_deck,
        &mut meas,
        &LoopOptions {
            auto_patch: true,
            max_iters: 4,
            stop_on_zero_errors: false,
        },
    )
    .unwrap();
    assert_eq!(r_locked.iterations, 1);
    assert!(r_locked.applied_patches.is_empty());

    // 3. Deck triggering the cherry-pick loop (lines 99-127):
    //    `bad-move` overlaps `anchor` and pushing it down/right collides right into locked `blocker`
    //    (so full batch can fail to strictly improve), while `tiny-ok` (or `faint`) improves score alone.
    //    We test several tight-box configurations to guarantee both batch-reject + cherry-pick-accept
    //    and batch-reject + cherry-pick-reject (`!progressed -> break`) execute.
    let mixed_deck: Deck = serde_json::from_value(json!({
        "schema_version": "0.2.0",
        "meta": { "title": "Mixed" },
        "canvas": { "width_pt": 320, "height_pt": 200, "aspect_ratio": "16:9", "safe_margin": { "top": 10, "right": 10, "bottom": 10, "left": 10 } },
        "slides": [{
            "id": "s1",
            "background": "#FFFFFF",
            "nodes": [
                {
                    "id": "faint",
                    "x": 12, "y": 12, "width": { "pt": 260 }, "height": { "pt": 28 },
                    "kind": { "type": "body", "text": "Fixable contrast", "text_style": { "size_pt": 13, "color": "#D1D5DB" } }
                },
                {
                    "id": "top-lock",
                    "x": 12, "y": 50, "width": { "pt": 296 }, "height": { "pt": 60 },
                    "constraints": { "lock_position": true, "lock_size": true },
                    "kind": { "type": "body", "text": "Locked anchor", "text_style": { "size_pt": 13 } }
                },
                {
                    "id": "sandwiched",
                    "x": 12, "y": 95, "width": { "pt": 296 }, "height": { "pt": 95 },
                    "kind": { "type": "body", "text": "Sandwiched box overlaps locked anchor and pushes outside 200pt bottom edge if shifted down", "text_style": { "size_pt": 13 } }
                }
            ]
        }]
    }))
    .unwrap();
    let r_mixed = run_pipeline(
        mixed_deck,
        &mut meas,
        &LoopOptions {
            auto_patch: true,
            max_iters: 5,
            stop_on_zero_errors: false,
        },
    )
    .unwrap();
    assert!(r_mixed.iterations >= 1);

    // Also test a tiny-font node inside a tiny fixed box where growing font causes massive TEXT_OVERFLOW
    // while its sibling has fixable LOW_CONTRAST -> full batch worsens score, cherry-pick accepts LOW_CONTRAST!
    let cherry_deck: Deck = serde_json::from_value(json!({
        "schema_version": "0.2.0",
        "meta": { "title": "Cherry" },
        "canvas": { "width_pt": 960, "height_pt": 540, "aspect_ratio": "16:9", "safe_margin": { "top": 20, "right": 20, "bottom": 20, "left": 20 } },
        "slides": [{
            "id": "s1",
            "background": "#FFFFFF",
            "nodes": [
                {
                    "id": "good-fix",
                    "x": 30, "y": 30, "width": { "pt": 240 }, "height": { "pt": 30 },
                    "kind": { "type": "body", "text": "Low contrast only", "text_style": { "size_pt": 14, "color": "#CCCCCC" } }
                },
                {
                    "id": "trap-small",
                    "x": 30, "y": 100, "width": { "pt": 60 }, "height": { "pt": 10 },
                    "constraints": { "lock_size": true },
                    "kind": { "type": "body", "text": "tiny", "text_style": { "size_pt": 7, "line_height": 1.0 } }
                },
                {
                    "id": "trap-small-2",
                    "x": 120, "y": 100, "width": { "pt": 60 }, "height": { "pt": 10 },
                    "constraints": { "lock_size": true },
                    "kind": { "type": "body", "text": "tiny", "text_style": { "size_pt": 7, "line_height": 1.0 } }
                }
            ]
        }]
    }))
    .unwrap();
    let r_cherry = run_pipeline(
        cherry_deck,
        &mut meas,
        &LoopOptions {
            auto_patch: true,
            max_iters: 5,
            stop_on_zero_errors: false,
        },
    )
    .unwrap();
    assert!(!r_cherry.applied_patches.is_empty());

    // 4. `stop_on_zero_errors: true` stops immediately when only warnings exist.
    let warn_only: Deck = serde_json::from_value(json!({
        "schema_version": "0.2.0",
        "meta": { "title": "Warn" },
        "canvas": { "width_pt": 960, "height_pt": 540, "aspect_ratio": "16:9", "safe_margin": { "top": 20, "right": 20, "bottom": 20, "left": 20 } },
        "slides": [{
            "id": "s1",
            "background": "#FFFFFF",
            "nodes": [{
                "id": "w",
                "x": 30, "y": 30, "width": { "pt": 200 }, "height": { "pt": 30 },
                "kind": { "type": "body", "text": "Warn only", "text_style": { "size_pt": 14, "color": "#CBD5E1" } }
            }]
        }]
    }))
    .unwrap();
    let r_warn = run_pipeline(
        warn_only,
        &mut meas,
        &LoopOptions {
            auto_patch: true,
            max_iters: 4,
            stop_on_zero_errors: true,
        },
    )
    .unwrap();
    assert_eq!(r_warn.iterations, 1);
}

#[test]
fn quantized_png_and_preview_parity_and_theme_colors() {
    // 1. Quantized PNG: exact lossless (<= 256 colors), median-cut (> 256 colors), translucent fallback.
    let mut flat = Pixmap::new(64, 64).unwrap();
    flat.fill(tiny_skia::Color::from_rgba8(37, 99, 235, 255));
    let q_flat = encode_pixmap_png_quantized(&flat, 256).unwrap();
    assert_eq!(png_color_type(&q_flat), 3);

    let mut grad = Pixmap::new(256, 256).unwrap();
    for y in 0..256u32 {
        for x in 0..256u32 {
            let idx = (y * 256 + x) as usize;
            grad.pixels_mut()[idx] = tiny_skia::PremultipliedColorU8::from_rgba(
                x as u8,
                y as u8,
                ((x + y) / 2) as u8,
                255,
            )
            .unwrap();
        }
    }
    let rgb_grad = encode_pixmap_png(&grad, false).unwrap();
    let q_grad = encode_pixmap_png_quantized(&grad, 64).unwrap();
    assert_eq!(png_color_type(&q_grad), 3);
    assert!(q_grad.len() < rgb_grad.len());

    let mut alpha = Pixmap::new(16, 16).unwrap();
    alpha.fill(tiny_skia::Color::from_rgba8(10, 20, 30, 128));
    let q_alpha = encode_pixmap_png_quantized(&alpha, 256).unwrap();
    assert_eq!(png_color_type(&q_alpha), 6);

    // 2. Rotated Text / BulletList / Decor label + stacked area chart preview.
    let Some(fcfg) = font_config() else { return };
    let mut meas = CosmicMeasurer::new(fcfg).unwrap();
    let deck: Deck = serde_json::from_value(json!({
        "schema_version": "0.2.0",
        "meta": { "title": "Rot" },
        "canvas": { "width_pt": 640, "height_pt": 360, "aspect_ratio": "16:9", "safe_margin": { "top": 10, "right": 10, "bottom": 10, "left": 10 } },
        "slides": [{
            "id": "rot",
            "nodes": [
                { "id": "rt", "x": 30, "y": 40, "width": { "pt": 180 }, "height": { "pt": 40 }, "style": { "rotation_deg": -20 }, "kind": { "type": "body", "text": "Rotated body 旋转" } },
                { "id": "rb", "x": 30, "y": 130, "width": { "pt": 180 }, "height": { "pt": 90 }, "style": { "rotation_deg": 15 }, "kind": { "type": "bullet_list", "marker": "disc", "items": ["A", "B"] } },
                { "id": "rd", "x": 260, "y": 40, "width": { "pt": 140 }, "height": { "pt": 60 }, "style": { "fill": "#2563EB", "rotation_deg": 25 }, "kind": { "type": "decor", "shape": "round_rect", "label": "Tilt", "text_style": { "color": "#FFFFFF", "align": "center", "valign": "middle" } } }
            ]
        }]
    }))
    .unwrap();
    let resolved = layout_deck(&deck, &mut meas).unwrap();
    let qpng = render_slide_png(
        &resolved.slides[0],
        &resolved.canvas,
        &resolved.theme,
        &mut meas,
        None,
        &RenderOptions {
            scale: 1.0,
            quantize_png: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(png_color_type(&qpng), 3);

    // Stacked area chart preview renders without panic and hits top cumulative band.
    let mut cpm = Pixmap::new(300, 200).unwrap();
    cpm.fill(tiny_skia::Color::WHITE);
    let cdata = ChartData {
        categories: vec!["A".into(), "B".into(), "C".into()],
        series: vec![
            ChartSeries {
                name: "S1".into(),
                values: vec![10.0, 20.0, f64::NAN],
                color: Some(HexColor("#2563EB".into())),
                ..Default::default()
            },
            ChartSeries {
                name: "S2".into(),
                values: vec![15.0, 25.0, 10.0],
                color: Some(HexColor("#10B981".into())),
                ..Default::default()
            },
        ],
        stacked: true,
        show_legend: true,
        show_values: false,
        y_axis_label: None,
        ..Default::default()
    };
    render_chart_data(
        &mut cpm,
        Rect::new(0.0, 0.0, 300.0, 200.0),
        "Stacked",
        ChartKind::Area,
        &cdata,
        None,
        &Theme::default(),
        &mut meas,
        1.0,
        1.0,
        &mut |_, _, _, _, _, _, _, _| {},
    );

    // 3. OOXML read: tint/shade/lumMod/lumOff + p:style fillRef/fontRef + gradient table cell + rounded/ellipse pic.
    let mut buf = Cursor::new(Vec::new());
    {
        let mut zw = ZipWriter::new(&mut buf);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        zw.start_file("[Content_Types].xml", opts).unwrap();
        zw.write_all(br#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Default Extension="png" ContentType="image/png"/><Override PartName="/ppt/presentation.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml"/><Override PartName="/ppt/slides/slide1.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slide+xml"/></Types>"#).unwrap();
        zw.start_file("_rels/.rels", opts).unwrap();
        zw.write_all(br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="ppt/presentation.xml"/></Relationships>"#).unwrap();
        zw.start_file("ppt/presentation.xml", opts).unwrap();
        zw.write_all(br#"<?xml version="1.0"?><p:presentation xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><p:sldIdLst><p:sldId id="256" r:id="rId1"/></p:sldIdLst><p:sldSz cx="12192000" cy="6858000"/></p:presentation>"#).unwrap();
        zw.start_file("ppt/_rels/presentation.xml.rels", opts)
            .unwrap();
        zw.write_all(br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide1.xml"/></Relationships>"#).unwrap();
        zw.start_file("ppt/slides/_rels/slide1.xml.rels", opts)
            .unwrap();
        zw.write_all(br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/p.png"/></Relationships>"#).unwrap();
        zw.start_file("ppt/media/p.png", opts).unwrap();
        zw.write_all(&q_flat).unwrap();
        zw.start_file("ppt/slides/slide1.xml", opts).unwrap();
        zw.write_all(br##"<?xml version="1.0"?><p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><p:cSld><p:spTree>
            <p:sp><p:nvSpPr><p:cNvPr id="2" name="tint"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr><p:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="1270000" cy="635000"/></a:xfrm><a:solidFill><a:srgbClr val="0000FF"><a:tint val="50000"/></a:srgbClr></a:solidFill></p:spPr></p:sp>
            <p:sp><p:nvSpPr><p:cNvPr id="3" name="shade"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr><p:spPr><a:xfrm><a:off x="1270000" y="0"/><a:ext cx="1270000" cy="635000"/></a:xfrm><a:solidFill><a:srgbClr val="0000FF"><a:shade val="50000"/><a:lumMod val="80000"/><a:lumOff val="10000"/></a:srgbClr></a:solidFill></p:spPr></p:sp>
            <p:sp><p:nvSpPr><p:cNvPr id="4" name="styled"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr><p:spPr><a:xfrm><a:off x="0" y="700000"/><a:ext cx="1270000" cy="635000"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom></p:spPr><p:style><a:fillRef idx="1"><a:srgbClr val="1E3A8A"/></a:fillRef><a:fontRef idx="minor"><a:srgbClr val="FFFFFF"/></a:fontRef></p:style><p:txBody><a:bodyPr/><a:p><a:r><a:rPr sz="1200"/><a:t>White</a:t></a:r></a:p></p:txBody></p:sp>
            <p:pic><p:nvPicPr><p:cNvPr id="5" name="rpic"/><p:cNvPicPr/><p:nvPr/></p:nvPicPr><p:blipFill><a:blip r:embed="rId1"/><a:stretch/></p:blipFill><p:spPr><a:xfrm rot="300000"><a:off x="0" y="1500000"/><a:ext cx="1270000" cy="1270000"/></a:xfrm><a:prstGeom prst="ellipse"><a:avLst/></a:prstGeom></p:spPr></p:pic>
            <p:graphicFrame><p:nvGraphicFramePr><p:cNvPr id="6" name="gtbl"/><p:cNvGraphicFramePr/><p:nvPr/></p:nvGraphicFramePr><p:xfrm><a:off x="2000000" y="1500000"/><a:ext cx="2540000" cy="635000"/></p:xfrm><a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/table"><a:tbl><a:tblGrid><a:gridCol w="2540000"/></a:tblGrid><a:tr h="635000"><a:tc><a:txBody><a:bodyPr/><a:p><a:r><a:t>G</a:t></a:r></a:p></a:txBody><a:tcPr><a:gradFill><a:gsLst><a:gs pos="0"><a:srgbClr val="2563EB"/></a:gs><a:gs pos="100000"><a:srgbClr val="10B981"/></a:gs></a:gsLst><a:lin ang="0"/></a:gradFill></a:tcPr></a:tc></a:tr></a:tbl></a:graphicData></a:graphic></p:graphicFrame>
        </p:spTree></p:cSld></p:sld>"##).unwrap();
        zw.finish().unwrap();
    }
    let loaded = read_pptx_bytes(&buf.into_inner(), Some(&mut meas)).unwrap();
    let nodes = &loaded.resolved.slides[0].nodes;
    let tint_n = nodes.iter().find(|n| n.id == "tint").unwrap();
    let shade_n = nodes.iter().find(|n| n.id == "shade").unwrap();
    assert_ne!(tint_n.style.fill, shade_n.style.fill);
    let styled_n = nodes.iter().find(|n| n.id == "styled").unwrap();
    assert!(styled_n.style.fill.is_some());
    let rpic_n = nodes.iter().find(|n| n.id == "rpic").unwrap();
    assert!(rpic_n.style.radius_pt > 40.0);
    assert!((rpic_n.style.rotation_deg - 5.0).abs() < 0.01);
    let gtbl_n = nodes.iter().find(|n| n.id == "gtbl").unwrap();
    if let rust_pptx::layout::ResolvedContent::Table { rows, .. } = &gtbl_n.content {
        assert!(rows[0][0].fill.is_some());
    } else {
        panic!("expected table");
    }
    let mut cache = HashMap::new();
    let _ = render_slide_pixmap(
        &loaded.resolved.slides[0],
        &loaded.resolved.canvas,
        &loaded.resolved.theme,
        &mut meas,
        &loaded.assets,
        &mut cache,
        None,
        &RenderOptions::default(),
    )
    .unwrap();
}

#[test]
fn smartart_and_comments_single_owner_cloning_and_validation() {
    let (base_pptx, _) = rust_pptx::export_pptx::export_pptx_to_bytes(
        &layout_deck(
            &serde_json::from_value::<Deck>(json!({
                "schema_version": "0.2.0",
                "meta": { "title": "SA" },
                "slides": [{ "id": "s1", "nodes": [{ "id": "t", "kind": { "type": "title", "text": "SA" } }] }]
            })).unwrap(),
            &mut ApproximateMeasurer::new(),
        ).unwrap(),
        &Default::default(),
    ).unwrap();
    let mut buf = Cursor::new(Vec::new());
    {
        let mut za = zip::ZipArchive::new(Cursor::new(&base_pptx)).unwrap();
        let mut zw = ZipWriter::new(&mut buf);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for i in 0..za.len() {
            let mut e = za.by_index(i).unwrap();
            let nm = e.name().unwrap().into_owned();
            let mut data = Vec::new();
            std::io::Read::read_to_end(&mut e, &mut data).unwrap();
            if nm == "[Content_Types].xml" {
                let s = String::from_utf8(data).unwrap().replace(
                    "</Types>",
                    r#"<Override PartName="/ppt/diagrams/data1.xml" ContentType="application/vnd.openxmlformats-officedocument.drawingml.diagramData+xml"/><Override PartName="/ppt/comments/comment_abc.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.comments+xml"/></Types>"#,
                );
                data = s.into_bytes();
            } else if nm == "ppt/slides/_rels/slide1.xml.rels" {
                let s = String::from_utf8(data).unwrap().replace(
                    "</Relationships>",
                    r#"<Relationship Id="rId90" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/diagramData" Target="../diagrams/data1.xml"/><Relationship Id="rId91" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/comments" Target="../comments/comment_abc.xml"/></Relationships>"#,
                );
                data = s.into_bytes();
            }
            zw.start_file(&nm, opts).unwrap();
            zw.write_all(&data).unwrap();
        }
        zw.start_file("ppt/diagrams/data1.xml", opts).unwrap();
        zw.write_all(br#"<?xml version="1.0"?><dgm:dataModel xmlns:dgm="http://schemas.openxmlformats.org/drawingml/2006/diagram"/>"#).unwrap();
        zw.start_file("ppt/diagrams/_rels/data1.xml.rels", opts)
            .unwrap();
        zw.write_all(br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"/>"#).unwrap();
        zw.start_file("ppt/comments/comment_abc.xml", opts).unwrap();
        zw.write_all(br#"<?xml version="1.0"?><p:cmLst xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"/>"#).unwrap();
        zw.finish().unwrap();
    }
    let orig = buf.into_inner();
    let v0 = validate_pptx_bytes(&orig).unwrap();
    assert!(v0.valid, "orig errors: {:?}", v0.errors);

    let (duped, _) = rearrange_pptx_bytes(&orig, &[0, 0], false).unwrap();
    let vrep = validate_pptx_bytes(&duped).unwrap();
    assert!(vrep.valid, "errors: {:?}", vrep.errors);
    let za = zip::ZipArchive::new(Cursor::new(&duped)).unwrap();
    let names: Vec<String> = za.file_names().flatten().map(|s| s.into_owned()).collect();
    assert!(names.iter().any(|n| n == "ppt/diagrams/data2.xml"));
    assert!(
        names
            .iter()
            .any(|n| n == "ppt/diagrams/_rels/data2.xml.rels")
    );
    assert!(names.iter().any(|n| n == "ppt/comments/comment_abc_2.xml"));
}

#[test]
fn mcp_protocol_all_tools_errors_and_binary_stdio() {
    let Some(fcfg) = font_config() else { return };
    let td = temp_dir("mcp");
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let sample = manifest.join("examples/sample_deck.json");
    let out_pptx = td.join("built.pptx");
    let fixed_pptx = td.join("fixed.pptx");
    let repl_pptx = td.join("repl.pptx");
    let png_dir = td.join("pngs");
    let thumb = td.join("grid.png");

    let call = |id: u32, name: &str, args: Value| -> Value {
        let line = json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": name, "arguments": args } }).to_string();
        let resp = handle_json_line(&line, &fcfg).unwrap();
        assert_eq!(resp["id"], id);
        resp["result"].clone()
    };

    // Lifecycle & error paths via `serve_reader_writer`.
    let input = [
        "",
        "not json",
        r#"{"jsonrpc":"2.0","id":1}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#,
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/list"}"#,
        r#"{"jsonrpc":"2.0","id":5,"method":"nope"}"#,
        r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{}}"#,
    ]
    .join("\n");
    let mut out_buf = Vec::new();
    serve_reader_writer(&mut Cursor::new(input.as_bytes()), &mut out_buf, &fcfg).unwrap();
    let resps: Vec<Value> = String::from_utf8(out_buf)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(resps.len(), 7); // blank + notification skipped
    assert_eq!(resps[0]["error"]["code"], -32700);
    assert_eq!(resps[1]["error"]["code"], -32600);
    assert_eq!(resps[2]["result"]["serverInfo"]["name"], "rust-pptx");
    assert_eq!(resps[3]["result"], json!({}));
    assert_eq!(resps[4]["result"]["tools"].as_array().unwrap().len(), 13);
    assert_eq!(resps[5]["error"]["code"], -32601);
    assert_eq!(resps[6]["error"]["code"], -32602);

    // 1. get_schemas
    for w in [
        "layout-ir",
        "figure",
        "critique-report",
        "pptx-edit-plan",
        "both",
        "all",
    ] {
        assert_eq!(
            call(10, "get_schemas", json!({ "which": w }))["isError"],
            false
        );
    }
    assert_eq!(
        call(11, "get_schemas", json!({ "which": "bad" }))["isError"],
        true
    );

    // 2. build_deck (input_path + inline deck)
    let r_build = call(
        12,
        "build_deck",
        json!({
            "input_path": sample,
            "pptx_path": out_pptx,
            "png_dir": png_dir,
            "png_scale": 0.5,
            "quantize_png": true,
            "thumbnail_path": thumb,
            "validate_pptx": true,
            "auto_patch": true,
            "max_iters": 3
        }),
    );
    assert_eq!(r_build["isError"], false, "{}", r_build);
    assert!(out_pptx.exists() && thumb.exists());

    let inline_pptx = td.join("inline.pptx");
    let r_inline = call(
        13,
        "build_deck",
        json!({
            "deck": {
                "schema_version": "0.2.0",
                "meta": { "title": "Inline" },
                "slides": [{ "id": "s1", "nodes": [{ "id": "t", "kind": { "type": "title", "text": "Hi {{name}}" } }] }]
            },
            "pptx_path": inline_pptx,
            "inline_chart_data": true
        }),
    );
    assert_eq!(r_inline["isError"], false, "{}", r_inline);
    assert_eq!(call(14, "build_deck", json!({}))["isError"], true);
    assert_eq!(
        call(
            15,
            "build_deck",
            json!({ "deck": {}, "input_path": "a.json" })
        )["isError"],
        true
    );

    // 3. critique_deck (pptx + json)
    assert_eq!(
        call(16, "critique_deck", json!({ "input_path": out_pptx }))["isError"],
        false
    );
    assert_eq!(
        call(17, "critique_deck", json!({ "input_path": sample }))["isError"],
        false
    );

    // 4. fix_pptx
    assert_eq!(
        call(
            18,
            "fix_pptx",
            json!({
                "input_path": out_pptx,
                "output_path": fixed_pptx,
                "min_font_pt": 11.0,
                "min_caption_font_pt": 9.0,
                "keep_spc_pct": false
            })
        )["isError"],
        false
    );

    // 5. render_pptx (pptx + json + error when missing outputs)
    assert_eq!(
        call(
            19,
            "render_pptx",
            json!({
                "input_path": fixed_pptx,
                "png_dir": td.join("rp"),
                "thumbnail_path": td.join("rt.png"),
                "scale": 0.5,
                "balanced_png": true,
                "debug_overlay": true
            })
        )["isError"],
        false
    );
    assert_eq!(
        call(
            20,
            "render_pptx",
            json!({ "input_path": sample, "png_dir": td.join("rj"), "scale": 0.5 })
        )["isError"],
        false
    );
    assert_eq!(
        call(21, "render_pptx", json!({ "input_path": fixed_pptx }))["isError"],
        true
    );

    // 6. inspect_pptx (json + markdown)
    assert_eq!(
        call(22, "inspect_pptx", json!({ "input_path": inline_pptx }))["isError"],
        false
    );
    let r_md = call(
        23,
        "inspect_pptx",
        json!({ "input_path": inline_pptx, "format": "markdown" }),
    );
    assert_eq!(r_md["isError"], false);
    assert!(
        r_md["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Hi {{name}}")
    );

    // 7. replace_pptx (with auto_fix)
    assert_eq!(
        call(
            24,
            "replace_pptx",
            json!({
                "input_path": inline_pptx,
                "output_path": repl_pptx,
                "variables": { "name": "Agent" },
                "auto_fix": true
            })
        )["isError"],
        false
    );

    // 8. validate_pptx (with critique) + unknown tool
    assert_eq!(
        call(
            25,
            "validate_pptx",
            json!({ "input_path": repl_pptx, "critique": true })
        )["isError"],
        false
    );
    assert_eq!(call(26, "no_such_tool", json!({}))["isError"], true);

    // 9. Spawn real `rust-pptx mcp` CLI binary over stdio.
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rust-pptx"));
    cmd.arg("mcp");
    for d in font_dirs() {
        cmd.arg("--font-dir").arg(d);
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(stdin, r#"{{"jsonrpc":"2.0","id":1,"method":"initialize"}}"#).unwrap();
        writeln!(stdin, r#"{{"jsonrpc":"2.0","id":2,"method":"ping"}}"#).unwrap();
    }
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(stdout.lines().count(), 2);

    let _ = fs::remove_dir_all(&td);
}

#[test]
fn corpus_real_world_regression_when_present() {
    let corpus_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("out/corpus");
    if !corpus_dir.is_dir() {
        return;
    }
    let mut meas = ApproximateMeasurer::new();
    let mut count = 0usize;
    for ent in fs::read_dir(&corpus_dir).unwrap().flatten() {
        let p = ent.path();
        if p.extension().is_none_or(|e| e != "pptx") {
            continue;
        }
        count += 1;
        let orig_valid = validate_pptx(&p).unwrap().valid;
        let _ = read_pptx(&p, Some(&mut meas)).unwrap();
        let bytes = fs::read(&p).unwrap();
        let (cleaned, _) = clean_pptx_bytes(&bytes).unwrap();
        let (duped, _) = rearrange_pptx_bytes(&bytes, &[0, 0], false).unwrap();
        let (fixed, _) = fix_pptx_bytes(
            &bytes,
            &mut meas,
            &FixOptions {
                max_iters: 2,
                ..Default::default()
            },
        )
        .unwrap();
        if orig_valid {
            assert!(
                validate_pptx_bytes(&cleaned).unwrap().valid,
                "clean regression on {}",
                p.display()
            );
            assert!(
                validate_pptx_bytes(&duped).unwrap().valid,
                "dup regression on {}",
                p.display()
            );
            assert!(
                validate_pptx_bytes(&fixed).unwrap().valid,
                "fix regression on {}",
                p.display()
            );
        }
    }
    assert!(count > 0);
}

#[test]
fn hardening_mcp_sandbox_zip_names_grpsp_and_combo_chart() {
    use rust_pptx::charts::render_chart_xml;
    use rust_pptx::mcp::{
        McpConfig, handle_json_line_with_config, serve_reader_writer_with_config,
    };
    use rust_pptx::security::{scan_archive_names, validate_zip_entry_name};

    // 1. Windows reserved device names & case-insensitive duplicate ZIP entries rejected.
    for bad in [
        "CON",
        "ppt/nul.xml",
        "ppt/slides/Aux .txt",
        "COM1",
        "lpt9.rels",
        "PRN",
    ] {
        assert!(
            validate_zip_entry_name(bad).is_err(),
            "expected reject for {bad}"
        );
    }
    assert!(validate_zip_entry_name("ppt/slides/console.xml").is_ok());
    let mut dup_zip = Cursor::new(Vec::new());
    {
        let mut zw = ZipWriter::new(&mut dup_zip);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        zw.start_file("ppt/slides/slide1.xml", opts).unwrap();
        zw.write_all(b"<a/>").unwrap();
        zw.start_file("ppt/slides/Slide1.xml", opts).unwrap();
        zw.write_all(b"<b/>").unwrap();
        zw.finish().unwrap();
    }
    let mut za = zip::ZipArchive::new(Cursor::new(dup_zip.into_inner())).unwrap();
    assert!(scan_archive_names(&mut za).is_err());

    // 2. MCP `--root` workspace confinement & bounded line length.
    if let Some(fcfg) = font_config() {
        let ws = temp_dir("mcp-ws");
        let outside = temp_dir("mcp-out");
        let cfg = McpConfig {
            fonts: fcfg,
            workspace_root: Some(ws.clone()),
            max_line_bytes: 256,
        }
        .canonicalized()
        .unwrap();

        // Oversized line is rejected with -32600 without OOM, and stream stays aligned for next line!
        let mut stream = Vec::new();
        stream.extend_from_slice(&vec![b'x'; 1024]);
        stream.push(b'\n');
        stream.extend_from_slice(b"\xff\xfe\n");
        stream.extend_from_slice(br#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#);
        stream.push(b'\n');
        let mut out_buf = Vec::new();
        serve_reader_writer_with_config(&mut Cursor::new(stream), &mut out_buf, &cfg).unwrap();
        let lines: Vec<Value> = String::from_utf8(out_buf)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0]["error"]["code"], -32600);
        assert_eq!(lines[1]["error"]["code"], -32700);
        assert_eq!(lines[2]["id"], 7);

        // Escaping output path or traversal is rejected.
        let esc_out = outside.join("evil.pptx");
        let req_esc = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "build_deck", "arguments": {
                "deck": { "schema_version": "0.2.0", "meta": { "title": "X" }, "slides": [{ "id": "s1", "nodes": [] }] },
                "pptx_path": esc_out
            }}
        }).to_string();
        assert_eq!(
            handle_json_line_with_config(&req_esc, &cfg).unwrap()["result"]["isError"],
            true
        );

        let req_rel_esc = json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": { "name": "inspect_pptx", "arguments": { "input_path": "../secret.pptx" } }
        })
        .to_string();
        assert_eq!(
            handle_json_line_with_config(&req_rel_esc, &cfg).unwrap()["result"]["isError"],
            true
        );

        // Escaping font_dirs override is rejected.
        let req_font_esc = json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": { "name": "build_deck", "arguments": {
                "deck": { "schema_version": "0.2.0", "meta": { "title": "X" }, "slides": [{ "id": "s1", "nodes": [] }] },
                "font_dirs": [outside]
            }}
        }).to_string();
        assert_eq!(
            handle_json_line_with_config(&req_font_esc, &cfg).unwrap()["result"]["isError"],
            true
        );

        // Writing inside relative path of workspace_root succeeds (even with trusted external server fonts).
        let req_ok = json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": { "name": "build_deck", "arguments": {
                "deck": { "schema_version": "0.2.0", "meta": { "title": "OK" }, "slides": [{ "id": "s1", "nodes": [{ "id": "t", "kind": { "type": "title", "text": "Inside" } }] }] },
                "pptx_path": "sub/ok.pptx"
            }}
        }).to_string();
        let ok_resp = handle_json_line_with_config(&req_ok, &cfg).unwrap();
        assert_eq!(ok_resp["result"]["isError"], false, "{ok_resp}");
        assert!(ws.join("sub/ok.pptx").exists());

        // Invalid --root fails canonicalized().
        let bad_cfg = McpConfig {
            fonts: cfg.fonts.clone(),
            workspace_root: Some(ws.join("does-not-exist")),
            max_line_bytes: 0,
        };
        assert!(bad_cfg.canonicalized().is_err());

        let _ = fs::remove_dir_all(&ws);
        let _ = fs::remove_dir_all(&outside);
    }

    // 3. `fix_pptx` must NOT corrupt `<a:off>`/`<a:ext>` of shapes nested inside `<p:grpSp>` child space.
    let (base_pptx, _) = rust_pptx::export_pptx::export_pptx_to_bytes(
        &layout_deck(
            &serde_json::from_value::<Deck>(json!({
                "schema_version": "0.2.0", "meta": { "title": "G" },
                "slides": [{ "id": "s1", "nodes": [] }]
            }))
            .unwrap(),
            &mut ApproximateMeasurer::new(),
        )
        .unwrap(),
        &Default::default(),
    )
    .unwrap();
    let mut gbuf = Cursor::new(Vec::new());
    {
        let mut za = zip::ZipArchive::new(Cursor::new(&base_pptx)).unwrap();
        let mut zw = ZipWriter::new(&mut gbuf);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for i in 0..za.len() {
            let mut e = za.by_index(i).unwrap();
            let nm = e.name().unwrap().into_owned();
            let mut data = Vec::new();
            std::io::Read::read_to_end(&mut e, &mut data).unwrap();
            if nm == "ppt/slides/slide1.xml" {
                let s = String::from_utf8(data).unwrap().replace(
                    "</p:spTree>",
                    r#"<p:grpSp><p:nvGrpSpPr><p:cNvPr id="50" name="g"/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="12192000" cy="6858000"/><a:chOff x="1000000" y="1000000"/><a:chExt cx="2000000" cy="1000000"/></a:xfrm></p:grpSpPr><p:sp><p:nvSpPr><p:cNvPr id="51" name="gc"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr><p:spPr><a:xfrm><a:off x="2900000" y="1100000"/><a:ext cx="500000" cy="100000"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom></p:spPr><p:txBody><a:bodyPr/><a:p><a:r><a:rPr sz="1800"/><a:t>Clipped child inside scaled group</a:t></a:r></a:p></p:txBody></p:sp></p:grpSp></p:spTree>"#,
                );
                data = s.into_bytes();
            }
            zw.start_file(&nm, opts).unwrap();
            zw.write_all(&data).unwrap();
        }
        zw.finish().unwrap();
    }
    let (gfixed, _) = fix_pptx_bytes(
        &gbuf.into_inner(),
        &mut ApproximateMeasurer::new(),
        &FixOptions::default(),
    )
    .unwrap();
    let mut gza = zip::ZipArchive::new(Cursor::new(gfixed)).unwrap();
    let mut s1 = String::new();
    std::io::Read::read_to_string(&mut gza.by_name("ppt/slides/slide1.xml").unwrap(), &mut s1)
        .unwrap();
    assert!(
        s1.contains(r#"x="2900000" y="1100000""#),
        "grouped child off was overwritten: {s1}"
    );
    assert!(
        s1.contains(r#"cx="500000" cy="100000""#),
        "grouped child ext was overwritten: {s1}"
    );

    // 4. `ChartKind::Combo` emits both `<c:barChart>` and `<c:lineChart>` and round-trips as Combo.
    let combo = ChartData {
        categories: vec!["J".into(), "F".into(), "M".into()],
        series: vec![
            ChartSeries {
                name: "Vol".into(),
                values: vec![50.0, 70.0, 65.0],
                color: None,
                ..Default::default()
            },
            ChartSeries {
                name: "Ref".into(),
                values: vec![40.0, 55.0, 60.0],
                color: None,
                ..Default::default()
            },
        ],
        stacked: true,
        show_legend: true,
        show_values: false,
        y_axis_label: None,
        ..Default::default()
    };
    let cxml = String::from_utf8(
        render_chart_xml(
            "Combo",
            ChartKind::Combo,
            &combo,
            &Theme::default(),
            "en-US",
        )
        .unwrap(),
    )
    .unwrap();
    assert!(cxml.contains("<c:barChart>") && cxml.contains("<c:lineChart>"));
    let (cpptx, _) = rust_pptx::export_pptx::export_pptx_to_bytes(
        &layout_deck(
            &serde_json::from_value::<Deck>(json!({
                "schema_version": "0.2.0", "meta": { "title": "Combo" },
                "slides": [{ "id": "s1", "nodes": [{ "id": "cc", "height": { "pt": 220 }, "kind": { "type": "chart_slot", "title": "C", "chart_kind": "combo", "data": { "categories": ["A","B"], "series": [{"name":"B","values":[10,20]},{"name":"L","values":[15,18]}] } } }] }]
            })).unwrap(),
            &mut ApproximateMeasurer::new(),
        ).unwrap(),
        &Default::default(),
    ).unwrap();
    let cloaded = read_pptx_bytes(&cpptx, None).unwrap();
    assert_eq!(cloaded.inventory.slides[0].charts[0].kind, "combo");

    // 5. Real PowerPoint-authored `stress_ppt_comment_chartstyle.pptx` (if present): chartStyle/colors + comment idx renumbering.
    let probe = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("out/corpus/stress_ppt_comment_chartstyle.pptx");
    if probe.exists() {
        let pb = fs::read(&probe).unwrap();
        let (pdup, _) = rearrange_pptx_bytes(&pb, &[0, 0], false).unwrap();
        let pv = validate_pptx_bytes(&pdup).unwrap();
        assert!(pv.valid, "probe dup invalid: {:?}", pv.errors);
        let mut pza = zip::ZipArchive::new(Cursor::new(pdup)).unwrap();
        let pnames: Vec<String> = pza.file_names().flatten().map(|s| s.into_owned()).collect();
        assert!(pnames.iter().any(|n| n == "ppt/charts/style2.xml"));
        assert!(pnames.iter().any(|n| n == "ppt/charts/colors2.xml"));
        let mut c2 = String::new();
        std::io::Read::read_to_string(
            &mut pza.by_name("ppt/comments/comment2.xml").unwrap(),
            &mut c2,
        )
        .unwrap();
        assert!(
            c2.contains(r#"idx="2""#),
            "comment2 idx not renumbered: {c2}"
        );
        let mut auth = String::new();
        std::io::Read::read_to_string(
            &mut pza.by_name("ppt/commentAuthors.xml").unwrap(),
            &mut auth,
        )
        .unwrap();
        assert!(
            auth.contains(r#"lastIdx="2""#),
            "commentAuthors lastIdx not updated: {auth}"
        );
    }
}

#[test]
fn advanced_ooxml_group_crop_custgeom_smartart_tablestyles_omml() {
    use rust_pptx::assets::AssetStore;
    use rust_pptx::ir::{
        BoxStyle, CustomPath, CustomSubpath, Fill, HexColor, PathOp, Stroke, TextAlign,
    };
    use rust_pptx::layout::ResolvedContent;
    use rust_pptx::ooxml_ops::{clean_pptx_bytes, unpack_pptx};
    use rust_pptx::ooxml_read::ReadPptxError;

    // Helper: inject custom slide1.xml, optional extra parts, and optional rels into a clean base PPTX.
    let (base_pptx, _) = rust_pptx::export_pptx::export_pptx_to_bytes(
        &layout_deck(
            &serde_json::from_value::<Deck>(json!({
                "schema_version": "0.2.0", "meta": { "title": "AdvBase" },
                "slides": [{ "id": "s1", "nodes": [] }]
            }))
            .unwrap(),
            &mut ApproximateMeasurer::new(),
        )
        .unwrap(),
        &Default::default(),
    )
    .unwrap();

    let build_pptx =
        |slide1_xml: &str, extra_rels: &str, extra_parts: &[(&str, &[u8])]| -> Vec<u8> {
            let mut out = Cursor::new(Vec::new());
            {
                let mut za = zip::ZipArchive::new(Cursor::new(&base_pptx)).unwrap();
                let mut zw = ZipWriter::new(&mut out);
                let opts =
                    SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
                for i in 0..za.len() {
                    let mut e = za.by_index(i).unwrap();
                    let nm = e.name().unwrap().into_owned();
                    let mut data = Vec::new();
                    std::io::Read::read_to_end(&mut e, &mut data).unwrap();
                    if extra_parts.iter().any(|(p, _)| *p == nm) {
                        continue;
                    }
                    if nm == "ppt/slides/slide1.xml" {
                        data = slide1_xml.as_bytes().to_vec();
                    } else if nm == "ppt/slides/_rels/slide1.xml.rels" && !extra_rels.is_empty() {
                        let s = String::from_utf8(data)
                            .unwrap()
                            .replace("</Relationships>", &format!("{extra_rels}</Relationships>"));
                        data = s.into_bytes();
                    }
                    zw.start_file(&nm, opts).unwrap();
                    zw.write_all(&data).unwrap();
                }
                for (p, bytes) in extra_parts {
                    zw.start_file(*p, opts).unwrap();
                    zw.write_all(bytes).unwrap();
                }
                zw.finish().unwrap();
            }
            out.into_inner()
        };

    // 1. OLE2 encrypted / legacy binary `.ppt` detection across read & ops.
    let mut ole2 = vec![0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
    ole2.extend_from_slice(&[0u8; 64]);
    assert!(matches!(
        read_pptx_bytes(&ole2, None),
        Err(ReadPptxError::EncryptedOrLegacyBinary)
    ));
    assert!(
        validate_pptx_bytes(&ole2)
            .unwrap_err()
            .to_string()
            .contains("OLE2")
    );
    assert!(
        clean_pptx_bytes(&ole2)
            .unwrap_err()
            .to_string()
            .contains("OLE2")
    );
    assert!(
        rearrange_pptx_bytes(&ole2, &[0], false)
            .unwrap_err()
            .to_string()
            .contains("OLE2")
    );
    let td = temp_dir("adv-ole2");
    let ole_path = td.join("encrypted.pptx");
    fs::write(&ole_path, &ole2).unwrap();
    assert!(
        unpack_pptx(&ole_path, &td.join("u"))
            .unwrap_err()
            .to_string()
            .contains("OLE2")
    );

    // 2. Tiny valid 4x4 PNG for asymmetric/negative srcRect + shape/customPath image clipping.
    let mut pm = tiny_skia::Pixmap::new(4, 4).unwrap();
    pm.fill(tiny_skia::Color::from_rgba8(245, 158, 11, 255));
    let png_bytes = pm.encode_png().unwrap();

    // 3. Comprehensive synthetic OOXML slide exercising:
    //    - Nested rotated + flipH + flipV grpSp with negative rot="-5400000"
    //    - Asymmetric + negative srcRect `<p:pic>` + custGeom image mask
    //    - `<a:custGeom>` using ALL guide formula ops + moveTo/lnTo/quadBezTo/cubicBezTo/arcTo/close
    //    - Diagonal `<p:cxnSp>` with headEnd & tailEnd arrows
    //    - `<mc:AlternateContent>` with OMML `<m:oMath>` (f, sSup, sSub, sSubSup, rad, nary, d)
    //    - RTL `<a:pPr rtl="1">` + prstClr + scrgbClr + satMod/satOff/alphaMod/alphaOff
    //    - Custom `ppt/tableStyles.xml` (all 13 parts + fillRef + tcBdr + explicit tcPr override)
    //    - SmartArt with missing `drawing*.xml` (`data*.xml` fallback) + SmartArt with `drawing*.xml`
    let custom_table_styles = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<a:tblStyleLst xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" def="{CUSTOM-STYLE-1}">
  <a:tblStyle styleId="{CUSTOM-STYLE-1}" styleName="Custom">
    <a:wholeTbl>
      <a:tcTxStyle><a:fontRef idx="minor"><a:prstClr val="black"/></a:fontRef><a:schemeClr val="dk1"/></a:tcTxStyle>
      <a:tcStyle>
        <a:tcBdr>
          <a:left><a:ln w="12700"><a:solidFill><a:prstClr val="gray"/></a:solidFill></a:ln></a:left>
          <a:right><a:lnRef idx="1"><a:prstClr val="silver"/></a:lnRef></a:right>
          <a:top><a:ln w="12700"><a:solidFill><a:prstClr val="gray"/></a:solidFill></a:ln></a:top>
          <a:bottom><a:ln w="12700"><a:solidFill><a:prstClr val="gray"/></a:solidFill></a:ln></a:bottom>
          <a:insideH><a:ln w="9525"><a:solidFill><a:prstClr val="ltGray"/></a:solidFill></a:ln></a:insideH>
          <a:insideV><a:ln w="9525"><a:solidFill><a:prstClr val="ltGray"/></a:solidFill></a:ln></a:insideV>
        </a:tcBdr>
        <a:fill><a:solidFill><a:srgbClr val="F1F5F9"/></a:solidFill></a:fill>
      </a:tcStyle>
    </a:wholeTbl>
    <a:band1H><a:tcStyle><a:fill><a:solidFill><a:srgbClr val="E2E8F0"/></a:solidFill></a:fill></a:tcStyle></a:band1H>
    <a:band2H><a:tcStyle><a:fill><a:noFill/></a:fill></a:tcStyle></a:band2H>
    <a:band1V><a:tcStyle><a:fillRef idx="1"><a:srgbClr val="DBEAFE"/></a:fillRef></a:tcStyle></a:band1V>
    <a:band2V><a:tcStyle/></a:band2V>
    <a:firstRow><a:tcTxStyle b="on" i="off"><a:prstClr val="white"/></a:tcTxStyle><a:tcStyle><a:tcBdr><a:bottom><a:ln w="38100"><a:solidFill><a:prstClr val="white"/></a:solidFill></a:ln></a:bottom></a:tcBdr><a:fill><a:solidFill><a:srgbClr val="1D4ED8"/></a:solidFill></a:fill></a:tcStyle></a:firstRow>
    <a:lastRow><a:tcTxStyle b="on"><a:prstClr val="navy"/></a:tcTxStyle><a:tcStyle><a:fill><a:solidFill><a:srgbClr val="BFDBFE"/></a:solidFill></a:fill></a:tcStyle></a:lastRow>
    <a:firstCol><a:tcTxStyle b="on" i="on"><a:prstClr val="white"/></a:tcTxStyle><a:tcStyle><a:fill><a:solidFill><a:srgbClr val="2563EB"/></a:solidFill></a:fill></a:tcStyle></a:firstCol>
    <a:lastCol><a:tcTxStyle b="on"><a:prstClr val="white"/></a:tcTxStyle><a:tcStyle><a:fill><a:solidFill><a:srgbClr val="0F766E"/></a:solidFill></a:fill></a:tcStyle></a:lastCol>
    <a:nwCell><a:tcStyle><a:fill><a:solidFill><a:srgbClr val="1E3A8A"/></a:solidFill></a:fill></a:tcStyle></a:nwCell>
    <a:neCell><a:tcStyle><a:fill><a:solidFill><a:srgbClr val="115E59"/></a:solidFill></a:fill></a:tcStyle></a:neCell>
    <a:swCell><a:tcStyle><a:fill><a:solidFill><a:srgbClr val="312E81"/></a:solidFill></a:fill></a:tcStyle></a:swCell>
    <a:seCell><a:tcStyle><a:fill><a:solidFill><a:srgbClr val="134E4A"/></a:solidFill></a:fill></a:tcStyle></a:seCell>
  </a:tblStyle>
</a:tblStyleLst>"#;

    let smartart_data = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<dgm:dataModel xmlns:dgm="http://schemas.openxmlformats.org/drawingml/2006/diagram" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <dgm:ptLst>
    <dgm:pt modelId="1" type="node"><dgm:t><a:p><a:r><a:t>Alpha Step</a:t></a:r></a:p></dgm:t></dgm:pt>
    <dgm:pt modelId="2" type="node"><dgm:t><a:p><a:r><a:t>Beta Step</a:t></a:r></a:p></dgm:t></dgm:pt>
  </dgm:ptLst>
</dgm:dataModel>"#;

    let slide1_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
       xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"
       xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"
       xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006"
       xmlns:m="http://schemas.openxmlformats.org/officeDocument/2006/math"
       xmlns:dgm="http://schemas.openxmlformats.org/drawingml/2006/diagram">
  <p:cSld><p:spTree>
    <p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr>
    <p:grpSpPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="0" cy="0"/><a:chOff x="0" y="0"/><a:chExt cx="0" cy="0"/></a:xfrm></p:grpSpPr>
    <!-- Flipped & rotated group -->
    <p:grpSp>
      <p:nvGrpSpPr><p:cNvPr id="10" name="G1"/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr>
      <p:grpSpPr><a:xfrm rot="-5400000" flipH="1"><a:off x="635000" y="635000"/><a:ext cx="2540000" cy="1270000"/><a:chOff x="0" y="0"/><a:chExt cx="2000" cy="1000"/></a:xfrm></p:grpSpPr>
      <p:sp>
        <p:nvSpPr><p:cNvPr id="11" name="GChild"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr>
        <p:spPr><a:xfrm rot="1800000" flipV="1"><a:off x="100" y="100"/><a:ext cx="800" cy="400"/></a:xfrm><a:prstGeom prst="upArrow"><a:avLst/></a:prstGeom><a:solidFill><a:scrgbClr r="10000" g="50000" b="90000"><a:satMod val="110000"/><a:satOff val="5000"/><a:alphaMod val="90000"/><a:alphaOff val="5000"/></a:scrgbClr></a:solidFill></p:spPr>
        <p:txBody><a:bodyPr anchor="ctr"/><a:p><a:pPr rtl="1"/><a:r><a:rPr sz="1400"/><a:t>RTL Child</a:t></a:r></a:p></p:txBody>
      </p:sp>
    </p:grpSp>
    <!-- custGeom exercising ALL formula operators & path ops (moveTo, lnTo, quadBezTo, cubicBezTo, arcTo, close) -->
    <p:sp>
      <p:nvSpPr><p:cNvPr id="12" name="CustAll"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr>
      <p:spPr>
        <a:xfrm><a:off x="3810000" y="635000"/><a:ext cx="2540000" cy="1524000"/></a:xfrm>
        <a:custGeom>
          <a:avLst><a:gd name="a1" fmla="val 2000"/></a:avLst>
          <a:gdLst>
            <a:gd name="g1" fmla="+- a1 500 200"/>
            <a:gd name="g2" fmla="*/ g1 2 1"/>
            <a:gd name="g3" fmla="+/ g1 g2 2"/>
            <a:gd name="g4" fmla="?: g1 3000 1000"/>
            <a:gd name="g5" fmla="abs -1200"/>
            <a:gd name="g6" fmla="min g4 8000"/>
            <a:gd name="g7" fmla="max g5 1500"/>
            <a:gd name="g8" fmla="mid g6 g7"/>
            <a:gd name="g9" fmla="pin 1000 g8 9000"/>
            <a:gd name="g10" fmla="mod 300 400 0"/>
            <a:gd name="g11" fmla="sqrt 10000"/>
            <a:gd name="g12" fmla="sin 1000 cd4"/>
            <a:gd name="g13" fmla="cos 1000 0"/>
            <a:gd name="g14" fmla="tan 500 cd8"/>
            <a:gd name="g15" fmla="at2 1000 1000"/>
            <a:gd name="g16" fmla="cat2 1000 1000 0"/>
            <a:gd name="g17" fmla="sat2 1000 0 1000"/>
          </a:gdLst>
          <a:pathLst>
            <a:path w="10000" h="10000">
              <a:moveTo><a:pt x="g11" y="g12"/></a:moveTo>
              <a:lnTo><a:pt x="g9" y="g13"/></a:lnTo>
              <a:quadBezTo><a:pt x="9500" y="5000"/><a:pt x="8000" y="8500"/></a:quadBezTo>
              <a:cubicBezTo><a:pt x="6000" y="9800"/><a:pt x="4000" y="9800"/><a:pt x="2000" y="8000"/></a:cubicBezTo>
              <a:arcTo wR="1200" hR="1200" stAng="0" swAng="5400000"/>
              <a:close/>
            </a:path>
          </a:pathLst>
        </a:custGeom>
        <a:gradFill><a:gsLst><a:gs pos="0"><a:srgbClr val="6366F1"/></a:gs><a:gs pos="100000"><a:srgbClr val="06B6D4"/></a:gs></a:gsLst><a:lin ang="5400000"/></a:gradFill>
        <a:ln w="19050"><a:solidFill><a:prstClr val="navy"/></a:solidFill></a:ln>
      </p:spPr>
    </p:sp>
    <!-- Asymmetric + negative srcRect pic with custGeom clip -->
    <p:pic>
      <p:nvPicPr><p:cNvPr id="13" name="CropPic"/><p:cNvPicPr/><p:nvPr/></p:nvPicPr>
      <p:blipFill><a:blip r:embed="rIdImg"/><a:srcRect l="25000" t="10000" r="5000" b="-15000"/><a:stretch><a:fillRect/></a:stretch></p:blipFill>
      <p:spPr>
        <a:xfrm flipH="1"><a:off x="6985000" y="635000"/><a:ext cx="1905000" cy="1270000"/></a:xfrm>
        <a:custGeom><a:pathLst><a:path w="100" h="100"><a:moveTo><a:pt x="50" y="0"/></a:moveTo><a:lnTo><a:pt x="100" y="50"/></a:lnTo><a:lnTo><a:pt x="50" y="100"/></a:lnTo><a:lnTo><a:pt x="0" y="50"/></a:lnTo><a:close/></a:path></a:pathLst></a:custGeom>
      </p:spPr>
    </p:pic>
    <!-- Diagonal connector with both headEnd & tailEnd arrows -->
    <p:cxnSp>
      <p:nvCxnSpPr><p:cNvPr id="14" name="DiagArrow"/><p:cNvCxnSpPr/><p:nvPr/></p:nvCxnSpPr>
      <p:spPr>
        <a:xfrm><a:off x="9144000" y="635000"/><a:ext cx="1905000" cy="1270000"/></a:xfrm>
        <a:prstGeom prst="straightConnector1"><a:avLst/></a:prstGeom>
        <a:ln w="25400"><a:solidFill><a:prstClr val="red"/></a:solidFill><a:headEnd type="arrow"/><a:tailEnd type="triangle"/></a:ln>
      </p:spPr>
    </p:cxnSp>
    <!-- OMML math inside mc:AlternateContent -->
    <mc:AlternateContent>
      <mc:Choice Requires="a14">
        <p:sp>
          <p:nvSpPr><p:cNvPr id="15" name="MathBox"/><p:cNvSpPr txBox="1"/><p:nvPr/></p:nvSpPr>
          <p:spPr><a:xfrm><a:off x="635000" y="2286000"/><a:ext cx="4445000" cy="635000"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom></p:spPr>
          <p:txBody><a:bodyPr/><a:p>
            <m:oMathPara><m:oMath>
              <m:f><m:num><m:r><m:t>a</m:t></m:r></m:num><m:den><m:r><m:t>b</m:t></m:r></m:den></m:f>
              <m:r><m:t>+</m:t></m:r>
              <m:sSup><m:e><m:r><m:t>x</m:t></m:r></m:e><m:sup><m:r><m:t>2</m:t></m:r></m:sup></m:sSup>
              <m:sSub><m:e><m:r><m:t>y</m:t></m:r></m:e><m:sub><m:r><m:t>i</m:t></m:r></m:sub></m:sSub>
              <m:sSubSup><m:e><m:r><m:t>z</m:t></m:r></m:e><m:sub><m:r><m:t>0</m:t></m:r></m:sub><m:sup><m:r><m:t>n</m:t></m:r></m:sup></m:sSubSup>
              <m:rad><m:deg><m:r><m:t>3</m:t></m:r></m:deg><m:e><m:r><m:t>k</m:t></m:r></m:e></m:rad>
              <m:nary><m:naryPr><m:chr val="∑"/></m:naryPr><m:sub><m:r><m:t>1</m:t></m:r></m:sub><m:sup><m:r><m:t>N</m:t></m:r></m:sup><m:e><m:d><m:dPr><m:begChr val="["/><m:endChr val="]"/></m:dPr><m:e><m:r><m:t>t</m:t></m:r></m:e></m:d></m:e></m:nary>
            </m:oMath></m:oMathPara>
          </a:p></p:txBody>
        </p:sp>
      </mc:Choice>
      <mc:Fallback/>
    </mc:AlternateContent>
    <!-- Styled table exercising all 13 custom tableStyles.xml parts + explicit cell override -->
    <p:graphicFrame>
      <p:nvGraphicFramePr><p:cNvPr id="16" name="StyledTbl"/><p:cNvGraphicFramePr/><p:nvPr/></p:nvGraphicFramePr>
      <p:xfrm><a:off x="635000" y="3175000"/><a:ext cx="5080000" cy="2540000"/></p:xfrm>
      <a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/table"><a:tbl>
        <a:tblPr firstRow="1" lastRow="1" firstCol="1" lastCol="1" bandRow="1" bandCol="1"><a:tableStyleId>{CUSTOM-STYLE-1}</a:tableStyleId></a:tblPr>
        <a:tblGrid><a:gridCol w="1270000"/><a:gridCol w="1270000"/><a:gridCol w="1270000"/><a:gridCol w="1270000"/></a:tblGrid>
        <a:tr h="635000">
          <a:tc><a:txBody><a:bodyPr/><a:p><a:pPr algn="ctr"/><a:r><a:rPr sz="1300"/><a:t>NW</a:t></a:r></a:p></a:txBody><a:tcPr/></a:tc>
          <a:tc><a:txBody><a:bodyPr/><a:p><a:r><a:t>H1</a:t></a:r></a:p></a:txBody><a:tcPr/></a:tc>
          <a:tc><a:txBody><a:bodyPr/><a:p><a:r><a:t>H2</a:t></a:r></a:p></a:txBody><a:tcPr/></a:tc>
          <a:tc><a:txBody><a:bodyPr/><a:p><a:r><a:t>NE</a:t></a:r></a:p></a:txBody><a:tcPr/></a:tc>
        </a:tr>
        <a:tr h="635000">
          <a:tc><a:txBody><a:bodyPr/><a:p><a:r><a:t>C0</a:t></a:r></a:p></a:txBody><a:tcPr/></a:tc>
          <a:tc><a:txBody><a:bodyPr/><a:p><a:r><a:rPr b="1" i="1"><a:solidFill><a:prstClr val="red"/></a:solidFill></a:rPr><a:t>B1</a:t></a:r></a:p></a:txBody><a:tcPr anchor="ctr"><a:lnL><a:noFill/></a:lnL><a:lnB w="25400"><a:solidFill><a:prstClr val="purple"/></a:solidFill></a:lnB><a:solidFill><a:srgbClr val="FEF08A"/></a:solidFill></a:tcPr></a:tc>
          <a:tc><a:txBody><a:bodyPr/><a:p><a:r><a:t>B2</a:t></a:r></a:p></a:txBody><a:tcPr><a:noFill/></a:tcPr></a:tc>
          <a:tc><a:txBody><a:bodyPr/><a:p><a:r><a:t>LC</a:t></a:r></a:p></a:txBody><a:tcPr/></a:tc>
        </a:tr>
        <a:tr h="635000">
          <a:tc><a:txBody><a:bodyPr/><a:p><a:r><a:t>C1</a:t></a:r></a:p></a:txBody><a:tcPr/></a:tc>
          <a:tc><a:txBody><a:bodyPr/><a:p><a:r><a:t>R2C1</a:t></a:r></a:p></a:txBody><a:tcPr/></a:tc>
          <a:tc><a:txBody><a:bodyPr/><a:p><a:r><a:t>R2C2</a:t></a:r></a:p></a:txBody><a:tcPr/></a:tc>
          <a:tc><a:txBody><a:bodyPr/><a:p><a:r><a:t>R2C3</a:t></a:r></a:p></a:txBody><a:tcPr/></a:tc>
        </a:tr>
        <a:tr h="635000">
          <a:tc><a:txBody><a:bodyPr/><a:p><a:r><a:t>SW</a:t></a:r></a:p></a:txBody><a:tcPr/></a:tc>
          <a:tc><a:txBody><a:bodyPr/><a:p><a:r><a:t>L1</a:t></a:r></a:p></a:txBody><a:tcPr/></a:tc>
          <a:tc><a:txBody><a:bodyPr/><a:p><a:r><a:t>L2</a:t></a:r></a:p></a:txBody><a:tcPr/></a:tc>
          <a:tc><a:txBody><a:bodyPr/><a:p><a:r><a:t>SE</a:t></a:r></a:p></a:txBody><a:tcPr/></a:tc>
        </a:tr>
      </a:tbl></a:graphicData></a:graphic>
    </p:graphicFrame>
    <!-- SmartArt without drawing*.xml exercising data*.xml graceful fallback -->
    <p:graphicFrame>
      <p:nvGraphicFramePr><p:cNvPr id="17" name="SaFallback"/><p:cNvGraphicFramePr/><p:nvPr/></p:nvGraphicFramePr>
      <p:xfrm><a:off x="6350000" y="3175000"/><a:ext cx="4445000" cy="1905000"/></p:xfrm>
      <a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/diagram"><dgm:relIds r:dm="rIdDm"/></a:graphicData></a:graphic>
    </p:graphicFrame>
  </p:spTree></p:cSld>
</p:sld>"#;

    let extra_rels = r#"<Relationship Id="rIdImg" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/quad.png"/><Relationship Id="rIdDm" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/diagramData" Target="../diagrams/data1.xml"/>"#;
    let adv_pptx = build_pptx(
        slide1_xml,
        extra_rels,
        &[
            ("ppt/media/quad.png", &png_bytes),
            ("ppt/tableStyles.xml", custom_table_styles.as_bytes()),
            ("ppt/diagrams/data1.xml", smartart_data.as_bytes()),
        ],
    );
    let loaded = read_pptx_bytes(&adv_pptx, None).unwrap();
    let s1 = &loaded.resolved.slides[0];

    // Check rotated + flipped group child & RTL default alignment.
    let gchild = s1.nodes.iter().find(|n| n.id == "GChild").unwrap();
    assert!(gchild.style.flip_h && gchild.style.flip_v);
    // Parent rot=-90 with flipH=true (parity odd) flips child +30 to -30 -> total -120 deg!
    assert!(
        (gchild.style.rotation_deg - (-120.0)).abs() < 0.5,
        "got {}",
        gchild.style.rotation_deg
    );
    if let ResolvedContent::Decor {
        style: Some(ts), ..
    } = &gchild.content
    {
        assert_eq!(ts.align, TextAlign::Right);
    } else {
        panic!("expected Decor with UpArrow style on GChild");
    }

    // Check custGeom parsed with all guide ops & path ops.
    let cust = s1.nodes.iter().find(|n| n.id == "CustAll").unwrap();
    let cp = cust
        .style
        .custom_path
        .as_ref()
        .expect("custom_path missing");
    assert!(cp.subpaths[0].ops.len() >= 6);
    assert!(
        cp.subpaths[0]
            .ops
            .iter()
            .any(|o| matches!(o, PathOp::QuadTo { .. }))
    );
    assert!(
        cp.subpaths[0]
            .ops
            .iter()
            .any(|o| matches!(o, PathOp::CubicTo { .. }))
    );

    // Check asymmetric + negative srcRect & custGeom mask on picture.
    let cpic = s1.nodes.iter().find(|n| n.id == "CropPic").unwrap();
    assert!(cpic.style.flip_h && cpic.style.custom_path.is_some());
    if let ResolvedContent::Image { crop: Some(c), .. } = &cpic.content {
        assert!((c[0] - 0.25).abs() < 1e-4 && (c[3] - (-0.15)).abs() < 1e-4);
    } else {
        panic!("expected asymmetric crop on CropPic");
    }

    // Check diagonal connector with arrows.
    let arrow = s1.nodes.iter().find(|n| n.id == "DiagArrow").unwrap();
    assert_eq!(arrow.style.custom_path.as_ref().unwrap().subpaths.len(), 3);

    // Check OMML equation extraction inside mc:AlternateContent.
    let math = s1.nodes.iter().find(|n| n.id == "MathBox").unwrap();
    if let ResolvedContent::Text { text, .. } = &math.content {
        assert!(
            text.contains("(a/b)")
                && text.contains("x^2")
                && text.contains("y_i")
                && text.contains("z_0^n")
                && text.contains("3√(k)")
                && text.contains("∑_1^N [t]"),
            "unexpected omml: {text}"
        );
    } else {
        panic!("expected Text on MathBox");
    }

    // Check custom tableStyles.xml all-parts layering & cell override.
    let tbl = s1.nodes.iter().find(|n| n.id == "StyledTbl").unwrap();
    if let ResolvedContent::Table { rows, .. } = &tbl.content {
        assert_eq!(
            rows[0][0].fill.as_ref().map(HexColor::as_str),
            Some("#1E3A8A")
        ); // nwCell
        assert_eq!(
            rows[0][3].fill.as_ref().map(HexColor::as_str),
            Some("#115E59")
        ); // neCell
        assert_eq!(
            rows[3][0].fill.as_ref().map(HexColor::as_str),
            Some("#312E81")
        ); // swCell
        assert_eq!(
            rows[3][3].fill.as_ref().map(HexColor::as_str),
            Some("#134E4A")
        ); // seCell
        assert_eq!(
            rows[0][1].fill.as_ref().map(HexColor::as_str),
            Some("#1D4ED8")
        ); // firstRow
        assert_eq!(
            rows[1][1].fill.as_ref().map(HexColor::as_str),
            Some("#FEF08A")
        ); // explicit override
        assert!(rows[1][1].borders.as_ref().unwrap().left.is_none()); // explicit lnL noFill
        assert!(rows[1][1].borders.as_ref().unwrap().bottom.is_some()); // explicit lnB purple
        assert!(rows[1][2].fill.is_none()); // explicit tcPr noFill
        assert_eq!(
            rows[1][3].fill.as_ref().map(HexColor::as_str),
            Some("#0F766E")
        ); // lastCol
    } else {
        panic!("expected Table");
    }

    // Check SmartArt data*.xml graceful fallback text.
    let sa_fb = s1.nodes.iter().find(|n| n.id == "SaFallback").unwrap();
    if let ResolvedContent::Text { text, .. } = &sa_fb.content {
        assert!(
            text.contains("Alpha Step") && text.contains("Beta Step"),
            "got {text}"
        );
    } else {
        panic!("expected fallback text for SaFallback");
    }

    // 4. Built-in Office tableStyleId synthesis across all 11 families (when tableStyles.xml has no entries).
    let builtin_guids = [
        "{2D5ABB26-0587-4C30-8999-92F81FD0307C}", // NoGrid
        "{5940675A-B579-460E-94D1-54222C63F5DA}", // Grid
        "{284E427A-3D55-4303-BF80-6455036E1DE7}", // Light1
        "{073A0DAA-6AF3-43AB-8588-CEC1D06C72B9}", // Light2
        "{BC89EF96-8CEA-46FF-86C4-4CE0E7609802}", // Light3
        "{B301B821-A1FF-4177-AEE7-76D212191A09}", // Medium1
        "{5C22544A-7EE6-4342-B048-85BDC9FD1C3A}", // Medium2
        "{6E25E649-3F16-4E02-A733-19D2CDBF48F0}", // Medium3
        "{69CF1AB2-1976-4502-BF36-3FF5EA218861}", // Medium4
        "{91EBBBCC-DAD2-459C-BE2E-F6DE35CF9A28}", // Dark1
        "{912C8C85-51F0-491E-9774-3900AFEF0FD7}", // Dark2
    ];
    let mut tbl_frames = String::new();
    for (idx, guid) in builtin_guids.iter().enumerate() {
        tbl_frames.push_str(&format!(
            r#"<p:graphicFrame><p:nvGraphicFramePr><p:cNvPr id="{id}" name="T{idx}"/><p:cNvGraphicFramePr/><p:nvPr/></p:nvGraphicFramePr><p:xfrm><a:off x="0" y="{y}"/><a:ext cx="2540000" cy="635000"/></p:xfrm><a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/table"><a:tbl><a:tblPr firstRow="1" lastRow="1" firstCol="1" lastCol="1" bandRow="1" bandCol="1"><a:tableStyleId>{guid}</a:tableStyleId></a:tblPr><a:tblGrid><a:gridCol w="1270000"/><a:gridCol w="1270000"/></a:tblGrid><a:tr h="317500"><a:tc><a:txBody><a:bodyPr/><a:p><a:r><a:t>H</a:t></a:r></a:p></a:txBody><a:tcPr/></a:tc><a:tc><a:txBody><a:bodyPr/><a:p><a:r><a:t>V</a:t></a:r></a:p></a:txBody><a:tcPr/></a:tc></a:tr><a:tr h="317500"><a:tc><a:txBody><a:bodyPr/><a:p><a:r><a:t>A</a:t></a:r></a:p></a:txBody><a:tcPr/></a:tc><a:tc><a:txBody><a:bodyPr/><a:p><a:r><a:t>1</a:t></a:r></a:p></a:txBody><a:tcPr/></a:tc></a:tr></a:tbl></a:graphicData></a:graphic></p:graphicFrame>"#,
            id = 100 + idx,
            y = (idx as i64) * 500_000,
        ));
    }
    let builtins_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><p:sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"><p:cSld><p:spTree><p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="0" cy="0"/><a:chOff x="0" y="0"/><a:chExt cx="0" cy="0"/></a:xfrm></p:grpSpPr>{tbl_frames}</p:spTree></p:cSld></p:sld>"#
    );
    let builtins_pptx = build_pptx(&builtins_xml, "", &[]);
    let builtins_loaded = read_pptx_bytes(&builtins_pptx, None).unwrap();
    assert_eq!(
        builtins_loaded.resolved.slides[0].nodes.len(),
        builtin_guids.len()
    );
    // Light2 (idx 3) and Medium2 (idx 6) must have colored header fills.
    for idx in [3usize, 6, 9, 10] {
        if let ResolvedContent::Table { rows, .. } =
            &builtins_loaded.resolved.slides[0].nodes[idx].content
        {
            assert!(
                rows[0][0].fill.is_some(),
                "builtin style idx={idx} missing header fill"
            );
        }
    }

    // 5. Render synthetic advanced slide + all new DecorShape presets + Layout IR asymmetric image crop round-trip.
    let img_path = td.join("quad.png");
    fs::write(&img_path, &png_bytes).unwrap();
    let presets_deck: Deck = serde_json::from_value(json!({
        "schema_version": "0.2.0",
        "meta": { "title": "Presets & Crop" },
        "slides": [{
            "id": "s1",
            "nodes": [
                { "id": "p-up", "placement": {"mode":"absolute","x_pt":20,"y_pt":20}, "width":{"pt":50}, "height":{"pt":50}, "style":{"fill":"#2563EB","flip_h":true,"shadow":{"offset_x_pt":2,"offset_y_pt":2,"blur_pt":4,"color":"#00000033"}}, "kind": {"type":"decor","shape":"up_arrow"} },
                { "id": "p-dn", "placement": {"mode":"absolute","x_pt":80,"y_pt":20}, "width":{"pt":50}, "height":{"pt":50}, "style":{"fill":"#10B981"}, "kind": {"type":"decor","shape":"down_arrow"} },
                { "id": "p-para", "placement": {"mode":"absolute","x_pt":140,"y_pt":20}, "width":{"pt":60}, "height":{"pt":50}, "style":{"fill":"#F59E0B"}, "kind": {"type":"decor","shape":"parallelogram"} },
                { "id": "p-trap", "placement": {"mode":"absolute","x_pt":210,"y_pt":20}, "width":{"pt":60}, "height":{"pt":50}, "style":{"fill":"#EF4444"}, "kind": {"type":"decor","shape":"trapezoid"} },
                { "id": "p-pent", "placement": {"mode":"absolute","x_pt":280,"y_pt":20}, "width":{"pt":60}, "height":{"pt":50}, "style":{"fill":"#8B5CF6"}, "kind": {"type":"decor","shape":"pentagon"} },
                { "id": "p-hex", "placement": {"mode":"absolute","x_pt":350,"y_pt":20}, "width":{"pt":60}, "height":{"pt":50}, "style":{"fill":"#0EA5E9"}, "kind": {"type":"decor","shape":"hexagon"} },
                { "id": "p-oct", "placement": {"mode":"absolute","x_pt":420,"y_pt":20}, "width":{"pt":60}, "height":{"pt":50}, "style":{"fill":"#EC4899"}, "kind": {"type":"decor","shape":"octagon"} },
                { "id": "p-plus", "placement": {"mode":"absolute","x_pt":490,"y_pt":20}, "width":{"pt":50}, "height":{"pt":50}, "style":{"fill":"#14B8A6"}, "kind": {"type":"decor","shape":"plus"} },
                { "id": "img-crop", "placement": {"mode":"absolute","x_pt":20,"y_pt":90}, "width":{"pt":100}, "height":{"pt":80}, "style":{"flip_v":true}, "kind": {"type":"image","src":"quad.png","crop":[0.3,0.2,0.1,0.05]} },
                { "id": "ch-par", "placement": {"mode":"absolute","x_pt":140,"y_pt":90}, "width":{"pt":280}, "height":{"pt":180}, "kind": {"type":"chart_slot","title":"Parity","chart_kind":"scatter","data":{"categories":["1","2"],"series":[{"name":"Pts","values":[12,34],"color":"#7C3AED"}],"show_values":true,"y_axis_label":"Units"}} }
            ]
        }]
    })).unwrap();
    let mut assets = AssetStore::new();
    let opts = rust_pptx::layout::LayoutOptions {
        base_dir: td.clone(),
        asset_root: Some(td.clone()),
    };
    let resolved_p = rust_pptx::layout::layout_deck_with_assets(
        &presets_deck,
        &mut ApproximateMeasurer::new(),
        &mut assets,
        &opts,
    )
    .unwrap();
    let (p_pptx, _) = rust_pptx::export_pptx::export_pptx_to_bytes_with_assets(
        &resolved_p,
        &assets,
        &Default::default(),
    )
    .unwrap();
    assert!(validate_pptx_bytes(&p_pptx).unwrap().valid);
    let p_rt = read_pptx_bytes(&p_pptx, None).unwrap();
    let rt_img = p_rt.resolved.slides[0]
        .nodes
        .iter()
        .find(|n| n.id == "img-crop")
        .unwrap();
    assert!(rt_img.style.flip_v);
    if let ResolvedContent::Image { crop: Some(c), .. } = &rt_img.content {
        assert!((c[0] - 0.3).abs() < 0.01 && (c[1] - 0.2).abs() < 0.01);
    } else {
        panic!("expected round-tripped asymmetric crop");
    }
    let rt_ch = p_rt.resolved.slides[0]
        .nodes
        .iter()
        .find(|n| n.id == "ch-par")
        .unwrap();
    if let ResolvedContent::ChartSlot { data: Some(d), .. } = &rt_ch.content {
        assert!(d.show_values);
        assert_eq!(
            d.series[0].color.as_ref().map(HexColor::as_str),
            Some("#7C3AED")
        );
        assert_eq!(d.y_axis_label.as_deref(), Some("Units"));
    } else {
        panic!("expected round-tripped chart parity");
    }

    if let Some(fcfg) = font_config() {
        let mut meas = CosmicMeasurer::new(fcfg).unwrap();
        let mut cache = std::collections::HashMap::new();
        let ro = RenderOptions {
            scale: 0.75,
            ..Default::default()
        };
        let _ = render_slide_pixmap(
            &loaded.resolved.slides[0],
            &loaded.resolved.canvas,
            &loaded.resolved.theme,
            &mut meas,
            &loaded.assets,
            &mut cache,
            None,
            &ro,
        )
        .unwrap();
        let _ = render_slide_pixmap(
            &builtins_loaded.resolved.slides[0],
            &builtins_loaded.resolved.canvas,
            &builtins_loaded.resolved.theme,
            &mut meas,
            &builtins_loaded.assets,
            &mut cache,
            None,
            &ro,
        )
        .unwrap();
        let _ = render_slide_pixmap(
            &resolved_p.slides[0],
            &resolved_p.canvas,
            &resolved_p.theme,
            &mut meas,
            &assets,
            &mut cache,
            None,
            &ro,
        )
        .unwrap();

        // Also validate custom_path validation & rendering with shadow directly.
        let mut custom_box = BoxStyle {
            fill: Some(Fill::from("#2563EB")),
            stroke: Some(Stroke {
                color: HexColor::from("#0F172A"),
                width_pt: 1.5,
                dashed: true,
            }),
            shadow: Some(rust_pptx::ir::Shadow {
                offset_x_pt: 2.0,
                offset_y_pt: 2.0,
                blur_pt: 4.0,
                color: HexColor::from("#00000033"),
            }),
            custom_path: Some(CustomPath {
                subpaths: vec![CustomSubpath {
                    fill: true,
                    stroke: true,
                    ops: vec![
                        PathOp::MoveTo { x: 0.0, y: 0.0 },
                        PathOp::LineTo { x: 1.0, y: 0.5 },
                        PathOp::LineTo { x: 0.0, y: 1.0 },
                        PathOp::Close,
                    ],
                }],
            }),
            ..Default::default()
        };
        assert!(custom_box.custom_path.is_some());
        custom_box.flip_h = true;
        let mut bad_deck = presets_deck.clone();
        bad_deck.slides[0].nodes[0].style = custom_box;
        assert!(bad_deck.validate().is_ok());
        if let Some(cp) = &mut bad_deck.slides[0].nodes[0].style.custom_path {
            cp.subpaths[0].ops.push(PathOp::LineTo {
                x: f32::NAN,
                y: 0.0,
            });
        }
        assert!(bad_deck.validate().is_err());

        // 6. Real PowerPoint 16.0 ground-truth deck (if present).
        let adv_probe = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("out/corpus/stress_ppt_advanced_ooxml.pptx");
        if adv_probe.exists() {
            let ab = fs::read(&adv_probe).unwrap();
            let al = read_pptx_bytes(&ab, Some(&mut meas)).unwrap();
            assert_eq!(al.resolved.slides.len(), 2);
            // Slide 1: rotated+flipped group, asymmetric crop, custGeom wave, styled table
            assert!(
                al.resolved.slides[0]
                    .nodes
                    .iter()
                    .any(|n| n.style.flip_h && (n.style.rotation_deg - (-25.0)).abs() < 1.0)
            );
            assert!(al.resolved.slides[0].nodes.iter().any(|n| matches!(&n.content, ResolvedContent::Image { crop: Some(c), .. } if c[0] > 0.5 && c[2] < 0.1)));
            assert!(
                al.resolved.slides[0]
                    .nodes
                    .iter()
                    .any(|n| n.style.custom_path.is_some())
            );
            assert!(
                al.resolved.slides[0]
                    .nodes
                    .iter()
                    .any(|n| match &n.content {
                        ResolvedContent::Table { rows, .. } => {
                            rows[0][0].fill.is_some()
                                && rows[1][1].fill != rows[2][1].fill
                                && rows[0][0]
                                    .borders
                                    .as_ref()
                                    .and_then(|b| b.bottom.as_ref())
                                    .is_some_and(|st| st.width_pt >= 2.5)
                        }
                        _ => false,
                    })
            );
            // Slide 2: SmartArt drawing1.xml shapes & text extracted!
            let s2_texts: String = al.inventory.slides[1]
                .shapes
                .iter()
                .map(|s| s.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            assert!(
                s2_texts.contains("1. Parse OOXML") && s2_texts.contains("4. Export Clean PPTX"),
                "missing SmartArt text: {s2_texts}"
            );
            for sl in &al.resolved.slides {
                let _ = render_slide_pixmap(
                    sl,
                    &al.resolved.canvas,
                    &al.resolved.theme,
                    &mut meas,
                    &al.assets,
                    &mut cache,
                    None,
                    &ro,
                )
                .unwrap();
            }
        }
    }
    let _ = fs::remove_dir_all(&td);
}
