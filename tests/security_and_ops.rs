mod common;

use rust_pptx::assets::{AssetStore, decode_to_pixmap, encode_pixmap_png, load_asset_from_bytes};
use rust_pptx::export_pptx::{
    ExportOptions, export_pptx_to_bytes, export_pptx_to_bytes_with_assets,
};
use rust_pptx::ir::{
    Anchor, BoxStyle, BulletItem, BulletMarker, Canvas, ChartData, ChartKind, ChartSeries,
    ContainerLayout, Deck, DeckConstraints, DeckMeta, DecorRole, DecorShape, Dim, Edges, Fill,
    GradientSpec, GradientStop, HexColor, ImageFit, LineSpacingMode, LinearGradient, Node,
    NodeConstraints, NodeKind, Placement, RichBulletItem, RichTableCell, Shadow, Slide,
    SlideTransition, Stroke, TableCell, TextAlign, TextRole, TextRun, TextStyleOverride, Theme,
    TransitionKind, VerticalAlign,
};
use rust_pptx::layout::{LayoutOptions, layout_deck, layout_deck_with_assets};
use rust_pptx::measure::{ApproximateMeasurer, CosmicMeasurer, FontConfig};
use rust_pptx::ooxml_ops::{
    AddSlideSource, FixOptions, ReplaceSpec, add_slide_pptx, clean_pptx_bytes, fix_pptx_bytes,
    pack_pptx, rearrange_pptx_bytes, replace_pptx_bytes, unpack_pptx, validate_pptx_bytes,
};
use rust_pptx::ooxml_read::{format_inventory_markdown, read_pptx_bytes};
use rust_pptx::render_png::{ThumbnailOptions, render_thumbnail_grid};
use rust_pptx::security::{
    ZipBudget, read_zip_xml, reject_xml_dtd_and_check_depth, resolve_asset_path, sanitize_xml_text,
    validate_hyperlink_url, validate_zip_entry_name,
};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Cursor, Read, Write};
use std::path::PathBuf;
use tiny_skia::{Color, Pixmap};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

fn make_tiny_png(r: u8, g: u8, b: u8) -> Vec<u8> {
    let mut pm = Pixmap::new(32, 20).unwrap();
    pm.fill(Color::from_rgba8(r, g, b, 255));
    encode_pixmap_png(&pm, false).unwrap()
}

fn make_sample_svg() -> Vec<u8> {
    br##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="0 0 64 64">
  <rect x="4" y="4" width="56" height="56" rx="12" fill="#2563EB"/>
  <circle cx="32" cy="32" r="16" fill="#FFFFFF"/>
  <circle cx="32" cy="32" r="7" fill="#10B981"/>
</svg>"##
        .to_vec()
}

fn temp_dir(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("rust_pptx_{}_{}", name, std::process::id()));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

fn node(id: &str, kind: NodeKind) -> Node {
    Node {
        id: id.into(),
        z_index: 0,
        placement: Placement::Flow,
        width: Dim::Auto,
        height: Dim::Auto,
        flex_grow: 0.0,
        flex_shrink: 1.0,
        margin: Edges::default(),
        style: BoxStyle::default(),
        constraints: NodeConstraints::default(),
        kind,
    }
}

#[test]
fn security_zip_slip_and_zip_bomb_and_dtd_rejected() {
    for bad in [
        "../evil.txt",
        "ppt/../../evil.txt",
        "/etc/passwd",
        r"C:\Windows\win.ini",
        r"ppt\slides\slide1.xml",
        "ppt/slides/a\0b.xml",
        "ppt/./slides/slide1.xml",
        "",
    ] {
        assert!(
            validate_zip_entry_name(bad).is_err(),
            "expected Zip Slip path '{bad}' to be rejected"
        );
    }
    assert!(validate_zip_entry_name("ppt/slides/slide1.xml").is_ok());

    // Build a 3 MiB all-zero XML zip bomb (~1000:1 compression ratio > 200:1 limit).
    let mut cur = Cursor::new(Vec::new());
    {
        let mut zw = ZipWriter::new(&mut cur);
        let opts = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .compression_level(Some(9));
        zw.start_file("ppt/slides/slide1.xml", opts).unwrap();
        let zeros = vec![b' '; 3 * 1024 * 1024];
        zw.write_all(&zeros).unwrap();
        zw.finish().unwrap();
    }
    let mut archive = ZipArchive::new(Cursor::new(cur.into_inner())).unwrap();
    let mut budget = ZipBudget::standard();
    let err = read_zip_xml(&mut archive, "ppt/slides/slide1.xml", &mut budget).unwrap_err();
    assert!(
        err.to_string().contains("compression ratio"),
        "expected CompressionBomb error, got: {err}"
    );

    // DTD / XXE rejection.
    let xxe = r#"<?xml version="1.0"?><!DOCTYPE foo [<!ENTITY xxe SYSTEM "file:///etc/passwd">]><root>&xxe;</root>"#;
    assert!(reject_xml_dtd_and_check_depth(xxe, "slide1.xml").is_err());

    // DTD inside SVG also rejected.
    let svg_xxe = br#"<!DOCTYPE svg [<!ENTITY x "y">]><svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"/>"#;
    assert!(load_asset_from_bytes(svg_xxe.to_vec()).is_err());

    // SVG referencing external file href does not fail or leak local files.
    let svg_ext = br##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16"><image href="file:///C:/Windows/win.ini" width="16" height="16"/></svg>"##;
    let asset = load_asset_from_bytes(svg_ext.to_vec()).unwrap();
    let pm = decode_to_pixmap(&asset, 16, 16).unwrap();
    assert!(pm.pixels().iter().all(|p| p.alpha() == 0));

    // Malicious Zip Slip archive rejected by unpack_pptx.
    let td = temp_dir("zipslip");
    let bad_zip = td.join("bad.pptx");
    let mut cur = Cursor::new(Vec::new());
    {
        let mut zw = ZipWriter::new(&mut cur);
        zw.start_file("../escaped.txt", SimpleFileOptions::default())
            .unwrap();
        zw.write_all(b"pwned").unwrap();
        zw.finish().unwrap();
    }
    fs::write(&bad_zip, cur.into_inner()).unwrap();
    assert!(unpack_pptx(&bad_zip, &td.join("out")).is_err());
    assert!(!td.join("escaped.txt").exists());
    let _ = fs::remove_dir_all(&td);
}

