mod common;

use rust_pptx::assets::{AssetStore, decode_to_pixmap, load_asset_from_bytes};
use rust_pptx::critique::{CrossingKind, IssueDetail, critique_deck};
#[cfg(feature = "pdf")]
use rust_pptx::export_pdf::{
    PdfOptions, export_deck_pdf, export_deck_pdf_bytes, export_slide_pdf_bytes,
};
use rust_pptx::export_pptx::{ExportOptions, export_pptx_to_bytes_with_assets};
use rust_pptx::export_svg::{SvgOptions, export_deck_svgs, export_slide_svg};
use rust_pptx::ir::{
    Anchor, AnchorSide, ArrowHead, BoxStyle, BulletItem, BulletMarker, Canvas, CanvasPreset,
    CellBorders, ChartAnnotation, ChartData, ChartKind, ChartSeries, Connector, ConnectorEndpoint,
    ConnectorRouting, ContainerLayout, CustomPath, CustomSubpath, Deck, DeckConstraints, DecorRole,
    DecorShape, Dim, Edges, Figure, Fill, FontWeight, GradientSpec, GradientStop, HexColor,
    ImageFit, IrError, LinearGradient, Node, NodeConstraints, NodeKind, PathOp, Placement,
    RadialGradient, RadialGradientSpec, RichBulletItem, Shadow, Stroke, SurfacePattern, TableCell,
    TableGridMode, TextAlign, TextRole, TextRun, TextStyleOverride, Theme, ThemePreset,
};
use rust_pptx::layout::{LayoutOptions, layout_deck, layout_deck_with_assets};
use rust_pptx::mcp::{McpConfig, handle_json_line_with_config};
use rust_pptx::measure::{ApproximateMeasurer, CosmicMeasurer, FontConfig};
use rust_pptx::ooxml_ops::validate_pptx_bytes;
use rust_pptx::patch::{PatchError, PatchOp, apply_patches};
use rust_pptx::pipeline::{LoopOptions, run_pipeline, run_pipeline_with_assets};
use rust_pptx::render_png::{RenderOptions, render_slide_png};
use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rust-pptx-vec-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn mounted_font_paths() -> Vec<PathBuf> {
    common::discover_test_font_paths()
}

fn mounted_measurer() -> Option<CosmicMeasurer> {
    let dirs = mounted_font_paths();
    if dirs.is_empty() {
        return None;
    }
    CosmicMeasurer::new(FontConfig {
        font_dirs: dirs,
        allow_system_fonts: false,
        locale: "zh-CN".into(),
        ..Default::default()
    })
    .ok()
}

fn mk_abs_node(id: &str, x: f32, y: f32, w: f32, h: f32, style: BoxStyle, kind: NodeKind) -> Node {
    Node {
        id: id.into(),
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
        z_index: 0,
        style,
        constraints: NodeConstraints::default(),
        kind,
    }
}

fn abs_box(id: &str, x: f32, y: f32, w: f32, h: f32, label: &str) -> Node {
    mk_abs_node(
        id,
        x,
        y,
        w,
        h,
        BoxStyle {
            fill: Some(Fill::Solid(HexColor::from("#EFF6FF"))),
            stroke: Some(Stroke {
                color: HexColor::from("#2563EB"),
                width_pt: 1.2,
                dashed: false,
            }),
            radius_pt: 6.0,
            padding: Edges::uniform(6.0),
            ..Default::default()
        },
        NodeKind::Decor {
            role: DecorRole::Badge,
            shape: DecorShape::RoundRect,
            label: Some(label.into()),
            text_style: Some(TextStyleOverride {
                size_pt: Some(11.0),
                color: Some(HexColor::from("#0F172A")),
                align: Some(TextAlign::Center),
                ..Default::default()
            }),
            svg_path: None,
        },
    )
}

fn make_conn(
    id: &str,
    from: &str,
    from_a: AnchorSide,
    to: &str,
    to_a: AnchorSide,
    routing: ConnectorRouting,
) -> Connector {
    Connector {
        id: id.into(),
        from: ConnectorEndpoint {
            node: from.into(),
            anchor: from_a,
            offset_pt: [0.0, 0.0],
        },
        to: ConnectorEndpoint {
            node: to.into(),
            anchor: to_a,
            offset_pt: [0.0, 0.0],
        },
        routing,
        start_arrow: ArrowHead::None,
        end_arrow: ArrowHead::Stealth,
        color: Some(HexColor::from("#1E40AF")),
        width_pt: 1.4,
        dashed: false,
        corner_radius_pt: 6.0,
        bend_pt: 0.0,
        label: None,
        label_pos: 0.5,
        label_offset_pt: 0.0,
        label_bg: None,
        label_style: None,
        z_index: 1,
    }
}

