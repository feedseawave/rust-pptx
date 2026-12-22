mod common;

use rust_pptx::assets::{
    AssetError, AssetFormat, AssetStore, compute_fit_rects, decode_to_pixmap, detect_format,
    encode_pixmap_png, load_asset_from_bytes, rasterize_svg_pixmap, rasterize_svg_png,
};
use rust_pptx::charts::{
    build_chart_xlsx, render_chart_data, render_chart_xml, render_chart_xml_with_workbook,
};
use rust_pptx::critique::{
    ClipBoundary, CritiqueIssue, IssueDetail, OverflowAxis, Severity, SlideEdge, critique_deck,
    critique_resolved,
};
use rust_pptx::export_pptx::{
    ExportOptions, export_pptx_to_bytes, export_pptx_to_bytes_with_assets,
};
use rust_pptx::ir::{
    Anchor, AspectRatio, BoxStyle, BulletMarker, Canvas, ChartData, ChartKind, ChartSeries,
    ContainerLayout, Deck, DeckConstraints, DeckMeta, DecorRole, DecorShape, Dim, Edges, Fill,
    GradientSpec, GradientStop, HexColor, ImageFit, LayoutMode, LineSpacingMode, LinearGradient,
    Node, NodeConstraints, NodeKind, Placement, Rect, Slide, TextRole, TextStyle,
    TextStyleOverride, TextWrap, Theme,
};
use rust_pptx::layout::{LayoutOptions, layout_deck, layout_deck_with_assets};
use rust_pptx::measure::{
    ApproximateMeasurer, CosmicMeasurer, EffectiveFontUsage, FontConfig, LoadedFontSummary,
    MissingGlyphRecord, TextMeasurer,
};
use rust_pptx::ooxml_ops::{
    AddSlideSource, FixOptions, ReplaceSpec, add_slide_pptx, clean_pptx_bytes, fix_pptx_bytes,
    pack_pptx, rearrange_pptx_bytes, replace_pptx_bytes, unpack_pptx, validate_pptx_bytes,
};
use rust_pptx::ooxml_read::read_pptx_bytes;
use rust_pptx::patch::{PatchError, PatchOp, apply_patches, suggest_patches};
use rust_pptx::pipeline::{LoopOptions, format_font_report, run_pipeline};
use rust_pptx::render_png::{
    RenderError, RenderOptions, ThumbnailOptions, render_deck_pngs, render_slide_png,
    render_thumbnail_grid,
};
use rust_pptx::security::{
    MAX_IMAGE_DIM, MAX_XML_DEPTH, SecurityError, ZipBudget, owner_part_for_rels, read_file_bounded,
    read_zip_entry_bounded, reject_xml_dtd_and_check_depth, resolve_asset_path, resolve_opc_target,
    validate_hyperlink_url, validate_zip_entry_name, write_file_atomic,
};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Cursor, Read, Write};
use std::path::PathBuf;
use tiny_skia::{Color, Pixmap};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

fn temp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("rust-pptx-cov-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

fn mounted_measurer() -> Option<CosmicMeasurer> {
    let existing = common::discover_basic_font_paths();
    if existing.is_empty() {
        return None;
    }
    CosmicMeasurer::new(FontConfig {
        font_dirs: existing,
        allow_system_fonts: false,
        locale: "zh-CN".into(),
        ..Default::default()
    })
    .ok()
}

fn node(id: &str, kind: NodeKind) -> Node {
    Node {
        id: id.to_string(),
        placement: Placement::Flow,
        width: Dim::Auto,
        height: Dim::Auto,
        margin: Edges::default(),
        flex_grow: 0.0,
        flex_shrink: 1.0,
        z_index: 0,
        style: BoxStyle::default(),
        constraints: NodeConstraints::default(),
        kind,
    }
}

fn make_png_with_color(w: u32, h: u32, ct: png::ColorType, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut enc = png::Encoder::new(&mut out, w, h);
    enc.set_color(ct);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header().unwrap().write_image_data(data).unwrap();
    out
}

#[test]
fn assets_formats_fits_encoding_and_error_paths() {
    assert_eq!(AssetFormat::Png.extension(), "png");
    assert_eq!(AssetFormat::Jpeg.extension(), "jpg");
    assert_eq!(AssetFormat::Svg.extension(), "svg");
    assert_eq!(AssetFormat::Png.content_type(), "image/png");
    assert_eq!(AssetFormat::Jpeg.content_type(), "image/jpeg");
    assert_eq!(AssetFormat::Svg.content_type(), "image/svg+xml");

    // 4 PNG color types: RGBA, RGB, GrayscaleAlpha, Grayscale
    let rgba = make_png_with_color(
        2,
        2,
        png::ColorType::Rgba,
        &[
            255, 0, 0, 255, 0, 255, 0, 128, 0, 0, 255, 0, 10, 20, 30, 200,
        ],
    );
    let rgb = make_png_with_color(
        2,
        2,
        png::ColorType::Rgb,
        &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12],
    );
    let ga = make_png_with_color(2, 1, png::ColorType::GrayscaleAlpha, &[128, 255, 200, 100]);
    let g = make_png_with_color(2, 1, png::ColorType::Grayscale, &[0, 255]);
    for bytes in [rgba, rgb, ga, g] {
        let a = load_asset_from_bytes(bytes).unwrap();
        assert_eq!(a.format, AssetFormat::Png);
        let pm = decode_to_pixmap(&a, 10, 10).unwrap();
        assert_eq!(pm.width(), a.width_px);
    }

    // Real JPEG from examples/assets/photo.jpg
    let jpg_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples/assets/photo.jpg");
    let mut store = AssetStore::new();
    let j1 = store.insert_file("p1", &jpg_path).unwrap().clone();
    assert_eq!(j1.format, AssetFormat::Jpeg);
    assert_eq!(j1.width_px, 160);
    // Repeat insert_file hits key cache
    let _ = store.insert_file("p1", &jpg_path).unwrap();
    // Different key, identical bytes -> deduplicated by SHA-256
    let _ = store.insert_file("p2", &jpg_path).unwrap();
    assert_eq!(store.len_unique(), 1);
    let jpm = decode_to_pixmap(&j1, 80, 50).unwrap();
    assert_eq!((jpm.width(), jpm.height()), (160, 100));

    // Opaque encode uses RGB24; transparent encode uses RGBA32
    let mut opaque_pm = Pixmap::new(8, 8).unwrap();
    opaque_pm.fill(Color::from_rgba8(10, 20, 30, 255));
    let enc_fast = encode_pixmap_png(&opaque_pm, true).unwrap();
    let enc_bal = encode_pixmap_png(&opaque_pm, false).unwrap();
    let info_rgb = png::Decoder::new(Cursor::new(&enc_fast))
        .read_info()
        .unwrap();
    assert_eq!(info_rgb.info().color_type, png::ColorType::Rgb);
    assert!(enc_bal.starts_with(b"\x89PNG\r\n\x1a\n"));

    let mut alpha_pm = Pixmap::new(4, 4).unwrap();
    alpha_pm.fill(Color::from_rgba8(10, 20, 30, 0));
    let enc_a = encode_pixmap_png(&alpha_pm, true).unwrap();
    let info_rgba = png::Decoder::new(Cursor::new(&enc_a)).read_info().unwrap();
    assert_eq!(info_rgba.info().color_type, png::ColorType::Rgba);

    // SVG with <?xml ...?> header and external image href (blocked safely, no panic)
    let svg_xml = br##"<?xml version="1.0"?><svg xmlns="http://www.w3.org/2000/svg" width="32" height="32"><rect width="32" height="32" fill="#2563EB"/><image href="https://evil.example/x.png" width="10" height="10"/><image href="data:image/png;base64,iVBORw0KGgo=" width="10" height="10"/></svg>"##;
    assert_eq!(detect_format(svg_xml), Some(AssetFormat::Svg));
    let svg_asset = load_asset_from_bytes(svg_xml.to_vec()).unwrap();
    assert_eq!((svg_asset.width_px, svg_asset.height_px), (32, 32));
    let _ = rasterize_svg_pixmap(svg_xml, 64, 64).unwrap();
    let spng = rasterize_svg_png(svg_xml, 48, 48).unwrap();
    assert!(spng.starts_with(b"\x89PNG\r\n\x1a\n"));

    // Error paths
    assert!(matches!(
        load_asset_from_bytes(b"not-an-image".to_vec()),
        Err(AssetError::UnsupportedFormat)
    ));
    assert!(matches!(
        load_asset_from_bytes(b"\x89PNG\r\n\x1a\nshort".to_vec()),
        Err(AssetError::PngDecode(_))
    ));
    assert!(matches!(
        load_asset_from_bytes(b"\xFF\xD8\xFF\x00".to_vec()),
        Err(AssetError::JpegDecode(_))
    ));
    let dtd_svg =
        br#"<!DOCTYPE svg><svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"/>"#;
    assert!(load_asset_from_bytes(dtd_svg.to_vec()).is_err());
    let bad_utf8_svg = b"<svg xmlns='http://www.w3.org/2000/svg'>\xFF\xFE</svg>";
    assert!(load_asset_from_bytes(bad_utf8_svg.to_vec()).is_err());
    let bad_svg = b"<svg xmlns='http://www.w3.org/2000/svg'><broken";
    assert!(matches!(
        load_asset_from_bytes(bad_svg.to_vec()),
        Err(AssetError::Security(_))
    ));
    let wrong_ns_svg = b"<svg xmlns='http://wrong.ns'/>";
    assert!(matches!(
        load_asset_from_bytes(wrong_ns_svg.to_vec()),
        Err(AssetError::Svg(_))
    ));
    // Oversized PNG header (> MAX_IMAGE_DIM)
    let mut big_png = make_png_with_color(1, 1, png::ColorType::Rgb, &[0, 0, 0]);
    let big_w = (MAX_IMAGE_DIM + 10).to_be_bytes();
    big_png[16..20].copy_from_slice(&big_w);
    assert!(load_asset_from_bytes(big_png).is_err());

    // compute_fit_rects all 3 fits x wide/tall
    let dst = Rect::new(10.0, 20.0, 100.0, 100.0);
    let (uv, dr) = compute_fit_rects(200, 100, dst, ImageFit::Stretch);
    assert_eq!((uv.width, dr.width, dr.height), (1.0, 100.0, 100.0));
    let (_, dr_cw) = compute_fit_rects(200, 100, dst, ImageFit::Contain);
    assert!((dr_cw.height - 50.0).abs() < 0.01);
    let (_, dr_ct) = compute_fit_rects(100, 200, dst, ImageFit::Contain);
    assert!((dr_ct.width - 50.0).abs() < 0.01);
    let (uv_kw, _) = compute_fit_rects(200, 100, dst, ImageFit::Cover);
    assert!((uv_kw.width - 0.5).abs() < 0.01);
    let (uv_kt, _) = compute_fit_rects(100, 200, dst, ImageFit::Cover);
    assert!((uv_kt.height - 0.5).abs() < 0.01);
}