#[test]
fn security_urls_assets_nan_and_xml_control_chars() {
    for ok in [
        "https://example.com/a?b=1",
        "http://localhost:8080",
        "mailto:test@example.com",
        "#slide-2",
    ] {
        assert!(validate_hyperlink_url(ok).is_ok(), "should allow '{ok}'");
    }
    for bad in [
        "javascript:alert(1)",
        "JAVASCRIPT:alert(1)",
        "vbscript:msgbox(1)",
        "file:///etc/passwd",
        "data:text/html,<script>",
        "ftp://example.com",
        "https://evil.com\nheader",
        "",
    ] {
        assert!(
            validate_hyperlink_url(bad).is_err(),
            "should reject '{bad}'"
        );
    }

    // Asset sandbox & SSRF rejection.
    let td = temp_dir("sandbox");
    let root = td.join("allowed");
    fs::create_dir_all(&root).unwrap();
    let inside = root.join("ok.png");
    let outside = td.join("secret.png");
    fs::write(&inside, make_tiny_png(1, 2, 3)).unwrap();
    fs::write(&outside, make_tiny_png(4, 5, 6)).unwrap();

    assert!(resolve_asset_path("ok.png", &root, Some(&root)).is_ok());
    assert!(resolve_asset_path("../secret.png", &root, Some(&root)).is_err());
    assert!(resolve_asset_path("https://evil.com/a.png", &root, Some(&root)).is_err());
    assert!(resolve_asset_path("file:///etc/passwd", &root, Some(&root)).is_err());
    let _ = fs::remove_dir_all(&td);

    // XML 1.0 illegal control characters stripped cleanly while keeping \t \n \r.
    let cleaned = sanitize_xml_text("ok\x00\x07\x0B\x0C\x1B\t\n\r!");
    assert_eq!(cleaned, "ok\t\n\r!");

    // NaN / Infinity / oversized canvas & deep nesting rejected by Deck::validate.
    let mut bad_deck = Deck {
        schema_version: "0.2.0".into(),
        meta: DeckMeta::default(),
        canvas: Canvas::widescreen_16_9(),
        theme: Theme::default(),
        constraints: DeckConstraints::default(),
        line_spacing_mode: LineSpacingMode::ExactPt,
        slides: vec![],
    };
    bad_deck.canvas.width_pt = f32::NAN;
    assert!(bad_deck.validate().is_err());
    bad_deck.canvas.width_pt = f32::INFINITY;
    assert!(bad_deck.validate().is_err());
    bad_deck.canvas.width_pt = 99_999.0;
    assert!(bad_deck.validate().is_err());
}