#[test]
fn deliberate_label_overlap_arrow_crossing_viewbox_crop_and_auto_patch() {
    // 1. Edge-edge crossing (X pattern: TL->BR crosses BL->TR)
    // 2. Edge-node piercing (c-pierce goes straight from left-mid to right-mid through blocker)
    // 3. Label overlap (no label_bg, offset=0 sits directly on stroke and collides with blocker)
    // 4. Viewbox crop (out-of-bounds box poking right and bottom outside 480x280 canvas)
    let mut c_x1 = make_conn(
        "c-x1",
        "tl",
        AnchorSide::Right,
        "br",
        AnchorSide::Left,
        ConnectorRouting::Straight,
    );
    c_x1.label = Some("Crossing Label".into());
    c_x1.label_offset_pt = 0.0;
    c_x1.label_bg = None; // triggers LABEL_OVERLAP against own line / obstacles

    let c_x2 = make_conn(
        "c-x2",
        "bl",
        AnchorSide::Right,
        "tr",
        AnchorSide::Left,
        ConnectorRouting::Straight,
    );
    let c_pierce = make_conn(
        "c-pierce",
        "left-m",
        AnchorSide::Right,
        "right-m",
        AnchorSide::Left,
        ConnectorRouting::Straight,
    );

    let mut out_box = abs_box("crop-node", 440.0, 250.0, 80.0, 50.0, "Cropped");
    out_box.style.rotation_deg = 12.0;
    out_box.style.shadow = Some(Shadow {
        offset_x_pt: 4.0,
        offset_y_pt: 6.0,
        blur_pt: 8.0,
        color: HexColor::from("#00000040"),
    });

    let fig = Figure {
        schema_version: "0.2.0".into(),
        id: "broken-fig".into(),
        title: "Deliberate Vector Issues".into(),
        locale: "zh-CN".into(),
        canvas: Canvas::from_dimensions(480.0, 280.0),
        theme: Theme::default(),
        constraints: DeckConstraints {
            check_safe_margin: false,
            min_font_pt: 9.0,
            min_caption_font_pt: 8.0,
            density_target_range: [5.0, 95.0],
            ..Default::default()
        },
        background: None,
        pattern: None,
        layout: ContainerLayout::default(),
        nodes: vec![
            abs_box("tl", 20.0, 20.0, 80.0, 34.0, "TL"),
            abs_box("bl", 20.0, 100.0, 80.0, 34.0, "BL"),
            abs_box("tr", 220.0, 20.0, 80.0, 34.0, "TR"),
            abs_box("br", 220.0, 100.0, 80.0, 34.0, "BR"),
            abs_box("left-m", 20.0, 180.0, 70.0, 34.0, "L"),
            abs_box("blocker", 150.0, 175.0, 80.0, 44.0, "Blocker"),
            abs_box("right-m", 290.0, 180.0, 70.0, 34.0, "R"),
            out_box,
        ],
        connectors: vec![c_x1, c_x2, c_pierce],
    };

    let deck = fig.into_deck();
    let mut approx = ApproximateMeasurer::new();
    let resolved = layout_deck(&deck, &mut approx).unwrap();
    let report = critique_deck(&deck, &resolved);

    assert!(
        report
            .issues
            .iter()
            .any(|i| matches!(i.detail, IssueDetail::LabelOverlap { .. })),
        "expected LABEL_OVERLAP, got: {:?}",
        report.issues
    );
    assert!(
        report.issues.iter().any(|i| matches!(
            i.detail,
            IssueDetail::ArrowCrossing {
                kind: CrossingKind::EdgeEdge,
                ..
            }
        )),
        "expected EdgeEdge ARROW_CROSSING, got: {:?}",
        report.issues
    );
    assert!(
        report.issues.iter().any(|i| matches!(
            i.detail,
            IssueDetail::ArrowCrossing {
                kind: CrossingKind::EdgeNode,
                ..
            }
        )),
        "expected EdgeNode ARROW_CROSSING, got: {:?}",
        report.issues
    );
    assert!(
        report
            .issues
            .iter()
            .any(|i| matches!(i.detail, IssueDetail::ViewboxCrop { .. })),
        "expected VIEWBOX_CROP, got: {:?}",
        report.issues
    );

    // Render debug critique overlays for all 3 new issue types when fonts are mounted.
    if let Some(mut cm) = mounted_measurer() {
        let issues_ref: Vec<_> = report.issues.iter().collect();
        let png = render_slide_png(
            &resolved.slides[0],
            &resolved.canvas,
            &resolved.theme,
            &mut cm,
            Some(&issues_ref),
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

    // Run monotonic --auto-patch and confirm dramatic error reduction (0 viewbox crop, 0 edge-node crossing, 0 label overlap).
    let fixed = run_pipeline(
        deck,
        &mut approx,
        &LoopOptions {
            auto_patch: true,
            max_iters: 6,
            stop_on_zero_errors: false,
        },
    )
    .unwrap();
    assert!(!fixed.applied_patches.is_empty());
    assert!(
        fixed.report.summary.error_count < report.summary.error_count,
        "auto-patch must reduce errors: before={}, after={}, remaining={:?}",
        report.summary.error_count,
        fixed.report.summary.error_count,
        fixed.report.issues
    );
    assert!(
        !fixed
            .report
            .issues
            .iter()
            .any(|i| matches!(i.detail, IssueDetail::ViewboxCrop { .. })),
        "VIEWBOX_CROP should be fully resolved after ExpandCanvas: {:?}",
        fixed.report.issues
    );
    assert!(
        !fixed
            .report
            .issues
            .iter()
            .any(|i| matches!(i.detail, IssueDetail::ArrowCrossing { .. })),
        "ARROW_CROSSING should be resolved by rerouting: {:?}",
        fixed.report.issues
    );
    assert!(
        !fixed
            .report
            .issues
            .iter()
            .any(|i| matches!(i.detail, IssueDetail::LabelOverlap { .. })),
        "LABEL_OVERLAP should be resolved by halo/repositioning: {:?}",
        fixed.report.issues
    );
}

#[test]
fn presets_auto_height_all_shapes_charts_svg_pdf_and_pptx_matrix() {
    // Exercise every CanvasPreset dimensions + default safe margin.
    for preset in [
        CanvasPreset::Widescreen16x9,
        CanvasPreset::Standard4x3,
        CanvasPreset::IeeeSingle,
        CanvasPreset::IeeeDouble,
        CanvasPreset::Neurips,
        CanvasPreset::NatureDouble,
        CanvasPreset::PosterA4,
        CanvasPreset::Social1200x630,
        CanvasPreset::Portrait1080x1350,
        CanvasPreset::WireframeMobile,
        CanvasPreset::WireframeDesktop,
        CanvasPreset::Card,
    ] {
        let c = Canvas::from_preset(preset);
        let (w, h) = c.resolved_dimensions();
        assert!(w >= 200.0 && h >= 200.0);
        assert!(c.resolved_safe_margin().left > 0.0);
    }

    let Some(mut cm) = mounted_measurer() else {
        return;
    };
    let td = temp_dir("matrix");

    // Create a tiny valid PNG, SVG, and custom path to test image embedding & clipping across SVG + PDF + PNG + PPTX.
    let svg_asset = b"<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'><circle cx='20' cy='20' r='18' fill='#2563EB'/></svg>";
    fs::write(td.join("icon.svg"), svg_asset).unwrap();
    let mut pm = tiny_skia::Pixmap::new(16, 16).unwrap();
    pm.fill(tiny_skia::Color::from_rgba8(16, 185, 129, 255));
    let png_bytes = rust_pptx::assets::encode_pixmap_png(&pm, true).unwrap();
    fs::write(td.join("tile.png"), &png_bytes).unwrap();

    // Build a comprehensive multi-feature figure exercising every shape, routing, arrow, chart, table, and rich text decoration.
    let shapes = [
        DecorShape::Ellipse,
        DecorShape::Triangle,
        DecorShape::Diamond,
        DecorShape::RightArrow,
        DecorShape::LeftArrow,
        DecorShape::UpArrow,
        DecorShape::DownArrow,
        DecorShape::Parallelogram,
        DecorShape::Trapezoid,
        DecorShape::Pentagon,
        DecorShape::Hexagon,
        DecorShape::Octagon,
        DecorShape::Plus,
        DecorShape::Chevron,
        DecorShape::Star5,
        DecorShape::Callout,
        DecorShape::BraceLeft,
        DecorShape::BraceRight,
        DecorShape::BraceTop,
        DecorShape::BraceBottom,
        DecorShape::BrowserFrame,
        DecorShape::PhoneFrame,
        DecorShape::BadgeCircle,
        DecorShape::LineH,
        DecorShape::LineV,
    ];
    let mut nodes: Vec<Node> = shapes
        .iter()
        .enumerate()
        .map(|(i, &sh)| {
            let col = (i % 7) as f32;
            let row = (i / 7) as f32;
            Node {
                constraints: NodeConstraints {
                    allow_overlap: true,
                    ..Default::default()
                },
                ..mk_abs_node(
                    &format!("sh-{i}"),
                    16.0 + col * 92.0,
                    16.0 + row * 72.0,
                    76.0,
                    54.0,
                    BoxStyle {
                        fill: Some(if i % 3 == 0 {
                            Fill::Gradient(LinearGradient {
                                gradient: GradientSpec {
                                    angle_deg: 90.0,
                                    stops: vec![
                                        GradientStop {
                                            pos: 0.0,
                                            color: HexColor::from("#DBEAFE"),
                                        },
                                        GradientStop {
                                            pos: 1.0,
                                            color: HexColor::from("#BFDBFE"),
                                        },
                                    ],
                                },
                            })
                        } else {
                            Fill::Solid(HexColor::from("#FFFFFF"))
                        }),
                        stroke: Some(Stroke {
                            color: HexColor::from("#334155"),
                            width_pt: 1.1,
                            dashed: i % 4 == 1,
                        }),
                        opacity: if i == 1 { 0.85 } else { 1.0 },
                        rotation_deg: if i == 2 { 8.0 } else { 0.0 },
                        flip_h: i == 3,
                        flip_v: i == 4,
                        shadow: if i == 0 {
                            Some(Shadow {
                                offset_x_pt: 1.0,
                                offset_y_pt: 2.0,
                                blur_pt: 4.0,
                                color: HexColor::from("#00000025"),
                            })
                        } else {
                            None
                        },
                        ..Default::default()
                    },
                    NodeKind::Decor {
                        role: DecorRole::Accent,
                        shape: sh,
                        label: if i == 22 { Some("1".into()) } else { None },
                        text_style: Some(TextStyleOverride {
                            size_pt: Some(10.0),
                            align: Some(TextAlign::Center),
                            ..Default::default()
                        }),
                        svg_path: None,
                    },
                )
            }
        })
        .collect();

    // CustomPath node
    nodes.push(mk_abs_node(
        "cust",
        680.0,
        16.0,
        90.0,
        54.0,
        BoxStyle {
            fill: Some(Fill::Solid(HexColor::from("#DCFCE7"))),
            stroke: Some(Stroke {
                color: HexColor::from("#059669"),
                width_pt: 1.2,
                dashed: false,
            }),
            custom_path: Some(CustomPath {
                subpaths: vec![CustomSubpath {
                    fill: true,
                    stroke: true,
                    ops: vec![
                        PathOp::MoveTo { x: 0.0, y: 0.5 },
                        PathOp::QuadTo {
                            cx: 0.5,
                            cy: 0.0,
                            x: 1.0,
                            y: 0.5,
                        },
                        PathOp::CubicTo {
                            c1x: 0.8,
                            c1y: 1.0,
                            c2x: 0.2,
                            c2y: 1.0,
                            x: 0.0,
                            y: 0.5,
                        },
                        PathOp::Close,
                    ],
                }],
            }),
            ..Default::default()
        },
        NodeKind::Decor {
            role: DecorRole::Accent,
            shape: DecorShape::Rect,
            label: None,
            text_style: None,
            svg_path: None,
        },
    ));

    // Cropped PNG + SVG images
    nodes.push(mk_abs_node(
        "img-png",
        680.0,
        82.0,
        90.0,
        54.0,
        BoxStyle {
            radius_pt: 8.0,
            ..Default::default()
        },
        NodeKind::Image {
            src: "tile.png".into(),
            fit: ImageFit::Cover,
            alt: Some("Tile".into()),
            crop: Some([0.1, 0.1, 0.1, 0.1]),
        },
    ));
    nodes.push(mk_abs_node(
        "img-svg",
        680.0,
        148.0,
        90.0,
        54.0,
        BoxStyle::default(),
        NodeKind::Decor {
            role: DecorRole::Accent,
            shape: DecorShape::Rect,
            label: None,
            text_style: None,
            svg_path: Some("icon.svg".into()),
        },
    ));

    // Rich text with highlight, underline, strikethrough, hyperlink, mixed CJK + Latin
    nodes.push(mk_abs_node(
        "rich-txt",
        16.0,
        310.0,
        320.0,
        46.0,
        BoxStyle::default(),
        NodeKind::Body {
            text: String::new(),
            runs: vec![
                TextRun {
                    text: "中英混排 ".into(),
                    bold: Some(true),
                    highlight: Some(HexColor::from("#FEF08A")),
                    ..Default::default()
                },
                TextRun {
                    text: "Link".into(),
                    link: Some("https://example.com".into()),
                    color: Some(HexColor::from("#2563EB")),
                    ..Default::default()
                },
                TextRun {
                    text: " Strike".into(),
                    strikethrough: Some(true),
                    italic: Some(true),
                    ..Default::default()
                },
            ],
            role: TextRole::Body,
            text_style: Some(TextStyleOverride {
                size_pt: Some(12.0),
                ..Default::default()
            }),
        },
    ));

    // BulletList with Check + Numbered + nested Disc
    nodes.push(mk_abs_node(
        "bl",
        350.0,
        310.0,
        220.0,
        80.0,
        BoxStyle::default(),
        NodeKind::BulletList {
            items: vec![
                BulletItem::Rich(RichBulletItem {
                    text: "Checked 中文".into(),
                    runs: vec![],
                    level: 0,
                    marker: Some(BulletMarker::Check),
                }),
                BulletItem::Rich(RichBulletItem {
                    text: "Numbered".into(),
                    runs: vec![],
                    level: 1,
                    marker: Some(BulletMarker::Numbered),
                }),
            ],
            marker: BulletMarker::Disc,
            item_gap_pt: 4.0,
            indent_pt: 14.0,
            text_style: Some(TextStyleOverride {
                size_pt: Some(11.0),
                ..Default::default()
            }),
        },
    ));

    // Table with rich cell fill + alignment
    nodes.push(mk_abs_node(
        "tbl",
        16.0,
        370.0,
        320.0,
        90.0,
        BoxStyle::default(),
        NodeKind::Table {
            headers: vec!["Key".into(), "Value".into()],
            rows: vec![vec![
                TableCell::Rich(rust_pptx::ir::RichTableCell {
                    text: "A".into(),
                    col_span: 1,
                    row_span: 1,
                    fill: Some(HexColor::from("#F1F5F9")),
                    text_style: None,
                    align: Some(TextAlign::Center),
                    valign: None,
                }),
                TableCell::Text("值 100%".into()),
            ]],
            columns: vec![],
            header_fill: Some(HexColor::from("#1E293B")),
            zebra_fill: None,
            border_color: None,
            grid_lines: rust_pptx::ir::TableGridMode::All,
            header_text_style: Some(TextStyleOverride {
                color: Some(HexColor::from("#FFFFFF")),
                ..Default::default()
            }),
            cell_text_style: None,
            cell_padding: None,
        },
    ));

    // Add all chart kinds + placeholder
    let chart_specs = [
        ("ch-bar", ChartKind::Bar, true, false, 16.0, 480.0),
        ("ch-combo", ChartKind::Combo, false, true, 166.0, 480.0),
        ("ch-area", ChartKind::Area, true, false, 316.0, 480.0),
        ("ch-scatter", ChartKind::Scatter, false, false, 466.0, 480.0),
        ("ch-pie", ChartKind::Pie, false, false, 616.0, 480.0),
        ("ch-donut", ChartKind::Doughnut, false, false, 16.0, 620.0),
    ];
    for (cid, kind, stacked, show_vals, cx, cy) in chart_specs {
        nodes.push(mk_abs_node(
            cid,
            cx,
            cy,
            140.0,
            125.0,
            BoxStyle {
                fill: Some(Fill::Solid(HexColor::from("#F8FAFC"))),
                ..Default::default()
            },
            NodeKind::ChartSlot {
                title: cid.into(),
                chart_kind: kind,
                data_ref: cid.into(),
                data: Some(ChartData {
                    categories: vec!["A".into(), "B".into(), "C".into()],
                    series: vec![
                        ChartSeries {
                            name: "S1".into(),
                            values: vec![10.0, 25.0, 18.0],
                            color: None,
                            ..Default::default()
                        },
                        ChartSeries {
                            name: "S2".into(),
                            values: vec![14.0, 19.0, 30.0],
                            color: None,
                            ..Default::default()
                        },
                    ],
                    show_legend: true,
                    show_values: show_vals,
                    stacked,
                    y_axis_label: Some("val".into()),
                    ..Default::default()
                }),
                caption: Some("cap".into()),
                preview_svg: None,
            },
        ));
    }
    nodes.push(mk_abs_node(
        "ch-placeholder",
        166.0,
        620.0,
        140.0,
        125.0,
        BoxStyle::default(),
        NodeKind::ChartSlot {
            title: "Placeholder".into(),
            chart_kind: ChartKind::Line,
            data_ref: "empty".into(),
            data: None,
            caption: Some("note".into()),
            preview_svg: None,
        },
    ));

    // Connectors covering all 4 routings & all 6 arrowheads!
    let mut c1 = make_conn(
        "m-c1",
        "sh-0",
        AnchorSide::Right,
        "sh-1",
        AnchorSide::Left,
        ConnectorRouting::Straight,
    );
    c1.start_arrow = ArrowHead::Dot;
    c1.end_arrow = ArrowHead::Arrow;
    c1.dashed = true;
    c1.label = Some("Dot->Arrow".into());
    c1.label_bg = Some(HexColor::from("#FFFFFF"));

    let mut c2 = make_conn(
        "m-c2",
        "sh-1",
        AnchorSide::Bottom,
        "sh-8",
        AnchorSide::Top,
        ConnectorRouting::Elbow,
    );
    c2.start_arrow = ArrowHead::Diamond;
    c2.end_arrow = ArrowHead::Bar;

    let mut c3 = make_conn(
        "m-c3",
        "sh-2",
        AnchorSide::Bottom,
        "sh-3",
        AnchorSide::Bottom,
        ConnectorRouting::Curved,
    );
    c3.end_arrow = ArrowHead::Stealth;

    let mut c4 = make_conn(
        "m-c4",
        "sh-5",
        AnchorSide::Bottom,
        "sh-6",
        AnchorSide::Bottom,
        ConnectorRouting::Bracket,
    );
    c4.end_arrow = ArrowHead::None;

    let mut fig = Figure {
        schema_version: "0.2.0".into(),
        id: "matrix-fig".into(),
        title: "Full Vector Matrix".into(),
        locale: "zh-CN".into(),
        canvas: Canvas {
            width_pt: 800.0,
            height_pt: 600.0,
            auto_height: true,
            ..Canvas::card_default()
        },
        theme: Theme::default(),
        constraints: DeckConstraints::default(),
        background: Some(Fill::Gradient(LinearGradient {
            gradient: GradientSpec {
                angle_deg: 180.0,
                stops: vec![
                    GradientStop {
                        pos: 0.0,
                        color: HexColor::from("#FFFFFF"),
                    },
                    GradientStop {
                        pos: 1.0,
                        color: HexColor::from("#F8FAFC"),
                    },
                ],
            },
        })),
        pattern: None,
        layout: ContainerLayout::default(),
        nodes,
        connectors: vec![c1, c2, c3, c4],
    };
    fig.canvas.preset = None;
    let deck = fig.into_deck();
    let mut assets = AssetStore::new();
    let resolved = layout_deck_with_assets(
        &deck,
        &mut cm,
        &mut assets,
        &LayoutOptions {
            base_dir: td.clone(),
            asset_root: Some(td.clone()),
        },
    )
    .unwrap();
    // auto_height should expand canvas height beyond 600 to wrap y=620+125=745 + margin.
    assert!(
        resolved.canvas.height_pt >= 760.0,
        "got {}",
        resolved.canvas.height_pt
    );

    // 1. Editable SVG + Outlined SVG (and verify resvg parses & renders BOTH cleanly!)
    let svg_edit = export_slide_svg(
        &resolved.slides[0],
        &resolved.canvas,
        &resolved.theme,
        &mut cm,
        &assets,
        &SvgOptions {
            text_to_path: false,
            embed_images: true,
            ..Default::default()
        },
    );
    assert!(
        svg_edit.contains("<text ")
            && svg_edit.contains("id=\"node-sh-0\"")
            && svg_edit.contains("id=\"connector-m-c1\"")
    );
    let svg_asset_edit = load_asset_from_bytes(svg_edit.as_bytes().to_vec()).unwrap();
    let pm_edit = decode_to_pixmap(&svg_asset_edit, 400, 400).unwrap();
    assert_eq!(pm_edit.width(), 400);

    let svg_path = export_slide_svg(
        &resolved.slides[0],
        &resolved.canvas,
        &resolved.theme,
        &mut cm,
        &assets,
        &SvgOptions {
            text_to_path: true,
            embed_images: true,
            ..Default::default()
        },
    );
    assert!(!svg_path.contains("<tspan") && svg_path.contains("<path d=\"M"));
    let svg_asset_path = load_asset_from_bytes(svg_path.as_bytes().to_vec()).unwrap();
    let pm_path = decode_to_pixmap(&svg_asset_path, 400, 400).unwrap();
    assert_eq!(pm_path.width(), 400);

    // Also test export_deck_svgs
    let svgs = export_deck_svgs(
        &resolved,
        &mut cm,
        &assets,
        &td.join("svgs"),
        &SvgOptions::default(),
    )
    .unwrap();
    assert_eq!(svgs.len(), 1);

    // 2. Pure-Rust subsetted PDF (both searchable embedded fonts AND outlined_text=true)
    #[cfg(feature = "pdf")]
    {
        let (pdf_bytes, pdf_rep) = export_slide_pdf_bytes(
            &resolved.slides[0],
            &resolved.canvas,
            &resolved.theme,
            &resolved.title,
            &mut cm,
            &assets,
            &PdfOptions {
                outlined_text: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(pdf_bytes.starts_with(b"%PDF-"));
        assert_eq!(pdf_rep.pages, 1);
        assert!(pdf_rep.fonts_embedded >= 2);
        assert!(
            pdf_bytes.len() < 300_000,
            "subsetted PDF should be compact, got {} B",
            pdf_bytes.len()
        );
        let pdf_latin1: String = pdf_bytes.iter().map(|&b| b as char).collect();
        assert!(pdf_latin1.contains("/Subtype /Type0"));
        assert!(pdf_latin1.contains("/CIDFontType2"));
        assert!(pdf_latin1.contains("/ToUnicode"));
        assert!(pdf_latin1.contains("/FontFile2"));

        let (pdf_out, _) = export_deck_pdf_bytes(
            &resolved,
            &mut cm,
            &assets,
            &PdfOptions {
                outlined_text: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(pdf_out.starts_with(b"%PDF-"));

        let file_rep = export_deck_pdf(
            &resolved,
            &mut cm,
            &assets,
            &td.join("deck.pdf"),
            &PdfOptions::default(),
        )
        .unwrap();
        assert_eq!(file_rep.pages, 1);
    }

    // 3. PNG + PPTX (strictly validated)
    let png = render_slide_png(
        &resolved.slides[0],
        &resolved.canvas,
        &resolved.theme,
        &mut cm,
        None,
        &RenderOptions {
            scale: 1.0,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));

    let (pptx_bytes, _) =
        export_pptx_to_bytes_with_assets(&resolved, &assets, &ExportOptions::default()).unwrap();
    let vrep = validate_pptx_bytes(&pptx_bytes).unwrap();
    assert!(vrep.valid, "PPTX validation errors: {:?}", vrep.errors);

    let _ = fs::remove_dir_all(&td);
}

#[test]
fn all_five_showcase_figures_strict_pass_and_resvg_svg_parity() {
    let Some(mut cm) = mounted_measurer() else {
        return;
    };
    let examples = [
        (
            "fig_paper_ieee",
            include_str!("../examples/fig_paper_ieee.json"),
        ),
        (
            "fig_comparison_card",
            include_str!("../examples/fig_comparison_card.json"),
        ),
        ("fig_poster", include_str!("../examples/fig_poster.json")),
        (
            "fig_ui_wireframe",
            include_str!("../examples/fig_ui_wireframe.json"),
        ),
        (
            "fig_whitepaper",
            include_str!("../examples/fig_whitepaper.json"),
        ),
    ];

    for (name, raw) in examples {
        let deck = Deck::from_json_deck_or_figure(raw).unwrap_or_else(|e| panic!("{name}: {e}"));
        let mut assets = AssetStore::new();
        let res = run_pipeline_with_assets(
            deck,
            &mut cm,
            &mut assets,
            &LayoutOptions::default(),
            &LoopOptions {
                auto_patch: true,
                max_iters: 6,
                stop_on_zero_errors: false,
            },
        )
        .unwrap();
        assert_eq!(
            res.report.summary.error_count, 0,
            "{name} had errors: {:?}",
            res.report.issues
        );
        assert_eq!(
            res.report.summary.warning_count, 0,
            "{name} had warnings: {:?}",
            res.report.issues
        );

        // Verify outlined SVG parses & rasterizes in resvg cleanly.
        let svg_p = export_slide_svg(
            &res.resolved.slides[0],
            &res.resolved.canvas,
            &res.resolved.theme,
            &mut cm,
            &assets,
            &SvgOptions {
                text_to_path: true,
                embed_images: true,
                ..Default::default()
            },
        );
        let asset = load_asset_from_bytes(svg_p.into_bytes()).unwrap();
        let pm = decode_to_pixmap(&asset, 320, 200).unwrap();
        assert_eq!(pm.width(), 320);

        // Verify PDF embeds subsetted fonts with ToUnicode.
        #[cfg(feature = "pdf")]
        {
            let (pdf, rep) = export_slide_pdf_bytes(
                &res.resolved.slides[0],
                &res.resolved.canvas,
                &res.resolved.theme,
                &res.resolved.title,
                &mut cm,
                &assets,
                &PdfOptions::default(),
            )
            .unwrap();
            assert!(pdf.starts_with(b"%PDF-"));
            assert!(rep.fonts_embedded >= 2);
            let s: String = pdf.iter().map(|&b| b as char).collect();
            assert!(s.contains("/ToUnicode") && s.contains("/CIDFontType2"));
        }

        // Verify PPTX passes strict OPC/OOXML validation.
        let (pptx, _) =
            export_pptx_to_bytes_with_assets(&res.resolved, &assets, &ExportOptions::default())
                .unwrap();
        let v = validate_pptx_bytes(&pptx).unwrap();
        assert!(v.valid, "{name} PPTX invalid: {:?}", v.errors);
    }
}

#[test]
fn cli_figure_build_render_vector_and_mcp_figure_sandbox() {
    let font_paths = mounted_font_paths();
    if font_paths.is_empty() {
        return;
    }
    let td = temp_dir("cli-mcp");
    let bin = env!("CARGO_BIN_EXE_rust-pptx");
    let mut font_args: Vec<String> = Vec::new();
    for p in &font_paths {
        font_args.push("--font-dir".into());
        font_args.push(p.display().to_string());
    }

    // 1. CLI `figure` -> svg + png + pdf + pptx + critique + emit-patched
    let fig_in = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples/fig_paper_ieee.json");
    let st = Command::new(bin)
        .arg("figure")
        .arg(&fig_in)
        .args(&font_args)
        .args([
            "--auto-patch",
            "--fail-on-critique",
            "--strict",
            "--print-fonts",
        ])
        .arg("--svg")
        .arg(td.join("f.svg"))
        .arg("--png")
        .arg(td.join("f.png"))
        .arg("--pdf")
        .arg(td.join("f.pdf"))
        .arg("--pptx")
        .arg(td.join("f.pptx"))
        .arg("--emit-patched")
        .arg(td.join("f.patched.json"))
        .arg("--critique")
        .arg(td.join("f.crit.json"))
        .status()
        .unwrap();
    assert!(st.success());
    assert!(
        td.join("f.svg").exists()
            && td.join("f.png").exists()
            && td.join("f.pdf").exists()
            && td.join("f.pptx").exists()
    );

    // 2. CLI `render` existing PPTX -> SVG + PDF (without --png-dir!)
    let st_ren = Command::new(bin)
        .arg("render")
        .arg(td.join("f.pptx"))
        .args(&font_args)
        .arg("--svg-dir")
        .arg(td.join("ren-svg"))
        .arg("--pdf")
        .arg(td.join("ren.pdf"))
        .status()
        .unwrap();
    assert!(st_ren.success());
    assert!(td.join("ren.pdf").exists());

    // 3. CLI `build` with --svg-dir and --pdf
    let st_bld = Command::new(bin)
        .arg("build")
        .arg(&fig_in)
        .args(&font_args)
        .arg("--auto-patch")
        .arg("--svg-dir")
        .arg(td.join("bld-svg"))
        .arg("--pdf")
        .arg(td.join("bld.pdf"))
        .status()
        .unwrap();
    assert!(st_bld.success());
    assert!(td.join("bld.pdf").exists());

    // 4. MCP `build_figure`, `critique_figure`, `build_deck` + `render_pptx` with SVG/PDF, and `--root` confinement!
    let ws = td.join("ws");
    fs::create_dir_all(&ws).unwrap();
    let cfg = McpConfig {
        fonts: FontConfig {
            font_dirs: font_paths,
            allow_system_fonts: false,
            locale: "zh-CN".into(),
            ..Default::default()
        },
        workspace_root: Some(ws.clone()),
        max_line_bytes: 16 * 1024 * 1024,
    }
    .canonicalized()
    .unwrap();

    let fig_json: Value =
        serde_json::from_str(include_str!("../examples/fig_comparison_card.json")).unwrap();
    let req_build = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "build_figure",
            "arguments": {
                "figure": fig_json,
                "auto_patch": true,
                "svg_path": "card.svg",
                "png_path": "card.png",
                "pdf_path": "card.pdf",
                "pptx_path": "card.pptx"
            }
        }
    });
    let resp = handle_json_line_with_config(&req_build.to_string(), &cfg).unwrap();
    assert_eq!(
        resp["result"]["isError"], false,
        "build_figure failed: {resp}"
    );
    assert!(
        ws.join("card.svg").exists()
            && ws.join("card.png").exists()
            && ws.join("card.pdf").exists()
            && ws.join("card.pptx").exists()
    );

    let req_crit = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "critique_figure",
            "arguments": { "figure": fig_json }
        }
    });
    let resp_c = handle_json_line_with_config(&req_crit.to_string(), &cfg).unwrap();
    assert_eq!(resp_c["result"]["isError"], false);

    // MCP `render_pptx` exporting svg_dir + pdf_path from card.pptx
    let req_ren = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": "render_pptx",
            "arguments": {
                "input_path": "card.pptx",
                "svg_dir": "out-svg",
                "pdf_path": "out-ren.pdf"
            }
        }
    });
    let resp_r = handle_json_line_with_config(&req_ren.to_string(), &cfg).unwrap();
    assert_eq!(
        resp_r["result"]["isError"], false,
        "render_pptx failed: {resp_r}"
    );
    assert!(ws.join("out-ren.pdf").exists());

    // Sandbox escape rejection on build_figure pdf_path & svg_path
    let req_esc = json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "tools/call",
        "params": {
            "name": "build_figure",
            "arguments": {
                "figure": fig_json,
                "pdf_path": "../escape.pdf"
            }
        }
    });
    let resp_e = handle_json_line_with_config(&req_esc.to_string(), &cfg).unwrap();
    assert_eq!(resp_e["result"]["isError"], true);
    assert!(!td.join("escape.pdf").exists());

    let _ = fs::remove_dir_all(&td);
}