#[test]
fn charts_all_kinds_xlsx_formula_safety_and_edge_cases() {
    let theme = Theme::default();
    let kinds = [
        ChartKind::Bar,
        ChartKind::Line,
        ChartKind::Area,
        ChartKind::Pie,
        ChartKind::Doughnut,
        ChartKind::Scatter,
        ChartKind::Combo,
    ];
    let data = ChartData {
        categories: vec![" Q1 ".into(), "=SUM(A1:A2)".into(), "Q3".into()],
        series: vec![
            ChartSeries {
                name: "Rev".into(),
                values: vec![12_500.0, -3_200.5, 2_500_000.0],
                color: Some(HexColor::from("#2563EB")),
                ..Default::default()
            },
            ChartSeries {
                name: "Cost".into(),
                values: vec![f64::NAN, 1_000.0, f64::INFINITY],
                color: None,
                ..Default::default()
            },
        ],
        show_legend: true,
        show_values: true,
        stacked: false,
        y_axis_label: Some("USD".into()),
        ..Default::default()
    };

    for &k in &kinds {
        let inline = render_chart_xml("Title", k, &data, &theme, "zh-CN").unwrap();
        assert!(
            std::str::from_utf8(&inline)
                .unwrap()
                .contains("c:chartSpace")
        );
        let ext =
            render_chart_xml_with_workbook("", k, &data, &theme, "zh-CN", Some("rId1")).unwrap();
        let ext_s = std::str::from_utf8(&ext).unwrap();
        assert!(ext_s.contains("c:externalData"));
        assert!(ext_s.contains("c:date1904"));

        let xlsx = build_chart_xlsx(k, &data).unwrap();
        let mut z = ZipArchive::new(Cursor::new(xlsx)).unwrap();
        let mut sst = String::new();
        z.by_name("xl/sharedStrings.xml")
            .unwrap()
            .read_to_string(&mut sst)
            .unwrap();
        assert!(sst.contains("Rev"));
        if k != ChartKind::Scatter {
            // Formula-looking label stored strictly as literal shared string, whitespace preserved.
            assert!(sst.contains("=SUM(A1:A2)"));
            assert!(sst.contains("xml:space=\"preserve\""));
        }
    }

    // > 26 series exercises multi-letter Excel column names (AA, AB)
    let many_series: Vec<ChartSeries> = (0..28)
        .map(|i| ChartSeries {
            name: format!("S{i}"),
            values: vec![i as f64 + 1.0],
            color: None,
            ..Default::default()
        })
        .collect();
    let wide = ChartData {
        categories: vec!["X".into()],
        series: many_series,
        show_legend: false,
        show_values: false,
        stacked: true,
        y_axis_label: None,
        ..Default::default()
    };
    let wide_xml = String::from_utf8(
        render_chart_xml_with_workbook(
            "Wide",
            ChartKind::Bar,
            &wide,
            &theme,
            "en-US",
            Some("rId1"),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(wide_xml.contains("Sheet1!$AC$1"));
    let wide_xlsx = build_chart_xlsx(ChartKind::Bar, &wide).unwrap();
    let mut wz = ZipArchive::new(Cursor::new(wide_xlsx)).unwrap();
    let mut s1 = String::new();
    wz.by_name("xl/worksheets/sheet1.xml")
        .unwrap()
        .read_to_string(&mut s1)
        .unwrap();
    assert!(s1.contains("r=\"AC1\""));
    assert!(!s1.contains("<f>"));

    // Empty / constant / tiny-rect chart rendering
    let flat = ChartData {
        categories: vec!["A".into()],
        series: vec![ChartSeries {
            name: "Zero".into(),
            values: vec![0.0],
            color: None,
            ..Default::default()
        }],
        show_legend: false,
        show_values: true,
        stacked: false,
        y_axis_label: None,
        ..Default::default()
    };
    let empty = ChartData {
        categories: vec![],
        series: vec![],
        show_legend: false,
        show_values: false,
        stacked: false,
        y_axis_label: None,
        ..Default::default()
    };
    if let Some(mut meas) = mounted_measurer() {
        let mut pm = Pixmap::new(320, 240).unwrap();
        let mut noop = |_p: &mut Pixmap,
                        _t: &str,
                        _s: &TextStyle,
                        _th: &Theme,
                        _r: Rect,
                        _c: rust_pptx::ir::Rgba,
                        _m: &mut CosmicMeasurer,
                        _sc: f32| {};
        for &k in &kinds {
            render_chart_data(
                &mut pm,
                Rect::new(0.0, 0.0, 200.0, 150.0),
                "T",
                k,
                &data,
                Some("cap"),
                &theme,
                &mut meas,
                0.9,
                1.0,
                &mut noop,
            );
            render_chart_data(
                &mut pm,
                Rect::new(0.0, 0.0, 10.0, 10.0),
                "T",
                k,
                &data,
                None,
                &theme,
                &mut meas,
                1.0,
                1.0,
                &mut noop,
            );
            render_chart_data(
                &mut pm,
                Rect::new(0.0, 0.0, 200.0, 150.0),
                "",
                k,
                &flat,
                None,
                &theme,
                &mut meas,
                1.0,
                1.0,
                &mut noop,
            );
            render_chart_data(
                &mut pm,
                Rect::new(0.0, 0.0, 200.0, 150.0),
                "",
                k,
                &empty,
                None,
                &theme,
                &mut meas,
                1.0,
                1.0,
                &mut noop,
            );
        }
        render_chart_data(
            &mut pm,
            Rect::new(0.0, 0.0, 200.0, 150.0),
            "Stacked",
            ChartKind::Bar,
            &wide,
            None,
            &theme,
            &mut meas,
            1.0,
            1.0,
            &mut noop,
        );
        let mut stacked_area = data.clone();
        stacked_area.stacked = true;
        render_chart_data(
            &mut pm,
            Rect::new(0.0, 0.0, 200.0, 150.0),
            "Area",
            ChartKind::Area,
            &stacked_area,
            None,
            &theme,
            &mut meas,
            1.0,
            1.0,
            &mut noop,
        );
    }
}

#[test]
fn patch_all_13_ops_errors_and_suggest_4_directions() {
    let mut deck = Deck {
        schema_version: "0.2.0".into(),
        meta: DeckMeta::default(),
        canvas: Canvas::widescreen_16_9(),
        theme: Theme::default(),
        constraints: DeckConstraints::default(),
        line_spacing_mode: LineSpacingMode::ExactPt,
        slides: vec![Slide {
            id: "s1".into(),
            title: None,
            background: None,
            pattern: None,
            safe_margin: None,
            layout_name: None,
            layout: ContainerLayout::default(),
            nodes: vec![
                node(
                    "t",
                    NodeKind::Title {
                        text: "Title".into(),
                        runs: vec![],
                        text_style: None,
                    },
                ),
                node(
                    "sub",
                    NodeKind::Subtitle {
                        text: "Sub".into(),
                        runs: vec![],
                        text_style: None,
                    },
                ),
                node(
                    "b",
                    NodeKind::Body {
                        text: "Body".into(),
                        runs: vec![],
                        role: TextRole::Body,
                        text_style: None,
                    },
                ),
                Node {
                    height: Dim::Pt(40.0),
                    kind: NodeKind::Container {
                        layout: ContainerLayout {
                            mode: LayoutMode::Column,
                            gap_pt: 8.0,
                            ..Default::default()
                        },
                        children: vec![node(
                            "inner",
                            NodeKind::Body {
                                text: "Long ".repeat(40),
                                runs: vec![],
                                role: TextRole::Body,
                                text_style: Some(TextStyleOverride {
                                    size_pt: Some(12.0),
                                    ..Default::default()
                                }),
                            },
                        )],
                    },
                    ..node(
                        "card",
                        NodeKind::Container {
                            layout: ContainerLayout::default(),
                            children: vec![],
                        },
                    )
                },
                node(
                    "cards",
                    NodeKind::Cards {
                        columns: 2,
                        gap_pt: 10.0,
                        row_gap_pt: None,
                        card_style: None,
                        children: vec![],
                    },
                ),
                node(
                    "bl",
                    NodeKind::BulletList {
                        items: vec!["one".into()],
                        marker: BulletMarker::Disc,
                        item_gap_pt: 8.0,
                        indent_pt: 16.0,
                        text_style: None,
                    },
                ),
                node(
                    "dec",
                    NodeKind::Decor {
                        role: DecorRole::Badge,
                        shape: DecorShape::Pill,
                        label: Some("old".into()),
                        text_style: None,
                        svg_path: None,
                    },
                ),
                Node {
                    placement: Placement::Absolute {
                        anchor: Anchor::SafeArea,
                        x_pt: 10.0,
                        y_pt: 10.0,
                    },
                    width: Dim::Pt(100.0),
                    height: Dim::Pt(30.0),
                    ..node(
                        "abs",
                        NodeKind::Body {
                            text: "Abs".into(),
                            runs: vec![],
                            role: TextRole::Body,
                            text_style: None,
                        },
                    )
                },
                Node {
                    placement: Placement::Absolute {
                        anchor: Anchor::Slide,
                        x_pt: 20.0,
                        y_pt: 20.0,
                    },
                    constraints: NodeConstraints {
                        lock_size: true,
                        lock_position: true,
                        lock_text: true,
                        ..Default::default()
                    },
                    ..node(
                        "locked",
                        NodeKind::Body {
                            text: "Lock".into(),
                            runs: vec![],
                            role: TextRole::Body,
                            text_style: None,
                        },
                    )
                },
                Node {
                    constraints: NodeConstraints {
                        lock_text: true,
                        ..Default::default()
                    },
                    ..node(
                        "locked-bl",
                        NodeKind::BulletList {
                            items: vec!["x".into()],
                            marker: BulletMarker::Disc,
                            item_gap_pt: 4.0,
                            indent_pt: 12.0,
                            text_style: None,
                        },
                    )
                },
            ],
            connectors: Vec::new(),
            notes: None,
            footer: None,
            show_slide_number: false,
            transition: None,
            hidden: false,
        }],
    };

    // Valid application of all 13 PatchOps
    let ops = vec![
        PatchOp::SetFontSize {
            slide_id: "s1".into(),
            node_id: "t".into(),
            size_pt: 30.0,
        },
        PatchOp::ScaleFontSize {
            slide_id: "s1".into(),
            node_id: "sub".into(),
            factor: 0.85,
            min_pt: 12.0,
        },
        PatchOp::SetLineHeight {
            slide_id: "s1".into(),
            node_id: "b".into(),
            line_height: 1.25,
        },
        PatchOp::SetHeight {
            slide_id: "s1".into(),
            node_id: "abs".into(),
            height: Dim::Pt(50.0),
        },
        PatchOp::SetWidth {
            slide_id: "s1".into(),
            node_id: "abs".into(),
            width: Dim::Pt(120.0),
        },
        PatchOp::SetPadding {
            slide_id: "s1".into(),
            node_id: "card".into(),
            padding: Edges::uniform(8.0),
        },
        PatchOp::SetGap {
            slide_id: "s1".into(),
            node_id: "card".into(),
            gap_pt: 4.0,
        },
        PatchOp::SetGap {
            slide_id: "s1".into(),
            node_id: "cards".into(),
            gap_pt: 6.0,
        },
        PatchOp::SetGap {
            slide_id: "s1".into(),
            node_id: "bl".into(),
            gap_pt: 3.0,
        },
        PatchOp::SetPosition {
            slide_id: "s1".into(),
            node_id: "abs".into(),
            x_pt: 30.0,
            y_pt: 40.0,
        },
        PatchOp::SetTextColor {
            slide_id: "s1".into(),
            node_id: "b".into(),
            color: HexColor::from("#1E293B"),
        },
        PatchOp::SetBackgroundColor {
            slide_id: "s1".into(),
            node_id: "card".into(),
            color: Fill::Solid(HexColor::from("#FFFFFF")),
        },
        PatchOp::ReplaceText {
            slide_id: "s1".into(),
            node_id: "b".into(),
            text: "New".into(),
        },
        PatchOp::ReplaceText {
            slide_id: "s1".into(),
            node_id: "dec".into(),
            text: "new-badge".into(),
        },
        PatchOp::SetBullets {
            slide_id: "s1".into(),
            node_id: "bl".into(),
            items: vec!["a".into(), "b".into()],
        },
        PatchOp::SetConstraints {
            slide_id: "s1".into(),
            node_id: "abs".into(),
            constraints: NodeConstraints {
                allow_overflow: true,
                ..Default::default()
            },
        },
    ];
    deck = apply_patches(&deck, &ops).unwrap();

    // Error variants
    assert!(matches!(
        apply_patches(
            &deck,
            &[PatchOp::SetFontSize {
                slide_id: "nope".into(),
                node_id: "t".into(),
                size_pt: 20.0
            }]
        ),
        Err(PatchError::SlideNotFound(_))
    ));
    assert!(matches!(
        apply_patches(
            &deck,
            &[PatchOp::SetFontSize {
                slide_id: "s1".into(),
                node_id: "nope".into(),
                size_pt: 20.0
            }]
        ),
        Err(PatchError::NodeNotFound { .. })
    ));
    assert!(matches!(
        apply_patches(
            &deck,
            &[PatchOp::SetFontSize {
                slide_id: "s1".into(),
                node_id: "t".into(),
                size_pt: f32::NAN
            }]
        ),
        Err(PatchError::InvalidValue(_))
    ));
    assert!(matches!(
        apply_patches(
            &deck,
            &[PatchOp::ScaleFontSize {
                slide_id: "s1".into(),
                node_id: "t".into(),
                factor: -1.0,
                min_pt: 10.0
            }]
        ),
        Err(PatchError::InvalidValue(_))
    ));
    assert!(matches!(
        apply_patches(
            &deck,
            &[PatchOp::ScaleFontSize {
                slide_id: "s1".into(),
                node_id: "card".into(),
                factor: 0.9,
                min_pt: 10.0
            }]
        ),
        Err(PatchError::UnsupportedNodeKind { .. })
    ));
    assert!(matches!(
        apply_patches(
            &deck,
            &[PatchOp::SetLineHeight {
                slide_id: "s1".into(),
                node_id: "b".into(),
                line_height: 9.0
            }]
        ),
        Err(PatchError::InvalidValue(_))
    ));
    assert!(matches!(
        apply_patches(
            &deck,
            &[PatchOp::SetHeight {
                slide_id: "s1".into(),
                node_id: "locked".into(),
                height: Dim::Pt(20.0)
            }]
        ),
        Err(PatchError::SizeLocked(_))
    ));
    assert!(matches!(
        apply_patches(
            &deck,
            &[PatchOp::SetWidth {
                slide_id: "s1".into(),
                node_id: "locked".into(),
                width: Dim::Pt(20.0)
            }]
        ),
        Err(PatchError::SizeLocked(_))
    ));
    assert!(matches!(
        apply_patches(
            &deck,
            &[PatchOp::SetPadding {
                slide_id: "s1".into(),
                node_id: "b".into(),
                padding: Edges {
                    top: -1.0,
                    ..Edges::default()
                }
            }]
        ),
        Err(PatchError::InvalidValue(_))
    ));
    assert!(matches!(
        apply_patches(
            &deck,
            &[PatchOp::SetGap {
                slide_id: "s1".into(),
                node_id: "b".into(),
                gap_pt: -1.0
            }]
        ),
        Err(PatchError::InvalidValue(_))
    ));
    assert!(matches!(
        apply_patches(
            &deck,
            &[PatchOp::SetGap {
                slide_id: "s1".into(),
                node_id: "b".into(),
                gap_pt: 2.0
            }]
        ),
        Err(PatchError::UnsupportedNodeKind { .. })
    ));
    assert!(matches!(
        apply_patches(
            &deck,
            &[PatchOp::SetPosition {
                slide_id: "s1".into(),
                node_id: "abs".into(),
                x_pt: f32::INFINITY,
                y_pt: 0.0
            }]
        ),
        Err(PatchError::InvalidValue(_))
    ));
    assert!(matches!(
        apply_patches(
            &deck,
            &[PatchOp::SetPosition {
                slide_id: "s1".into(),
                node_id: "locked".into(),
                x_pt: 0.0,
                y_pt: 0.0
            }]
        ),
        Err(PatchError::PositionLocked(_))
    ));
    assert!(matches!(
        apply_patches(
            &deck,
            &[PatchOp::SetPosition {
                slide_id: "s1".into(),
                node_id: "b".into(),
                x_pt: 0.0,
                y_pt: 0.0
            }]
        ),
        Err(PatchError::UnsupportedNodeKind { .. })
    ));
    assert!(matches!(
        apply_patches(
            &deck,
            &[PatchOp::SetTextColor {
                slide_id: "s1".into(),
                node_id: "b".into(),
                color: HexColor::from("bad")
            }]
        ),
        Err(PatchError::InvalidValue(_))
    ));
    assert!(matches!(
        apply_patches(
            &deck,
            &[PatchOp::SetBackgroundColor {
                slide_id: "s1".into(),
                node_id: "b".into(),
                color: Fill::Solid(HexColor::from("bad"))
            }]
        ),
        Err(PatchError::InvalidValue(_))
    ));
    assert!(matches!(
        apply_patches(
            &deck,
            &[PatchOp::ReplaceText {
                slide_id: "s1".into(),
                node_id: "locked".into(),
                text: "x".into()
            }]
        ),
        Err(PatchError::TextLocked(_))
    ));
    assert!(matches!(
        apply_patches(
            &deck,
            &[PatchOp::ReplaceText {
                slide_id: "s1".into(),
                node_id: "card".into(),
                text: "x".into()
            }]
        ),
        Err(PatchError::UnsupportedNodeKind { .. })
    ));
    assert!(matches!(
        apply_patches(
            &deck,
            &[PatchOp::SetBullets {
                slide_id: "s1".into(),
                node_id: "locked-bl".into(),
                items: vec![]
            }]
        ),
        Err(PatchError::TextLocked(_))
    ));
    assert!(matches!(
        apply_patches(
            &deck,
            &[PatchOp::SetBullets {
                slide_id: "s1".into(),
                node_id: "b".into(),
                items: vec![]
            }]
        ),
        Err(PatchError::UnsupportedNodeKind { .. })
    ));

    // suggest_patches: horizontal overflow, all 4 clip edges, ancestor expansion, and overlap pushed near bottom-right corner
    let clip_deck = Deck {
        schema_version: "0.2.0".into(),
        meta: DeckMeta::default(),
        canvas: Canvas::widescreen_16_9(),
        theme: Theme::default(),
        constraints: DeckConstraints {
            check_safe_margin: true,
            ..Default::default()
        },
        line_spacing_mode: LineSpacingMode::ExactPt,
        slides: vec![Slide {
            id: "s".into(),
            title: None,
            background: None,
            pattern: None,
            safe_margin: None,
            layout_name: None,
            layout: ContainerLayout::default(),
            nodes: vec![
                Node {
                    placement: Placement::Absolute {
                        anchor: Anchor::Slide,
                        x_pt: -10.0,
                        y_pt: -10.0,
                    },
                    width: Dim::Pt(80.0),
                    height: Dim::Pt(30.0),
                    ..node(
                        "cl-tl",
                        NodeKind::Body {
                            text: "TL".into(),
                            runs: vec![],
                            role: TextRole::Body,
                            text_style: None,
                        },
                    )
                },
                Node {
                    placement: Placement::Absolute {
                        anchor: Anchor::Slide,
                        x_pt: 920.0,
                        y_pt: 520.0,
                    },
                    width: Dim::Pt(80.0),
                    height: Dim::Pt(40.0),
                    ..node(
                        "cl-br",
                        NodeKind::Body {
                            text: "BR".into(),
                            runs: vec![],
                            role: TextRole::Body,
                            text_style: None,
                        },
                    )
                },
                Node {
                    placement: Placement::Absolute {
                        anchor: Anchor::SafeArea,
                        x_pt: 100.0,
                        y_pt: 100.0,
                    },
                    width: Dim::Pt(40.0),
                    height: Dim::Pt(24.0),
                    ..node(
                        "hov",
                        NodeKind::Body {
                            text: "VeryLongUnwrappedSingleLineToken".into(),
                            runs: vec![],
                            role: TextRole::Body,
                            text_style: Some(TextStyleOverride {
                                wrap: Some(TextWrap::None),
                                ..Default::default()
                            }),
                        },
                    )
                },
                // Anchor near bottom-right of safe area so mover must shift up or left!
                Node {
                    placement: Placement::Absolute {
                        anchor: Anchor::Slide,
                        x_pt: 780.0,
                        y_pt: 440.0,
                    },
                    width: Dim::Pt(120.0),
                    height: Dim::Pt(60.0),
                    constraints: NodeConstraints {
                        lock_position: true,
                        ..Default::default()
                    },
                    ..node(
                        "pin",
                        NodeKind::Body {
                            text: "Pin".into(),
                            runs: vec![],
                            role: TextRole::Body,
                            text_style: None,
                        },
                    )
                },
                Node {
                    placement: Placement::Absolute {
                        anchor: Anchor::Slide,
                        x_pt: 760.0,
                        y_pt: 430.0,
                    },
                    width: Dim::Pt(120.0),
                    height: Dim::Pt(60.0),
                    ..node(
                        "mv",
                        NodeKind::Body {
                            text: "Mv".into(),
                            runs: vec![],
                            role: TextRole::Body,
                            text_style: None,
                        },
                    )
                },
                // Unlocked fixed-height card with overflowing bullet at min_font_pt
                Node {
                    placement: Placement::Absolute {
                        anchor: Anchor::Slide,
                        x_pt: 200.0,
                        y_pt: 160.0,
                    },
                    width: Dim::Pt(220.0),
                    height: Dim::Pt(30.0),
                    ..node(
                        "anc",
                        NodeKind::Container {
                            layout: ContainerLayout::default(),
                            children: vec![node(
                                "child-bl",
                                NodeKind::BulletList {
                                    items: vec![
                                        "Line one with text".into(),
                                        "Line two with text".into(),
                                        "Line three with text".into(),
                                    ],
                                    marker: BulletMarker::Disc,
                                    item_gap_pt: 10.0,
                                    indent_pt: 12.0,
                                    text_style: Some(TextStyleOverride {
                                        size_pt: Some(12.0),
                                        line_height: Some(1.6),
                                        ..Default::default()
                                    }),
                                },
                            )],
                        },
                    )
                },
            ],
            connectors: Vec::new(),
            notes: None,
            footer: None,
            show_slide_number: false,
            transition: None,
            hidden: false,
        }],
    };
    let mut meas = ApproximateMeasurer::new();
    let res = layout_deck(&clip_deck, &mut meas).unwrap();
    let rep = critique_deck(&clip_deck, &res);
    let suggested = suggest_patches(&clip_deck, &res, &rep);
    assert!(
        suggested
            .iter()
            .any(|o| matches!(o, PatchOp::SetWidth { node_id, .. } if node_id == "hov"))
    );
    assert!(
        suggested
            .iter()
            .any(|o| matches!(o, PatchOp::SetPosition { node_id, .. } if node_id == "mv"))
    );
    assert!(
        suggested
            .iter()
            .any(|o| matches!(o, PatchOp::SetPosition { node_id, .. } if node_id == "cl-tl"))
    );
    assert!(
        suggested
            .iter()
            .any(|o| matches!(o, PatchOp::SetPosition { node_id, .. } if node_id == "cl-br"))
    );
    assert!(
        suggested
            .iter()
            .any(|o| matches!(o, PatchOp::SetHeight { node_id, .. } if node_id == "anc"))
    );

    // pipeline run_pipeline (auto_patch=false + auto_patch=true + cherry-pick + format_font_report)
    let r0 = run_pipeline(
        clip_deck.clone(),
        &mut meas,
        &LoopOptions {
            auto_patch: false,
            max_iters: 0,
            stop_on_zero_errors: false,
        },
    )
    .unwrap();
    assert_eq!(r0.iterations, 1);
    let r1 = run_pipeline(
        clip_deck,
        &mut meas,
        &LoopOptions {
            auto_patch: true,
            max_iters: 6,
            stop_on_zero_errors: false,
        },
    )
    .unwrap();
    assert!(r1.iterations >= 2);
    assert!(!r1.applied_patches.is_empty());

    let summary = LoadedFontSummary {
        total_faces: 2,
        unique_families: 2,
        dirs_loaded: vec![PathBuf::from("fonts/")],
        system_fonts_enabled: false,
        default_sans_serif: Some("Segoe UI".into()),
    };
    let empty_rep = format_font_report(&summary, &[], &[]);
    assert!(empty_rep.contains("(none recorded)"));
    let full_rep = format_font_report(
        &summary,
        &[
            EffectiveFontUsage {
                family: "Segoe UI".into(),
                post_script_name: "SegoeUI".into(),
                weight: 400,
                style: "normal".into(),
                source: "s.ttf".into(),
                glyph_count: 10,
                is_fallback: false,
            },
            EffectiveFontUsage {
                family: "Arial".into(),
                post_script_name: "Arial".into(),
                weight: 400,
                style: "normal".into(),
                source: "a.ttf".into(),
                glyph_count: 2,
                is_fallback: true,
            },
        ],
        &[MissingGlyphRecord {
            slide_id: Some("s".into()),
            node_id: Some("n".into()),
            character: "\u{E000}".into(),
            codepoint: "U+E000".into(),
            requested_family: "Segoe UI".into(),
        }],
    );
    assert!(
        full_rep.contains("primary")
            && full_rep.contains("fallback")
            && full_rep.contains("U+E000")
    );
}

#[test]
fn security_ir_and_measure_edge_branches() {
    let td = temp_dir("sec");
    let sub = td.join("assets");
    fs::create_dir_all(&sub).unwrap();
    let f = sub.join("ok.txt");
    write_file_atomic(&f, b"hello").unwrap();
    assert!(matches!(
        read_file_bounded(&f, 2),
        Err(SecurityError::FileTooLarge { .. })
    ));
    assert!(resolve_asset_path("assets/ok.txt", &td, Some(&sub)).is_ok());
    assert!(resolve_asset_path("../outside.png", &td, Some(&sub)).is_err());
    assert!(resolve_asset_path("https://evil.example/a.png", &td, None).is_err());
    assert!(resolve_asset_path("bad\0name.png", &td, None).is_err());

    assert!(validate_zip_entry_name("ppt/slides/slide1.xml").is_ok());
    assert!(validate_zip_entry_name("../evil").is_err());
    assert!(validate_zip_entry_name("/abs/path").is_err());
    assert!(validate_zip_entry_name("a\\b").is_err());
    assert!(validate_zip_entry_name("C:drive").is_err());
    assert!(resolve_opc_target("ppt/slides/slide1.xml", "../../../../etc/passwd").is_err());
    assert_eq!(owner_part_for_rels("_rels/.rels").as_deref(), Some(""));
    assert_eq!(
        owner_part_for_rels("ppt/slides/_rels/slide1.xml.rels").as_deref(),
        Some("ppt/slides/slide1.xml")
    );
    assert_eq!(owner_part_for_rels("not-a-rels.xml"), None);

    let deep = format!(
        "{}x{}",
        "<a>".repeat(MAX_XML_DEPTH + 5),
        "</a>".repeat(MAX_XML_DEPTH + 5)
    );
    assert!(matches!(
        reject_xml_dtd_and_check_depth(&deep, "x.xml"),
        Err(SecurityError::XmlTooDeep { .. })
    ));

    for bad in [
        "javascript:alert(1)",
        "file:///C:/a",
        "data:text/html,hi",
        "ftp://x",
        "",
    ] {
        assert!(
            validate_hyperlink_url(bad).is_err(),
            "expected err for {bad}"
        );
    }
    for ok in [
        "https://example.com",
        "http://example.com",
        "mailto:a@b.com",
        "#slide-1",
    ] {
        assert!(validate_hyperlink_url(ok).is_ok(), "expected ok for {ok}");
    }

    // Compression ratio bomb (2 MiB of zeros compresses to ~2 KiB -> ratio > 200x)
    let mut bomb = Cursor::new(Vec::new());
    {
        let mut zw = ZipWriter::new(&mut bomb);
        zw.start_file(
            "zeros.bin",
            SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
        )
        .unwrap();
        zw.write_all(&vec![0u8; 2 * 1024 * 1024]).unwrap();
        zw.finish().unwrap();
    }
    let mut bz = ZipArchive::new(Cursor::new(bomb.into_inner())).unwrap();
    let mut budget = ZipBudget::standard();
    assert!(read_zip_entry_bounded(&mut bz, "zeros.bin", 10 * 1024 * 1024, &mut budget).is_err());

    // Deck::validate edge errors + 4:3 canvas
    let mut d = Deck {
        schema_version: "0.2.0".into(),
        meta: DeckMeta::default(),
        canvas: Canvas {
            width_pt: 720.0,
            height_pt: 540.0,
            aspect_ratio: AspectRatio::Standard4x3,
            safe_margin: Edges::uniform(24.0),
            preset: None,
            auto_height: false,
        },
        theme: Theme::default(),
        constraints: DeckConstraints::default(),
        line_spacing_mode: LineSpacingMode::ExactPt,
        slides: vec![],
    };
    assert!(d.validate().is_ok());
    d.canvas.width_pt = f32::NAN;
    assert!(d.validate().is_err());
    d.canvas.width_pt = 720.0;
    d.theme.accent = HexColor::from("not-hex");
    assert!(d.validate().is_err());
    d.theme.accent = HexColor::from("#2563EB");
    d.slides.push(Slide {
        id: "s".into(),
        title: None,
        background: Some(Fill::Gradient(LinearGradient {
            gradient: GradientSpec {
                angle_deg: 0.0,
                stops: vec![GradientStop {
                    pos: 0.0,
                    color: HexColor::from("#000000"),
                }],
            },
        })),
        pattern: None,
        safe_margin: None,
        layout_name: None,
        layout: ContainerLayout::default(),
        nodes: vec![],
        connectors: Vec::new(),
        notes: None,
        footer: None,
        show_slide_number: false,
        transition: None,
        hidden: false,
    });
    assert!(d.validate().is_err());
    d.slides[0].background = None;
    d.slides[0].nodes.push(node(
        "c0",
        NodeKind::Cards {
            columns: 0,
            gap_pt: 8.0,
            row_gap_pt: None,
            card_style: None,
            children: vec![],
        },
    ));
    assert!(d.validate().is_err());

    // CosmicMeasurer errors + missing glyph recording (.notdef)
    assert!(
        CosmicMeasurer::new(FontConfig {
            font_dirs: vec![td.join("no-such-dir")],
            allow_system_fonts: false,
            ..Default::default()
        })
        .is_err()
    );
    assert!(
        CosmicMeasurer::new(FontConfig {
            font_dirs: vec![],
            allow_system_fonts: false,
            ..Default::default()
        })
        .is_err()
    );
    if let Some(mut cm) = mounted_measurer() {
        let _ = cm.measure_text(
            "Hello \u{0378}",
            &TextStyle::default(),
            &Theme::default(),
            Some(200.0),
            true,
            Some(("s", "n")),
        );
        assert!(!cm.missing_glyphs().is_empty());
        assert!(!cm.effective_fonts().is_empty());
        cm.reset_usage();
        assert!(cm.missing_glyphs().is_empty());
        assert!(cm.effective_fonts().is_empty());
    }

    let _ = fs::remove_dir_all(&td);
}

#[test]
fn full_matrix_render_export_and_ops_coverage() {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let raw = fs::read_to_string(manifest.join("examples/full_matrix.json")).unwrap();
    let deck: Deck = serde_json::from_str(&raw).unwrap();
    deck.validate().unwrap();

    let Some(mut meas) = mounted_measurer() else {
        return;
    };
    let mut assets = AssetStore::new();
    let resolved = layout_deck_with_assets(
        &deck,
        &mut meas,
        &mut assets,
        &LayoutOptions {
            base_dir: manifest.join("examples"),
            asset_root: Some(manifest.join("examples")),
        },
    )
    .unwrap();
    let rep = critique_deck(&deck, &resolved);

    // Parallel multi-slide PNG render (fast + balanced) + single-slide render_slide_png + thumbnail grid
    let td = temp_dir("matrix");
    let paths_fast = render_deck_pngs(
        &resolved,
        &mut meas,
        &assets,
        Some(&rep),
        &td.join("fast"),
        &RenderOptions {
            scale: 0.75,
            draw_safe_margin: true,
            draw_critique_overlay: true,
            fast_png: true,
            quantize_png: false,
        },
    )
    .unwrap();
    assert_eq!(paths_fast.len(), 5);
    let paths_bal = render_deck_pngs(
        &resolved,
        &mut meas,
        &assets,
        None,
        &td.join("bal"),
        &RenderOptions {
            scale: 0.5,
            draw_safe_margin: false,
            draw_critique_overlay: false,
            fast_png: false,
            quantize_png: false,
        },
    )
    .unwrap();
    assert_eq!(paths_bal.len(), 5);
    let one = render_slide_png(
        &resolved.slides[0],
        &resolved.canvas,
        &resolved.theme,
        &mut meas,
        None,
        &RenderOptions {
            scale: 0.5,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(one.starts_with(b"\x89PNG\r\n\x1a\n"));

    // Invalid pixmap size guard
    let huge = Canvas::from_dimensions(20_000.0, 20_000.0);
    assert!(matches!(
        render_slide_png(
            &resolved.slides[0],
            &huge,
            &resolved.theme,
            &mut meas,
            None,
            &RenderOptions::default()
        ),
        Err(RenderError::InvalidPixmapSize { .. })
    ));

    // Render all 6 critique overlay variants explicitly
    let synth_issues = [
        CritiqueIssue {
            slide_id: "shapes".into(),
            slide_index: 0,
            node_id: Some("d-rect".into()),
            severity: Severity::Error,
            message: "ov".into(),
            suggestion: None,
            detail: IssueDetail::TextOverflow {
                overflow_pt: 20.0,
                axis: OverflowAxis::Vertical,
                content_size_pt: 100.0,
                box_size_pt: 80.0,
                is_parity_warning: false,
            },
        },
        CritiqueIssue {
            slide_id: "shapes".into(),
            slide_index: 0,
            node_id: Some("d-rrect".into()),
            severity: Severity::Error,
            message: "lap".into(),
            suggestion: None,
            detail: IssueDetail::ElementOverlap {
                pair: ["d-rect".into(), "d-rrect".into()],
                overlap_area_pt2: 100.0,
                overlap_rect: Rect::new(50.0, 50.0, 20.0, 20.0),
                overlap_ratio_min: 0.2,
                caused_by_overflow: false,
            },
        },
        CritiqueIssue {
            slide_id: "shapes".into(),
            slide_index: 0,
            node_id: Some("d-pill".into()),
            severity: Severity::Error,
            message: "clip".into(),
            suggestion: None,
            detail: IssueDetail::ClippedSlide {
                edge: SlideEdge::Right,
                clip_pt: 5.0,
                boundary: ClipBoundary::Canvas,
            },
        },
        CritiqueIssue {
            slide_id: "shapes".into(),
            slide_index: 0,
            node_id: Some("d-ellipse".into()),
            severity: Severity::Warning,
            message: "small".into(),
            suggestion: None,
            detail: IssueDetail::FontTooSmall {
                actual_pt: 8.0,
                min_pt: 12.0,
                role: "body".into(),
            },
        },
        CritiqueIssue {
            slide_id: "shapes".into(),
            slide_index: 0,
            node_id: Some("d-tri".into()),
            severity: Severity::Warning,
            message: "low".into(),
            suggestion: None,
            detail: IssueDetail::LowContrast {
                fg: "#CCCCCC".into(),
                bg: "#FFFFFF".into(),
                ratio: 1.5,
                min_ratio: 4.5,
                is_large_text: false,
            },
        },
        CritiqueIssue {
            slide_id: "shapes".into(),
            slide_index: 0,
            node_id: None,
            severity: Severity::Warning,
            message: "dense".into(),
            suggestion: None,
            detail: IssueDetail::DensityTooHigh {
                coverage_pct: 90.0,
                target_range: [20.0, 72.0],
                occupied_area_pt2: 100.0,
                reference_area_pt2: 110.0,
            },
        },
    ];
    let refs: Vec<&CritiqueIssue> = synth_issues.iter().collect();
    let _ = render_slide_png(
        &resolved.slides[0],
        &resolved.canvas,
        &resolved.theme,
        &mut meas,
        Some(&refs),
        &RenderOptions {
            scale: 0.5,
            draw_safe_margin: true,
            draw_critique_overlay: true,
            fast_png: true,
            quantize_png: false,
        },
    )
    .unwrap();
    let grid = render_thumbnail_grid(
        &resolved,
        &mut meas,
        &assets,
        &ThumbnailOptions {
            cols: 2,
            thumb_width_px: 200,
            gap_px: 10,
            fast_png: false,
            quantize_png: false,
        },
    )
    .unwrap();
    assert!(grid.starts_with(b"\x89PNG\r\n\x1a\n"));

    // Export PPTX, validate, read back, and check dark-card slide kept masterClrMapping + hidden slide has show="0"
    let (pptx, erep) =
        export_pptx_to_bytes_with_assets(&resolved, &assets, &ExportOptions::default()).unwrap();
    assert_eq!(erep.slide_count, 5);
    assert_eq!(erep.charts_written, 8);
    let vr = validate_pptx_bytes(&pptx).unwrap();
    assert!(
        vr.valid && vr.warnings.is_empty(),
        "e={:?} w={:?}",
        vr.errors,
        vr.warnings
    );
    let mut z = ZipArchive::new(Cursor::new(&pptx)).unwrap();
    let mut s4 = String::new();
    z.by_name("ppt/slides/slide4.xml")
        .unwrap()
        .read_to_string(&mut s4)
        .unwrap();
    assert!(
        s4.contains("a:masterClrMapping"),
        "dark slide with white-card link must keep masterClrMapping"
    );
    let mut s5 = String::new();
    z.by_name("ppt/slides/slide5.xml")
        .unwrap()
        .read_to_string(&mut s5)
        .unwrap();
    assert!(s5.contains("show=\"0\""));

    // Round-trip read + single-slide render of imported deck (covers workers==1 branch + imported JPEG/charts/shapes)
    let loaded = read_pptx_bytes(&pptx, Some(&mut meas)).unwrap();
    assert_eq!(loaded.inventory.slide_count, 5);
    let mut single_deck = loaded.resolved.clone();
    single_deck.slides.truncate(1);
    let _ = render_deck_pngs(
        &single_deck,
        &mut meas,
        &loaded.assets,
        None,
        &td.join("one"),
        &RenderOptions {
            scale: 0.5,
            ..Default::default()
        },
    )
    .unwrap();

    // replace split-run {{project}}
    let mut vars = BTreeMap::new();
    vars.insert("project".into(), "RustPPTX-GA".into());
    let (replaced, rrep) = replace_pptx_bytes(
        &pptx,
        &ReplaceSpec {
            variables: vars,
            shapes: BTreeMap::new(),
        },
    )
    .unwrap();
    assert!(rrep.variable_replacements >= 2);
    let rloaded = read_pptx_bytes(&replaced, None).unwrap();
    assert!(
        rloaded.inventory.slides[3]
            .shapes
            .iter()
            .any(|s| s.text.contains("RustPPTX-GA"))
    );

    // rearrange one_based + error branches + clean + unpack/pack (.DS_Store skipped) + add_slide_pptx
    assert!(rearrange_pptx_bytes(&pptx, &[0], true).is_err());
    assert!(rearrange_pptx_bytes(&pptx, &[99], false).is_err());
    let (re1, _) = rearrange_pptx_bytes(&pptx, &[2, 1, 2], true).unwrap();
    assert!(validate_pptx_bytes(&re1).unwrap().valid);
    let (_, crep) = clean_pptx_bytes(&re1).unwrap();
    assert_eq!(crep.removed_parts.len(), 0);

    let pfile = td.join("m.pptx");
    fs::write(&pfile, &pptx).unwrap();
    let unpacked = td.join("u");
    unpack_pptx(&pfile, &unpacked).unwrap();
    fs::write(unpacked.join(".DS_Store"), b"junk").unwrap();
    let repacked = td.join("rp.pptx");
    pack_pptx(&unpacked, &repacked, true).unwrap();
    assert!(
        validate_pptx_bytes(&fs::read(&repacked).unwrap())
            .unwrap()
            .valid
    );

    let added = td.join("add.pptx");
    add_slide_pptx(
        &pfile,
        &added,
        AddSlideSource::Layout("Blank".into()),
        Some(1),
    )
    .unwrap();
    assert!(add_slide_pptx(&pfile, &added, AddSlideSource::Duplicate(99), None).is_err());

    // fix_pptx_bytes on all-4-edges clipping + horizontal right-push overlap
    let _ = fs::remove_dir_all(&td);
}

#[test]
fn fix_pptx_4_edge_clips_and_right_push_overlap() {
    let deck = Deck {
        schema_version: "0.2.0".into(),
        meta: DeckMeta::default(),
        canvas: Canvas::widescreen_16_9(),
        theme: Theme::default(),
        constraints: DeckConstraints::default(),
        line_spacing_mode: LineSpacingMode::ExactPt,
        slides: vec![Slide {
            id: "s".into(),
            title: None,
            background: None,
            pattern: None,
            safe_margin: None,
            layout_name: None,
            layout: ContainerLayout::default(),
            nodes: vec![
                Node {
                    placement: Placement::Absolute {
                        anchor: Anchor::Slide,
                        x_pt: -20.0,
                        y_pt: -15.0,
                    },
                    width: Dim::Pt(100.0),
                    height: Dim::Pt(30.0),
                    ..node(
                        "tl",
                        NodeKind::Body {
                            text: "TL".into(),
                            runs: vec![],
                            role: TextRole::Body,
                            text_style: None,
                        },
                    )
                },
                Node {
                    placement: Placement::Absolute {
                        anchor: Anchor::Slide,
                        x_pt: 900.0,
                        y_pt: 520.0,
                    },
                    width: Dim::Pt(100.0),
                    height: Dim::Pt(40.0),
                    ..node(
                        "br",
                        NodeKind::Body {
                            text: "BR".into(),
                            runs: vec![],
                            role: TextRole::Body,
                            text_style: None,
                        },
                    )
                },
                // Overlapping near bottom so lower box cannot move down -> must push right
                Node {
                    placement: Placement::Absolute {
                        anchor: Anchor::Slide,
                        x_pt: 80.0,
                        y_pt: 440.0,
                    },
                    width: Dim::Pt(120.0),
                    height: Dim::Pt(70.0),
                    ..node(
                        "o1",
                        NodeKind::Body {
                            text: "O1".into(),
                            runs: vec![],
                            role: TextRole::Body,
                            text_style: None,
                        },
                    )
                },
                Node {
                    placement: Placement::Absolute {
                        anchor: Anchor::Slide,
                        x_pt: 100.0,
                        y_pt: 460.0,
                    },
                    width: Dim::Pt(120.0),
                    height: Dim::Pt(60.0),
                    ..node(
                        "o2",
                        NodeKind::Body {
                            text: "O2".into(),
                            runs: vec![],
                            role: TextRole::Body,
                            text_style: None,
                        },
                    )
                },
            ],
            connectors: Vec::new(),
            notes: None,
            footer: None,
            show_slide_number: false,
            transition: None,
            hidden: false,
        }],
    };
    let mut meas = ApproximateMeasurer::new();
    let res = layout_deck(&deck, &mut meas).unwrap();
    let (bytes, _) = export_pptx_to_bytes(&res, &ExportOptions::default()).unwrap();
    let (fixed, frep) = fix_pptx_bytes(&bytes, &mut meas, &FixOptions::default()).unwrap();
    assert!(frep.shapes_modified > 0);
    let reloaded = read_pptx_bytes(&fixed, Some(&mut meas)).unwrap();
    let crep = critique_resolved(
        &DeckConstraints {
            check_safe_margin: false,
            ..Default::default()
        },
        &reloaded.resolved,
    );
    assert!(crep.summary.error_count < frep.before.summary.error_count);
}