#[test]
fn rich_deck_roundtrip_charts_images_dedup_merged_table_and_notes() {
    let td = temp_dir("rich");
    let png_path = td.join("photo.png");
    let png_dup_path = td.join("photo_copy.png");
    let svg_path = td.join("logo.svg");
    let png_bytes = make_tiny_png(37, 99, 235);
    fs::write(&png_path, &png_bytes).unwrap();
    fs::write(&png_dup_path, &png_bytes).unwrap();
    fs::write(&svg_path, make_sample_svg()).unwrap();

    let deck = Deck {
        schema_version: "0.2.0".into(),
        meta: DeckMeta {
            title: "Rich Showcase".into(),
            author: Some("QA".into()),
            locale: "zh-CN".into(),
            theme_name: None,
        },
        canvas: Canvas::widescreen_16_9(),
        theme: Theme::default(),
        constraints: DeckConstraints::default(),
        line_spacing_mode: LineSpacingMode::ExactPt,
        slides: vec![
            Slide {
                id: "s-cover".into(),
                title: Some("Cover".into()),
                background: Some(Fill::Gradient(LinearGradient {
                    gradient: GradientSpec {
                        angle_deg: 135.0,
                        stops: vec![
                            GradientStop {
                                pos: 0.0,
                                color: HexColor::from("#0F172A"),
                            },
                            GradientStop {
                                pos: 1.0,
                                color: HexColor::from("#1E3A8A"),
                            },
                        ],
                    },
                })),
                pattern: None,
                safe_margin: None,
                layout_name: None,
                layout: ContainerLayout::default(),
                nodes: vec![
                    Node {
                        style: BoxStyle {
                            shadow: Some(Shadow {
                                offset_x_pt: 2.0,
                                offset_y_pt: 4.0,
                                blur_pt: 8.0,
                                color: HexColor::from("#00000044"),
                            }),
                            ..Default::default()
                        },
                        ..node(
                            "title",
                            NodeKind::Title {
                                text: String::new(),
                                runs: vec![
                                    TextRun {
                                        text: "Hello ".into(),
                                        color: Some(HexColor::from("#FFFFFF")),
                                        bold: Some(true),
                                        ..Default::default()
                                    },
                                    TextRun {
                                        text: "rust-pptx".into(),
                                        color: Some(HexColor::from("#93C5FD")),
                                        italic: Some(true),
                                        underline: Some(true),
                                        link: Some("https://example.com".into()),
                                        ..Default::default()
                                    },
                                    TextRun {
                                        text: " (第 {{slide}}/{{total}} 页)".into(),
                                        color: Some(HexColor::from("#E2E8F0")),
                                        ..Default::default()
                                    },
                                ],
                                text_style: None,
                            },
                        )
                    },
                    Node {
                        width: Dim::Pt(48.0),
                        height: Dim::Pt(48.0),
                        ..node(
                            "logo",
                            NodeKind::Image {
                                src: "logo.svg".into(),
                                fit: ImageFit::Contain,
                                alt: Some("Logo".into()),
                                crop: None,
                            },
                        )
                    },
                    Node {
                        width: Dim::Pt(120.0),
                        height: Dim::Pt(60.0),
                        ..node(
                            "img1",
                            NodeKind::Image {
                                src: "photo.png".into(),
                                fit: ImageFit::Cover,
                                alt: None,
                                crop: None,
                            },
                        )
                    },
                    Node {
                        width: Dim::Pt(120.0),
                        height: Dim::Pt(60.0),
                        ..node(
                            "img2",
                            NodeKind::Image {
                                src: "photo_copy.png".into(),
                                fit: ImageFit::Stretch,
                                alt: None,
                                crop: None,
                            },
                        )
                    },
                    Node {
                        width: Dim::Pt(60.0),
                        height: Dim::Pt(30.0),
                        style: BoxStyle {
                            fill: Some(Fill::from("#10B981")),
                            rotation_deg: 15.0,
                            ..Default::default()
                        },
                        ..node(
                            "arrow",
                            NodeKind::Decor {
                                role: DecorRole::Accent,
                                shape: DecorShape::RightArrow,
                                label: None,
                                text_style: None,
                                svg_path: None,
                            },
                        )
                    },
                ],
                connectors: Vec::new(),
                notes: Some("Cover note for slide {{slide}} with \x07bell stripped.".into()),
                footer: Some("Confidential · {{slide}}/{{total}}".into()),
                show_slide_number: true,
                transition: Some(SlideTransition {
                    kind: TransitionKind::Fade,
                    duration_ms: 400,
                }),
                hidden: false,
            },
            Slide {
                id: "s-data".into(),
                title: Some("Data & Charts".into()),
                background: None,
                pattern: None,
                safe_margin: None,
                layout_name: None,
                layout: ContainerLayout::default(),
                nodes: vec![
                    node(
                        "bullets",
                        NodeKind::BulletList {
                            items: vec![
                                BulletItem::from("Top level item"),
                                BulletItem::Rich(RichBulletItem {
                                    text: "Nested level 1".into(),
                                    runs: Vec::new(),
                                    level: 1,
                                    marker: None,
                                }),
                                BulletItem::Rich(RichBulletItem {
                                    text: "Nested level 2".into(),
                                    runs: Vec::new(),
                                    level: 2,
                                    marker: Some(BulletMarker::Check),
                                }),
                            ],
                            marker: BulletMarker::Disc,
                            item_gap_pt: 4.0,
                            indent_pt: 16.0,
                            text_style: None,
                        },
                    ),
                    node(
                        "tbl",
                        NodeKind::Table {
                            columns: vec![],
                            headers: vec!["Region".into(), "Q1".into(), "Q2".into()],
                            rows: vec![
                                vec![
                                    TableCell::Rich(RichTableCell {
                                        text: "APAC".into(),
                                        col_span: 1,
                                        row_span: 2,
                                        fill: Some(HexColor::from("#DBEAFE")),
                                        align: Some(TextAlign::Center),
                                        valign: Some(VerticalAlign::Middle),
                                        text_style: None,
                                    }),
                                    TableCell::from_str("120"),
                                    TableCell::from_str("145"),
                                ],
                                vec![
                                    TableCell::from_str(""),
                                    TableCell::from_str("98"),
                                    TableCell::from_str("112"),
                                ],
                                vec![
                                    TableCell::Rich(RichTableCell {
                                        text: "Merged Total".into(),
                                        col_span: 2,
                                        row_span: 1,
                                        ..Default::default()
                                    }),
                                    TableCell::from_str(""),
                                    TableCell::from_str("475"),
                                ],
                            ],
                            header_fill: None,
                            header_text_style: None,
                            cell_text_style: None,
                            zebra_fill: None,
                            border_color: Some(HexColor::from("#CBD5E1")),
                            grid_lines: rust_pptx::ir::TableGridMode::All,
                            cell_padding: None,
                        },
                    ),
                    Node {
                        height: Dim::Pt(200.0),
                        style: BoxStyle {
                            stroke: Some(Stroke {
                                color: HexColor::from("#CBD5E1"),
                                width_pt: 1.0,
                                dashed: false,
                            }),
                            ..Default::default()
                        },
                        ..node(
                            "chart-bar",
                            NodeKind::ChartSlot {
                                title: "Latency Comparison (ms)".into(),
                                chart_kind: ChartKind::Bar,
                                data_ref: "bench".into(),
                                data: Some(ChartData {
                                    categories: vec!["2 slides".into(), "10 slides".into()],
                                    series: vec![
                                        ChartSeries {
                                            name: "rust-pptx".into(),
                                            values: vec![35.0, 140.0],
                                            color: Some(HexColor::from("#2563EB")),
                                            ..Default::default()
                                        },
                                        ChartSeries {
                                            name: "PowerPoint".into(),
                                            values: vec![877.0, 3200.0],
                                            color: Some(HexColor::from("#94A3B8")),
                                            ..Default::default()
                                        },
                                    ],
                                    show_legend: true,
                                    show_values: true,
                                    stacked: false,
                                    y_axis_label: Some("ms".into()),
                                    ..Default::default()
                                }),
                                caption: Some("Lower is better".into()),
                                preview_svg: None,
                            },
                        )
                    },
                ],
                connectors: Vec::new(),
                notes: None,
                footer: None,
                show_slide_number: true,
                transition: None,
                hidden: false,
            },
        ],
    };

    deck.validate().unwrap();
    let mut measurer = ApproximateMeasurer::new();
    let mut assets = AssetStore::new();
    let resolved = layout_deck_with_assets(
        &deck,
        &mut measurer,
        &mut assets,
        &LayoutOptions {
            base_dir: td.clone(),
            asset_root: Some(td.clone()),
        },
    )
    .unwrap();

    let (bytes, rep) =
        export_pptx_to_bytes_with_assets(&resolved, &assets, &ExportOptions::default()).unwrap();
    assert_eq!(rep.slide_count, 2);
    assert_eq!(rep.notes_written, 1);
    assert_eq!(rep.charts_written, 1);
    // photo.png and photo_copy.png share SHA-256 -> only 1 PNG + 1 rasterized SVG = 2 media files.
    assert_eq!(rep.media_written, 2);

    // Strict OPC/OOXML validation must pass with 0 errors and 0 warnings.
    let vrep = validate_pptx_bytes(&bytes).unwrap();
    assert!(vrep.valid, "errors: {:?}", vrep.errors);
    assert!(vrep.warnings.is_empty(), "warnings: {:?}", vrep.warnings);

    // Read back with `read_pptx_bytes` and verify inventory + token expansion + sanitized notes + chart + table.
    let loaded = read_pptx_bytes(&bytes, Some(&mut measurer)).unwrap();
    assert_eq!(loaded.inventory.slide_count, 2);
    assert_eq!(loaded.inventory.media_parts.len(), 2);
    assert!(
        loaded.inventory.slides[0]
            .notes
            .as_deref()
            .unwrap()
            .contains("slide 1")
    );
    assert!(
        !loaded.inventory.slides[0]
            .notes
            .as_deref()
            .unwrap()
            .contains('\x07')
    );
    assert_eq!(loaded.inventory.slides[1].charts.len(), 1);
    assert_eq!(loaded.inventory.slides[1].charts[0].series.len(), 2);
    assert_eq!(loaded.inventory.slides[1].tables.len(), 1);
    assert_eq!(loaded.inventory.slides[1].tables[0].rows, 4);

    let md = format_inventory_markdown(&loaded.inventory);
    assert!(md.contains("Hello rust-pptx (第 1/2 页)"));
    assert!(md.contains("Latency Comparison"));

    // Verify xml:space="preserve" emitted on "Hello ".
    let mut z = ZipArchive::new(Cursor::new(&bytes)).unwrap();
    let mut s1 = String::new();
    z.by_name("ppt/slides/slide1.xml")
        .unwrap()
        .read_to_string(&mut s1)
        .unwrap();
    assert!(s1.contains("xml:space=\"preserve\""));
    assert!(s1.contains("a:gradFill"));
    assert!(s1.contains("a:outerShdw"));
    assert!(s1.contains("a:hlinkClick"));
    assert!(s1.contains("p:transition"));

    // Verify merged cells in slide2.xml.
    let mut s2 = String::new();
    z.by_name("ppt/slides/slide2.xml")
        .unwrap()
        .read_to_string(&mut s2)
        .unwrap();
    assert!(s2.contains("rowSpan=\"2\""));
    assert!(s2.contains("gridSpan=\"2\""));
    assert!(s2.contains("vMerge=\"1\""));
    assert!(s2.contains("hMerge=\"1\""));
    // Table cells must use bare <a:bodyPr/> so WPS honors <a:tcPr marL..marB>.
    assert!(s2.contains("<a:txBody><a:bodyPr/><a:lstStyle/>"));
    assert!(s2.contains("lvl=\"1\""));
    assert!(s2.contains("lvl=\"2\""));

    // Default export embeds a real .xlsx workbook behind the native chart.
    let mut c1 = String::new();
    z.by_name("ppt/charts/chart1.xml")
        .unwrap()
        .read_to_string(&mut c1)
        .unwrap();
    assert!(c1.contains("<c:strRef>"));
    assert!(c1.contains("<c:numRef>"));
    assert!(c1.contains("Sheet1!$B$1"));
    assert!(c1.contains("c:externalData"));
    let mut c1_rels = String::new();
    z.by_name("ppt/charts/_rels/chart1.xml.rels")
        .unwrap()
        .read_to_string(&mut c1_rels)
        .unwrap();
    assert!(c1_rels.contains("../embeddings/Microsoft_Excel_Worksheet1.xlsx"));
    let mut ct_xml = String::new();
    z.by_name("[Content_Types].xml")
        .unwrap()
        .read_to_string(&mut ct_xml)
        .unwrap();
    assert!(ct_xml.contains("Extension=\"xlsx\""));
    let mut xlsx_bytes = Vec::new();
    z.by_name("ppt/embeddings/Microsoft_Excel_Worksheet1.xlsx")
        .unwrap()
        .read_to_end(&mut xlsx_bytes)
        .unwrap();
    let mut xz = ZipArchive::new(Cursor::new(&xlsx_bytes)).unwrap();
    assert!(xz.by_name("xl/workbook.xml").is_ok());
    assert!(xz.by_name("xl/styles.xml").is_ok());
    let mut sst = String::new();
    xz.by_name("xl/sharedStrings.xml")
        .unwrap()
        .read_to_string(&mut sst)
        .unwrap();
    assert!(sst.contains("rust-pptx"));
    assert!(sst.contains("2 slides"));
    let mut sheet1 = String::new();
    xz.by_name("xl/worksheets/sheet1.xml")
        .unwrap()
        .read_to_string(&mut sheet1)
        .unwrap();
    assert!(sheet1.contains("r=\"B1\" t=\"s\""));
    assert!(sheet1.contains("<v>35</v>"));

    // Opt-out inline mode emits strLit/numLit with zero embedded .xlsx parts.
    let (inline_bytes, _) = export_pptx_to_bytes_with_assets(
        &resolved,
        &assets,
        &ExportOptions {
            embed_chart_workbooks: false,
            ..Default::default()
        },
    )
    .unwrap();
    let mut iz = ZipArchive::new(Cursor::new(&inline_bytes)).unwrap();
    assert!(
        iz.by_name("ppt/embeddings/Microsoft_Excel_Worksheet1.xlsx")
            .is_err()
    );
    let mut ic1 = String::new();
    iz.by_name("ppt/charts/chart1.xml")
        .unwrap()
        .read_to_string(&mut ic1)
        .unwrap();
    assert!(ic1.contains("<c:strLit>"));
    assert!(ic1.contains("<c:numLit>"));

    // Duplicating a chart-bearing slide must clone both chartN.xml AND its embedded .xlsx workbook.
    let (dup_bytes, _) = rearrange_pptx_bytes(&bytes, &[1, 0, 1], false).unwrap();
    let dup_v = validate_pptx_bytes(&dup_bytes).unwrap();
    assert!(dup_v.valid, "dup errors: {:?}", dup_v.errors);
    assert!(
        dup_v.warnings.is_empty(),
        "dup warnings: {:?}",
        dup_v.warnings
    );
    let mut dz = ZipArchive::new(Cursor::new(&dup_bytes)).unwrap();
    assert!(dz.by_name("ppt/charts/chart1.xml").is_ok());
    assert!(dz.by_name("ppt/charts/chart2.xml").is_ok());
    assert!(
        dz.by_name("ppt/embeddings/Microsoft_Excel_Worksheet1.xlsx")
            .is_ok()
    );
    assert!(
        dz.by_name("ppt/embeddings/Microsoft_Excel_Worksheet2.xlsx")
            .is_ok()
    );
    let mut c2_rels = String::new();
    dz.by_name("ppt/charts/_rels/chart2.xml.rels")
        .unwrap()
        .read_to_string(&mut c2_rels)
        .unwrap();
    assert!(c2_rels.contains("Microsoft_Excel_Worksheet2.xlsx"));

    // Validator must reject two charts sharing the same embedded .xlsx workbook.
    let mut bad_xlsx = Cursor::new(Vec::new());
    {
        let mut zw = zip::ZipWriter::new(&mut bad_xlsx);
        let opts = zip::write::SimpleFileOptions::default();
        for i in 0..dz.len() {
            let mut e = dz.by_index(i).unwrap();
            let name = e.name().unwrap().to_string();
            let mut data = Vec::new();
            e.read_to_end(&mut data).unwrap();
            zw.start_file(&name, opts).unwrap();
            if name == "ppt/charts/_rels/chart2.xml.rels" {
                let s = String::from_utf8(data)
                    .unwrap()
                    .replace("Worksheet2.xlsx", "Worksheet1.xlsx");
                std::io::Write::write_all(&mut zw, s.as_bytes()).unwrap();
            } else {
                std::io::Write::write_all(&mut zw, &data).unwrap();
            }
        }
        zw.finish().unwrap();
    }
    let bad_xv = validate_pptx_bytes(&bad_xlsx.into_inner()).unwrap();
    assert!(!bad_xv.valid);
    assert!(
        bad_xv
            .errors
            .iter()
            .any(|e| e.contains("embedded workbook")),
        "expected shared embedded workbook error, got: {:?}",
        bad_xv.errors
    );

    let _ = fs::remove_dir_all(&td);
}