#[test]
fn connector_validation_and_patch_error_paths() {
    let mut fig = Figure {
        schema_version: "0.2.0".into(),
        id: "f".into(),
        title: "Errs".into(),
        locale: "zh-CN".into(),
        canvas: Canvas::card_default(),
        theme: Theme::default(),
        constraints: DeckConstraints::default(),
        background: None,
        pattern: None,
        layout: ContainerLayout::default(),
        nodes: vec![
            abs_box("a", 20.0, 20.0, 80.0, 40.0, "A"),
            abs_box("b", 180.0, 20.0, 80.0, 40.0, "B"),
        ],
        connectors: vec![
            make_conn(
                "dup",
                "a",
                AnchorSide::Right,
                "b",
                AnchorSide::Left,
                ConnectorRouting::Straight,
            ),
            make_conn(
                "dup",
                "a",
                AnchorSide::Bottom,
                "b",
                AnchorSide::Bottom,
                ConnectorRouting::Curved,
            ),
        ],
    };
    let bad_deck = fig.clone().into_deck();
    assert!(matches!(
        bad_deck.validate(),
        Err(IrError::DuplicateConnectorId { .. })
    ));

    fig.connectors.pop();
    let deck = fig.into_deck();
    assert!(deck.validate().is_ok());

    assert!(matches!(
        apply_patches(
            &deck,
            &[PatchOp::AdjustConnectorLabel {
                slide_id: "f".into(),
                connector_id: "missing".into(),
                label_t: 0.5,
                label_offset_pt: 12.0,
                label_bg: None,
            }]
        ),
        Err(PatchError::ConnectorNotFound { .. })
    ));
    assert!(matches!(
        apply_patches(
            &deck,
            &[PatchOp::AdjustConnectorLabel {
                slide_id: "f".into(),
                connector_id: "dup".into(),
                label_t: 5.0,
                label_offset_pt: 0.0,
                label_bg: None,
            }]
        ),
        Err(PatchError::InvalidValue(_))
    ));
    assert!(matches!(
        apply_patches(
            &deck,
            &[PatchOp::AdjustConnectorRouting {
                slide_id: "f".into(),
                connector_id: "missing".into(),
                routing: ConnectorRouting::Elbow,
                curve_offset_pt: Some(20.0),
                from_anchor: None,
                to_anchor: None,
            }]
        ),
        Err(PatchError::ConnectorNotFound { .. })
    ));
    assert!(matches!(
        apply_patches(
            &deck,
            &[PatchOp::ExpandCanvas {
                width_pt: Some(99_999.0),
                height_pt: None,
                shift_x_pt: 0.0,
                shift_y_pt: 0.0,
            }]
        ),
        Err(PatchError::InvalidValue(_))
    ));
}

