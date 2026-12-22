mod common;

use rust_pptx::assets::{AssetStore, encode_pixmap_png};
use rust_pptx::export_pptx::{ExportOptions, export_pptx_to_bytes_with_assets};
use rust_pptx::ir::{
    Anchor, BoxStyle, Canvas, ChartData, ChartKind, ChartSeries, ContainerLayout, Deck,
    DeckConstraints, DeckMeta, Dim, Edges, Fill, FontWeight, HexColor, ImageFit, LayoutMode, Node,
    NodeConstraints, NodeKind, Placement, Rect, RichTableCell, Shadow, Slide, Stroke, TableCell,
    TextAlign, TextRole, TextStyleOverride, Theme,
};
use rust_pptx::layout::{LayoutOptions, layout_deck_with_assets};
use rust_pptx::mcp::{McpConfig, handle_json_line_with_config};
use rust_pptx::measure::{CosmicMeasurer, FontConfig};
use rust_pptx::ooxml_edit::{
    AutoFixScope, ChartSeriesPatch, EditError, EditOp, EditOptions, InsertZOrder, NotesUpdateMode,
    PptxEditPlan, ShapeKindFilter, ShapeSelector, StyleFillPatch, StyleShadowPatch,
    StyleStrokePatch, TableCellPatch, TableRowAppend, TableRowInsert, ZOrderAction, edit_pptx,
    edit_pptx_bytes,
};
use rust_pptx::ooxml_ops::validate_pptx_bytes;
use rust_pptx::ooxml_read::read_pptx_bytes;
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use std::io::{Cursor, Read, Write};
use std::path::PathBuf;
use std::process::Command;
use tiny_skia::{Pixmap, PremultipliedColorU8};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

fn test_measurer() -> Option<CosmicMeasurer> {
    let paths = common::discover_basic_font_paths();
    if paths.is_empty() {
        return None;
    }
    CosmicMeasurer::new(FontConfig {
        font_dirs: paths,
        allow_system_fonts: false,
        locale: "en-US".to_string(),
        ..Default::default()
    })
    .ok()
}

fn read_zip_part_bytes(pptx: &[u8], part: &str) -> Option<Vec<u8>> {
    let mut z = ZipArchive::new(Cursor::new(pptx)).ok()?;
    let mut f = z.by_name(part).ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    Some(buf)
}

fn read_zip_part_str(pptx: &[u8], part: &str) -> String {
    let bytes =
        read_zip_part_bytes(pptx, part).unwrap_or_else(|| panic!("missing part {part} in archive"));
    String::from_utf8(bytes).unwrap()
}

fn make_solid_png(w: u32, h: u32, r: u8, g: u8, b: u8) -> Vec<u8> {
    let mut pm = Pixmap::new(w, h).unwrap();
    for px in pm.pixels_mut() {
        *px = PremultipliedColorU8::from_rgba(r, g, b, 255).unwrap();
    }
    encode_pixmap_png(&pm, true).unwrap()
}

fn make_portrait_alpha_webp(w: u32, h: u32) -> Vec<u8> {
    let mut out = Vec::new();
    let enc = image_webp::WebPEncoder::new(&mut out);
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for _y in 0..h {
        for x in 0..w {
            let a = if x < w / 6 || x > (5 * w) / 6 { 0 } else { 240 };
            rgba.extend_from_slice(&[20, 140, 180, a]);
        }
    }
    enc.encode(&rgba, w, h, image_webp::ColorType::Rgba8)
        .unwrap();
    out
}

fn make_landscape_gif(w: u16, h: u16) -> Vec<u8> {
    let palette = [15, 23, 42, 245, 158, 11, 56, 189, 248, 248, 250, 252];
    let mut out = Vec::new();
    {
        let mut enc = gif::Encoder::new(&mut out, w, h, &palette).unwrap();
        let mut pixels = vec![0u8; usize::from(w) * usize::from(h)];
        for y in 0..usize::from(h) {
            for x in 0..usize::from(w) {
                pixels[y * usize::from(w) + x] = ((x / 20 + y / 20) % 4) as u8;
            }
        }
        let frame = gif::Frame {
            width: w,
            height: h,
            buffer: std::borrow::Cow::Owned(pixels),
            ..Default::default()
        };
        enc.write_frame(&frame).unwrap();
    }
    out
}

fn base_node(id: &str, x: f32, y: f32, w: f32, h: f32, kind: NodeKind) -> Node {
    Node {
        id: id.to_string(),
        z_index: 1,
        placement: Placement::Absolute {
            anchor: Anchor::Slide,
            x_pt: x,
            y_pt: y,
        },
        width: Dim::Pt(w),
        height: Dim::Pt(h),
        flex_grow: 0.0,
        flex_shrink: 1.0,
        margin: Edges::default(),
        style: BoxStyle::default(),
        constraints: NodeConstraints::default(),
        kind,
    }
}

fn build_pptx_from_slides(
    slides: Vec<Slide>,
    theme: Theme,
    meas: &mut CosmicMeasurer,
    base_dir: PathBuf,
) -> Vec<u8> {
    let deck = Deck {
        schema_version: "1.0.0".to_string(),
        meta: DeckMeta {
            title: "Surgical Edit Fixture".to_string(),
            author: None,
            locale: "en-US".to_string(),
            theme_name: None,
        },
        canvas: Canvas::widescreen_16_9(),
        theme,
        constraints: DeckConstraints::default(),
        line_spacing_mode: Default::default(),
        slides,
    };
    let mut assets = AssetStore::new();
    let lopts = LayoutOptions {
        base_dir,
        asset_root: None,
    };
    let resolved = layout_deck_with_assets(&deck, meas, &mut assets, &lopts).unwrap();
    let (bytes, _) =
        export_pptx_to_bytes_with_assets(&resolved, &assets, &ExportOptions::default()).unwrap();
    bytes
}

#[test]
fn surgical_chart_dual_sync_xml_and_embedded_xlsx() {
    let Some(mut meas) = test_measurer() else {
        return;
    };
    let s1 = Slide {
        id: "chart-slide".into(),
        title: Some("Charts".into()),
        background: Some(Fill::Solid(HexColor::from("#FFFFFF"))),
        pattern: None,
        safe_margin: None,
        layout_name: None,
        layout: ContainerLayout::default(),
        nodes: vec![
            base_node(
                "bar-chart",
                40.0,
                50.0,
                420.0,
                320.0,
                NodeKind::ChartSlot {
                    title: "Old Revenue".into(),
                    chart_kind: ChartKind::Bar,
                    data_ref: String::new(),
                    data: Some(ChartData {
                        categories: vec!["Q1".into(), "Q2".into(), "Q3".into()],
                        series: vec![
                            ChartSeries {
                                name: "Actual".into(),
                                values: vec![10.0, 20.0, 30.0],
                                color: Some(HexColor::from("#2563EB")),
                                ..Default::default()
                            },
                            ChartSeries {
                                name: "Target".into(),
                                values: vec![15.0, 25.0, 35.0],
                                color: Some(HexColor::from("#94A3B8")),
                                ..Default::default()
                            },
                        ],
                        ..Default::default()
                    }),
                    caption: None,
                    preview_svg: None,
                },
            ),
            base_node(
                "line-chart",
                490.0,
                50.0,
                420.0,
                320.0,
                NodeKind::ChartSlot {
                    title: "Latency Trend".into(),
                    chart_kind: ChartKind::Line,
                    data_ref: String::new(),
                    data: Some(ChartData {
                        categories: vec!["Jan".into(), "Feb".into()],
                        series: vec![ChartSeries {
                            name: "P95".into(),
                            values: vec![42.0, 38.0],
                            ..Default::default()
                        }],
                        ..Default::default()
                    }),
                    caption: None,
                    preview_svg: None,
                },
            ),
        ],
        connectors: Vec::new(),
        notes: None,
        footer: None,
        show_slide_number: false,
        transition: None,
        hidden: false,
    };
    let s2 = Slide {
        id: "untouched".into(),
        title: Some("Untouched".into()),
        background: Some(Fill::Solid(HexColor::from("#F8FAFC"))),
        pattern: None,
        safe_margin: None,
        layout_name: None,
        layout: ContainerLayout::default(),
        nodes: vec![base_node(
            "keep-title",
            40.0,
            40.0,
            600.0,
            60.0,
            NodeKind::Title {
                text: "Untouched Slide Must Stay Byte-Exact".into(),
                runs: Vec::new(),
                text_style: None,
            },
        )],
        connectors: Vec::new(),
        notes: None,
        footer: None,
        show_slide_number: false,
        transition: None,
        hidden: false,
    };

    let orig_bytes = build_pptx_from_slides(
        vec![s1, s2],
        Theme::default(),
        &mut meas,
        PathBuf::from("."),
    );
    let orig_slide2 = read_zip_part_bytes(&orig_bytes, "ppt/slides/slide2.xml").unwrap();

    let plan = PptxEditPlan {
        operations: vec![
            EditOp::UpdateChart {
                target: ShapeSelector {
                    slide_index: 0,
                    kind: Some(ShapeKindFilter::Chart),
                    occurrence: 0,
                    ..Default::default()
                },
                title: Some("FY26 Revenue (Updated)".into()),
                categories: Some(vec!["Q1".into(), "Q2".into(), "Q3".into(), "Q4".into()]),
                series: vec![
                    ChartSeriesPatch {
                        index: Some(0),
                        match_name: None,
                        name: Some("Actuals".into()),
                        values: Some(vec![112.5, 134.0, 158.0, 192.0]),
                        color: Some(HexColor::from("#059669")),
                    },
                    ChartSeriesPatch {
                        index: None,
                        match_name: Some("Target".into()),
                        name: Some("Plan".into()),
                        values: Some(vec![100.0, 120.0, 145.0, 180.0]),
                        color: None,
                    },
                ],
                replace_all_series: None,
            },
            EditOp::UpdateChart {
                target: ShapeSelector {
                    slide_index: 0,
                    kind: Some(ShapeKindFilter::Chart),
                    occurrence: 1,
                    ..Default::default()
                },
                title: None,
                categories: Some(vec!["Jan".into(), "Feb".into(), "Mar".into()]),
                series: Vec::new(),
                replace_all_series: Some(vec![
                    ChartSeries {
                        name: "P50".into(),
                        values: vec![12.0, 10.5, 9.0],
                        color: Some(HexColor::from("#2563EB")),
                        ..Default::default()
                    },
                    ChartSeries {
                        name: "P99".into(),
                        values: vec![48.0, 39.0, 28.0],
                        color: Some(HexColor::from("#DC2626")),
                        ..Default::default()
                    },
                ]),
            },
        ],
        ..Default::default()
    };

    let (edited, rep) =
        edit_pptx_bytes(&orig_bytes, &plan, Some(&mut meas), &EditOptions::default()).unwrap();
    assert!(
        rep.validation.valid,
        "validation failed: {:?}",
        rep.validation.errors
    );
    assert_eq!(rep.charts_synced, 2);

    // 1. Untouched slide 2 is preserved BYTE-FOR-BYTE!
    let after_slide2 = read_zip_part_bytes(&edited, "ppt/slides/slide2.xml").unwrap();
    assert_eq!(
        orig_slide2, after_slide2,
        "untouched slide2.xml bytes drifted!"
    );

    // 2. Read-back verifies updated chart XML title, categories, and series.
    let loaded = read_pptx_bytes(&edited, Some(&mut meas)).unwrap();
    let charts = &loaded.inventory.slides[0].charts;
    assert_eq!(charts.len(), 2);
    assert_eq!(charts[0].title, "FY26 Revenue (Updated)");
    assert_eq!(charts[0].categories, vec!["Q1", "Q2", "Q3", "Q4"]);
    assert_eq!(charts[0].series[0].name, "Actuals");
    assert_eq!(charts[0].series[0].values, vec![112.5, 134.0, 158.0, 192.0]);
    assert_eq!(charts[0].series[1].name, "Plan");
    assert_eq!(charts[0].series[1].values, vec![100.0, 120.0, 145.0, 180.0]);

    assert_eq!(charts[1].categories, vec!["Jan", "Feb", "Mar"]);
    assert_eq!(charts[1].series.len(), 2);
    assert_eq!(charts[1].series[1].name, "P99");
    assert_eq!(charts[1].series[1].values, vec![48.0, 39.0, 28.0]);

    // 3. Embedded `.xlsx` workbook is dual-synced with exact updated categories, headers, and numbers!
    let xlsx_bytes =
        read_zip_part_bytes(&edited, "ppt/embeddings/Microsoft_Excel_Worksheet1.xlsx").unwrap();
    let sst_xml = read_zip_part_str(&xlsx_bytes, "xl/sharedStrings.xml");
    let sheet_xml = read_zip_part_str(&xlsx_bytes, "xl/worksheets/sheet1.xml");
    assert!(
        sst_xml.contains("Actuals"),
        "xlsx sharedStrings missing Actuals: {sst_xml}"
    );
    assert!(
        sst_xml.contains("Plan"),
        "xlsx sharedStrings missing Plan: {sst_xml}"
    );
    assert!(
        sst_xml.contains("Q4"),
        "xlsx sharedStrings missing Q4: {sst_xml}"
    );
    assert!(
        sheet_xml.contains("112.5"),
        "xlsx sheet missing 112.5: {sheet_xml}"
    );
    assert!(
        sheet_xml.contains("192"),
        "xlsx sheet missing 192: {sheet_xml}"
    );
    assert!(
        sheet_xml.contains("180"),
        "xlsx sheet missing 180: {sheet_xml}"
    );
}