trait CellFromStr {
    fn from_str(s: &str) -> Self;
}
impl CellFromStr for TableCell {
    fn from_str(s: &str) -> Self {
        TableCell::Text(s.to_string())
    }
}

#[test]
fn package_ops_unpack_pack_clean_rearrange_add_slide_and_replace() {
    let raw = include_str!("../examples/sample_deck.json");
    let deck: Deck = serde_json::from_str(raw).unwrap();
    let mut measurer = ApproximateMeasurer::new();
    let resolved = layout_deck(&deck, &mut measurer).unwrap();
    let (base_bytes, _) = export_pptx_to_bytes(&resolved, &ExportOptions::default()).unwrap();

    // 1. Rearrange: [1, 0, 1] (reorder + duplicate slide 1 which has notes).
    let (re_bytes, re_clean) = rearrange_pptx_bytes(&base_bytes, &[1, 0, 1], false).unwrap();
    let re_val = validate_pptx_bytes(&re_bytes).unwrap();
    assert!(re_val.valid, "rearrange errors: {:?}", re_val.errors);
    assert!(
        re_val.warnings.is_empty(),
        "rearrange warnings: {:?}",
        re_val.warnings
    );
    assert_eq!(re_val.slide_count, 3);
    assert_eq!(re_clean.removed_parts.len(), 0);

    // 2. Unpack -> pack round-trip.
    let td = temp_dir("ops");
    let re_path = td.join("re.pptx");
    let unpacked = td.join("unpacked");
    let repacked = td.join("repacked.pptx");
    fs::write(&re_path, &re_bytes).unwrap();
    let urep = unpack_pptx(&re_path, &unpacked).unwrap();
    assert!(urep.files_written >= 12);
    // Drop a .DS_Store junk file to ensure pack ignores it.
    fs::write(unpacked.join(".DS_Store"), b"junk").unwrap();
    let prep = pack_pptx(&unpacked, &repacked, true).unwrap();
    assert_eq!(prep.files_packed, urep.files_written);

    // 3. AddSlide from layout & duplicate.
    let added = td.join("added.pptx");
    add_slide_pptx(
        &repacked,
        &added,
        AddSlideSource::Layout("Blank".into()),
        Some(1),
    )
    .unwrap();
    let added_val = validate_pptx_bytes(&fs::read(&added).unwrap()).unwrap();
    assert!(added_val.valid, "{:?}", added_val.errors);
    assert_eq!(added_val.slide_count, 4);

    // 4. Clean removes orphaned slide + duplicate media.
    let mut dirty = Cursor::new(Vec::new());
    {
        let mut zr = ZipArchive::new(Cursor::new(&base_bytes)).unwrap();
        let mut zw = ZipWriter::new(&mut dirty);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for i in 0..zr.len() {
            let mut f = zr.by_index(i).unwrap();
            let name = f.name().unwrap().into_owned();
            if name == "ppt/slides/_rels/slide1.xml.rels" {
                let mut xml = String::new();
                f.read_to_string(&mut xml).unwrap();
                let injected = xml.replace(
                    "</Relationships>",
                    r#"<Relationship Id="rId90" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/dup1.png"/><Relationship Id="rId91" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/dup2.png"/></Relationships>"#,
                );
                zw.start_file(&name, opts).unwrap();
                zw.write_all(injected.as_bytes()).unwrap();
            } else {
                zw.raw_copy_file(f).unwrap();
            }
        }
        let img = make_tiny_png(9, 9, 9);
        zw.start_file("ppt/media/dup1.png", opts).unwrap();
        zw.write_all(&img).unwrap();
        zw.start_file("ppt/media/dup2.png", opts).unwrap();
        zw.write_all(&img).unwrap();
        zw.start_file("ppt/media/orphan.png", opts).unwrap();
        zw.write_all(&make_tiny_png(1, 1, 1)).unwrap();
        zw.finish().unwrap();
    }
    let (cleaned, crep) = clean_pptx_bytes(&dirty.into_inner()).unwrap();
    assert_eq!(crep.deduplicated_media, 1);
    assert!(
        crep.removed_parts
            .iter()
            .any(|p| p == "ppt/media/orphan.png")
    );
    assert!(crep.removed_parts.iter().any(|p| p == "ppt/media/dup2.png"));
    let mut cz = ZipArchive::new(Cursor::new(cleaned)).unwrap();
    assert!(cz.by_name("ppt/media/dup1.png").is_ok());
    assert!(cz.by_name("ppt/media/dup2.png").is_err());

    // 5. Replace with split-run `{{client}}` AND per-shape replacement.
    let mut tpl = Cursor::new(Vec::new());
    {
        let mut zr = ZipArchive::new(Cursor::new(&base_bytes)).unwrap();
        let mut zw = ZipWriter::new(&mut tpl);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for i in 0..zr.len() {
            let mut f = zr.by_index(i).unwrap();
            let name = f.name().unwrap().into_owned();
            if name == "ppt/slides/slide1.xml" {
                let mut xml = String::new();
                f.read_to_string(&mut xml).unwrap();
                let split = xml.replace(
                    "rust-pptx：原生可编辑 PPTX 排版引擎",
                    "Welcome </a:t></a:r><a:r><a:t>{{</a:t></a:r><a:r><a:t>client</a:t></a:r><a:r><a:t>}}</a:t></a:r><a:r><a:t>!",
                );
                zw.start_file(&name, opts).unwrap();
                zw.write_all(split.as_bytes()).unwrap();
            } else {
                zw.raw_copy_file(f).unwrap();
            }
        }
        zw.finish().unwrap();
    }
    let mut vars = BTreeMap::new();
    vars.insert("client".into(), "Acme Corp".into());
    let mut s1_shapes = BTreeMap::new();
    s1_shapes.insert("s1-subtitle".into(), vec!["Updated subtitle line".into()]);
    let mut shapes = BTreeMap::new();
    shapes.insert("slide-1".into(), s1_shapes);

    let (rep_bytes, rrep) = replace_pptx_bytes(
        &tpl.into_inner(),
        &ReplaceSpec {
            variables: vars,
            shapes,
        },
    )
    .unwrap();
    assert_eq!(rrep.variable_replacements, 1);
    assert_eq!(rrep.shape_replacements, 1);
    let rep_loaded = read_pptx_bytes(&rep_bytes, None).unwrap();
    let title_txt = &rep_loaded.inventory.slides[0]
        .shapes
        .iter()
        .find(|s| s.name == "s1-title")
        .unwrap()
        .text;
    assert_eq!(title_txt, "Welcome Acme Corp!");
    let sub_txt = &rep_loaded.inventory.slides[0]
        .shapes
        .iter()
        .find(|s| s.name == "s1-subtitle")
        .unwrap()
        .text;
    assert_eq!(sub_txt, "Updated subtitle line");

    let _ = fs::remove_dir_all(&td);
}