#[test]
fn studio_visual_primitives_all_four_backends_and_validation() {
    let Some(mut cm) = mounted_measurer() else {
        return;
    };

    // Exercise all 5 curated ThemePresets.
    for preset in [
        ThemePreset::NatureAcademic,
        ThemePreset::SwissEditorial,
        ThemePreset::LinearObsidian,
        ThemePreset::BlueprintSpec,
        ThemePreset::WarmMonocle,
    ] {
        let mut t = Theme::from_preset(preset);
        t.preset = Some(preset);
        let mat = t.materialized();
        assert!(mat.background.parse_rgba().is_ok());
        assert!(mat.accent.parse_rgba().is_ok());
    }

    // Exercise radial fill, all 4 surface patterns, TableGridMode::None & Horizontal,
    // BoxStyle.borders, letter_spacing_pt, FontWeight::Black, smooth spline + confidence band +
    // horizontal bar + whisker error bars + ChartAnnotation across PNG, SVG, PDF, and PPTX.
    let radial_bg = Fill::Radial(RadialGradient {
        radial: RadialGradientSpec {
            cx: 0.25,
            cy: 0.2,
            radius: 0.85,
            stops: vec![
                GradientStop {
                    pos: 0.0,
                    color: HexColor::from("#1A2238"),
                },
                GradientStop {
                    pos: 1.0,
                    color: HexColor::from("#08090C"),
                },
            ],
        },
    });
    assert!(radial_bg.validate("bg").is_ok());

    let fig = Figure {
        schema_version: "0.2.0".into(),
        id: "studio-prims".into(),
        title: "Studio Visual Primitives".into(),
        locale: "en-US".into(),
        canvas: Canvas::from_dimensions(640.0, 440.0),
        theme: Theme::from_preset(ThemePreset::LinearObsidian),
        constraints: DeckConstraints {
            check_safe_margin: false,
            min_font_pt: 7.5,
            min_caption_font_pt: 7.0,
            density_target_range: [5.0, 98.0],
            ..Default::default()
        },
        background: Some(radial_bg),
        pattern: Some(SurfacePattern::DotGrid {
            spacing_pt: 20.0,
            radius_pt: 0.8,
            color: HexColor::from("#FFFFFF18"),
        }),
        layout: ContainerLayout::default(),
        nodes: vec![
            mk_abs_node(
                "hero",
                20.0,
                16.0,
                600.0,
                34.0,
                BoxStyle {
                    borders: Some(CellBorders {
                        top: Some(Stroke {
                            color: HexColor::from("#818CF8"),
                            width_pt: 2.0,
                            dashed: false,
                        }),
                        bottom: Some(Stroke {
                            color: HexColor::from("#38BDF8"),
                            width_pt: 1.0,
                            dashed: true,
                        }),
                        left: None,
                        right: None,
                    }),
                    ..Default::default()
                },
                NodeKind::Title {
                    text: "PRECISION VECTOR ENGINE".into(),
                    runs: vec![],
                    text_style: Some(TextStyleOverride {
                        size_pt: Some(22.0),
                        weight: Some(FontWeight::Black),
                        letter_spacing_pt: Some(1.4),
                        color: Some(HexColor::from("#F8FAFC")),
                        ..Default::default()
                    }),
                },
            ),
            mk_abs_node(
                "pat-line",
                20.0,
                60.0,
                140.0,
                60.0,
                BoxStyle {
                    fill: Some(Fill::Solid(HexColor::from("#141923"))),
                    pattern: Some(SurfacePattern::LineGrid {
                        spacing_pt: 12.0,
                        width_pt: 0.5,
                        color: HexColor::from("#FFFFFF22"),
                    }),
                    shadow: Some(Shadow {
                        offset_x_pt: 0.0,
                        offset_y_pt: 6.0,
                        blur_pt: 14.0,
                        color: HexColor::from("#00000060"),
                    }),
                    ..Default::default()
                },
                NodeKind::Decor {
                    role: DecorRole::Background,
                    shape: DecorShape::RoundRect,
                    label: None,
                    text_style: None,
                    svg_path: None,
                },
            ),
            mk_abs_node(
                "pat-cross",
                172.0,
                60.0,
                140.0,
                60.0,
                BoxStyle {
                    fill: Some(Fill::Solid(HexColor::from("#141923"))),
                    pattern: Some(SurfacePattern::CrossGrid {
                        spacing_pt: 16.0,
                        size_pt: 4.0,
                        width_pt: 0.5,
                        color: HexColor::from("#FFFFFF28"),
                    }),
                    ..Default::default()
                },
                NodeKind::Decor {
                    role: DecorRole::Background,
                    shape: DecorShape::Rect,
                    label: None,
                    text_style: None,
                    svg_path: None,
                },
            ),
            mk_abs_node(
                "pat-hatch",
                324.0,
                60.0,
                140.0,
                60.0,
                BoxStyle {
                    fill: Some(Fill::Solid(HexColor::from("#141923"))),
                    pattern: Some(SurfacePattern::DiagonalHatch {
                        spacing_pt: 8.0,
                        width_pt: 0.6,
                        color: HexColor::from("#818CF855"),
                    }),
                    custom_path: Some(CustomPath {
                        subpaths: vec![CustomSubpath {
                            fill: true,
                            stroke: false,
                            ops: vec![
                                PathOp::MoveTo { x: 0.0, y: 0.0 },
                                PathOp::LineTo { x: 1.0, y: 0.0 },
                                PathOp::LineTo { x: 1.0, y: 1.0 },
                                PathOp::LineTo { x: 0.0, y: 1.0 },
                                PathOp::Close,
                            ],
                        }],
                    }),
                    ..Default::default()
                },
                NodeKind::Decor {
                    role: DecorRole::Background,
                    shape: DecorShape::Rect,
                    label: None,
                    text_style: None,
                    svg_path: None,
                },
            ),
            mk_abs_node(
                "tbl-none",
                476.0,
                60.0,
                144.0,
                60.0,
                BoxStyle::default(),
                NodeKind::Table {
                    headers: vec!["K".into(), "V".into()],
                    rows: vec![vec![
                        TableCell::Text("A".into()),
                        TableCell::Text("1".into()),
                    ]],
                    columns: vec![],
                    header_fill: Some(HexColor::from("#00000000")),
                    zebra_fill: None,
                    border_color: None,
                    grid_lines: TableGridMode::None,
                    header_text_style: Some(TextStyleOverride {
                        size_pt: Some(8.5),
                        color: Some(HexColor::from("#94A3B8")),
                        ..Default::default()
                    }),
                    cell_text_style: Some(TextStyleOverride {
                        size_pt: Some(8.5),
                        color: Some(HexColor::from("#F8FAFC")),
                        ..Default::default()
                    }),
                    cell_padding: None,
                },
            ),
            mk_abs_node(
                "ch-hbar",
                20.0,
                136.0,
                290.0,
                140.0,
                BoxStyle::default(),
                NodeKind::ChartSlot {
                    title: "Ranked P99".into(),
                    chart_kind: ChartKind::HorizontalBar,
                    data_ref: "hb".into(),
                    data: Some(ChartData {
                        categories: vec!["A".into(), "B".into(), "C".into()],
                        series: vec![ChartSeries {
                            name: "P99".into(),
                            values: vec![0.84, 1.35, 2.40],
                            error_low: vec![0.75, 1.20, 2.10],
                            error_high: vec![0.93, 1.50, 2.70],
                            color: None,
                            dashed: false,
                        }],
                        minimal_axes: true,
                        bar_radius_pt: 2.5,
                        show_values: true,
                        ..Default::default()
                    }),
                    caption: None,
                    preview_svg: None,
                },
            ),
            mk_abs_node(
                "ch-spline",
                326.0,
                136.0,
                294.0,
                140.0,
                BoxStyle::default(),
                NodeKind::ChartSlot {
                    title: "Smooth Gradient Area".into(),
                    chart_kind: ChartKind::Area,
                    data_ref: "sp".into(),
                    data: Some(ChartData {
                        categories: vec!["T1".into(), "T2".into(), "T3".into(), "T4".into()],
                        series: vec![
                            ChartSeries {
                                name: "S1".into(),
                                values: vec![12.0, 24.0, 18.0, 32.0],
                                error_low: vec![10.0, 21.0, 15.0, 28.0],
                                error_high: vec![14.0, 27.0, 21.0, 36.0],
                                color: Some(HexColor::from("#38BDF8")),
                                dashed: false,
                            },
                            ChartSeries {
                                name: "S2".into(),
                                values: vec![8.0, 14.0, 11.0, 19.0],
                                color: Some(HexColor::from("#818CF8")),
                                dashed: true,
                                ..Default::default()
                            },
                        ],
                        smooth: true,
                        area_gradient: true,
                        minimal_axes: true,
                        direct_labels: true,
                        show_markers: Some(false),
                        y_min: Some(0.0),
                        y_max: Some(40.0),
                        annotations: vec![
                            ChartAnnotation::VerticalBand {
                                start_index: 2.0,
                                end_index: 3.0,
                                label: Some("Proj".into()),
                                color: Some(HexColor::from("#818CF822")),
                            },
                            ChartAnnotation::HorizontalLine {
                                value: 36.0,
                                label: Some("Cap".into()),
                                color: Some(HexColor::from("#F43F5E")),
                                dashed: true,
                            },
                        ],
                        ..Default::default()
                    }),
                    caption: None,
                    preview_svg: None,
                },
            ),
        ],
        connectors: vec![],
    };

    let deck = fig.into_deck();
    deck.validate().unwrap();
    let assets = AssetStore::new();
    let resolved = layout_deck(&deck, &mut cm).unwrap();
    let svg = export_slide_svg(
        &resolved.slides[0],
        &resolved.canvas,
        &resolved.theme,
        &mut cm,
        &assets,
        &SvgOptions::default(),
    );
    assert!(svg.contains("<radialGradient"));
    assert!(svg.contains("<pattern"));
    assert!(svg.contains("letter-spacing=\"1.4\""));
    let png = render_slide_png(
        &resolved.slides[0],
        &resolved.canvas,
        &resolved.theme,
        &mut cm,
        None,
        &RenderOptions {
            scale: 1.0,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
    #[cfg(feature = "pdf")]
    {
        let (pdf, _) = export_slide_pdf_bytes(
            &resolved.slides[0],
            &resolved.canvas,
            &resolved.theme,
            &resolved.title,
            &mut cm,
            &assets,
            &PdfOptions::default(),
        )
        .unwrap();
        assert!(pdf.starts_with(b"%PDF-"));
    }
    let (pptx, _) =
        export_pptx_to_bytes_with_assets(&resolved, &assets, &ExportOptions::default()).unwrap();
    let vrep = validate_pptx_bytes(&pptx).unwrap();
    assert!(vrep.valid, "PPTX errors: {:?}", vrep.errors);

    // Validation rejects out-of-range pattern spacing & letter spacing.
    let mut bad = deck.clone();
    bad.slides[0].pattern = Some(SurfacePattern::DotGrid {
        spacing_pt: 0.5,
        radius_pt: 1.0,
        color: HexColor::from("#FFFFFF"),
    });
    assert!(bad.validate().is_err());
    let mut bad2 = deck;
    if let NodeKind::Title { text_style, .. } = &mut bad2.slides[0].nodes[0].kind {
        text_style.as_mut().unwrap().letter_spacing_pt = Some(999.0);
    }
    assert!(bad2.validate().is_err());
}