#[test]
fn surgical_table_cells_rows_and_vertical_merge_repair() {
    let Some(mut meas) = test_measurer() else {
        return;
    };
    // Build a table with a vertical merge spanning body rows 0..=2 (overall rows 1..=3) in column 0.
    let s1 = Slide {
        id: "tbl-slide".into(),
        title: Some("Tables".into()),
        background: Some(Fill::Solid(HexColor::from("#FFFFFF"))),
        pattern: None,
        safe_margin: None,
        layout_name: None,
        layout: ContainerLayout::default(),
        nodes: vec![base_node(
            "kpi-table",
            40.0,
            60.0,
            640.0,
            220.0,
            NodeKind::Table {
                columns: Vec::new(),
                headers: vec!["Region".into(), "Metric".into(), "Value".into()],
                rows: vec![
                    vec![
                        TableCell::Rich(RichTableCell {
                            text: "EMEA".into(),
                            col_span: 1,
                            row_span: 3,
                            ..Default::default()
                        }),
                        TableCell::Text("ARR".into()),
                        TableCell::Text("$1.2M".into()),
                    ],
                    vec![
                        TableCell::Text(String::new()),
                        TableCell::Text("NRR".into()),
                        TableCell::Text("118%".into()),
                    ],
                    vec![
                        TableCell::Text(String::new()),
                        TableCell::Text("Churn".into()),
                        TableCell::Text("2.1%".into()),
                    ],
                ],
                header_fill: Some(HexColor::from("#1E293B")),
                zebra_fill: Some(HexColor::from("#F8FAFC")),
                border_color: Some(HexColor::from("#CBD5E1")),
                grid_lines: Default::default(),
                cell_padding: None,
                header_text_style: Some(TextStyleOverride {
                    color: Some(HexColor::from("#FFFFFF")),
                    weight: Some(FontWeight::Bold),
                    ..Default::default()
                }),
                cell_text_style: None,
            },
        )],
        connectors: Vec::new(),
        notes: None,
        footer: None,
        show_slide_number: false,
        transition: None,
        hidden: false,
    };

    let orig = build_pptx_from_slides(vec![s1], Theme::default(), &mut meas, PathBuf::from("."));

    // Step 1: update cell (0,1), insert a row at index 2 (inside rowSpan=3 -> becomes rowSpan=4),
    // append a row at end, then delete row 1 (the merge ANCHOR!) so row 2 promotes cleanly to rowSpan=3,
    // and delete row 3 (a continuation row -> rowSpan shrinks cleanly to 2!).
    let plan = PptxEditPlan {
        operations: vec![EditOp::UpdateTable {
            target: ShapeSelector {
                slide_index: 0,
                kind: Some(ShapeKindFilter::Table),
                ..Default::default()
            },
            cells: vec![TableCellPatch {
                row: 0,
                col: 1,
                text: Some("KPI Name".into()),
                fill: Some(HexColor::from("#0F172A")),
                text_color: Some(HexColor::from("#F8FAFC")),
                bold: Some(true),
                font_size_pt: Some(13.0),
                align: Some(TextAlign::Center),
            }],
            insert_rows: vec![TableRowInsert {
                index: 2,
                cells: vec!["".into(), "Pipeline".into(), "$4.8M".into()],
                fill: None,
                height_pt: Some(26.0),
            }],
            append_rows: vec![TableRowAppend {
                cells: vec!["APAC".into(), "ARR".into(), "$2.4M".into()],
                fill: Some(HexColor::from("#ECFDF5")),
                height_pt: Some(28.0),
            }],
            // After insert (at 2) and append (at 5), rows are:
            // 0: Header
            // 1: EMEA (rowSpan=4) | ARR | $1.2M
            // 2: [vMerge]         | Pipeline | $4.8M
            // 3: [vMerge]         | NRR | 118%
            // 4: [vMerge]         | Churn | 2.1%
            // 5: APAC             | ARR | $2.4M
            // Deleting rows 1 (anchor!) and 3 (continuation!) must leave row 1 (formerly 2: Pipeline)
            // promoted as anchor with `rowSpan="2"` (no vMerge!), followed by Churn (`vMerge="1"`), then APAC!
            delete_rows: vec![1, 3],
            col_widths_pt: Some(vec![180.0, 260.0, 220.0]),
        }],
        ..Default::default()
    };

    let (edited, rep) =
        edit_pptx_bytes(&orig, &plan, Some(&mut meas), &EditOptions::default()).unwrap();
    assert!(
        rep.validation.valid,
        "table edit invalid: {:?}",
        rep.validation.errors
    );
    assert_eq!(rep.tables_updated, 1);

    let s1_xml = read_zip_part_str(&edited, "ppt/slides/slide1.xml");
    let doc = roxmltree::Document::parse(&s1_xml).unwrap();
    let rows: Vec<_> = doc
        .descendants()
        .find(|n| n.tag_name().name() == "tbl")
        .unwrap()
        .children()
        .filter(|n| n.tag_name().name() == "tr")
        .collect();
    assert_eq!(rows.len(), 4, "expected 4 rows after +2 -2");

    // Verify row 1 col 0 was promoted cleanly from vMerge -> rowSpan="2" (no vMerge attr!).
    let r1_c0 = rows[1]
        .children()
        .find(|n| n.tag_name().name() == "tc")
        .unwrap();
    assert_eq!(r1_c0.attribute("rowSpan"), Some("2"));
    assert_eq!(r1_c0.attribute("vMerge"), None);

    // Verify row 2 col 0 remains vMerge="1".
    let r2_c0 = rows[2]
        .children()
        .find(|n| n.tag_name().name() == "tc")
        .unwrap();
    assert_eq!(r2_c0.attribute("vMerge"), Some("1"));

    // Verify read-back cell texts.
    let loaded = read_pptx_bytes(&edited, Some(&mut meas)).unwrap();
    let tbl = &loaded.inventory.slides[0].tables[0];
    assert_eq!(tbl.rows, 4);
    assert_eq!(tbl.data[0][1], "KPI Name");
    assert_eq!(
        tbl.data[1][0], "EMEA",
        "promoted vertical-merge anchor must retain group label"
    );
    assert_eq!(tbl.data[1][1], "Pipeline");
    assert_eq!(tbl.data[2][1], "Churn");
    assert_eq!(tbl.data[3][0], "APAC");
    assert_eq!(tbl.data[3][2], "$2.4M");
}