#[test]
fn fix_pptx_resolves_overlapping_and_overflowing_shapes_in_place() {
    let broken_deck = Deck {
        schema_version: "0.2.0".into(),
        meta: DeckMeta::default(),
        canvas: Canvas::widescreen_16_9(),
        theme: Theme::default(),
        constraints: DeckConstraints::default(),
        line_spacing_mode: LineSpacingMode::Proportional, // simulate python-pptx/PowerPoint spcPct
        slides: vec![Slide {
            id: "broken".into(),
            title: Some("Broken".into()),
            background: None,
            pattern: None,
            safe_margin: None,
            layout_name: None,
            layout: ContainerLayout::default(),
            nodes: vec![
                Node {
                    placement: Placement::Absolute {
                        anchor: Anchor::Slide,
                        x_pt: 60.0,
                        y_pt: 60.0,
                    },
                    width: Dim::Pt(320.0),
                    height: Dim::Pt(40.0),
                    ..node(
                        "top-text",
                        NodeKind::Body {
                            text: "This is a deliberately long paragraph that overflows its 40 pt box height significantly when formatted at 16 pt with proportional line spacing.".into(),
                            runs: Vec::new(),
                            role: TextRole::Body,
                            text_style: Some(TextStyleOverride {
                                size_pt: Some(16.0),
                                line_height: Some(1.4),
                                ..Default::default()
                            }),
                        },
                    )
                },
                Node {
                    placement: Placement::Absolute {
                        anchor: Anchor::Slide,
                        x_pt: 60.0,
                        y_pt: 75.0,
                    },
                    width: Dim::Pt(320.0),
                    height: Dim::Pt(40.0),
                    ..node(
                        "bottom-text",
                        NodeKind::Body {
                            text: "Colliding second box".into(),
                            runs: Vec::new(),
                            role: TextRole::Body,
                            text_style: Some(TextStyleOverride {
                                size_pt: Some(14.0),
                                ..Default::default()
                            }),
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

    let mut measurer = ApproximateMeasurer::new();
    let res = layout_deck(&broken_deck, &mut measurer).unwrap();
    let (broken_bytes, _) = export_pptx_to_bytes(&res, &ExportOptions::default()).unwrap();

    let (fixed_bytes, frep) =
        fix_pptx_bytes(&broken_bytes, &mut measurer, &FixOptions::default()).unwrap();
    assert!(
        frep.before.summary.error_count >= 2,
        "expected overflow + overlap before fix"
    );
    assert_eq!(
        frep.after.summary.error_count, 0,
        "expected 0 errors after fix, remaining: {:?}",
        frep.after.issues
    );
    let vrep = validate_pptx_bytes(&fixed_bytes).unwrap();
    assert!(vrep.valid, "{:?}", vrep.errors);

    // Verify proportional spcPct was normalized to exact spcPts on modified shape.
    let mut z = ZipArchive::new(Cursor::new(fixed_bytes)).unwrap();
    let mut s1 = String::new();
    z.by_name("ppt/slides/slide1.xml")
        .unwrap()
        .read_to_string(&mut s1)
        .unwrap();
    assert!(s1.contains("<a:spcPts val="));
}

#[test]
fn thumbnail_grid_from_imported_pptx_with_fonts() {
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
    .unwrap();

    let deck: Deck = serde_json::from_str(include_str!("../examples/sample_deck.json")).unwrap();
    let resolved = layout_deck(&deck, &mut measurer).unwrap();
    let (bytes, _) = export_pptx_to_bytes(&resolved, &ExportOptions::default()).unwrap();

    let loaded = read_pptx_bytes(&bytes, Some(&mut measurer)).unwrap();
    let grid = render_thumbnail_grid(
        &loaded.resolved,
        &mut measurer,
        &loaded.assets,
        &ThumbnailOptions {
            cols: 2,
            thumb_width_px: 320,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(grid.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert!(grid.len() > 2_000);
}

#[test]
fn rich_runs_contrast_tiny_run_and_notes_master_structure() {
    use rust_pptx::critique::{IssueDetail, critique_deck};
    use rust_pptx::ir::{TextStyleOverride, Theme};

    let deck = Deck {
        schema_version: "0.2.0".into(),
        meta: Default::default(),
        canvas: Canvas::widescreen_16_9(),
        theme: Theme::default(), // light theme: dark text_primary #0F172A
        constraints: DeckConstraints {
            check_safe_margin: false,
            ..Default::default()
        },
        line_spacing_mode: LineSpacingMode::ExactPt,
        slides: vec![Slide {
            id: "dark".into(),
            title: None,
            background: Some(Fill::Solid(HexColor::from("#0F172A"))),
            pattern: None,
            safe_margin: None,
            layout_name: None,
            layout: ContainerLayout::default(),
            nodes: vec![
                node(
                    "good-rich",
                    NodeKind::Title {
                        text: String::new(),
                        runs: vec![
                            TextRun {
                                text: "Bright ".into(),
                                color: Some(HexColor::from("#FFFFFF")),
                                size_pt: Some(32.0),
                                ..Default::default()
                            },
                            TextRun {
                                text: "Accent".into(),
                                color: Some(HexColor::from("#38BDF8")),
                                size_pt: Some(32.0),
                                ..Default::default()
                            },
                        ],
                        text_style: None,
                    },
                ),
                node(
                    "bad-rich",
                    NodeKind::Title {
                        text: String::new(),
                        runs: vec![
                            TextRun {
                                text: "Visible ".into(),
                                color: Some(HexColor::from("#FFFFFF")),
                                size_pt: Some(28.0),
                                ..Default::default()
                            },
                            TextRun {
                                text: "Hidden".into(),
                                color: Some(HexColor::from("#1E293B")),
                                size_pt: Some(6.0),
                                ..Default::default()
                            },
                        ],
                        text_style: Some(TextStyleOverride {
                            color: Some(HexColor::from("#FFFFFF")),
                            size_pt: Some(28.0),
                            ..Default::default()
                        }),
                    },
                ),
            ],
            connectors: Vec::new(),
            notes: Some("Speaker note line 1\nSpeaker note line 2".into()),
            footer: None,
            show_slide_number: false,
            transition: None,
            hidden: false,
        }],
    };

    let mut measurer = ApproximateMeasurer::new();
    let resolved = layout_deck(&deck, &mut measurer).unwrap();
    let report = critique_deck(&deck, &resolved);

    assert!(
        !report.issues.iter().any(|i| {
            i.node_id.as_deref() == Some("good-rich")
                && matches!(i.detail, IssueDetail::LowContrast { .. })
        }),
        "white/sky rich runs on dark bg must not trigger LOW_CONTRAST: {:?}",
        report.issues
    );
    assert!(
        report.issues.iter().any(|i| {
            i.node_id.as_deref() == Some("bad-rich")
                && matches!(i.detail, IssueDetail::LowContrast { .. })
        }),
        "dark inline run on dark bg must trigger LOW_CONTRAST: {:?}",
        report.issues
    );
    assert!(
        report.issues.iter().any(|i| {
            i.node_id.as_deref() == Some("bad-rich")
                && matches!(i.detail, IssueDetail::FontTooSmall { actual_pt, .. } if actual_pt <= 6.1)
        }),
        "tiny 6pt inline run must trigger FONT_TOO_SMALL: {:?}",
        report.issues
    );

    // Exported notes master/slide must include sldImg placeholder, notesStyle, and a dedicated theme part.
    let (bytes, _) = export_pptx_to_bytes(&resolved, &ExportOptions::default()).unwrap();
    let vrep = validate_pptx_bytes(&bytes).unwrap();
    assert!(vrep.valid, "errors: {:?}", vrep.errors);
    assert!(vrep.warnings.is_empty(), "warnings: {:?}", vrep.warnings);
    let mut z = ZipArchive::new(Cursor::new(&bytes)).unwrap();
    let mut nm = String::new();
    z.by_name("ppt/notesMasters/notesMaster1.xml")
        .unwrap()
        .read_to_string(&mut nm)
        .unwrap();
    assert!(nm.contains("<p:notesStyle>"));
    assert!(nm.contains(r#"type="sldImg""#));
    let mut nm_rels = String::new();
    z.by_name("ppt/notesMasters/_rels/notesMaster1.xml.rels")
        .unwrap()
        .read_to_string(&mut nm_rels)
        .unwrap();
    assert!(
        nm_rels.contains("../theme/theme2.xml"),
        "notesMaster must reference dedicated theme2.xml, got: {nm_rels}"
    );
    assert!(z.by_name("ppt/theme/theme2.xml").is_ok());
    let mut ns = String::new();
    z.by_name("ppt/notesSlides/notesSlide1.xml")
        .unwrap()
        .read_to_string(&mut ns)
        .unwrap();
    assert!(ns.contains(r#"type="sldImg""#));
    assert!(ns.contains("<a:endParaRPr"));

    // Validator must reject a mutated archive where notesMaster shares theme1.xml with slideMaster.
    let mut bad_buf = Cursor::new(Vec::new());
    {
        let mut zw = zip::ZipWriter::new(&mut bad_buf);
        let opts = zip::write::SimpleFileOptions::default();
        for i in 0..z.len() {
            let mut e = z.by_index(i).unwrap();
            let name = e.name().unwrap().to_string();
            let mut data = Vec::new();
            e.read_to_end(&mut data).unwrap();
            zw.start_file(&name, opts).unwrap();
            if name == "ppt/notesMasters/_rels/notesMaster1.xml.rels" {
                let s = String::from_utf8(data)
                    .unwrap()
                    .replace("theme2.xml", "theme1.xml");
                std::io::Write::write_all(&mut zw, s.as_bytes()).unwrap();
            } else {
                std::io::Write::write_all(&mut zw, &data).unwrap();
            }
        }
        zw.finish().unwrap();
    }
    let bad_v = validate_pptx_bytes(&bad_buf.into_inner()).unwrap();
    assert!(!bad_v.valid);
    assert!(
        bad_v.errors.iter().any(|e| e.contains("0x80070570")),
        "expected shared-theme validation error, got: {:?}",
        bad_v.errors
    );
}

#[test]
fn dark_slide_hyperlink_override_and_consistent_fix_defaults() {
    use rust_pptx::critique::{IssueDetail, critique_resolved};
    use rust_pptx::ir::{
        DEFAULT_MIN_CAPTION_FONT_PT, DEFAULT_MIN_FONT_PT, TextStyleOverride, Theme,
    };

    // 1. Default FixOptions must match DeckConstraints defaults.
    let fopts = FixOptions::default();
    let dc = DeckConstraints::default();
    assert_eq!(fopts.min_font_pt, DEFAULT_MIN_FONT_PT);
    assert_eq!(fopts.min_caption_font_pt, DEFAULT_MIN_CAPTION_FONT_PT);
    assert_eq!(fopts.min_font_pt, dc.min_font_pt);
    assert_eq!(fopts.min_caption_font_pt, dc.min_caption_font_pt);

    // 2. Dark slide with link -> overrideClrMapping hlink="lt2"; dark slide with link on white card -> masterClrMapping; light slide -> masterClrMapping.
    let deck = Deck {
        schema_version: "0.2.0".into(),
        meta: Default::default(),
        canvas: Canvas::widescreen_16_9(),
        theme: Theme::default(),
        constraints: DeckConstraints::default(),
        line_spacing_mode: LineSpacingMode::ExactPt,
        slides: vec![
            Slide {
                id: "dark-link".into(),
                title: None,
                background: Some(Fill::Solid(HexColor::from("#0F172A"))),
                pattern: None,
                safe_margin: None,
                layout_name: None,
                layout: ContainerLayout::default(),
                nodes: vec![node(
                    "lnk",
                    NodeKind::Body {
                        text: String::new(),
                        runs: vec![TextRun {
                            text: "Docs".into(),
                            color: Some(HexColor::from("#E0F2FE")),
                            link: Some("https://example.com".into()),
                            ..Default::default()
                        }],
                        role: TextRole::Body,
                        text_style: None,
                    },
                )],
                connectors: Vec::new(),
                notes: None,
                footer: None,
                show_slide_number: false,
                transition: None,
                hidden: false,
            },
            Slide {
                id: "dark-card-link".into(),
                title: None,
                background: Some(Fill::Solid(HexColor::from("#0F172A"))),
                pattern: None,
                safe_margin: None,
                layout_name: None,
                layout: ContainerLayout::default(),
                nodes: vec![Node {
                    style: BoxStyle {
                        fill: Some(Fill::Solid(HexColor::from("#FFFFFF"))),
                        ..Default::default()
                    },
                    ..node(
                        "white-lnk",
                        NodeKind::Body {
                            text: String::new(),
                            runs: vec![TextRun {
                                text: "Card Link".into(),
                                color: Some(HexColor::from("#2563EB")),
                                link: Some("https://example.com".into()),
                                ..Default::default()
                            }],
                            role: TextRole::Body,
                            text_style: None,
                        },
                    )
                }],
                connectors: Vec::new(),
                notes: None,
                footer: None,
                show_slide_number: false,
                transition: None,
                hidden: false,
            },
            Slide {
                id: "light-footnote".into(),
                title: None,
                background: Some(Fill::Solid(HexColor::from("#FFFFFF"))),
                pattern: None,
                safe_margin: None,
                layout_name: None,
                layout: ContainerLayout::default(),
                nodes: vec![node(
                    "s3-tiny-footnote",
                    NodeKind::Body {
                        text: "Tiny footnote".into(),
                        runs: Vec::new(),
                        role: TextRole::Footnote,
                        text_style: Some(TextStyleOverride {
                            size_pt: Some(8.0),
                            ..Default::default()
                        }),
                    },
                )],
                connectors: Vec::new(),
                notes: None,
                footer: None,
                show_slide_number: false,
                transition: None,
                hidden: false,
            },
        ],
    };

    let mut measurer = ApproximateMeasurer::new();
    let resolved = layout_deck(&deck, &mut measurer).unwrap();
    let (bytes, _) = export_pptx_to_bytes(&resolved, &ExportOptions::default()).unwrap();
    let mut z = ZipArchive::new(Cursor::new(&bytes)).unwrap();
    let mut s1 = String::new();
    z.by_name("ppt/slides/slide1.xml")
        .unwrap()
        .read_to_string(&mut s1)
        .unwrap();
    assert!(s1.contains("a:overrideClrMapping"));
    assert!(s1.contains(r#"hlink="lt2""#));
    assert!(s1.contains(r#"folHlink="lt1""#));

    let mut s2 = String::new();
    z.by_name("ppt/slides/slide2.xml")
        .unwrap()
        .read_to_string(&mut s2)
        .unwrap();
    assert!(s2.contains("a:masterClrMapping"));

    // 3. Round-trip footnote role + default fix -> 0 FONT_TOO_SMALL under default critique constraints.
    let loaded = read_pptx_bytes(&bytes, Some(&mut measurer)).unwrap();
    let fn_node = loaded.resolved.slides[2]
        .find_node("s3-tiny-footnote")
        .unwrap();
    assert_eq!(fn_node.text_slots[0].role, "footnote");
    let (fixed, _) = fix_pptx_bytes(&bytes, &mut measurer, &FixOptions::default()).unwrap();
    let reloaded = read_pptx_bytes(&fixed, Some(&mut measurer)).unwrap();
    let rep = critique_resolved(
        &DeckConstraints {
            check_safe_margin: false,
            ..DeckConstraints::default()
        },
        &reloaded.resolved,
    );
    assert!(
        !rep.issues
            .iter()
            .any(|i| matches!(i.detail, IssueDetail::FontTooSmall { .. })),
        "default fix + default critique must agree with 0 FONT_TOO_SMALL: {:?}",
        rep.issues
    );
}