#[test]
fn surgical_replace_image_webp_gif_aspect_ratio_and_shared_media_safety() {
    let Some(mut meas) = test_measurer() else {
        return;
    };
    let td = std::env::temp_dir().join(format!("rust-pptx-repimg-{}", std::process::id()));
    let _ = fs::remove_dir_all(&td);
    fs::create_dir_all(&td).unwrap();

    fs::write(td.join("shared.png"), make_solid_png(300, 200, 180, 60, 60)).unwrap();
    fs::write(td.join("second.png"), make_solid_png(300, 200, 60, 180, 60)).unwrap();
    fs::write(td.join("portrait.webp"), make_portrait_alpha_webp(240, 480)).unwrap();
    fs::write(td.join("wide.gif"), make_landscape_gif(480, 160)).unwrap();

    let s1 = Slide {
        id: "img-s1".into(),
        title: Some("Images 1".into()),
        background: Some(Fill::Solid(HexColor::from("#FFFFFF"))),
        pattern: None,
        safe_margin: None,
        layout_name: None,
        layout: ContainerLayout::default(),
        nodes: vec![
            base_node(
                "hero-pic",
                40.0,
                60.0,
                320.0,
                200.0,
                NodeKind::Image {
                    src: "shared.png".into(),
                    fit: ImageFit::Cover,
                    alt: Some("Old Hero".into()),
                    crop: None,
                },
            ),
            base_node(
                "badge-pic",
                400.0,
                60.0,
                320.0,
                200.0,
                NodeKind::Image {
                    src: "second.png".into(),
                    fit: ImageFit::Cover,
                    alt: None,
                    crop: None,
                },
            ),
        ],
        connectors: Vec::new(),
        notes: None,
        footer: None,
        show_slide_number: false,
        transition: None,
        hidden: false,
    };
    // Slide 2 shares `shared.png` (SHA-256 deduplicated into `ppt/media/image1.png`)!
    let s2 = Slide {
        id: "img-s2".into(),
        title: Some("Images 2".into()),
        background: Some(Fill::Solid(HexColor::from("#FFFFFF"))),
        pattern: None,
        safe_margin: None,
        layout_name: None,
        layout: ContainerLayout::default(),
        nodes: vec![base_node(
            "shared-pic-copy",
            40.0,
            60.0,
            320.0,
            200.0,
            NodeKind::Image {
                src: "shared.png".into(),
                fit: ImageFit::Cover,
                alt: None,
                crop: None,
            },
        )],
        connectors: Vec::new(),
        notes: None,
        footer: None,
        show_slide_number: false,
        transition: None,
        hidden: false,
    };

    let orig = build_pptx_from_slides(vec![s1, s2], Theme::default(), &mut meas, td.clone());
    let orig_s2_xml = read_zip_part_bytes(&orig, "ppt/slides/slide2.xml").unwrap();

    let plan = PptxEditPlan {
        operations: vec![
            EditOp::ReplaceImage {
                target: ShapeSelector {
                    slide_index: 0,
                    shape_name: Some("hero-pic".into()),
                    kind: Some(ShapeKindFilter::Image),
                    ..Default::default()
                },
                src: "portrait.webp".into(),
                fit: Some(ImageFit::Cover),
                alt: Some("Updated Portrait WebP".into()),
                max_image_dpi: Some(220.0),
                image_quality: Some(85),
            },
            EditOp::ReplaceImage {
                target: ShapeSelector {
                    slide_index: 0,
                    shape_name: Some("badge-pic".into()),
                    kind: Some(ShapeKindFilter::Image),
                    ..Default::default()
                },
                src: "wide.gif".into(),
                fit: Some(ImageFit::Contain),
                alt: Some("Updated GIF".into()),
                max_image_dpi: None,
                image_quality: None,
            },
        ],
        ..Default::default()
    };

    let eopts = EditOptions {
        base_dir: td.clone(),
        asset_root: Some(td.clone()),
        ..Default::default()
    };
    let (edited, rep) = edit_pptx_bytes(&orig, &plan, Some(&mut meas), &eopts).unwrap();
    assert!(
        rep.validation.valid,
        "replace_image invalid: {:?}",
        rep.validation.errors
    );
    assert_eq!(rep.images_replaced, 2);

    // 1. Slide 2 is untouched byte-for-byte AND its original shared `image1.png` was NOT overwritten or deleted!
    assert_eq!(
        orig_s2_xml,
        read_zip_part_bytes(&edited, "ppt/slides/slide2.xml").unwrap()
    );
    let loaded = read_pptx_bytes(&edited, Some(&mut meas)).unwrap();
    assert_eq!(loaded.inventory.slides[1].images.len(), 1);
    let s2_media_part = &loaded.inventory.slides[1].images[0].part;
    assert_eq!(
        read_zip_part_bytes(&edited, s2_media_part).unwrap(),
        make_solid_png(300, 200, 180, 60, 60)
    );

    // 2. Portrait WebP inside 320x200 landscape box with `Cover` got symmetric vertical `<a:srcRect t="..." b="..."/>` crop!
    let s1_xml = read_zip_part_str(&edited, "ppt/slides/slide1.xml");
    assert!(
        s1_xml.contains(r#"srcRect t=""#) && s1_xml.contains(r#"b=""#),
        "expected vertical srcRect crop for portrait WebP in landscape frame: {s1_xml}"
    );
    assert!(s1_xml.contains("Updated Portrait WebP"));

    // 3. Landscape 480x160 GIF (3:1) inside 320x200 box with `Contain` shrunk height to ~106.7pt and centered vertically!
    let gif_img = loaded.inventory.slides[0]
        .images
        .iter()
        .find(|i| i.name == "badge-pic")
        .unwrap();
    assert!(
        (gif_img.height_pt - 106.7).abs() < 1.5,
        "expected Contain height ~106.7pt, got {}",
        gif_img.height_pt
    );
    assert!(
        gif_img.y_pt > 90.0,
        "expected vertically centered Contain y > 90pt, got {}",
        gif_img.y_pt
    );

    let _ = fs::remove_dir_all(&td);
}

fn build_animated_grouped_pptx() -> Vec<u8> {
    let mut cur = Cursor::new(Vec::new());
    let mut zw = ZipWriter::new(&mut cur);
    let def = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    let ct = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/ppt/presentation.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml"/>
  <Override PartName="/ppt/slideMasters/slideMaster1.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slideMaster+xml"/>
  <Override PartName="/ppt/slideLayouts/slideLayout1.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slideLayout+xml"/>
  <Override PartName="/ppt/theme/theme1.xml" ContentType="application/vnd.openxmlformats-officedocument.theme+xml"/>
  <Override PartName="/ppt/slides/slide1.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slide+xml"/>
  <Override PartName="/ppt/slides/slide2.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slide+xml"/>
</Types>"#;

    let root_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="ppt/presentation.xml"/>
</Relationships>"#;

    let pres = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:presentation xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">
  <p:sldMasterIdLst><p:sldMasterId id="2147483648" r:id="rId1"/></p:sldMasterIdLst>
  <p:sldIdLst><p:sldId id="256" r:id="rId3"/><p:sldId id="257" r:id="rId4"/></p:sldIdLst>
  <p:sldSz cx="12192000" cy="6858000" type="screen16x9"/>
  <p:notesSz cx="6858000" cy="9144000"/>
</p:presentation>"#;

    let pres_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideMaster" Target="slideMasters/slideMaster1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme" Target="theme/theme1.xml"/>
  <Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide1.xml"/>
  <Relationship Id="rId4" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide2.xml"/>
</Relationships>"#;

    let master = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sldMaster xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">
  <p:cSld><p:spTree><p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="0" cy="0"/><a:chOff x="0" y="0"/><a:chExt cx="0" cy="0"/></a:xfrm></p:grpSpPr></p:spTree></p:cSld>
  <p:clrMap bg1="lt1" tx1="dk1" bg2="lt2" tx2="dk2" accent1="accent1" accent2="accent2" accent3="accent3" accent4="accent4" accent5="accent5" accent6="accent6" hlink="hlink" folHlink="folHlink"/>
  <p:sldLayoutIdLst><p:sldLayoutId id="2147483649" r:id="rId1"/></p:sldLayoutIdLst>
</p:sldMaster>"#;

    let master_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideLayout" Target="../slideLayouts/slideLayout1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme" Target="../theme/theme1.xml"/>
</Relationships>"#;

    let layout = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sldLayout xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" type="blank">
  <p:cSld name="Blank"><p:spTree><p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="0" cy="0"/><a:chOff x="0" y="0"/><a:chExt cx="0" cy="0"/></a:xfrm></p:grpSpPr></p:spTree></p:cSld>
  <p:clrMapOvr><a:masterClrMapping/></p:clrMapOvr>
</p:sldLayout>"#;

    let layout_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideMaster" Target="../slideMasters/slideMaster1.xml"/>
</Relationships>"#;

    let theme = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<a:theme xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" name="CorpNavy">
  <a:themeElements>
    <a:clrScheme name="CorpNavy">
      <a:dk1><a:srgbClr val="102A43"/></a:dk1><a:lt1><a:srgbClr val="FAF9F6"/></a:lt1>
      <a:dk2><a:srgbClr val="486581"/></a:dk2><a:lt2><a:srgbClr val="F0F4F8"/></a:lt2>
      <a:accent1><a:srgbClr val="D97706"/></a:accent1><a:accent2><a:srgbClr val="0F766E"/></a:accent2>
      <a:accent3><a:srgbClr val="10B981"/></a:accent3><a:accent4><a:srgbClr val="F59E0B"/></a:accent4>
      <a:accent5><a:srgbClr val="8B5CF6"/></a:accent5><a:accent6><a:srgbClr val="EC4899"/></a:accent6>
      <a:hlink><a:srgbClr val="2563EB"/></a:hlink><a:folHlink><a:srgbClr val="7C3AED"/></a:folHlink>
    </a:clrScheme>
    <a:fontScheme name="CorpFonts">
      <a:majorFont><a:latin typeface="Georgia"/><a:ea typeface="Noto Serif SC"/><a:cs typeface=""/></a:majorFont>
      <a:minorFont><a:latin typeface="Arial"/><a:ea typeface="Noto Sans SC"/><a:cs typeface=""/></a:minorFont>
    </a:fontScheme>
    <a:fmtScheme name="Default"><a:fillStyleLst><a:solidFill><a:schemeClr val="phClr"/></a:solidFill></a:fillStyleLst><a:lnStyleLst><a:ln w="9525"><a:solidFill><a:schemeClr val="phClr"/></a:solidFill></a:ln></a:lnStyleLst><a:effectStyleLst><a:effectStyle><a:effectLst/></a:effectStyle></a:effectStyleLst><a:bgFillStyleLst><a:solidFill><a:schemeClr val="phClr"/></a:solidFill></a:bgFillStyleLst></a:fmtScheme>
  </a:themeElements>
</a:theme>"#;

    let slide1 = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">
  <p:cSld name="Animated">
    <p:spTree>
      <p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr>
      <p:grpSpPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="0" cy="0"/><a:chOff x="0" y="0"/><a:chExt cx="0" cy="0"/></a:xfrm></p:grpSpPr>
      <p:grpSp>
        <p:nvGrpSpPr><p:cNvPr id="5" name="ArchGroup"/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr>
        <p:grpSpPr><a:xfrm><a:off x="508000" y="508000"/><a:ext cx="4572000" cy="2286000"/><a:chOff x="0" y="0"/><a:chExt cx="4572000" cy="2286000"/></a:xfrm></p:grpSpPr>
        <p:sp>
          <p:nvSpPr><p:cNvPr id="10" name="InnerBox"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr>
          <p:spPr><a:xfrm><a:off x="100000" y="100000"/><a:ext cx="3810000" cy="1270000"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom><a:solidFill><a:srgbClr val="E2E8F0"/></a:solidFill></p:spPr>
          <p:txBody><a:bodyPr/><a:lstStyle/><a:p><a:r><a:rPr lang="en-US" sz="1800"/><a:t>Uptime: {{met</a:t></a:r><a:r><a:rPr lang="en-US" sz="1800"/><a:t>ric}}</a:t></a:r><a:endParaRPr lang="en-US"/></a:p></p:txBody>
        </p:sp>
      </p:grpSp>
      <p:sp>
        <p:nvSpPr><p:cNvPr id="20" name="ToDelete"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr>
        <p:spPr><a:xfrm><a:off x="5500000" y="508000"/><a:ext cx="2540000" cy="1000000"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom><a:solidFill><a:srgbClr val="FEE2E2"/></a:solidFill></p:spPr>
        <p:txBody><a:bodyPr/><a:lstStyle/><a:p><a:r><a:rPr lang="en-US" sz="1600"/><a:t>Obsolete Banner</a:t></a:r></a:p></p:txBody>
      </p:sp>
      <p:sp>
        <p:nvSpPr><p:cNvPr id="21" name="KeepAnimated"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr>
        <p:spPr><a:xfrm><a:off x="5500000" y="2000000"/><a:ext cx="2540000" cy="1000000"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom><a:solidFill><a:srgbClr val="DCFCE7"/></a:solidFill></p:spPr>
        <p:txBody><a:bodyPr/><a:lstStyle/><a:p><a:r><a:rPr lang="en-US" sz="1600"/><a:t>Retained Animated Shape</a:t></a:r></a:p></p:txBody>
      </p:sp>
    </p:spTree>
  </p:cSld>
  <p:clrMapOvr><a:masterClrMapping/></p:clrMapOvr>
  <p:timing>
    <p:tnLst>
      <p:par>
        <p:cTn id="1" dur="indefinite" nodeType="tmRoot">
          <p:childTnLst>
            <p:set><p:cBhvr><p:cTn id="2" dur="1"/><p:tgtEl><p:spTgt spid="20"/></p:tgtEl></p:cBhvr></p:set>
            <p:set><p:cBhvr><p:cTn id="3" dur="1"/><p:tgtEl><p:spTgt spid="21"/></p:tgtEl></p:cBhvr></p:set>
          </p:childTnLst>
        </p:cTn>
      </p:par>
    </p:tnLst>
  </p:timing>
</p:sld>"#;

    let slide2 = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">
  <p:cSld name="VendorPreserved"><p:spTree><p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="0" cy="0"/><a:chOff x="0" y="0"/><a:chExt cx="0" cy="0"/></a:xfrm></p:grpSpPr></p:spTree></p:cSld>
  <p:clrMapOvr><a:masterClrMapping/></p:clrMapOvr>
  <p:transition spd="med"><p:fade/></p:transition>
  <p:extLst><p:ext uri="{DEADBEEF-0000-0000-0000-000000000001}"/></p:extLst>
</p:sld>"#;

    let srels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideLayout" Target="../slideLayouts/slideLayout1.xml"/>
</Relationships>"#;

    for (name, body) in [
        ("[Content_Types].xml", ct),
        ("_rels/.rels", root_rels),
        ("ppt/presentation.xml", pres),
        ("ppt/_rels/presentation.xml.rels", pres_rels),
        ("ppt/slideMasters/slideMaster1.xml", master),
        ("ppt/slideMasters/_rels/slideMaster1.xml.rels", master_rels),
        ("ppt/slideLayouts/slideLayout1.xml", layout),
        ("ppt/slideLayouts/_rels/slideLayout1.xml.rels", layout_rels),
        ("ppt/theme/theme1.xml", theme),
        ("ppt/slides/slide1.xml", slide1),
        ("ppt/slides/_rels/slide1.xml.rels", srels),
        ("ppt/slides/slide2.xml", slide2),
        ("ppt/slides/_rels/slide2.xml.rels", srels),
    ] {
        zw.start_file(name, def).unwrap();
        zw.write_all(body.as_bytes()).unwrap();
    }
    zw.finish().unwrap();
    cur.into_inner()
}

#[test]
fn surgical_nested_group_selector_text_bounds_style_notes_and_timing_delete() {
    let orig = build_animated_grouped_pptx();
    let orig_s2 = read_zip_part_bytes(&orig, "ppt/slides/slide2.xml").unwrap();

    let mut vars = BTreeMap::new();
    vars.insert("metric".to_string(), "99.98%".to_string());

    let plan = PptxEditPlan {
        operations: vec![
            EditOp::UpdateText {
                target: ShapeSelector {
                    slide_index: 0,
                    shape_name: Some("InnerBox".into()),
                    group_path: vec!["ArchGroup".into()],
                    ..Default::default()
                },
                text: None,
                paragraphs: None,
                variables: Some(vars),
                preserve_style: true,
            },
            EditOp::SetBounds {
                target: ShapeSelector {
                    slide_index: 0,
                    shape_id: Some(21),
                    ..Default::default()
                },
                x_pt: Some(460.0),
                y_pt: Some(180.0),
                width_pt: Some(240.0),
                height_pt: Some(90.0),
                rotation_deg: Some(12.0),
                z_order: Some(ZOrderAction::SendToBack),
            },
            EditOp::SetStyle {
                target: ShapeSelector {
                    slide_index: 0,
                    shape_id: Some(21),
                    ..Default::default()
                },
                fill: Some(StyleFillPatch::Solid {
                    color: HexColor::from("#0F172A"),
                }),
                stroke: Some(StyleStrokePatch::Stroke {
                    stroke: Stroke {
                        color: HexColor::from("#38BDF8"),
                        width_pt: 1.5,
                        dashed: true,
                    },
                }),
                radius_pt: Some(10.0),
                shadow: Some(StyleShadowPatch::Shadow {
                    shadow: Shadow {
                        color: HexColor::from("#00000040"),
                        blur_pt: 6.0,
                        offset_x_pt: 2.0,
                        offset_y_pt: 3.0,
                    },
                }),
                text_color: Some(HexColor::from("#F8FAFC")),
                font_size_pt: Some(15.0),
                bold: Some(true),
                italic: Some(false),
                opacity: Some(0.95),
            },
            EditOp::DeleteShape {
                target: ShapeSelector {
                    slide_index: 0,
                    shape_id: Some(20),
                    ..Default::default()
                },
            },
            EditOp::UpdateNotes {
                slide_index: 0,
                text: "Speaker talking point 1\nVerify SLA numbers.".into(),
                mode: NotesUpdateMode::Replace,
            },
            EditOp::UpdateNotes {
                slide_index: 0,
                text: "Appended footnote.".into(),
                mode: NotesUpdateMode::Append,
            },
        ],
        ..Default::default()
    };

    let (edited, rep) = edit_pptx_bytes(&orig, &plan, None, &EditOptions::default()).unwrap();
    assert!(rep.validation.valid, "invalid: {:?}", rep.validation.errors);
    assert_eq!(rep.shapes_deleted, 1);
    assert_eq!(rep.notes_updated, 2);

    // 1. Untouched slide 2 (including <p:transition> and <p:extLst>) is byte-exact!
    assert_eq!(
        orig_s2,
        read_zip_part_bytes(&edited, "ppt/slides/slide2.xml").unwrap()
    );

    // 2. Deleted shape 20 and its `<p:spTgt spid="20"/>` animation target are gone; spid="21" preserved!
    let s1_xml = read_zip_part_str(&edited, "ppt/slides/slide1.xml");
    assert!(
        !s1_xml.contains(r#"spid="20""#),
        "dangling spTgt spid=20 in timing: {s1_xml}"
    );
    assert!(
        s1_xml.contains(r#"spid="21""#),
        "valid spTgt spid=21 was lost: {s1_xml}"
    );
    assert!(
        s1_xml.contains("Uptime: 99.98%"),
        "split-run variable not replaced: {s1_xml}"
    );
    assert!(
        s1_xml.contains(r#"prst="roundRect""#),
        "radius_pt did not switch to roundRect"
    );
    assert!(s1_xml.contains("outerShdw"), "shadow not emitted");

    // 3. Dedicated `theme2.xml` created for synthesized `notesMaster1.xml` (prevents PowerPoint 0x80070570!).
    assert!(
        read_zip_part_bytes(&edited, "ppt/theme/theme2.xml").is_some(),
        "dedicated theme2.xml missing for notesMaster"
    );
    let nm_rels = read_zip_part_str(&edited, "ppt/notesMasters/_rels/notesMaster1.xml.rels");
    assert!(nm_rels.contains("../theme/theme2.xml"));

    let loaded = read_pptx_bytes(&edited, None).unwrap();
    let notes = loaded.inventory.slides[0].notes.as_deref().unwrap_or("");
    assert!(notes.contains("Speaker talking point 1"));
    assert!(notes.contains("Appended footnote."));
}

#[test]
fn surgical_insert_node_auto_free_space_insert_slide_delete_slide_and_atomicity() {
    let Some(mut meas) = test_measurer() else {
        return;
    };
    let orig = build_animated_grouped_pptx();
    let td = std::env::temp_dir().join(format!("rust-pptx-atomic-{}", std::process::id()));
    let _ = fs::remove_dir_all(&td);
    fs::create_dir_all(&td).unwrap();

    let in_path = td.join("in.pptx");
    let out_path = td.join("out.pptx");
    fs::write(&in_path, &orig).unwrap();

    // 1. Transactional atomicity: valid op #0 + failing op #1 must fail cleanly and NOT create `out.pptx`!
    let bad_plan = PptxEditPlan {
        operations: vec![
            EditOp::UpdateNotes {
                slide_index: 0,
                text: "Should roll back".into(),
                mode: NotesUpdateMode::Replace,
            },
            EditOp::DeleteShape {
                target: ShapeSelector {
                    slide_index: 0,
                    shape_name: Some("DefinitelyDoesNotExist".into()),
                    ..Default::default()
                },
            },
        ],
        ..Default::default()
    };
    let err = edit_pptx(
        &in_path,
        &out_path,
        &bad_plan,
        Some(&mut meas),
        &EditOptions::default(),
    )
    .unwrap_err();
    assert!(matches!(err, EditError::TargetNotFound { op_index: 1, .. }));
    assert!(
        !out_path.exists(),
        "transactional failure must not write output file"
    );

    // 2. Valid plan: auto-free-space InsertNode + chart InsertNode + InsertSlideFromIr + DeleteSlide (with cleanup_orphans=false!).
    let flow_callout = Node {
        id: "auto-callout".into(),
        z_index: 5,
        placement: Placement::Flow,
        width: Dim::Pt(260.0),
        height: Dim::Pt(110.0),
        flex_grow: 0.0,
        flex_shrink: 1.0,
        margin: Edges::default(),
        style: BoxStyle {
            fill: Some(Fill::Solid(HexColor::from("#FFFFFF"))),
            stroke: Some(Stroke {
                color: HexColor::from("#CBD5E1"),
                width_pt: 1.0,
                dashed: false,
            }),
            radius_pt: 8.0,
            padding: Edges::uniform(12.0),
            ..Default::default()
        },
        constraints: NodeConstraints::default(),
        kind: NodeKind::Body {
            text: "Inserted into largest free space inheriting corporate theme.".into(),
            runs: Vec::new(),
            role: TextRole::Body,
            text_style: None,
        },
    };

    let inserted_chart = base_node(
        "new-chart",
        40.0,
        290.0,
        360.0,
        210.0,
        NodeKind::ChartSlot {
            title: "Inserted Live Chart".into(),
            chart_kind: ChartKind::Bar,
            data_ref: String::new(),
            data: Some(ChartData {
                categories: vec!["A".into(), "B".into()],
                series: vec![ChartSeries {
                    name: "Score".into(),
                    values: vec![84.0, 96.0],
                    ..Default::default()
                }],
                ..Default::default()
            }),
            caption: None,
            preview_svg: None,
        },
    );

    let new_slide = Slide {
        id: "inserted-ir-slide".into(),
        title: Some("Inserted Executive Summary".into()),
        background: None,
        pattern: None,
        safe_margin: None,
        layout_name: None,
        layout: ContainerLayout {
            mode: LayoutMode::Column,
            gap_pt: 16.0,
            ..Default::default()
        },
        nodes: vec![Node {
            id: "ins-title".into(),
            z_index: 1,
            placement: Placement::Flow,
            width: Dim::Pct(100.0),
            height: Dim::Auto,
            flex_grow: 0.0,
            flex_shrink: 1.0,
            margin: Edges::default(),
            style: BoxStyle::default(),
            constraints: NodeConstraints::default(),
            kind: NodeKind::Title {
                text: "Inserted Slide Inheriting CorpNavy Theme".into(),
                runs: Vec::new(),
                text_style: None,
            },
        }],
        connectors: Vec::new(),
        notes: Some("Notes on newly inserted slide".into()),
        footer: None,
        show_slide_number: false,
        transition: None,
        hidden: false,
    };

    let good_plan = PptxEditPlan {
        cleanup_orphans: false, // explicitly verify DeleteSlide keeps [Content_Types].xml valid even without orphan sweep!
        operations: vec![
            EditOp::InsertNode {
                slide_index: 0,
                node: flow_callout,
                bounds_pt: None,
                inherit_theme: true,
                z_order: InsertZOrder::Top,
            },
            EditOp::InsertNode {
                slide_index: 0,
                node: inserted_chart,
                bounds_pt: Some(Rect::new(40.0, 290.0, 360.0, 210.0)),
                inherit_theme: true,
                z_order: InsertZOrder::Top,
            },
            EditOp::InsertSlideFromIr {
                at_index: Some(1),
                slide: new_slide,
                layout: Some("Blank".into()),
                inherit_theme: true,
            },
            EditOp::DeleteSlide { slide_index: 2 },
        ],
        ..Default::default()
    };

    let rep = edit_pptx(
        &in_path,
        &out_path,
        &good_plan,
        Some(&mut meas),
        &EditOptions::default(),
    )
    .unwrap();
    assert!(
        rep.validation.valid,
        "validation failed: {:?}",
        rep.validation.errors
    );
    assert_eq!(rep.slides_inserted, 1);
    assert_eq!(rep.slides_deleted, 1);
    assert!(rep.shapes_inserted >= 2);

    let out_bytes = fs::read(&out_path).unwrap();
    let loaded = read_pptx_bytes(&out_bytes, Some(&mut meas)).unwrap();
    assert_eq!(loaded.inventory.slide_count, 2);
    assert_eq!(loaded.inventory.slides[0].charts.len(), 1);
    assert_eq!(
        loaded.inventory.slides[0].charts[0].title,
        "Inserted Live Chart"
    );
    assert!(
        read_zip_part_bytes(&out_bytes, "ppt/embeddings/Microsoft_Excel_Worksheet1.xlsx").is_some(),
        "inserted chart must carry embedded Excel workbook"
    );
    assert!(
        loaded.inventory.slides[1]
            .shapes
            .iter()
            .any(|s| s.text.contains("Inserted Slide Inheriting CorpNavy Theme"))
    );
    assert!(
        loaded.inventory.slides[1]
            .notes
            .as_deref()
            .unwrap_or("")
            .contains("Notes on newly inserted slide")
    );

    let _ = fs::remove_dir_all(&td);
}

#[test]
fn surgical_scoped_reflow_diff_previews_cli_and_mcp_e2e() {
    let font_paths = common::discover_basic_font_paths();
    if font_paths.is_empty() {
        return;
    }
    let Some(mut meas) = test_measurer() else {
        return;
    };
    let td = std::env::temp_dir().join(format!("rust-pptx-scoped-{}", std::process::id()));
    let _ = fs::remove_dir_all(&td);
    fs::create_dir_all(&td).unwrap();

    // Slide 0 has TWO shapes: `edit-target` (will overflow after edit) and `untouched-overflow` (already overflows!).
    // Under `auto_fix_scope = modified`, ONLY `edit-target` may be adjusted; `untouched-overflow` must stay untouched!
    let s1 = Slide {
        id: "scoped".into(),
        title: Some("Scoped".into()),
        background: Some(Fill::Solid(HexColor::from("#FFFFFF"))),
        pattern: None,
        safe_margin: None,
        layout_name: None,
        layout: ContainerLayout::default(),
        nodes: vec![
            base_node(
                "edit-target",
                40.0,
                50.0,
                340.0,
                46.0,
                NodeKind::Body {
                    text: "Short initial summary.".into(),
                    runs: Vec::new(),
                    role: TextRole::Body,
                    text_style: Some(TextStyleOverride {
                        size_pt: Some(16.0),
                        ..Default::default()
                    }),
                },
            ),
            base_node(
                "untouched-overflow",
                480.0,
                50.0,
                220.0,
                36.0,
                NodeKind::Body {
                    text: "This untouched manual box intentionally overflows its 36pt height across multiple lines so we verify modified-scope reflow never mutates it.".into(),
                    runs: Vec::new(),
                    role: TextRole::Body,
                    text_style: Some(TextStyleOverride {
                        size_pt: Some(14.0),
                        ..Default::default()
                    }),
                },
            ),
        ],
        connectors: Vec::new(),
        notes: None,
        footer: None,
        show_slide_number: false,
        transition: None,
        hidden: false,
    };
    let s2 = Slide {
        id: "s2-static".into(),
        title: Some("Static".into()),
        background: Some(Fill::Solid(HexColor::from("#FFFFFF"))),
        pattern: None,
        safe_margin: None,
        layout_name: None,
        layout: ContainerLayout::default(),
        nodes: vec![base_node(
            "static-txt",
            40.0,
            40.0,
            400.0,
            60.0,
            NodeKind::Title {
                text: "Static Slide 2".into(),
                runs: Vec::new(),
                text_style: None,
            },
        )],
        connectors: Vec::new(),
        notes: None,
        footer: None,
        show_slide_number: false,
        transition: None,
        hidden: false,
    };

    let orig = build_pptx_from_slides(vec![s1, s2], Theme::default(), &mut meas, td.clone());
    let orig_loaded = read_pptx_bytes(&orig, Some(&mut meas)).unwrap();
    let orig_untouched_rect = orig_loaded.inventory.slides[0]
        .shapes
        .iter()
        .find(|s| s.name == "untouched-overflow")
        .unwrap()
        .clone();

    let diff_dir = td.join("diffs");
    let plan = PptxEditPlan {
        auto_fix_scope: AutoFixScope::Modified,
        operations: vec![EditOp::UpdateText {
            target: ShapeSelector {
                slide_index: 0,
                shape_name: Some("edit-target".into()),
                ..Default::default()
            },
            text: Some("A dramatically expanded executive update paragraph that definitely overflows the original 46pt height and triggers scoped reflow on ONLY this edited shape while preserving every untouched shape elsewhere on the slide.".into()),
            paragraphs: None,
            variables: None,
            preserve_style: true,
        }],
        ..Default::default()
    };

    let eopts = EditOptions {
        base_dir: td.clone(),
        diff_dir: Some(diff_dir.clone()),
        diff_scale: 0.75,
        ..Default::default()
    };
    let (edited, rep) = edit_pptx_bytes(&orig, &plan, Some(&mut meas), &eopts).unwrap();
    assert!(rep.validation.valid);
    assert!(
        rep.auto_fix_iterations >= 1,
        "expected scoped reflow to run"
    );
    assert!(rep.auto_fix_shapes_adjusted >= 1);
    assert_eq!(rep.diff_previews.len(), 1);
    assert!(diff_dir.join("slide-01-before.png").exists());
    assert!(diff_dir.join("slide-01-after.png").exists());
    assert!(diff_dir.join("slide-01-diff.png").exists());

    // Confirm `untouched-overflow` kept its exact original coordinates & font size!
    let after_loaded = read_pptx_bytes(&edited, Some(&mut meas)).unwrap();
    let after_untouched = after_loaded.inventory.slides[0]
        .shapes
        .iter()
        .find(|s| s.name == "untouched-overflow")
        .unwrap();
    assert!((after_untouched.height_pt - orig_untouched_rect.height_pt).abs() < 0.1);
    assert_eq!(
        after_untouched.font_size_pt,
        orig_untouched_rect.font_size_pt
    );

    // Confirm `edit-target` grew or scaled cleanly.
    let after_target = after_loaded.inventory.slides[0]
        .shapes
        .iter()
        .find(|s| s.name == "edit-target")
        .unwrap();
    assert!(
        after_target.height_pt > 47.0 || after_target.font_size_pt < Some(15.9),
        "expected edit-target to be reflowed, got h={} sz={:?}",
        after_target.height_pt,
        after_target.font_size_pt
    );

    // CLI `edit` + MCP `edit_pptx` + sandbox jail check.
    let in_pptx = td.join("deck.pptx");
    let plan_path = td.join("plan.json");
    let cli_out = td.join("cli_edited.pptx");
    let cli_rep = td.join("cli_report.json");
    fs::write(&in_pptx, &orig).unwrap();
    fs::write(&plan_path, serde_json::to_string_pretty(&plan).unwrap()).unwrap();

    let bin = PathBuf::from(env!("CARGO_BIN_EXE_rust-pptx"));
    let mut cmd = Command::new(&bin);
    cmd.args([
        "edit",
        in_pptx.to_str().unwrap(),
        "--ops",
        plan_path.to_str().unwrap(),
        "-o",
        cli_out.to_str().unwrap(),
        "--report",
        cli_rep.to_str().unwrap(),
    ]);
    for fp in &font_paths {
        cmd.arg("--font-dir").arg(fp);
    }
    let st = cmd.status().unwrap();
    assert!(st.success(), "CLI `rust-pptx edit` failed");
    assert!(cli_out.exists() && cli_rep.exists());
    assert!(
        validate_pptx_bytes(&fs::read(&cli_out).unwrap())
            .unwrap()
            .valid
    );

    // MCP `edit_pptx` inline plan + sandbox jail rejection.
    let mut cfg = McpConfig::new(FontConfig {
        font_dirs: font_paths,
        allow_system_fonts: false,
        locale: "en-US".to_string(),
        ..Default::default()
    });
    cfg.workspace_root = Some(td.clone());
    let mcp_out = td.join("mcp_edited.pptx");
    let ok_req = json!({
        "jsonrpc": "2.0",
        "id": 100,
        "method": "tools/call",
        "params": {
            "name": "edit_pptx",
            "arguments": {
                "input_path": in_pptx,
                "output_path": mcp_out,
                "plan": {
                    "operations": [{
                        "op": "update_notes",
                        "slide_index": 0,
                        "text": "Edited via MCP edit_pptx"
                    }]
                }
            }
        }
    });
    let ok_resp = handle_json_line_with_config(&ok_req.to_string(), &cfg).unwrap();
    assert_eq!(
        ok_resp["result"]["isError"], false,
        "MCP edit_pptx failed: {ok_resp}"
    );
    assert!(mcp_out.exists());

    // Sandbox traversal attempt via `replace_image` escaping `--root` MUST be blocked!
    let escape_req = json!({
        "jsonrpc": "2.0",
        "id": 101,
        "method": "tools/call",
        "params": {
            "name": "edit_pptx",
            "arguments": {
                "input_path": in_pptx,
                "output_path": td.join("escaped.pptx"),
                "plan": {
                    "operations": [{
                        "op": "replace_image",
                        "target": { "slide_index": 0, "kind": "image" },
                        "src": "../../outside.png"
                    }]
                }
            }
        }
    });
    let esc_resp = handle_json_line_with_config(&escape_req.to_string(), &cfg).unwrap();
    assert_eq!(
        esc_resp["result"]["isError"], true,
        "MCP edit_pptx must reject path traversal outside --root"
    );

    let _ = fs::remove_dir_all(&td);
}

#[test]
fn dense_dark_slide_table_vmerge_style_inheritance_and_chart_axis_expansion() {
    let Some(mut meas) = test_measurer() else {
        return;
    };

    let mut dark_chart = base_node(
        "dark-line-chart",
        460.0,
        60.0,
        460.0,
        240.0,
        NodeKind::ChartSlot {
            // Initially titleless chart WITH a Y-axis title (`<c:valAx><c:title>`), locked `y_max=25`, and 3-pt error bars!
            title: String::new(),
            chart_kind: ChartKind::Line,
            data_ref: String::new(),
            data: Some(ChartData {
                categories: vec!["Q1".into(), "Q2".into(), "Q3".into()],
                series: vec![ChartSeries {
                    name: "Peak".into(),
                    values: vec![10.0, 15.0, 21.0],
                    color: Some(HexColor::from("#38BDF8")),
                    dashed: false,
                    error_low: vec![9.0, 13.5, 19.5],
                    error_high: vec![11.0, 16.5, 22.5],
                }],
                y_axis_label: Some("k QPS".into()),
                y_min: Some(0.0),
                y_max: Some(25.0),
                minimal_axes: true,
                ..ChartData::default()
            }),
            caption: None,
            preview_svg: None,
        },
    );
    dark_chart.style.fill = Some(Fill::Solid(HexColor::from("#111827")));

    let dark_tbl = base_node(
        "dark-fin-tbl",
        30.0,
        60.0,
        410.0,
        220.0,
        NodeKind::Table {
            columns: Vec::new(),
            headers: vec!["Group".into(), "Pool".into(), "Cost".into()],
            rows: vec![
                vec![
                    TableCell::Rich(RichTableCell {
                        text: "LLM".into(),
                        col_span: 1,
                        row_span: 2,
                        fill: Some(HexColor::from("#172554")),
                        text_style: Some(TextStyleOverride {
                            size_pt: Some(8.0),
                            weight: Some(FontWeight::Bold),
                            color: Some(HexColor::from("#93C5FD")),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    TableCell::Rich(RichTableCell {
                        text: "Chat-405B".into(),
                        col_span: 1,
                        row_span: 1,
                        fill: Some(HexColor::from("#111827")),
                        ..Default::default()
                    }),
                    TableCell::Rich(RichTableCell {
                        text: "$620k".into(),
                        col_span: 1,
                        row_span: 1,
                        fill: Some(HexColor::from("#111827")),
                        ..Default::default()
                    }),
                ],
                vec![
                    TableCell::Rich(RichTableCell {
                        text: String::new(),
                        col_span: 1,
                        row_span: 1,
                        fill: Some(HexColor::from("#0F172A")),
                        ..Default::default()
                    }),
                    TableCell::Rich(RichTableCell {
                        text: "Code-Agent".into(),
                        col_span: 1,
                        row_span: 1,
                        fill: Some(HexColor::from("#0F172A")),
                        ..Default::default()
                    }),
                    TableCell::Rich(RichTableCell {
                        text: "$410k".into(),
                        col_span: 1,
                        row_span: 1,
                        fill: Some(HexColor::from("#0F172A")),
                        ..Default::default()
                    }),
                ],
            ],
            header_fill: Some(HexColor::from("#1E293B")),
            zebra_fill: Some(HexColor::from("#0F172A")),
            border_color: Some(HexColor::from("#334155")),
            grid_lines: rust_pptx::ir::TableGridMode::Horizontal,
            cell_padding: None,
            header_text_style: Some(TextStyleOverride {
                size_pt: Some(8.5),
                weight: Some(FontWeight::Bold),
                color: Some(HexColor::from("#F8FAFC")),
                ..Default::default()
            }),
            cell_text_style: Some(TextStyleOverride {
                size_pt: Some(8.0),
                color: Some(HexColor::from("#E2E8F0")),
                ..Default::default()
            }),
        },
    );

    let dark_slide = Slide {
        id: "dark-s1".into(),
        title: Some("Dark Torture".into()),
        background: Some(Fill::Solid(HexColor::from("#0B1120"))),
        pattern: None,
        safe_margin: None,
        layout_name: None,
        layout: ContainerLayout::default(),
        nodes: vec![dark_tbl, dark_chart],
        connectors: Vec::new(),
        notes: None,
        footer: None,
        show_slide_number: false,
        transition: None,
        hidden: false,
    };

    // Build inside a LIGHT global theme (`Theme::default()`) to verify dark-slide table & chart surface contrast!
    let deck = Deck {
        schema_version: rust_pptx::ir::IR_SCHEMA_VERSION.to_string(),
        meta: DeckMeta::default(),
        canvas: Canvas::default(),
        theme: Theme::default(),
        constraints: DeckConstraints {
            min_font_pt: 7.5,
            min_caption_font_pt: 7.5,
            check_safe_margin: false,
            ..DeckConstraints::default()
        },
        line_spacing_mode: rust_pptx::ir::LineSpacingMode::ExactPt,
        slides: vec![dark_slide],
    };
    let mut assets = rust_pptx::assets::AssetStore::new();
    let resolved = rust_pptx::layout::layout_deck_with_assets(
        &deck,
        &mut meas,
        &mut assets,
        &rust_pptx::layout::LayoutOptions::default(),
    )
    .unwrap();
    let crit = rust_pptx::critique::critique_resolved(&deck.constraints, &resolved);
    assert_eq!(
        crit.summary
            .by_code
            .get("LOW_CONTRAST")
            .copied()
            .unwrap_or(0),
        0,
        "dark table on dark slide inside light-theme deck must not trigger false LOW_CONTRAST: {:?}",
        crit.issues
    );

    let orig = build_pptx_from_slides(
        deck.slides.clone(),
        Theme::default(),
        &mut meas,
        PathBuf::from("."),
    );
    // Initial dark-card chart axis/label text must use high-contrast light color (`94A3B8`) instead of dark `#475569`.
    let c1_before = read_zip_part_str(&orig, "ppt/charts/chart1.xml");
    assert!(
        c1_before.contains("94A3B8"),
        "expected dark-card chart axes to auto-adapt to light #94A3B8, got: {c1_before}"
    );

    // Surgical edit:
    // 1. Insert a new unmerged row at index 2 (cloning row 2 whose col 0 was an empty `vMerge="1"` cell!)
    //    and delete row 1 (`LLM` anchor).
    // 2. Expand the 3-point `y_max=25` chart with `<c:errBars>` to 4 points peaking at `52.0`, AND add a main chart title
    //    without clobbering the existing `<c:valAx>/<c:title>` ("k QPS")!
    let plan = PptxEditPlan {
        operations: vec![
            EditOp::UpdateTable {
                target: ShapeSelector {
                    slide_index: 0,
                    kind: Some(ShapeKindFilter::Table),
                    ..Default::default()
                },
                cells: Vec::new(),
                append_rows: Vec::new(),
                insert_rows: vec![TableRowInsert {
                    index: 3,
                    cells: vec!["RAG".into(), "ANN-Search".into(), "$92k".into()],
                    fill: None,
                    height_pt: None,
                }],
                delete_rows: vec![1],
                col_widths_pt: None,
            },
            EditOp::UpdateChart {
                target: ShapeSelector {
                    slide_index: 0,
                    kind: Some(ShapeKindFilter::Chart),
                    ..Default::default()
                },
                title: Some("B200 Throughput Jump".into()),
                categories: Some(vec!["Q1".into(), "Q2".into(), "Q3".into(), "Q4".into()]),
                series: vec![ChartSeriesPatch {
                    index: Some(0),
                    match_name: None,
                    name: Some("Peak".into()),
                    values: Some(vec![10.0, 15.0, 21.0, 52.0]),
                    color: None,
                }],
                replace_all_series: None,
            },
        ],
        ..Default::default()
    };

    let (edited, rep) =
        edit_pptx_bytes(&orig, &plan, Some(&mut meas), &EditOptions::default()).unwrap();
    assert!(
        rep.validation.valid,
        "edited deck invalid: {:?}",
        rep.validation.errors
    );

    // Verify inserted row's col 0 ("RAG") inherited 8pt (`sz="800"`) light `#E2E8F0` style from unmerged sibling cell!
    let s1_after = read_zip_part_str(&edited, "ppt/slides/slide1.xml");
    let sdoc = roxmltree::Document::parse(&s1_after).unwrap();
    let trs: Vec<_> = sdoc
        .descendants()
        .find(|n| n.tag_name().name() == "tbl")
        .unwrap()
        .children()
        .filter(|n| n.tag_name().name() == "tr")
        .collect();
    assert_eq!(trs.len(), 3);
    // Row 1 is promoted "LLM" anchor; Row 2 is newly inserted "RAG" unmerged row.
    let rag_tc = trs[2]
        .children()
        .find(|n| n.tag_name().name() == "tc")
        .unwrap();
    let rag_rpr = rag_tc
        .descendants()
        .find(|n| n.tag_name().name() == "rPr")
        .expect("inserted col 0 must inherit <a:rPr> from unmerged sibling cell");
    assert_eq!(rag_rpr.attribute("sz"), Some("800"));
    let rag_clr = rag_rpr
        .descendants()
        .find(|n| n.tag_name().name() == "srgbClr")
        .and_then(|n| n.attribute("val"));
    assert_eq!(rag_clr, Some("E2E8F0"));

    // Verify chart1.xml: main `<c:chart>/<c:title>` added, `<c:valAx>/<c:title>` ("k QPS") preserved,
    // `<c:autoTitleDeleted val="0"/>` flipped, `<c:errBars>` pruned on length change, and `<c:max>` expanded >= 52!
    let c1_after = read_zip_part_str(&edited, "ppt/charts/chart1.xml");
    assert!(c1_after.contains("B200 Throughput Jump"));
    assert!(
        c1_after.contains("k QPS"),
        "axis title must not be overwritten by chart title patch"
    );
    assert!(c1_after.contains(r#"<c:autoTitleDeleted val="0"/>"#));
    assert!(
        !c1_after.contains("<c:errBars>"),
        "mismatched 3-pt errBars must be pruned when series grows to 4 pts"
    );
    let cdoc = roxmltree::Document::parse(&c1_after).unwrap();
    let max_val: f64 = cdoc
        .descendants()
        .find(|n| n.tag_name().name() == "max")
        .and_then(|n| n.attribute("val"))
        .and_then(|s| s.parse().ok())
        .unwrap();
    assert!(
        max_val >= 52.0,
        "locked y_max=25 must auto-expand >= 52.0, got {max_val}"
    );
}

#[test]
fn deep_audit_line_scatter_colors_office365_svgblip_a14_and_inline_chart() {
    let Some(mut meas) = test_measurer() else {
        return;
    };
    let td = std::env::temp_dir().join(format!("rust-pptx-audit-{}", std::process::id()));
    let _ = fs::remove_dir_all(&td);
    fs::create_dir_all(&td).unwrap();
    fs::write(td.join("orig.png"), make_solid_png(120, 80, 40, 80, 160)).unwrap();
    fs::write(td.join("new.png"), make_solid_png(160, 100, 16, 185, 129)).unwrap();

    let s1 = Slide {
        id: "audit-s1".into(),
        title: Some("Deep Audit".into()),
        background: Some(Fill::Solid(HexColor::from("#FFFFFF"))),
        pattern: None,
        safe_margin: None,
        layout_name: None,
        layout: ContainerLayout::default(),
        nodes: vec![
            base_node(
                "o365-box",
                30.0,
                30.0,
                420.0,
                50.0,
                NodeKind::Body {
                    text: "Placeholder".into(),
                    runs: Vec::new(),
                    text_style: None,
                    role: Default::default(),
                },
            ),
            base_node(
                "svg-pic",
                30.0,
                95.0,
                160.0,
                100.0,
                NodeKind::Image {
                    src: "orig.png".into(),
                    fit: ImageFit::Cover,
                    alt: None,
                    crop: None,
                },
            ),
            base_node(
                "line-c",
                220.0,
                95.0,
                350.0,
                220.0,
                NodeKind::ChartSlot {
                    title: "Line Color".into(),
                    chart_kind: ChartKind::Line,
                    data_ref: String::new(),
                    data: Some(ChartData {
                        categories: vec!["A".into(), "B".into(), "C".into()],
                        series: vec![ChartSeries {
                            name: "OldLine".into(),
                            values: vec![12.0, 15.0, 18.0],
                            color: Some(HexColor::from("#DC2626")),
                            ..Default::default()
                        }],
                        y_min: Some(10.0),
                        y_max: Some(20.0),
                        ..ChartData::default()
                    }),
                    caption: None,
                    preview_svg: None,
                },
            ),
            base_node(
                "scatter-c",
                590.0,
                95.0,
                330.0,
                220.0,
                NodeKind::ChartSlot {
                    title: "Scatter Color".into(),
                    chart_kind: ChartKind::Scatter,
                    data_ref: String::new(),
                    data: Some(ChartData {
                        categories: vec!["1".into(), "2".into(), "3".into()],
                        series: vec![ChartSeries {
                            name: "Pts".into(),
                            values: vec![10.0, 20.0, 30.0],
                            color: Some(HexColor::from("#8B5CF6")),
                            ..Default::default()
                        }],
                        ..ChartData::default()
                    }),
                    caption: None,
                    preview_svg: None,
                },
            ),
        ],
        connectors: Vec::new(),
        notes: None,
        footer: None,
        show_slide_number: false,
        transition: None,
        hidden: false,
    };

    // Export with `embed_chart_workbooks: false` to ALSO verify inline-only `<c:numLit>`/`<c:strLit>` editing!
    let deck = Deck {
        schema_version: rust_pptx::ir::IR_SCHEMA_VERSION.to_string(),
        meta: DeckMeta::default(),
        canvas: Canvas::default(),
        theme: Theme::default(),
        constraints: DeckConstraints::default(),
        line_spacing_mode: rust_pptx::ir::LineSpacingMode::ExactPt,
        slides: vec![s1],
    };
    let mut assets = rust_pptx::assets::AssetStore::new();
    let resolved = rust_pptx::layout::layout_deck_with_assets(
        &deck,
        &mut meas,
        &mut assets,
        &rust_pptx::layout::LayoutOptions {
            base_dir: td.clone(),
            asset_root: None,
        },
    )
    .unwrap();
    let (mut pptx_bytes, _) = rust_pptx::export_pptx::export_pptx_to_bytes_with_assets(
        &resolved,
        &assets,
        &rust_pptx::export_pptx::ExportOptions {
            embed_chart_workbooks: false,
            ..Default::default()
        },
    )
    .unwrap();

    // Inject realistic Office 365 extensions into slide1.xml:
    // 1. `<a14:shadowObscured/>` inside `o365-box`'s `<p:spPr>` (previously caused silent no-op!)
    // 2. `<a:extLst><a:ext uri="{96DAC541-7B7A-43D3-8B79-37D633B846F1}"><asvg:svgBlip r:embed="rId99"/></a:ext></a:extLst>`,
    //    `r:link="rId98"`, and `<a:tile tx="0" ty="0"/>` inside `svg-pic`'s `<p:blipFill>`!
    {
        let mut s1_xml = read_zip_part_str(&pptx_bytes, "ppt/slides/slide1.xml");
        s1_xml = s1_xml.replace(
            r#"xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main""#,
            r#"xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a14="http://schemas.microsoft.com/office/drawing/2010/main" xmlns:asvg="http://schemas.microsoft.com/office/drawing/2016/SVG/main""#,
        );
        s1_xml = s1_xml.replacen(
            "</p:spPr>",
            r#"<a:extLst><a:ext uri="{TEST}"><a14:shadowObscured/></a:ext></a:extLst></p:spPr>"#,
            1,
        );
        let blip_pos = s1_xml.find("<a:blip ").unwrap();
        let blip_end = s1_xml[blip_pos..].find("/>").unwrap() + blip_pos + 2;
        let orig_blip = s1_xml[blip_pos..blip_end].to_string();
        let open_blip = orig_blip.trim_end_matches("/>");
        let o365_blip = format!(
            r#"{open_blip} r:link="rId98"><a:extLst><a:ext uri="{{96DAC541-7B7A-43D3-8B79-37D633B846F1}}"><asvg:svgBlip r:embed="rId99"/></a:ext></a:extLst></a:blip>"#
        );
        s1_xml.replace_range(blip_pos..blip_end, &o365_blip);
        s1_xml = s1_xml.replacen(
            "<a:stretch><a:fillRect/></a:stretch>",
            r#"<a:tile tx="0" ty="0"/>"#,
            1,
        );

        let mut zin = zip::ZipArchive::new(std::io::Cursor::new(&pptx_bytes)).unwrap();
        let mut out = std::io::Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut out);
            for i in 0..zin.len() {
                let mut f = zin.by_index(i).unwrap();
                let nm = f.name().unwrap().into_owned();
                if nm == "ppt/slides/slide1.xml" {
                    zw.start_file(&nm, zip::write::SimpleFileOptions::default())
                        .unwrap();
                    std::io::Write::write_all(&mut zw, s1_xml.as_bytes()).unwrap();
                } else {
                    let mut buf = Vec::new();
                    std::io::Read::read_to_end(&mut f, &mut buf).unwrap();
                    zw.start_file(&nm, zip::write::SimpleFileOptions::default())
                        .unwrap();
                    std::io::Write::write_all(&mut zw, &buf).unwrap();
                }
            }
            zw.finish().unwrap();
        }
        pptx_bytes = out.into_inner();
    }

    let mut vars = BTreeMap::new();
    vars.insert("ver".to_string(), "v1.0.0".to_string());
    let plan = PptxEditPlan {
        operations: vec![
            EditOp::UpdateText {
                target: ShapeSelector {
                    slide_index: 0,
                    shape_name: Some("o365-box".into()),
                    ..Default::default()
                },
                text: None,
                paragraphs: Some(vec![rust_pptx::ooxml_edit::RichParagraphPatch {
                    text: None,
                    runs: vec![rust_pptx::ooxml_edit::RichRunPatch {
                        text: "Release {{ver}} Verified".into(),
                        bold: Some(true),
                        ..Default::default()
                    }],
                    align: None,
                }]),
                variables: Some(vars),
                preserve_style: true,
            },
            EditOp::SetStyle {
                target: ShapeSelector {
                    slide_index: 0,
                    shape_name: Some("o365-box".into()),
                    ..Default::default()
                },
                fill: Some(StyleFillPatch::Solid {
                    color: HexColor::from("#ECFDF5"),
                }),
                stroke: None,
                radius_pt: None,
                shadow: None,
                text_color: None,
                font_size_pt: None,
                bold: None,
                italic: None,
                opacity: None,
            },
            EditOp::ReplaceImage {
                target: ShapeSelector {
                    slide_index: 0,
                    shape_name: Some("svg-pic".into()),
                    ..Default::default()
                },
                src: "new.png".into(),
                fit: Some(ImageFit::Cover),
                alt: Some("Replaced Raster".into()),
                max_image_dpi: None,
                image_quality: None,
            },
            EditOp::UpdateChart {
                target: ShapeSelector {
                    slide_index: 0,
                    kind: Some(ShapeKindFilter::Chart),
                    occurrence: 0,
                    ..Default::default()
                },
                title: None,
                categories: Some(vec!["A".into(), "B".into(), "C".into()]),
                series: vec![ChartSeriesPatch {
                    index: None,
                    match_name: Some("OldLine".into()),
                    name: Some("NewLine".into()),
                    values: Some(vec![9.6, 14.0, 22.0]),
                    color: Some(HexColor::from("#059669")),
                }],
                replace_all_series: None,
            },
            EditOp::UpdateChart {
                target: ShapeSelector {
                    slide_index: 0,
                    kind: Some(ShapeKindFilter::Chart),
                    occurrence: 1,
                    ..Default::default()
                },
                title: None,
                categories: None,
                series: vec![ChartSeriesPatch {
                    index: Some(0),
                    match_name: None,
                    name: Some("PtsNew".into()),
                    values: Some(vec![15.0, 25.0, 45.0]),
                    color: Some(HexColor::from("#059669")),
                }],
                replace_all_series: None,
            },
        ],
        ..Default::default()
    };

    let (edited, rep) = edit_pptx_bytes(
        &pptx_bytes,
        &plan,
        Some(&mut meas),
        &EditOptions {
            base_dir: td.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        rep.validation.valid,
        "deep audit edit invalid: {:?}",
        rep.validation.errors
    );

    let s1_after = read_zip_part_str(&edited, "ppt/slides/slide1.xml");
    assert!(
        s1_after.contains("Release v1.0.0 Verified"),
        "paragraphs + variables must substitute"
    );
    assert!(
        s1_after.contains("ECFDF5"),
        "SetStyle must succeed even with <a14:*> extension inside <p:spPr>"
    );
    assert!(
        !s1_after.contains("svgBlip"),
        "ReplaceImage must strip stale Office 365 <asvg:svgBlip>"
    );
    assert!(
        !s1_after.contains("r:link="),
        "ReplaceImage must strip stale r:link"
    );
    assert!(
        !s1_after.contains("<a:tile"),
        "ReplaceImage must replace <a:tile> with <a:stretch>"
    );
    assert!(s1_after.contains("<a:stretch><a:fillRect/></a:stretch>"));

    // Verify Line chart: color applied to `<a:ln>` (`059669`), inline `<c:numLit>` preserved (no phantom `Sheet1!`),
    // and positive `min` expanded strictly below `9.6` (e.g. `8`, NOT `10`)!
    let c1 = read_zip_part_str(&edited, "ppt/charts/chart1.xml");
    let c1doc = roxmltree::Document::parse(&c1).unwrap();
    let ln_clr = c1doc
        .descendants()
        .find(|n| n.tag_name().name() == "ser")
        .and_then(|s| s.children().find(|n| n.tag_name().name() == "spPr"))
        .and_then(|sp| sp.children().find(|n| n.tag_name().name() == "ln"))
        .and_then(|ln| ln.descendants().find(|n| n.tag_name().name() == "srgbClr"))
        .and_then(|c| c.attribute("val"));
    assert_eq!(
        ln_clr,
        Some("059669"),
        "Line chart color must patch <c:spPr><a:ln>, got: {c1}"
    );
    assert!(
        c1.contains("<c:numLit>") && !c1.contains("Sheet1!"),
        "inline chart must not emit phantom Sheet1! refs"
    );
    let min_val: f64 = c1doc
        .descendants()
        .find(|n| n.tag_name().name() == "min")
        .and_then(|n| n.attribute("val"))
        .and_then(|s| s.parse().ok())
        .unwrap();
    assert!(
        min_val <= 9.0,
        "positive data_min=9.6 < cur_min=10 must expand <= 9.0, got {min_val}"
    );

    // Verify Scatter chart: color applied to `<c:marker><c:spPr>` (`059669`)!
    let c2 = read_zip_part_str(&edited, "ppt/charts/chart2.xml");
    let c2doc = roxmltree::Document::parse(&c2).unwrap();
    let marker_clr = c2doc
        .descendants()
        .find(|n| n.tag_name().name() == "ser")
        .and_then(|s| s.children().find(|n| n.tag_name().name() == "marker"))
        .and_then(|m| m.descendants().find(|n| n.tag_name().name() == "srgbClr"))
        .and_then(|c| c.attribute("val"));
    assert_eq!(
        marker_clr,
        Some("059669"),
        "Scatter chart color must patch <c:marker><c:spPr>, got: {c2}"
    );

    let _ = fs::remove_dir_all(&td);
}

#[test]
fn surgical_edit_exhaustive_branches_fallback_measurer_cli_replace_image_and_mcp_ops_path() {
    let Some(mut meas) = test_measurer() else {
        return;
    };
    let td = std::env::temp_dir().join(format!("rust-pptx-cov-edit-{}", std::process::id()));
    let _ = fs::remove_dir_all(&td);
    fs::create_dir_all(&td).unwrap();
    let img_a = td.join("a.png");
    let img_b = td.join("b.png");
    fs::write(&img_a, make_solid_png(200, 100, 30, 64, 175)).unwrap();
    fs::write(&img_b, make_solid_png(100, 220, 5, 150, 105)).unwrap();

    // Build a 2-slide seed deck with table, stacked bar chart, line chart, image, text, and no initial notes.
    let s1 = Slide {
        id: "cov-s1".into(),
        title: Some("Slide 1".into()),
        background: Some(Fill::Solid(HexColor::from("#FFFFFF"))),
        pattern: None,
        safe_margin: None,
        layout_name: None,
        layout: ContainerLayout::default(),
        nodes: vec![
            base_node(
                "t-box",
                30.0,
                30.0,
                300.0,
                46.0,
                NodeKind::Body {
                    text: "Original Text".into(),
                    runs: Vec::new(),
                    text_style: None,
                    role: Default::default(),
                },
            ),
            base_node(
                "pic-1",
                360.0,
                30.0,
                160.0,
                100.0,
                NodeKind::Image {
                    src: "a.png".into(),
                    fit: ImageFit::Cover,
                    alt: None,
                    crop: None,
                },
            ),
            base_node(
                "tbl-1",
                30.0,
                150.0,
                400.0,
                150.0,
                NodeKind::Table {
                    columns: Vec::new(),
                    headers: vec!["K".into(), "V".into()],
                    rows: vec![vec![
                        TableCell::Text("R1".into()),
                        TableCell::Text("10".into()),
                    ]],
                    header_fill: Some(HexColor::from("#F1F5F9")),
                    zebra_fill: None,
                    border_color: Some(HexColor::from("#CBD5E1")),
                    grid_lines: Default::default(),
                    cell_padding: None,
                    header_text_style: None,
                    cell_text_style: None,
                },
            ),
            base_node(
                "stack-bar",
                460.0,
                150.0,
                440.0,
                220.0,
                NodeKind::ChartSlot {
                    title: "Stacked".into(),
                    chart_kind: ChartKind::Bar,
                    data_ref: String::new(),
                    data: Some(ChartData {
                        categories: vec!["Q1".into(), "Q2".into()],
                        series: vec![
                            ChartSeries {
                                name: "S1".into(),
                                values: vec![10.0, 20.0],
                                color: None,
                                ..Default::default()
                            },
                            ChartSeries {
                                name: "S2".into(),
                                values: vec![5.0, 15.0],
                                color: None,
                                ..Default::default()
                            },
                        ],
                        stacked: true,
                        y_min: Some(0.0),
                        y_max: Some(40.0),
                        ..ChartData::default()
                    }),
                    caption: None,
                    preview_svg: None,
                },
            ),
        ],
        connectors: Vec::new(),
        notes: None,
        footer: None,
        show_slide_number: false,
        transition: None,
        hidden: false,
    };
    let s2 = Slide {
        id: "cov-s2".into(),
        title: Some("Slide 2".into()),
        background: Some(Fill::Solid(HexColor::from("#F8FAFC"))),
        pattern: None,
        safe_margin: None,
        layout_name: None,
        layout: ContainerLayout::default(),
        nodes: vec![base_node(
            "s2-txt",
            40.0,
            40.0,
            300.0,
            40.0,
            NodeKind::Body {
                text: "Second Slide".into(),
                runs: Vec::new(),
                text_style: None,
                role: Default::default(),
            },
        )],
        connectors: Vec::new(),
        notes: None,
        footer: None,
        show_slide_number: false,
        transition: None,
        hidden: false,
    };

    let orig = build_pptx_from_slides(vec![s1, s2], Theme::default(), &mut meas, td.clone());

    // 1. Exercise `edit_pptx_bytes(..., None, ...)` (FallbackMeasurer inside `insert_ops.rs`!) +
    //    `InsertZOrder::Bottom`, rich runs (`latin_font`, `ea_font`, `italic`, `underline`, `link`),
    //    `SetStyle` (`None` patches + `radius_pt: 0.0` + bold/italic/text_color/font_size_pt),
    //    `SetBounds` (`SendToBack`, `BringForward`, `SendBackward`),
    //    `UpdateChart` stacked expansion + `replace_all_series` grow (2 -> 3) & shrink (3 -> 1),
    //    `ReplaceImage` `Stretch` & `Contain`, `InsertSlideFromIr` by layout index `"0"`, and `UpdateNotes` Replace + Append!
    let plan = PptxEditPlan {
        auto_fix_scope: AutoFixScope::None,
        operations: vec![
            EditOp::UpdateText {
                target: ShapeSelector {
                    slide_index: 0,
                    shape_name: Some("t-box".into()),
                    ..Default::default()
                },
                text: None,
                paragraphs: Some(vec![rust_pptx::ooxml_edit::RichParagraphPatch {
                    text: None,
                    runs: vec![rust_pptx::ooxml_edit::RichRunPatch {
                        text: "Styled Link".into(),
                        bold: Some(true),
                        italic: Some(true),
                        underline: Some(true),
                        size_pt: Some(14.0),
                        color: Some(HexColor::from("#1D4ED8")),
                        latin_font: Some("Segoe UI".into()),
                        ea_font: Some("Microsoft YaHei".into()),
                        link: Some("https://example.com".into()),
                    }],
                    align: Some(TextAlign::Center),
                }]),
                variables: None,
                preserve_style: false,
            },
            EditOp::SetStyle {
                target: ShapeSelector {
                    slide_index: 0,
                    shape_name: Some("t-box".into()),
                    ..Default::default()
                },
                fill: Some(StyleFillPatch::None),
                stroke: Some(StyleStrokePatch::None),
                radius_pt: Some(0.0),
                shadow: Some(StyleShadowPatch::None),
                text_color: Some(HexColor::from("#0F172A")),
                font_size_pt: Some(13.0),
                bold: Some(false),
                italic: Some(false),
                opacity: Some(0.95),
            },
            EditOp::SetBounds {
                target: ShapeSelector {
                    slide_index: 0,
                    shape_name: Some("t-box".into()),
                    ..Default::default()
                },
                x_pt: Some(32.0),
                y_pt: Some(32.0),
                width_pt: Some(310.0),
                height_pt: Some(48.0),
                rotation_deg: Some(0.0),
                z_order: Some(ZOrderAction::SendToBack),
            },
            EditOp::SetBounds {
                target: ShapeSelector {
                    slide_index: 0,
                    shape_name: Some("t-box".into()),
                    ..Default::default()
                },
                x_pt: None,
                y_pt: None,
                width_pt: None,
                height_pt: None,
                rotation_deg: None,
                z_order: Some(ZOrderAction::BringForward),
            },
            EditOp::SetBounds {
                target: ShapeSelector {
                    slide_index: 0,
                    shape_name: Some("t-box".into()),
                    ..Default::default()
                },
                x_pt: None,
                y_pt: None,
                width_pt: None,
                height_pt: None,
                rotation_deg: None,
                z_order: Some(ZOrderAction::SendBackward),
            },
            // Stacked bar grow 2 -> 3 series exceeding locked `y_max=40` (50+40+30=120 > 40) + negative value (< y_min=0)!
            EditOp::UpdateChart {
                target: ShapeSelector {
                    slide_index: 0,
                    kind: Some(ShapeKindFilter::Chart),
                    ..Default::default()
                },
                title: Some("Stacked Expanded".into()),
                categories: Some(vec!["Q1".into(), "Q2".into()]),
                series: Vec::new(),
                replace_all_series: Some(vec![
                    ChartSeries {
                        name: "A".into(),
                        values: vec![-15.0, 50.0],
                        color: Some(HexColor::from("#2563EB")),
                        ..Default::default()
                    },
                    ChartSeries {
                        name: "B".into(),
                        values: vec![10.0, 40.0],
                        color: Some(HexColor::from("#10B981")),
                        ..Default::default()
                    },
                    ChartSeries {
                        name: "C".into(),
                        values: vec![5.0, 30.0],
                        color: Some(HexColor::from("#F59E0B")),
                        ..Default::default()
                    },
                ]),
            },
            // Then shrink series 3 -> 1!
            EditOp::UpdateChart {
                target: ShapeSelector {
                    slide_index: 0,
                    kind: Some(ShapeKindFilter::Chart),
                    ..Default::default()
                },
                title: None,
                categories: None,
                series: Vec::new(),
                replace_all_series: Some(vec![ChartSeries {
                    name: "Solo".into(),
                    values: vec![25.0, 80.0],
                    color: Some(HexColor::from("#7C3AED")),
                    ..Default::default()
                }]),
            },
            // ReplaceImage with Stretch then Contain (taller portrait image)
            EditOp::ReplaceImage {
                target: ShapeSelector {
                    slide_index: 0,
                    shape_name: Some("pic-1".into()),
                    ..Default::default()
                },
                src: "b.png".into(),
                fit: Some(ImageFit::Stretch),
                alt: Some("Stretched".into()),
                max_image_dpi: None,
                image_quality: None,
            },
            EditOp::ReplaceImage {
                target: ShapeSelector {
                    slide_index: 0,
                    shape_name: Some("pic-1".into()),
                    ..Default::default()
                },
                src: "b.png".into(),
                fit: Some(ImageFit::Contain),
                alt: None,
                max_image_dpi: Some(150.0),
                image_quality: Some(80),
            },
            // InsertNode with `InsertZOrder::Bottom` & `measurer = None` (exercises FallbackMeasurer + Bottom splice!)
            EditOp::InsertNode {
                slide_index: 0,
                node: Node {
                    id: "bottom-card".into(),
                    placement: Placement::Flow,
                    width: Dim::Pt(240.0),
                    height: Dim::Pt(90.0),
                    flex_grow: 0.0,
                    flex_shrink: 1.0,
                    margin: Default::default(),
                    z_index: 0,
                    style: BoxStyle {
                        fill: Some(Fill::Solid(HexColor::from("#EFF6FF"))),
                        ..Default::default()
                    },
                    constraints: NodeConstraints::default(),
                    kind: NodeKind::BulletList {
                        items: vec![
                            rust_pptx::ir::BulletItem::Text("Fallback item 1".into()),
                            rust_pptx::ir::BulletItem::Text("Fallback 中文条目 2".into()),
                        ],
                        marker: Default::default(),
                        item_gap_pt: 3.0,
                        indent_pt: 12.0,
                        text_style: None,
                    },
                },
                bounds_pt: None,
                inherit_theme: false,
                z_order: InsertZOrder::Bottom,
            },
            // InsertSlideFromIr selecting layout by 0-based index `"0"` with `inherit_theme: false`!
            EditOp::InsertSlideFromIr {
                at_index: Some(1),
                layout: Some("0".into()),
                inherit_theme: false,
                slide: Slide {
                    id: "ins-idx".into(),
                    title: Some("Inserted".into()),
                    background: Some(Fill::Solid(HexColor::from("#FFFFFF"))),
                    pattern: None,
                    safe_margin: None,
                    layout_name: None,
                    layout: ContainerLayout::default(),
                    nodes: vec![base_node(
                        "ins-t",
                        40.0,
                        40.0,
                        300.0,
                        40.0,
                        NodeKind::Title {
                            text: "Fallback Title".into(),
                            runs: Vec::new(),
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
            },
            // UpdateNotes Replace (creates notesMaster + theme2) followed by Append!
            EditOp::UpdateNotes {
                slide_index: 0,
                text: "First note line".into(),
                mode: NotesUpdateMode::Replace,
            },
            EditOp::UpdateNotes {
                slide_index: 0,
                text: "Appended line".into(),
                mode: NotesUpdateMode::Append,
            },
        ],
        ..Default::default()
    };

    let (edited, rep) = edit_pptx_bytes(
        &orig,
        &plan,
        None,
        &EditOptions {
            base_dir: td.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(rep.validation.valid, "invalid: {:?}", rep.validation.errors);
    assert_eq!(rep.slides_inserted, 1);
    assert_eq!(rep.notes_updated, 2);

    // 2. Exercise error validation branches cleanly (every invalid input must return Err, never panic!).
    let bad_plans = vec![
        // Empty selector
        PptxEditPlan {
            operations: vec![EditOp::DeleteShape {
                target: ShapeSelector {
                    slide_index: 0,
                    ..Default::default()
                },
            }],
            ..Default::default()
        },
        // UpdateText with none of text/paragraphs/variables
        PptxEditPlan {
            operations: vec![EditOp::UpdateText {
                target: ShapeSelector {
                    slide_index: 0,
                    shape_name: Some("t-box".into()),
                    ..Default::default()
                },
                text: None,
                paragraphs: None,
                variables: None,
                preserve_style: true,
            }],
            ..Default::default()
        },
        // SetBounds with width <= 0
        PptxEditPlan {
            operations: vec![EditOp::SetBounds {
                target: ShapeSelector {
                    slide_index: 0,
                    shape_name: Some("t-box".into()),
                    ..Default::default()
                },
                x_pt: None,
                y_pt: None,
                width_pt: Some(0.0),
                height_pt: None,
                rotation_deg: None,
                z_order: None,
            }],
            ..Default::default()
        },
        // SetStyle negative radius
        PptxEditPlan {
            operations: vec![EditOp::SetStyle {
                target: ShapeSelector {
                    slide_index: 0,
                    shape_name: Some("t-box".into()),
                    ..Default::default()
                },
                fill: None,
                stroke: None,
                radius_pt: Some(-2.0),
                shadow: None,
                text_color: None,
                font_size_pt: None,
                bold: None,
                italic: None,
                opacity: None,
            }],
            ..Default::default()
        },
        // UpdateTable row out of bounds
        PptxEditPlan {
            operations: vec![EditOp::UpdateTable {
                target: ShapeSelector {
                    slide_index: 0,
                    kind: Some(ShapeKindFilter::Table),
                    ..Default::default()
                },
                cells: vec![TableCellPatch {
                    row: 99,
                    col: 0,
                    text: Some("X".into()),
                    ..Default::default()
                }],
                append_rows: Vec::new(),
                insert_rows: Vec::new(),
                delete_rows: Vec::new(),
                col_widths_pt: None,
            }],
            ..Default::default()
        },
        // UpdateChart empty replace_all_series
        PptxEditPlan {
            operations: vec![EditOp::UpdateChart {
                target: ShapeSelector {
                    slide_index: 0,
                    kind: Some(ShapeKindFilter::Chart),
                    ..Default::default()
                },
                title: None,
                categories: None,
                series: Vec::new(),
                replace_all_series: Some(Vec::new()),
            }],
            ..Default::default()
        },
        // ReplaceImage targeting non-pic shape
        PptxEditPlan {
            operations: vec![EditOp::ReplaceImage {
                target: ShapeSelector {
                    slide_index: 0,
                    shape_name: Some("t-box".into()),
                    ..Default::default()
                },
                src: "b.png".into(),
                fit: None,
                alt: None,
                max_image_dpi: None,
                image_quality: None,
            }],
            ..Default::default()
        },
        // InsertNode invalid bounds_pt
        PptxEditPlan {
            operations: vec![EditOp::InsertNode {
                slide_index: 0,
                node: base_node(
                    "bad",
                    0.0,
                    0.0,
                    10.0,
                    10.0,
                    NodeKind::Body {
                        text: "x".into(),
                        runs: Vec::new(),
                        text_style: None,
                        role: Default::default(),
                    },
                ),
                bounds_pt: Some(Rect::new(0.0, 0.0, -5.0, 10.0)),
                inherit_theme: true,
                z_order: InsertZOrder::Top,
            }],
            ..Default::default()
        },
        // InsertSlideFromIr nonexistent layout
        PptxEditPlan {
            operations: vec![EditOp::InsertSlideFromIr {
                at_index: None,
                layout: Some("NonexistentLayoutName".into()),
                inherit_theme: true,
                slide: Slide {
                    id: "bad-l".into(),
                    title: None,
                    background: None,
                    pattern: None,
                    safe_margin: None,
                    layout_name: None,
                    layout: ContainerLayout::default(),
                    nodes: Vec::new(),
                    connectors: Vec::new(),
                    notes: None,
                    footer: None,
                    show_slide_number: false,
                    transition: None,
                    hidden: false,
                },
            }],
            ..Default::default()
        },
        // DeleteSlide out of bounds
        PptxEditPlan {
            operations: vec![EditOp::DeleteSlide { slide_index: 99 }],
            ..Default::default()
        },
    ];
    for (idx, bp) in bad_plans.iter().enumerate() {
        assert!(
            edit_pptx_bytes(
                &orig,
                bp,
                None,
                &EditOptions {
                    base_dir: td.clone(),
                    ..Default::default()
                },
            )
            .is_err(),
            "bad plan #{idx} should have returned Err"
        );
    }

    // 3. CLI `rust-pptx replace-image` + MCP `edit_pptx` via `ops_path` + `get_schemas` `"pptx-edit-plan"` + MCP `build_deck` svg+pdf!
    let in_path = td.join("orig.pptx");
    let cli_rep_out = td.join("cli_repimg.pptx");
    fs::write(&in_path, &edited).unwrap();
    let bin = env!("CARGO_BIN_EXE_rust-pptx");
    let status = std::process::Command::new(bin)
        .args([
            "replace-image",
            in_path.to_str().unwrap(),
            "--slide",
            "0",
            "--shape-name",
            "pic-1",
            "--image",
            img_a.to_str().unwrap(),
            "--fit",
            "cover",
            "--alt",
            "CLI Replaced",
            "--max-image-dpi",
            "180",
            "-o",
            cli_rep_out.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    assert!(status.success(), "CLI replace-image failed");
    assert!(cli_rep_out.exists());

    // MCP `ops_path` + error cases + `get_schemas` `"pptx-edit-plan"` + `build_deck` with `svg_dir` & `pdf_path`.
    let ops_file = td.join("ops.json");
    fs::write(
        &ops_file,
        serde_json::to_string(&PptxEditPlan {
            operations: vec![EditOp::UpdateNotes {
                slide_index: 0,
                text: "MCP ops_path notes".into(),
                mode: NotesUpdateMode::Replace,
            }],
            ..Default::default()
        })
        .unwrap(),
    )
    .unwrap();
    let mut cfg = McpConfig::new(FontConfig {
        font_dirs: Vec::new(),
        allow_system_fonts: true,
        locale: "en-US".to_string(),
        ..Default::default()
    });
    cfg.workspace_root = Some(td.clone());

    let mcp_ops_out = td.join("mcp_ops_out.pptx");
    let mcp_diff = td.join("mcp_diffs");
    let r_ops = handle_json_line_with_config(
        &json!({
            "jsonrpc": "2.0",
            "id": 200,
            "method": "tools/call",
            "params": {
                "name": "edit_pptx",
                "arguments": {
                    "input_path": in_path,
                    "output_path": mcp_ops_out,
                    "ops_path": ops_file,
                    "auto_fix_scope": "slide",
                    "diff_dir": mcp_diff
                }
            }
        })
        .to_string(),
        &cfg,
    )
    .unwrap();
    assert_eq!(
        r_ops["result"]["isError"], false,
        "MCP ops_path failed: {r_ops}"
    );

    // Both `plan` and `ops_path` -> error; neither -> error.
    let r_both = handle_json_line_with_config(
        &json!({
            "jsonrpc": "2.0",
            "id": 201,
            "method": "tools/call",
            "params": {
                "name": "edit_pptx",
                "arguments": {
                    "input_path": in_path,
                    "output_path": td.join("x.pptx"),
                    "plan": { "operations": [] },
                    "ops_path": ops_file
                }
            }
        })
        .to_string(),
        &cfg,
    )
    .unwrap();
    assert_eq!(r_both["result"]["isError"], true);
    let r_neither = handle_json_line_with_config(
        &json!({
            "jsonrpc": "2.0",
            "id": 202,
            "method": "tools/call",
            "params": {
                "name": "edit_pptx",
                "arguments": {
                    "input_path": in_path,
                    "output_path": td.join("x.pptx")
                }
            }
        })
        .to_string(),
        &cfg,
    )
    .unwrap();
    assert_eq!(r_neither["result"]["isError"], true);

    // MCP `get_schemas` for `pptx-edit-plan` + `build_deck` with `svg_dir` & `pdf_path`.
    let r_sch = handle_json_line_with_config(
        &json!({
            "jsonrpc": "2.0",
            "id": 203,
            "method": "tools/call",
            "params": { "name": "get_schemas", "arguments": { "kind": "pptx-edit-plan" } }
        })
        .to_string(),
        &cfg,
    )
    .unwrap();
    assert_eq!(r_sch["result"]["isError"], false);

    let r_bld = handle_json_line_with_config(
        &json!({
            "jsonrpc": "2.0",
            "id": 204,
            "method": "tools/call",
            "params": {
                "name": "build_deck",
                "arguments": {
                    "deck": {
                        "schema_version": "1.0.0",
                        "slides": [{
                            "id": "s1",
                            "nodes": [{ "id": "t", "kind": { "type": "title", "text": "MCP 4-Format" } }]
                        }]
                    },
                    "svg_dir": td.join("mcp_svg"),
                    "pdf_path": td.join("mcp.pdf")
                }
            }
        })
        .to_string(),
        &cfg,
    )
    .unwrap();
    assert_eq!(
        r_bld["result"]["isError"], false,
        "MCP build_deck svg+pdf failed: {r_bld}"
    );
    assert!(td.join("mcp.pdf").exists());

    let _ = fs::remove_dir_all(&td);
}

#[test]
fn surgical_edge_cases_table_chart_xml_and_mcp_coverage() {
    use rust_pptx::ir::{TableColumn, TableGridMode, TrackSize};
    use rust_pptx::mcp::{serve_reader_writer, serve_reader_writer_with_config};
    use rust_pptx::ooxml_edit::{RichParagraphPatch, RichRunPatch};

    let Some(mut meas) = test_measurer() else {
        return;
    };
    let td = std::env::temp_dir().join(format!("rust-pptx-mcp-edge-{}", std::process::id()));
    let _ = fs::create_dir_all(&td);

    // 1. Build a rich PPTX fixture containing a merged table + bar/line/scatter charts + notes + plain text.
    let s1 = Slide {
        id: "s1".into(),
        title: Some("Edge Fixture".into()),
        background: None,
        pattern: None,
        safe_margin: None,
        layout_name: None,
        layout: ContainerLayout::default(),
        nodes: vec![
            base_node(
                "title-box",
                36.0,
                20.0,
                400.0,
                40.0,
                NodeKind::Title {
                    text: "Q3 {{metric}}".into(),
                    runs: Vec::new(),
                    text_style: None,
                },
            ),
            base_node(
                "tbl-merged",
                36.0,
                70.0,
                420.0,
                180.0,
                NodeKind::Table {
                    columns: vec![
                        TableColumn {
                            width: TrackSize::Pt(120.0),
                            align: TextAlign::Left,
                        },
                        TableColumn {
                            width: TrackSize::Pt(150.0),
                            align: TextAlign::Left,
                        },
                        TableColumn {
                            width: TrackSize::Pt(150.0),
                            align: TextAlign::Right,
                        },
                    ],
                    headers: vec!["Group".into(), "Item".into(), "Score".into()],
                    rows: vec![
                        vec![
                            TableCell::Rich(RichTableCell {
                                text: "Core".into(),
                                col_span: 1,
                                row_span: 2,
                                ..Default::default()
                            }),
                            TableCell::Text("A1".into()),
                            TableCell::Text("91".into()),
                        ],
                        vec![
                            TableCell::Text("".into()),
                            TableCell::Text("A2".into()),
                            TableCell::Text("94".into()),
                        ],
                        vec![
                            TableCell::Rich(RichTableCell {
                                text: "Total Summary".into(),
                                col_span: 2,
                                row_span: 1,
                                ..Default::default()
                            }),
                            TableCell::Text("".into()),
                            TableCell::Text("185".into()),
                        ],
                    ],
                    header_fill: None,
                    header_text_style: None,
                    cell_text_style: None,
                    zebra_fill: None,
                    border_color: None,
                    cell_padding: Some(Edges::uniform(4.0)),
                    grid_lines: TableGridMode::All,
                },
            ),
            base_node(
                "ch-bar",
                480.0,
                70.0,
                220.0,
                160.0,
                NodeKind::ChartSlot {
                    title: "Bar Chart".into(),
                    chart_kind: ChartKind::Bar,
                    data_ref: "b".into(),
                    data: Some(ChartData {
                        categories: vec!["Q1".into(), "Q2".into()],
                        series: vec![
                            ChartSeries {
                                name: "Rev".into(),
                                values: vec![10.0, 20.0],
                                ..Default::default()
                            },
                            ChartSeries {
                                name: "Cost".into(),
                                values: vec![5.0, 8.0],
                                ..Default::default()
                            },
                        ],
                        ..Default::default()
                    }),
                    caption: None,
                    preview_svg: None,
                },
            ),
            base_node(
                "ch-line",
                710.0,
                70.0,
                220.0,
                160.0,
                NodeKind::ChartSlot {
                    title: "Line Chart".into(),
                    chart_kind: ChartKind::Line,
                    data_ref: "l".into(),
                    data: Some(ChartData {
                        categories: vec!["M1".into(), "M2".into()],
                        series: vec![ChartSeries {
                            name: "Trend".into(),
                            values: vec![1.0, 3.0],
                            ..Default::default()
                        }],
                        ..Default::default()
                    }),
                    caption: None,
                    preview_svg: None,
                },
            ),
            base_node(
                "ch-scatter",
                480.0,
                250.0,
                220.0,
                160.0,
                NodeKind::ChartSlot {
                    title: "Scatter".into(),
                    chart_kind: ChartKind::Scatter,
                    data_ref: "sc".into(),
                    data: Some(ChartData {
                        categories: vec!["1".into(), "2".into()],
                        series: vec![ChartSeries {
                            name: "Pts".into(),
                            values: vec![2.0, 4.0],
                            ..Default::default()
                        }],
                        ..Default::default()
                    }),
                    caption: None,
                    preview_svg: None,
                },
            ),
        ],
        connectors: Vec::new(),
        notes: Some("Line A\nLine B".into()),
        footer: None,
        show_slide_number: false,
        transition: None,
        hidden: false,
    };
    let orig = build_pptx_from_slides(vec![s1], Theme::default(), &mut meas, td.clone());

    // Mutate the raw XML in a crafted copy to hit tricky real-world PowerPoint XML forms:
    // - shape `<a:r>` without `<a:rPr>`, shape `<p:spPr>` without `<a:xfrm>`, `ph type="ctrTitle"`,
    // - table cell without `<a:tcPr>`,
    // - Bar series without `<c:spPr>`, Line series without `<c:spPr>` + `<c:marker>` without `<c:spPr>`,
    // - Scatter series with visible connecting `<a:ln>` and marker `<c:spPr><a:ln>`!
    let crafted = {
        let mut ar = zip::ZipArchive::new(Cursor::new(&orig)).unwrap();
        let mut out = Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut out);
            let opts = zip::write::SimpleFileOptions::default();
            for i in 0..ar.len() {
                let mut f = ar.by_index(i).unwrap();
                let name = f.name().unwrap().into_owned();
                let mut data = Vec::new();
                std::io::Read::read_to_end(&mut f, &mut data).unwrap();
                if name == "ppt/slides/slide1.xml" {
                    let mut xml = String::from_utf8(data).unwrap();
                    // Inject a ctrTitle shape whose <p:spPr> lacks <a:xfrm> and whose <a:r> lacks <a:rPr>.
                    let extra_sp = r#"<p:sp><p:nvSpPr><p:cNvPr id="901" name="CtrTitleNoXfrm"/><p:cNvSpPr/><p:nvPr><p:ph type="ctrTitle"/></p:nvPr></p:nvSpPr><p:spPr/><p:txBody><a:bodyPr/><a:lstStyle/><a:p><a:r><a:t>Bare Run</a:t></a:r></a:p></p:txBody></p:sp>"#;
                    xml = xml.replacen("</p:spTree>", &format!("{extra_sp}</p:spTree>"), 1);
                    // Strip `<a:tcPr .../>` or `<a:tcPr>...</a:tcPr>` from the very first `<a:tc>` to test tcPr creation.
                    if let Some(tc_pos) = xml.find("<a:tc")
                        && let Some(pr_rel) = xml[tc_pos..].find("<a:tcPr")
                    {
                        let pr_start = tc_pos + pr_rel;
                        if let Some(end_rel) = xml[pr_start..].find("</a:tcPr>") {
                            let pr_end = pr_start + end_rel + "</a:tcPr>".len();
                            xml.replace_range(pr_start..pr_end, "");
                        }
                    }
                    data = xml.into_bytes();
                } else if name == "ppt/charts/chart1.xml" {
                    // Strip `<c:spPr>...</c:spPr>` from the first bar series so `SerPlotKind::Fill` inserts one.
                    let mut xml = String::from_utf8(data).unwrap();
                    if let Some(ser_pos) = xml.find("<c:ser>")
                        && let Some(sp_rel) = xml[ser_pos..].find("<c:spPr>")
                        && let Some(end_rel) = xml[ser_pos + sp_rel..].find("</c:spPr>")
                    {
                        xml.replace_range(
                            ser_pos + sp_rel..ser_pos + sp_rel + end_rel + "</c:spPr>".len(),
                            "",
                        );
                    }
                    data = xml.into_bytes();
                } else if name == "ppt/charts/chart2.xml" {
                    // Strip `<c:spPr>...</c:spPr>` from line series and strip `<c:spPr>` inside `<c:marker>`!
                    let mut xml = String::from_utf8(data).unwrap();
                    if let Some(ser_pos) = xml.find("<c:ser>")
                        && let Some(sp_rel) = xml[ser_pos..].find("<c:spPr>")
                        && let Some(end_rel) = xml[ser_pos + sp_rel..].find("</c:spPr>")
                    {
                        xml.replace_range(
                            ser_pos + sp_rel..ser_pos + sp_rel + end_rel + "</c:spPr>".len(),
                            "",
                        );
                    }
                    if let Some(mk_pos) = xml.find("<c:marker>")
                        && let Some(sp_rel) = xml[mk_pos..].find("<c:spPr>")
                        && let Some(end_rel) = xml[mk_pos + sp_rel..].find("</c:spPr>")
                    {
                        xml.replace_range(
                            mk_pos + sp_rel..mk_pos + sp_rel + end_rel + "</c:spPr>".len(),
                            "",
                        );
                    }
                    data = xml.into_bytes();
                } else if name == "ppt/charts/chart3.xml" {
                    // Replace `<a:noFill/>` inside scatter `<a:ln>` with `<a:solidFill>` so scatter line + marker ln patch run!
                    let mut xml = String::from_utf8(data).unwrap();
                    xml = xml.replacen(
                        "<a:ln><a:noFill/></a:ln>",
                        r#"<a:ln w="12700"><a:solidFill><a:srgbClr val="112233"/></a:solidFill></a:ln>"#,
                        1,
                    );
                    if let Some(mk_pos) = xml.find("<c:marker>")
                        && let Some(sp_rel) = xml[mk_pos..].find("</c:spPr>")
                    {
                        let at = mk_pos + sp_rel;
                        xml.insert_str(
                            at,
                            r#"<a:ln w="9525"><a:solidFill><a:srgbClr val="112233"/></a:solidFill></a:ln>"#,
                        );
                    }
                    data = xml.into_bytes();
                }
                zw.start_file(&name, opts).unwrap();
                std::io::Write::write_all(&mut zw, &data).unwrap();
            }
            zw.finish().unwrap();
        }
        out.into_inner()
    };

    // 2. Verify validation errors across data_ops & xml_ops.
    for bad_op in [
        // Empty selector
        EditOp::DeleteShape {
            target: ShapeSelector {
                slide_index: 0,
                ..Default::default()
            },
        },
        // UpdateTable on a non-table shape
        EditOp::UpdateTable {
            target: ShapeSelector {
                slide_index: 0,
                shape_name: Some("title-box".into()),
                ..Default::default()
            },
            cells: Vec::new(),
            append_rows: Vec::new(),
            insert_rows: Vec::new(),
            delete_rows: Vec::new(),
            col_widths_pt: None,
        },
        // UpdateTable invalid col_widths_pt
        EditOp::UpdateTable {
            target: ShapeSelector {
                slide_index: 0,
                shape_name: Some("tbl-merged".into()),
                ..Default::default()
            },
            cells: Vec::new(),
            append_rows: Vec::new(),
            insert_rows: Vec::new(),
            delete_rows: Vec::new(),
            col_widths_pt: Some(vec![100.0, -5.0]),
        },
        // UpdateTable invalid append row height_pt <= 0
        EditOp::UpdateTable {
            target: ShapeSelector {
                slide_index: 0,
                shape_name: Some("tbl-merged".into()),
                ..Default::default()
            },
            cells: Vec::new(),
            append_rows: vec![TableRowAppend {
                cells: vec!["X".into(), "Y".into(), "Z".into()],
                fill: None,
                height_pt: Some(-10.0),
            }],
            insert_rows: Vec::new(),
            delete_rows: Vec::new(),
            col_widths_pt: None,
        },
        // UpdateTable deleting ALL rows
        EditOp::UpdateTable {
            target: ShapeSelector {
                slide_index: 0,
                shape_name: Some("tbl-merged".into()),
                ..Default::default()
            },
            cells: Vec::new(),
            append_rows: Vec::new(),
            insert_rows: Vec::new(),
            delete_rows: vec![0, 1, 2, 3],
            col_widths_pt: None,
        },
        // UpdateChart multi-series without index/match_name
        EditOp::UpdateChart {
            target: ShapeSelector {
                slide_index: 0,
                shape_name: Some("ch-bar".into()),
                ..Default::default()
            },
            title: None,
            categories: None,
            series: vec![ChartSeriesPatch {
                index: None,
                match_name: None,
                name: Some("NoIdx".into()),
                values: None,
                color: None,
            }],
            replace_all_series: None,
        },
        // UpdateChart unknown match_name
        EditOp::UpdateChart {
            target: ShapeSelector {
                slide_index: 0,
                shape_name: Some("ch-bar".into()),
                ..Default::default()
            },
            title: None,
            categories: None,
            series: vec![ChartSeriesPatch {
                index: None,
                match_name: Some("DoesNotExist".into()),
                name: None,
                values: Some(vec![1.0, 2.0]),
                color: None,
            }],
            replace_all_series: None,
        },
        // UpdateChart non-finite value
        EditOp::UpdateChart {
            target: ShapeSelector {
                slide_index: 0,
                shape_name: Some("ch-line".into()),
                ..Default::default()
            },
            title: None,
            categories: None,
            series: vec![ChartSeriesPatch {
                index: Some(0),
                match_name: None,
                name: None,
                values: Some(vec![f64::NAN, 2.0]),
                color: None,
            }],
            replace_all_series: None,
        },
    ] {
        let p = PptxEditPlan {
            operations: vec![bad_op],
            ..Default::default()
        };
        assert!(
            edit_pptx_bytes(&crafted, &p, None, &EditOptions::default()).is_err(),
            "expected invalid EditOp to return Err"
        );
    }

    // 3. Apply valid edge-case operations in one plan on `crafted`:
    let mut vars = BTreeMap::new();
    vars.insert("metric".into(), "ARR".into());
    let ok_plan = PptxEditPlan {
        operations: vec![
            EditOp::SetBounds {
                target: ShapeSelector {
                    slide_index: 0,
                    placeholder_type: Some("title".into()),
                    ..Default::default()
                },
                x_pt: Some(40.0),
                y_pt: Some(420.0),
                width_pt: Some(300.0),
                height_pt: Some(50.0),
                rotation_deg: Some(15.0),
                z_order: None,
            },
            EditOp::SetStyle {
                target: ShapeSelector {
                    slide_index: 0,
                    shape_id: Some(901),
                    ..Default::default()
                },
                fill: None,
                stroke: None,
                radius_pt: None,
                shadow: None,
                text_color: Some(HexColor::from("#1E293B")),
                font_size_pt: Some(18.0),
                bold: Some(true),
                italic: Some(true),
                opacity: None,
            },
            EditOp::UpdateText {
                target: ShapeSelector {
                    slide_index: 0,
                    shape_name: Some("title-box".into()),
                    ..Default::default()
                },
                text: None,
                paragraphs: Some(vec![RichParagraphPatch {
                    text: None,
                    runs: vec![RichRunPatch {
                        text: "Updated {{metric}}".into(),
                        bold: Some(true),
                        ..Default::default()
                    }],
                    align: Some(TextAlign::Left),
                }]),
                variables: Some(vars),
                preserve_style: true,
            },
            EditOp::UpdateTable {
                target: ShapeSelector {
                    slide_index: 0,
                    shape_name: Some("tbl-merged".into()),
                    ..Default::default()
                },
                cells: vec![TableCellPatch {
                    row: 0,
                    col: 0,
                    text: None,
                    fill: Some(HexColor::from("#DBEAFE")),
                    text_color: Some(HexColor::from("#1E3A8A")),
                    bold: Some(true),
                    font_size_pt: Some(11.0),
                    align: Some(TextAlign::Center),
                }],
                append_rows: vec![TableRowAppend {
                    cells: vec!["NewGrp".into(), "B1".into(), "99".into()],
                    fill: Some(HexColor::from("#F1F5F9")),
                    height_pt: Some(24.0),
                }],
                insert_rows: Vec::new(),
                delete_rows: vec![1],
                col_widths_pt: Some(vec![130.0, 145.0, 145.0]),
            },
            EditOp::UpdateChart {
                target: ShapeSelector {
                    slide_index: 0,
                    shape_name: Some("ch-bar".into()),
                    ..Default::default()
                },
                title: Some("Bar Patched".into()),
                categories: None,
                series: vec![ChartSeriesPatch {
                    index: Some(0),
                    match_name: None,
                    name: None,
                    values: Some(vec![12.0, 24.0]),
                    color: Some(HexColor::from("#059669")),
                }],
                replace_all_series: None,
            },
            EditOp::UpdateChart {
                target: ShapeSelector {
                    slide_index: 0,
                    shape_name: Some("ch-line".into()),
                    ..Default::default()
                },
                title: None,
                categories: None,
                series: vec![ChartSeriesPatch {
                    index: None,
                    match_name: None,
                    name: None,
                    values: Some(vec![2.0, 5.0]),
                    color: Some(HexColor::from("#DC2626")),
                }],
                replace_all_series: None,
            },
            EditOp::UpdateChart {
                target: ShapeSelector {
                    slide_index: 0,
                    shape_name: Some("ch-scatter".into()),
                    ..Default::default()
                },
                title: None,
                categories: None,
                series: vec![ChartSeriesPatch {
                    index: Some(0),
                    match_name: None,
                    name: None,
                    values: Some(vec![3.0, 6.0]),
                    color: Some(HexColor::from("#7C3AED")),
                }],
                replace_all_series: None,
            },
            EditOp::UpdateNotes {
                slide_index: 0,
                text: "Line C".into(),
                mode: NotesUpdateMode::Append,
            },
        ],
        ..Default::default()
    };
    let (edited, rep) = edit_pptx_bytes(&crafted, &ok_plan, None, &EditOptions::default()).unwrap();
    assert!(rep.validation.valid, "invalid: {:?}", rep.validation.errors);
    let s1 = read_zip_part_str(&edited, "ppt/slides/slide1.xml");
    assert!(s1.contains("Updated ARR"));
    assert!(s1.contains(r#"rot="900000""#));
    assert!(s1.contains("DBEAFE"));
    assert!(read_zip_part_str(&edited, "ppt/charts/chart1.xml").contains("059669"));
    assert!(read_zip_part_str(&edited, "ppt/charts/chart2.xml").contains("DC2626"));
    assert!(read_zip_part_str(&edited, "ppt/charts/chart3.xml").contains("7C3AED"));

    // 4. Exercise MCP streaming & confinement edge cases (`mcp.rs`).
    let dummy_file = td.join("not_a_dir.txt");
    fs::write(&dummy_file, b"hi").unwrap();
    let bad_cfg = McpConfig {
        fonts: FontConfig::default(),
        workspace_root: Some(dummy_file.clone()),
        max_line_bytes: 0,
    };
    assert!(bad_cfg.canonicalized().is_err());

    let ok_cfg = McpConfig {
        fonts: FontConfig::default(),
        workspace_root: Some(td.clone()),
        max_line_bytes: 64,
    }
    .canonicalized()
    .unwrap();
    // Feed: oversized line (>64B), invalid UTF-8 bytes, blank line, and valid ping!
    let mut stream_in: Vec<u8> = Vec::new();
    stream_in.extend_from_slice(&[b'a'; 200]);
    stream_in.push(b'\n');
    stream_in.extend_from_slice(&[0xff, 0xfe, b'\n']);
    stream_in.extend_from_slice(b"\n");
    stream_in.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n");
    let mut reader = Cursor::new(stream_in);
    let mut writer = Vec::new();
    serve_reader_writer_with_config(&mut reader, &mut writer, &ok_cfg).unwrap();
    let out_str = String::from_utf8(writer).unwrap();
    assert!(out_str.contains("-32600"));
    assert!(out_str.contains("-32700"));
    assert!(out_str.contains("\"id\":1"));

    // Also hit `serve_reader_writer` wrapper + workspace escape rejection on non-existent nested path.
    let mut r2 = Cursor::new(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n".to_vec());
    let mut w2 = Vec::new();
    serve_reader_writer(&mut r2, &mut w2, &FontConfig::default()).unwrap();
    assert!(String::from_utf8(w2).unwrap().contains("\"id\":2"));

    let esc = rust_pptx::mcp::handle_json_line_with_config(
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "inspect_pptx",
                "arguments": { "input_path": "../../does_not_exist_outside/foo.pptx" }
            }
        })
        .to_string(),
        &ok_cfg,
    )
    .unwrap();
    assert_eq!(esc["result"]["isError"], true);

    let _ = fs::remove_dir_all(&td);
}
