use rust_pptx::critique::{CritiqueReport, IssueDetail, critique_resolved};
use rust_pptx::export_pdf::{PdfOptions, export_deck_pdf_bytes};
use rust_pptx::export_svg::{SvgOptions, export_slide_svg};
use rust_pptx::ir::{
    Anchor, AnchorSide, ArrowHead, BoxStyle, BulletItem, BulletMarker, Canvas, ChartData,
    ChartKind, ChartSeries, Connector, ConnectorEndpoint, ConnectorRouting, ContainerLayout,
    CustomPath, CustomSubpath, Deck, DeckConstraints, DeckMeta, DecorRole, DecorShape, Dim, Edges,
    Fill, FontWeight, GradientSpec, GradientStop, HexColor, LayoutMode, LineSpacingMode,
    LinearGradient, Node, NodeConstraints, NodeKind, PathOp, Placement, RadialGradient,
    RadialGradientSpec, Shadow, Slide, Stroke, SurfacePattern, TextRole, TextRun, TextStyle,
    TextStyleOverride, TextWrap, Theme,
};
use rust_pptx::layout::{LayoutOptions, layout_deck, layout_deck_with_assets};
use rust_pptx::measure::{CosmicMeasurer, FontConfig, TextMeasurer};
use rust_pptx::pipeline::{LoopOptions, run_pipeline};
use rust_pptx::render_png::{RenderOptions, render_slide_png};
use rust_pptx::security::{
    ZipBudget, read_file_bounded, reject_xml_dtd_and_check_depth, validate_hyperlink_url,
    validate_zip_entry_name,
};
use rust_pptx::templates::build_template;
use serde_json::json;
use std::fs;
use std::path::PathBuf;

fn system_measurer() -> Option<CosmicMeasurer> {
    let require = std::env::var("RUST_PPTX_REQUIRE_FONTS").is_ok();
    let cfg = FontConfig {
        font_dirs: Vec::new(),
        allow_system_fonts: true,
        locale: "zh-CN".to_string(),
        ..Default::default()
    };
    match CosmicMeasurer::new(cfg) {
        Ok(m) => Some(m),
        Err(e) if require => panic!("RUST_PPTX_REQUIRE_FONTS=1 set, failed to load fonts: {e}"),
        Err(_) => None,
    }
}

fn abs_node(id: &str, x: f32, y: f32, w: f32, h: f32, kind: NodeKind) -> Node {
    Node {
        id: id.to_string(),
        placement: Placement::Absolute {
            anchor: Anchor::Slide,
            x_pt: x,
            y_pt: y,
        },
        width: Dim::Pt(w),
        height: Dim::Pt(h),
        flex_grow: 0.0,
        flex_shrink: 1.0,
        margin: Default::default(),
        z_index: 0,
        style: BoxStyle::default(),
        constraints: NodeConstraints::default(),
        kind,
    }
}

#[test]
fn templates_full_param_overrides_and_validation_errors() {
    let econ = build_template(
        "economist_spread",
        &json!({
            "kicker": "SPECIAL BRIEFING",
            "title": "AI Infrastructure CapEx Trajectory",
            "subtitle": "2024–2028 hyperscaler spend vs. power grid limits",
            "chart_title": "Quarterly GPU Demand (GW)",
            "categories": ["25Q1", "25Q2", "25Q3", "25Q4", "26Q1", "26Q2"],
            "series": [
                { "name": "Demand", "values": [12.0, 18.0, 25.0, 34.0, 44.0, 56.0], "color": "#C83E2B" },
                { "name": "Grid Cap", "values": [20.0, 24.0, 28.0, 33.0, 39.0, 46.0], "dashed": true, "color": "#1B4965" }
            ],
            "forecast_start": 3.5,
            "forecast_end": 5.0,
            "forecast_label": "2026 Forecast",
            "ceiling_value": 40.0,
            "ceiling_label": "Grid Threshold (40 GW)",
            "bar_title": "Regional Share (%)",
            "bar_categories": ["US", "CN", "EU", "JP"],
            "bar_values": [52.0, 24.0, 15.0, 9.0],
            "table_headers": ["Region", "2025", "2026E"],
            "table_rows": [["North America", "14 GW", "28 GW"], ["Asia-Pacific", "8 GW", "15 GW"]],
            "callout_title": "Key Finding",
            "callout_body": "Grid interconnection queues now exceed transformer lead times by 18 months.",
            "source": "Source: Internal Telemetry Bench"
        }),
    )
    .expect("economist_spread with full param overrides");
    assert_eq!(econ.slides.len(), 1);

    let kpi = build_template(
        "linear_kpi_card",
        &json!({
            "title": "Cluster Live Telemetry",
            "subtitle": "B200 NVL72 Global Fleet",
            "badge": "LIVE · 99.99%",
            "metrics": [
                { "label": "QPS", "value": "46.8k", "delta": "+154%" },
                { "label": "TTFT", "value": "19.8ms", "delta": "-42%" },
                { "label": "COST", "value": "$0.58", "delta": "-59%" }
            ]
        }),
    )
    .expect("linear_kpi_card custom params");
    assert_eq!(kpi.slides.len(), 1);

    let nat = build_template(
        "nature_multipanel",
        &json!({
            "title": "Fig. 2 | Scaling laws of FP4 quantization",
            "panel_a_title": "a  Throughput Scaling",
            "panel_b_title": "b  Accuracy Parity",
            "caption": "All experiments averaged over 5 seeds."
        }),
    )
    .expect("nature_multipanel custom params");
    assert_eq!(nat.slides.len(), 1);

    let bau = build_template(
        "bauhaus_poster",
        &json!({
            "kicker": "RUST SYSTEMS SYMPOSIUM",
            "title": "FORM FOLLOWS METRICS",
            "subtitle": "Deterministic Vector Typography",
            "date": "2026.10",
            "venue": "ZURICH · ETH"
        }),
    )
    .expect("bauhaus_poster custom params");
    assert_eq!(bau.slides.len(), 1);

    let cad = build_template(
        "cad_redline_spec",
        &json!({
            "top_left": "SPEC-042 · NAVIGATION SHELL",
            "top_right": "REV 4.2 · 16px GRID",
            "window_title": "Control Plane Console",
            "kpis": [
                { "label": "P50", "value": "11.2ms" },
                { "label": "P99", "value": "38.4ms" },
                { "label": "ERR", "value": "0.01%" }
            ],
            "stream_title": "Ingress RPS (k)",
            "stream_values": [14.0, 19.0, 22.0, 28.0, 31.0, 35.0],
            "drawing_no": "DWG-2026-042",
            "spec_subtitle": "Redline Tolerance ±0.5pt",
            "table_headers": ["Event", "Latency", "Status"],
            "table_rows": [["GET /health", "4ms", "200 OK"]]
        }),
    )
    .expect("cad_redline_spec custom params");
    assert_eq!(cad.slides.len(), 1);

    assert!(build_template("nonexistent_tpl", &json!({})).is_err());
    assert!(build_template("economist_spread", &json!("not-an-object")).is_err());
    assert!(build_template("economist_spread", &json!({ "bar_values": ["bad"] })).is_err());
    assert!(build_template("economist_spread", &json!({ "bar_categories": [123] })).is_err());
}

#[test]
fn critique_label_overlap_horizontal_overflow_connectors_and_pipeline_auto_patch() {
    let Some(mut meas) = system_measurer() else {
        return;
    };

    let mut n_a = abs_node(
        "box-a",
        60.0,
        80.0,
        120.0,
        56.0,
        NodeKind::Body {
            text: "Node A".into(),
            runs: Vec::new(),
            text_style: None,
            role: Default::default(),
        },
    );
    n_a.style.fill = Some(Fill::Solid(HexColor::from("#DBEAFE")));

    let mut n_b = abs_node(
        "box-b",
        380.0,
        80.0,
        120.0,
        56.0,
        NodeKind::Body {
            text: "Node B".into(),
            runs: Vec::new(),
            text_style: None,
            role: Default::default(),
        },
    );
    n_b.style.fill = Some(Fill::Solid(HexColor::from("#DCFCE7")));

    let mut n_mid = abs_node(
        "box-mid",
        235.0,
        85.0,
        90.0,
        44.0,
        NodeKind::Body {
            text: "Mid".into(),
            runs: Vec::new(),
            text_style: None,
            role: Default::default(),
        },
    );
    n_mid.style.fill = Some(Fill::Solid(HexColor::from("#FEF3C7")));

    let n_horiz = abs_node(
        "horiz-overflow",
        60.0,
        320.0,
        110.0,
        36.0,
        NodeKind::Body {
            text: "SuperLongUnwrappedHorizontalOverflowHeaderTextThatExceedsBoxWidth".into(),
            runs: Vec::new(),
            text_style: Some(TextStyleOverride {
                size_pt: Some(14.0),
                wrap: Some(TextWrap::None),
                ..Default::default()
            }),
            role: Default::default(),
        },
    );

    let c_collide_1 = Connector {
        id: "c-hit-1".into(),
        from: ConnectorEndpoint {
            node: "box-a".into(),
            anchor: AnchorSide::TopRight,
            offset_pt: [0.0, 0.0],
        },
        to: ConnectorEndpoint {
            node: "box-b".into(),
            anchor: AnchorSide::TopLeft,
            offset_pt: [0.0, 0.0],
        },
        routing: ConnectorRouting::Straight,
        bend_pt: 18.0,
        corner_radius_pt: 6.0,
        color: Some(HexColor::from("#1D4ED8")),
        width_pt: 1.5,
        dashed: false,
        start_arrow: ArrowHead::None,
        end_arrow: ArrowHead::Stealth,
        label: Some("Colliding Label Alpha".into()),
        label_pos: 0.5,
        label_offset_pt: 0.0,
        label_style: None,
        label_bg: Some(HexColor::from("#FFFFFF")),
        z_index: 2,
    };
    let c_collide_2 = Connector {
        id: "c-hit-2".into(),
        from: ConnectorEndpoint {
            node: "box-a".into(),
            anchor: AnchorSide::TopRight,
            offset_pt: [0.0, 2.0],
        },
        to: ConnectorEndpoint {
            node: "box-b".into(),
            anchor: AnchorSide::TopLeft,
            offset_pt: [0.0, 2.0],
        },
        routing: ConnectorRouting::Straight,
        bend_pt: 16.0,
        corner_radius_pt: 6.0,
        color: Some(HexColor::from("#DC2626")),
        width_pt: 1.5,
        dashed: true,
        start_arrow: ArrowHead::Dot,
        end_arrow: ArrowHead::Diamond,
        label: Some("Colliding Label Beta".into()),
        label_pos: 0.5,
        label_offset_pt: 0.0,
        label_style: None,
        label_bg: None,
        z_index: 2,
    };
    let c_curved_same = Connector {
        id: "c-curve".into(),
        from: ConnectorEndpoint {
            node: "box-a".into(),
            anchor: AnchorSide::Top,
            offset_pt: [0.0, 0.0],
        },
        to: ConnectorEndpoint {
            node: "box-b".into(),
            anchor: AnchorSide::Top,
            offset_pt: [0.0, 0.0],
        },
        routing: ConnectorRouting::Curved,
        bend_pt: 0.0,
        corner_radius_pt: 6.0,
        color: None,
        width_pt: 1.2,
        dashed: false,
        start_arrow: ArrowHead::None,
        end_arrow: ArrowHead::Stealth,
        label: None,
        label_pos: 0.5,
        label_offset_pt: 0.0,
        label_style: None,
        label_bg: None,
        z_index: 1,
    };
    let c_zero = Connector {
        id: "c-zero".into(),
        from: ConnectorEndpoint {
            node: "box-a".into(),
            anchor: AnchorSide::Center,
            offset_pt: [0.0, 0.0],
        },
        to: ConnectorEndpoint {
            node: "box-a".into(),
            anchor: AnchorSide::Center,
            offset_pt: [0.0, 0.0],
        },
        routing: ConnectorRouting::Straight,
        bend_pt: 0.0,
        corner_radius_pt: 0.0,
        color: None,
        width_pt: 1.0,
        dashed: false,
        start_arrow: ArrowHead::None,
        end_arrow: ArrowHead::None,
        label: None,
        label_pos: 0.5,
        label_offset_pt: 0.0,
        label_style: None,
        label_bg: None,
        z_index: 1,
    };

    let deck = Deck {
        schema_version: "1.0.0".into(),
        meta: DeckMeta::default(),
        canvas: Canvas::default(),
        theme: Theme::default(),
        constraints: DeckConstraints {
            check_safe_margin: false,
            ..DeckConstraints::default()
        },
        line_spacing_mode: LineSpacingMode::ExactPt,
        slides: vec![Slide {
            id: "crit-s1".into(),
            title: Some("Critique Matrix".into()),
            background: Some(Fill::Solid(HexColor::from("#FFFFFF"))),
            pattern: None,
            safe_margin: None,
            layout_name: None,
            layout: ContainerLayout::default(),
            nodes: vec![n_a, n_b, n_mid, n_horiz],
            connectors: vec![c_collide_1, c_collide_2, c_curved_same, c_zero],
            notes: None,
            footer: None,
            show_slide_number: false,
            transition: None,
            hidden: false,
        }],
    };

    let mut assets = rust_pptx::assets::AssetStore::new();
    let resolved =
        layout_deck_with_assets(&deck, &mut meas, &mut assets, &LayoutOptions::default()).unwrap();
    let rep: CritiqueReport = critique_resolved(&deck.constraints, &resolved);
    let has_node_lbl_overlap = rep.issues.iter().any(|i| {
        matches!(
            &i.detail,
            IssueDetail::LabelOverlap { other_kind, .. } if other_kind == "node"
        )
    });
    let has_lbl_lbl_overlap = rep.issues.iter().any(|i| {
        matches!(
            &i.detail,
            IssueDetail::LabelOverlap { other_kind, .. } if other_kind == "label"
        )
    });
    let has_horiz_overflow = rep
        .issues
        .iter()
        .any(|i| matches!(&i.detail, IssueDetail::TextOverflow { .. }));
    assert!(
        has_node_lbl_overlap,
        "expected LABEL_OVERLAP(node), got: {:?}",
        rep.issues
    );
    assert!(
        has_lbl_lbl_overlap,
        "expected LABEL_OVERLAP(label), got: {:?}",
        rep.issues
    );
    assert!(
        has_horiz_overflow,
        "expected horizontal TEXT_OVERFLOW, got: {:?}",
        rep.issues
    );

    let popts = LoopOptions {
        auto_patch: true,
        max_iters: 4,
        ..LoopOptions::default()
    };
    let pres = run_pipeline(deck, &mut meas, &popts).unwrap();
    assert!(pres.iterations >= 1);
}

#[test]
fn renderers_browser_phone_frames_custom_path_quantize_and_measurer_aliases() {
    let Some(mut meas) = system_measurer() else {
        return;
    };

    for (latin, ea) in [
        ("Georgia", "STSong"),
        ("Consolas", "Microsoft YaHei"),
        ("Segoe UI", "PingFang SC"),
        ("UnknownFontXyz", "SimSun"),
    ] {
        let th = Theme {
            latin_font: latin.into(),
            ea_font: ea.into(),
            ..Theme::default()
        };
        let ts = TextStyle {
            size_pt: 12.0,
            weight: FontWeight::Regular,
            ..TextStyle::default()
        };
        let (buf, rl, re) = meas.build_shaped_buffer("Hello 世界 123", &ts, &th, Some(200.0), 1.0);
        assert!(!rl.is_empty() && !re.is_empty());
        assert!(buf.layout_runs().count() >= 1);
    }

    let bad_dir = CosmicMeasurer::new(FontConfig {
        font_dirs: vec![PathBuf::from("__definitely_nonexistent_font_dir_12345__")],
        allow_system_fonts: false,
        ..Default::default()
    });
    assert!(bad_dir.is_err());
    let no_fonts = CosmicMeasurer::new(FontConfig {
        font_dirs: Vec::new(),
        allow_system_fonts: false,
        ..Default::default()
    });
    assert!(no_fonts.is_err());

    let mut browser = abs_node(
        "big-browser",
        36.0,
        40.0,
        300.0,
        180.0,
        NodeKind::Decor {
            role: DecorRole::Accent,
            shape: DecorShape::BrowserFrame,
            label: Some("Web Console".into()),
            text_style: None,
            svg_path: None,
        },
    );
    browser.style.fill = Some(Fill::Solid(HexColor::from("#FFFFFF")));
    browser.style.stroke = Some(Stroke {
        color: HexColor::from("#CBD5E1"),
        width_pt: 1.0,
        dashed: false,
    });

    let mut phone = abs_node(
        "big-phone",
        370.0,
        40.0,
        120.0,
        220.0,
        NodeKind::Decor {
            role: DecorRole::Accent,
            shape: DecorShape::PhoneFrame,
            label: Some("Mobile".into()),
            text_style: None,
            svg_path: None,
        },
    );
    phone.style.fill = Some(Fill::Solid(HexColor::from("#F8FAFC")));
    phone.style.stroke = Some(Stroke {
        color: HexColor::from("#334155"),
        width_pt: 1.5,
        dashed: false,
    });

    let mut custom = abs_node(
        "custom-vec",
        530.0,
        40.0,
        220.0,
        180.0,
        NodeKind::Decor {
            role: DecorRole::Accent,
            shape: DecorShape::Rect,
            label: None,
            text_style: None,
            svg_path: None,
        },
    );
    custom.style.custom_path = Some(CustomPath {
        subpaths: vec![CustomSubpath {
            fill: true,
            stroke: true,
            ops: vec![
                PathOp::MoveTo { x: 0.1, y: 0.1 },
                PathOp::LineTo { x: 0.9, y: 0.15 },
                PathOp::QuadTo {
                    cx: 0.95,
                    cy: 0.55,
                    x: 0.8,
                    y: 0.9,
                },
                PathOp::CubicTo {
                    c1x: 0.6,
                    c1y: 0.98,
                    c2x: 0.25,
                    c2y: 0.95,
                    x: 0.1,
                    y: 0.75,
                },
                PathOp::Close,
            ],
        }],
    });
    custom.style.fill = Some(Fill::Gradient(LinearGradient {
        gradient: GradientSpec {
            angle_deg: 35.0,
            stops: vec![
                GradientStop {
                    pos: 0.0,
                    color: HexColor::from("#38BDF8"),
                },
                GradientStop {
                    pos: 0.5,
                    color: HexColor::from("#818CF8"),
                },
                GradientStop {
                    pos: 1.0,
                    color: HexColor::from("#F472B6"),
                },
            ],
        },
    }));
    custom.style.pattern = Some(SurfacePattern::DotGrid {
        spacing_pt: 12.0,
        radius_pt: 1.0,
        color: HexColor::from("#FFFFFF66"),
    });
    custom.style.stroke = Some(Stroke {
        color: HexColor::from("#1E3A8A"),
        width_pt: 1.5,
        dashed: true,
    });
    custom.style.shadow = Some(Shadow {
        offset_x_pt: 3.0,
        offset_y_pt: 4.0,
        blur_pt: 6.0,
        color: HexColor::from("#0F172A44"),
    });
    custom.style.flip_h = true;

    let mut dark_chart = abs_node(
        "dark-area",
        36.0,
        280.0,
        440.0,
        210.0,
        NodeKind::ChartSlot {
            title: "Dark Gradient Area".into(),
            chart_kind: ChartKind::Area,
            data_ref: String::new(),
            data: Some(ChartData {
                categories: vec!["Q1".into(), "Q2".into(), "Q3".into(), "Q4".into()],
                series: vec![ChartSeries {
                    name: "Load".into(),
                    values: vec![12.0, 28.0, 35.0, 49.0],
                    color: Some(HexColor::from("#38BDF8")),
                    ..Default::default()
                }],
                area_gradient: true,
                show_legend: true,
                ..ChartData::default()
            }),
            caption: Some("Telemetry caption".into()),
            preview_svg: None,
        },
    );
    dark_chart.style.fill = Some(Fill::Solid(HexColor::from("#0F172A")));

    let deck = Deck {
        schema_version: "1.0.0".into(),
        meta: DeckMeta::default(),
        canvas: Canvas::default(),
        theme: Theme::default(),
        constraints: DeckConstraints::default(),
        line_spacing_mode: LineSpacingMode::ExactPt,
        slides: vec![Slide {
            id: "frames-s1".into(),
            title: Some("Frames + CustomPath".into()),
            background: Some(Fill::Gradient(LinearGradient {
                gradient: GradientSpec {
                    angle_deg: 135.0,
                    stops: vec![
                        GradientStop {
                            pos: 0.0,
                            color: HexColor::from("#F8FAFC"),
                        },
                        GradientStop {
                            pos: 1.0,
                            color: HexColor::from("#E0F2FE"),
                        },
                    ],
                },
            })),
            pattern: None,
            safe_margin: None,
            layout_name: None,
            layout: ContainerLayout {
                mode: LayoutMode::Column,
                ..Default::default()
            },
            nodes: vec![browser, phone, custom, dark_chart],
            connectors: Vec::new(),
            notes: None,
            footer: None,
            show_slide_number: false,
            transition: None,
            hidden: false,
        }],
    };

    let mut assets = rust_pptx::assets::AssetStore::new();
    let resolved =
        layout_deck_with_assets(&deck, &mut meas, &mut assets, &LayoutOptions::default()).unwrap();
    let rep = critique_resolved(&deck.constraints, &resolved);
    let slide_issues: Vec<_> = rep.issues.iter().collect();

    let png = render_slide_png(
        &resolved.slides[0],
        &resolved.canvas,
        &resolved.theme,
        &mut meas,
        Some(&slide_issues),
        &RenderOptions {
            scale: 1.0,
            draw_safe_margin: true,
            draw_critique_overlay: true,
            quantize_png: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(png.starts_with(b"\x89PNG"));

    let svg1 = export_slide_svg(
        &resolved.slides[0],
        &resolved.canvas,
        &resolved.theme,
        &mut meas,
        &assets,
        &SvgOptions {
            text_to_path: false,
            embed_images: true,
            ..Default::default()
        },
    );
    assert!(svg1.contains("<svg") && svg1.contains("Web Console"));
    let svg2 = export_slide_svg(
        &resolved.slides[0],
        &resolved.canvas,
        &resolved.theme,
        &mut meas,
        &assets,
        &SvgOptions {
            text_to_path: true,
            embed_images: true,
            ..Default::default()
        },
    );
    assert!(svg2.contains("<path"));

    let (pdf1, _) = export_deck_pdf_bytes(
        &resolved,
        &mut meas,
        &assets,
        &PdfOptions {
            outlined_text: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(pdf1.starts_with(b"%PDF-"));
    let (pdf2, _) = export_deck_pdf_bytes(
        &resolved,
        &mut meas,
        &assets,
        &PdfOptions {
            outlined_text: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(pdf2.starts_with(b"%PDF-"));
}

#[test]
fn security_hardening_rejections_exhaustive() {
    for bad in [
        "",
        "   ",
        "javascript:alert(1)",
        "JAVASCRIPT:void(0)",
        "vbscript:msgbox(1)",
        "data:text/html,<script>",
        "file:///etc/passwd",
        "ftp://example.com/a",
    ] {
        assert!(
            validate_hyperlink_url(bad).is_err(),
            "expected hyperlink rejection for '{bad}'"
        );
    }
    for ok in [
        "https://example.com/path?a=1&b=2",
        "http://example.org",
        "mailto:user@example.com",
        "#slide-2",
    ] {
        assert!(
            validate_hyperlink_url(ok).is_ok(),
            "expected valid hyperlink for '{ok}'"
        );
    }

    for bad in [
        "",
        "/etc/passwd",
        "../evil.xml",
        "a/../b",
        "C:\\win.ini",
        "a\0b",
    ] {
        assert!(
            validate_zip_entry_name(bad).is_err(),
            "expected ZIP entry rejection for '{bad}'"
        );
    }

    assert!(reject_xml_dtd_and_check_depth("<!DOCTYPE foo><a/>", "test.xml").is_err());
    assert!(reject_xml_dtd_and_check_depth("<!ENTITY xxe 'boom'><a/>", "test.xml").is_err());
    let deep = "<a>".repeat(300) + &"</a>".repeat(300);
    assert!(reject_xml_dtd_and_check_depth(&deep, "deep.xml").is_err());

    let mut budget = ZipBudget {
        bytes_read: 0,
        max_total: 100,
    };
    assert!(budget.consume(60).is_ok());
    assert!(budget.consume(60).is_err());

    let tmp = std::env::temp_dir().join(format!("rust-pptx-sec-{}.bin", std::process::id()));
    fs::write(&tmp, vec![0u8; 512]).unwrap();
    assert!(read_file_bounded(&tmp, 128).is_err());
    assert_eq!(read_file_bounded(&tmp, 1024).unwrap().len(), 512);
    let _ = fs::remove_file(&tmp);

    // OPC target resolution edge cases (absolute `/`, `..` escapes, fragments, empty, root-only).
    assert_eq!(
        rust_pptx::security::resolve_opc_target("ppt/slides/slide1.xml", "/ppt/media/img1.png")
            .unwrap(),
        "ppt/media/img1.png"
    );
    assert_eq!(
        rust_pptx::security::resolve_opc_target("ppt/slides/slide1.xml", "#256").unwrap(),
        "ppt/slides/slide1.xml"
    );
    assert_eq!(
        rust_pptx::security::resolve_opc_target("ppt/slides/slide1.xml", "slide2.xml#256").unwrap(),
        "ppt/slides/slide2.xml"
    );
    for bad_target in [
        "",
        "/",
        "/ppt/../secret.xml",
        "../../../etc/passwd",
        "..\\evil.xml",
        "a\0b",
    ] {
        assert!(
            rust_pptx::security::resolve_opc_target("ppt/slides/slide1.xml", bad_target).is_err(),
            "expected OPC target rejection for '{bad_target}'"
        );
    }
    assert_eq!(
        rust_pptx::security::owner_part_for_rels("_rels/.rels").as_deref(),
        Some("")
    );
    assert_eq!(
        rust_pptx::security::owner_part_for_rels("ppt/slides/_rels/slide1.xml.rels").as_deref(),
        Some("ppt/slides/slide1.xml")
    );
    assert!(rust_pptx::security::owner_part_for_rels("not_a_rels.xml").is_none());
    assert!(validate_zip_entry_name("ppt/CON.xml").is_err());

    // ZIP entry scanning & bounded read rejections (duplicate case-insensitive, directory entry, entry too large).
    let make_zip = |entries: &[(&str, &[u8])]| -> Vec<u8> {
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default();
            for (name, data) in entries {
                if name.ends_with('/') {
                    zw.add_directory(*name, opts).unwrap();
                } else {
                    zw.start_file(*name, opts).unwrap();
                    std::io::Write::write_all(&mut zw, data).unwrap();
                }
            }
            zw.finish().unwrap();
        }
        buf.into_inner()
    };
    let dup_zip = make_zip(&[("ppt/a.xml", b"<a/>"), ("ppt/A.xml", b"<a/>")]);
    let mut dup_ar = zip::ZipArchive::new(std::io::Cursor::new(dup_zip)).unwrap();
    assert!(rust_pptx::security::scan_archive_names(&mut dup_ar).is_err());

    let ok_zip = make_zip(&[("ppt/", b""), ("ppt/big.bin", &[b'x'; 256])]);
    let mut ok_ar = zip::ZipArchive::new(std::io::Cursor::new(ok_zip)).unwrap();
    let names = rust_pptx::security::scan_archive_names(&mut ok_ar).unwrap();
    assert_eq!(names, vec!["ppt/big.bin"]);
    let mut b2 = ZipBudget {
        bytes_read: 0,
        max_total: 1024,
    };
    assert!(
        rust_pptx::security::read_zip_entry_bounded(&mut ok_ar, "ppt/big.bin", 64, &mut b2)
            .is_err()
    );
}

#[test]
fn patch_gradient_radial_halo_floor_height_and_measurer_aliases() {
    let Some(mut meas) = system_measurer() else {
        return;
    };

    // Exercise all font alias groups + empty text/runs/bullets early-return paths in `measure.rs`.
    for (latin, ea) in [
        ("Arial Black", "DengXian"),
        ("Times New Roman", "STZhongsong"),
        ("Cascadia Code", "PingFang SC"),
        ("Calibri", "SimSun"),
    ] {
        let th = Theme {
            latin_font: latin.into(),
            ea_font: ea.into(),
            ..Theme::default()
        };
        let ts = TextStyle {
            size_pt: 12.0,
            ..TextStyle::default()
        };
        let m_empty = meas.measure_text("", &ts, &th, Some(100.0), false, None);
        assert_eq!(m_empty.line_count, 0);
        let m_runs = meas.measure_runs(
            &[TextRun {
                text: String::new(),
                ..Default::default()
            }],
            &ts,
            &th,
            Some(100.0),
            false,
            None,
        );
        assert_eq!(m_runs.line_count, 0);
        let (bm, bhs) = rust_pptx::measure::measure_bullet_list(
            &mut meas,
            &[],
            BulletMarker::Disc,
            4.0,
            12.0,
            &ts,
            &th,
            Some(200.0),
            false,
            None,
        );
        assert_eq!(bm.line_count, 0);
        assert!(bhs.is_empty());
        let _ = meas.measure_text("Hello 世界 2026", &ts, &th, Some(120.0), true, None);
    }

    // Exercise `patch.rs`:
    // 1) Connector label overlap over `Fill::Gradient` and `Fill::Radial` slide backgrounds.
    // 2) `TEXT_OVERFLOW` when font is already at min_pt floor -> unlocked fixed-height expansion
    //    AND locked child inside unlocked fixed-height ancestor card expansion.
    // 3) `PatchOp::ScaleFontSize` + `PatchSet` default schema_version deserialization across all text roles.
    let ps_from_json: rust_pptx::patch::PatchSet = serde_json::from_str(r#"{"ops":[]}"#).unwrap();
    assert!(!ps_from_json.version.is_empty());

    for (bg_idx, bg) in [
        Fill::Gradient(LinearGradient {
            gradient: GradientSpec {
                angle_deg: 135.0,
                stops: vec![
                    GradientStop {
                        pos: 0.0,
                        color: HexColor::from("#F8FAFC"),
                    },
                    GradientStop {
                        pos: 1.0,
                        color: HexColor::from("#E2E8F0"),
                    },
                ],
            },
        }),
        Fill::Radial(RadialGradient {
            radial: RadialGradientSpec {
                cx: 0.5,
                cy: 0.5,
                radius: 0.8,
                stops: vec![
                    GradientStop {
                        pos: 0.0,
                        color: HexColor::from("#FFFFFF"),
                    },
                    GradientStop {
                        pos: 1.0,
                        color: HexColor::from("#CBD5E1"),
                    },
                ],
            },
        }),
    ]
    .into_iter()
    .enumerate()
    {
        let mut a = abs_node(
            "a",
            80.0,
            120.0,
            120.0,
            60.0,
            NodeKind::Body {
                text: "Source".into(),
                runs: Vec::new(),
                role: TextRole::CardTitle,
                text_style: None,
            },
        );
        a.style.fill = Some(Fill::Solid(HexColor::from("#EFF6FF")));
        let mut b = abs_node(
            "b",
            360.0,
            120.0,
            120.0,
            60.0,
            NodeKind::Body {
                text: "Target".into(),
                runs: Vec::new(),
                role: TextRole::Caption,
                text_style: None,
            },
        );
        b.style.fill = Some(Fill::Solid(HexColor::from("#EFF6FF")));
        let mut c_block = abs_node(
            "blocker",
            220.0,
            125.0,
            110.0,
            50.0,
            NodeKind::Decor {
                role: DecorRole::Accent,
                shape: DecorShape::RoundRect,
                label: Some("Mid".into()),
                text_style: None,
                svg_path: None,
            },
        );
        c_block.style.fill = Some(Fill::Solid(HexColor::from("#DBEAFE")));

        // Fixed-height node already at min_pt (12pt) that overflows vertically -> triggers SetHeight.
        let mut floor_box = abs_node(
            "floor-overflow",
            40.0,
            240.0,
            180.0,
            24.0,
            NodeKind::Body {
                text: "Long paragraph already at minimum body font size so auto-patch must expand its unlocked fixed height instead of shrinking font.".into(),
                runs: Vec::new(),
                role: TextRole::Body,
                text_style: Some(TextStyleOverride {
                    size_pt: Some(12.0),
                    ..Default::default()
                }),
            },
        );
        floor_box.constraints.min_font_pt = Some(12.0);

        // Locked child inside an unlocked fixed-height ancestor container -> triggers ancestor SetHeight.
        let inner_locked = Node {
            id: "locked-child".into(),
            placement: Placement::Flow,
            width: Dim::Pct(100.0),
            height: Dim::Auto,
            flex_grow: 0.0,
            flex_shrink: 0.0,
            margin: Edges::default(),
            z_index: 0,
            style: BoxStyle::default(),
            constraints: NodeConstraints {
                min_font_pt: Some(12.0),
                lock_size: true,
                ..Default::default()
            },
            kind: NodeKind::Body {
                text: "Overflowing child at minimum font size inside a fixed-height unlocked parent card so ancestor expansion runs.".into(),
                runs: Vec::new(),
                role: TextRole::Footnote,
                text_style: Some(TextStyleOverride {
                    size_pt: Some(12.0),
                    ..Default::default()
                }),
            },
        };
        let ancestor_card = abs_node(
            "anc-card",
            260.0,
            240.0,
            200.0,
            30.0,
            NodeKind::Container {
                layout: ContainerLayout::default(),
                children: vec![inner_locked],
            },
        );

        let mut deck = Deck {
            schema_version: "1.0.0".into(),
            meta: DeckMeta::default(),
            canvas: Canvas::default(),
            theme: Theme::default(),
            constraints: DeckConstraints::default(),
            line_spacing_mode: LineSpacingMode::ExactPt,
            slides: vec![Slide {
                id: format!("s-bg-{bg_idx}"),
                title: None,
                background: Some(bg),
                pattern: None,
                safe_margin: None,
                layout_name: None,
                layout: ContainerLayout::default(),
                nodes: vec![
                    abs_node(
                        "t",
                        40.0,
                        36.0,
                        400.0,
                        44.0,
                        NodeKind::Title {
                            text: "Patch Branch Coverage".into(),
                            runs: Vec::new(),
                            text_style: None,
                        },
                    ),
                    abs_node(
                        "sub",
                        40.0,
                        82.0,
                        400.0,
                        28.0,
                        NodeKind::Subtitle {
                            text: "Subtitle role".into(),
                            runs: Vec::new(),
                            text_style: None,
                        },
                    ),
                    abs_node(
                        "bl",
                        500.0,
                        240.0,
                        220.0,
                        90.0,
                        NodeKind::BulletList {
                            items: vec![BulletItem::Text("Item 1".into())],
                            marker: BulletMarker::Disc,
                            item_gap_pt: 4.0,
                            indent_pt: 12.0,
                            text_style: None,
                        },
                    ),
                    a,
                    b,
                    c_block,
                    floor_box,
                    ancestor_card,
                ],
                connectors: vec![Connector {
                    id: "c1".into(),
                    from: ConnectorEndpoint {
                        node: "a".into(),
                        anchor: AnchorSide::Right,
                        offset_pt: [0.0, 0.0],
                    },
                    to: ConnectorEndpoint {
                        node: "b".into(),
                        anchor: AnchorSide::Left,
                        offset_pt: [0.0, 0.0],
                    },
                    routing: ConnectorRouting::Straight,
                    bend_pt: 0.0,
                    corner_radius_pt: 0.0,
                    color: Some(HexColor::from("#2563EB")),
                    width_pt: 1.5,
                    dashed: false,
                    start_arrow: ArrowHead::None,
                    end_arrow: ArrowHead::Arrow,
                    label: Some("Colliding Label".into()),
                    label_pos: 0.5,
                    label_offset_pt: 0.0,
                    label_bg: None,
                    label_style: None,
                    z_index: 5,
                }],
                notes: None,
                footer: None,
                show_slide_number: false,
                transition: None,
                hidden: false,
            }],
        };

        let resolved = layout_deck(&deck, &mut meas).unwrap();
        let report = critique_resolved(&deck.constraints, &resolved);
        let proposed = rust_pptx::patch::suggest_patches(&deck, &resolved, &report);
        assert!(
            !proposed.is_empty(),
            "expected auto-patches for floor overflow + label overlap"
        );
        if let Ok(patched) = rust_pptx::patch::apply_patches(&deck, &proposed) {
            deck = patched;
        }

        // Direct `ScaleFontSize` over Title, Subtitle, Body(CardTitle/Caption/Footnote), BulletList, Decor.
        let mut scale_ops = Vec::new();
        for nid in ["t", "sub", "a", "b", "bl", "blocker"] {
            scale_ops.push(rust_pptx::patch::PatchOp::ScaleFontSize {
                slide_id: format!("s-bg-{bg_idx}"),
                node_id: nid.into(),
                factor: 0.9,
                min_pt: 8.0,
            });
        }
        let _ = rust_pptx::patch::apply_patches(&deck, &scale_ops).unwrap();
    }
}

#[test]
fn mcp_figure_fix_and_multiformat_rich_assets_ir_helpers_coverage() {
    use rust_pptx::ir::{
        CellBorders, ImageFit, RichBulletItem, RichTableCell, TableCell, TableGridMode,
    };
    use rust_pptx::mcp::{McpConfig, handle_json_line_with_config};

    let Some(mut meas) = system_measurer() else {
        return;
    };

    let td = std::env::temp_dir().join(format!("rust-pptx-cov-final-{}", std::process::id()));
    let _ = fs::create_dir_all(&td);
    let svg_path = td.join("mini.svg");
    fs::write(
        &svg_path,
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="80" height="60" viewBox="0 0 80 60"><rect width="80" height="60" fill="#2563EB"/><circle cx="40" cy="30" r="18" fill="#F8FAFC"/></svg>"##,
    )
    .unwrap();

    // 1. Exercise `ir.rs` public convenience helpers & `Fill` edge cases.
    let empty_grad = Fill::Gradient(LinearGradient {
        gradient: GradientSpec {
            angle_deg: 90.0,
            stops: Vec::new(),
        },
    });
    assert!(empty_grad.as_solid().is_none());
    assert_eq!(empty_grad.representative_rgba().r, 255);
    assert!(empty_grad.validate("g").is_err());
    let solid_f = Fill::Solid(HexColor::from("#112233"));
    assert!(solid_f.as_solid().is_some());

    // 2. Render rich bullets (inline runs), ChartSlot preview_svg, Image with custom_path clip,
    //    Image with missing asset (placeholder box), and Table cell with dashed CellBorders
    //    across ALL 3 backends (PNG, SVG, PDF)!
    let mut clipped_img = abs_node(
        "img-clip",
        36.0,
        240.0,
        140.0,
        90.0,
        NodeKind::Image {
            src: "mini.svg".into(),
            fit: ImageFit::Cover,
            alt: Some("Clipped SVG".into()),
            crop: None,
        },
    );
    clipped_img.style.custom_path = Some(CustomPath {
        subpaths: vec![CustomSubpath {
            fill: true,
            stroke: true,
            ops: vec![
                PathOp::MoveTo { x: 0.5, y: 0.0 },
                PathOp::LineTo { x: 1.0, y: 0.5 },
                PathOp::LineTo { x: 0.5, y: 1.0 },
                PathOp::LineTo { x: 0.0, y: 0.5 },
                PathOp::Close,
            ],
        }],
    });

    let rich_tbl = abs_node(
        "tbl-dashed",
        200.0,
        240.0,
        260.0,
        100.0,
        NodeKind::Table {
            columns: Vec::new(),
            headers: vec!["Metric".into(), "Value".into()],
            rows: vec![vec![
                TableCell::Rich(RichTableCell {
                    text: "Latency".into(),
                    col_span: 1,
                    row_span: 1,
                    ..Default::default()
                }),
                TableCell::Text("12ms".into()),
            ]],
            header_fill: None,
            header_text_style: None,
            cell_text_style: None,
            zebra_fill: None,
            border_color: None,
            cell_padding: Some(Edges::uniform(4.0)),
            grid_lines: TableGridMode::Horizontal,
        },
    );

    let deck = Deck {
        schema_version: "1.0.0".into(),
        meta: DeckMeta::default(),
        canvas: Canvas::widescreen_16_9(),
        theme: Theme::default(),
        constraints: DeckConstraints::default(),
        line_spacing_mode: LineSpacingMode::ExactPt,
        slides: vec![Slide {
            id: "s-rich".into(),
            title: Some("Rich Assets".into()),
            background: None,
            pattern: None,
            safe_margin: None,
            layout_name: None,
            layout: ContainerLayout::default(),
            nodes: vec![
                abs_node(
                    "bl-rich",
                    36.0,
                    36.0,
                    420.0,
                    120.0,
                    NodeKind::BulletList {
                        items: vec![BulletItem::Rich(RichBulletItem {
                            text: String::new(),
                            runs: vec![
                                TextRun {
                                    text: "Bold ".into(),
                                    bold: Some(true),
                                    ..Default::default()
                                },
                                TextRun {
                                    text: "Inline Run".into(),
                                    italic: Some(true),
                                    color: Some(HexColor::from("#2563EB")),
                                    ..Default::default()
                                },
                            ],
                            level: 0,
                            marker: Some(BulletMarker::Check),
                        })],
                        marker: BulletMarker::Disc,
                        item_gap_pt: 4.0,
                        indent_pt: 14.0,
                        text_style: None,
                    },
                ),
                abs_node(
                    "ch-prev",
                    490.0,
                    36.0,
                    220.0,
                    160.0,
                    NodeKind::ChartSlot {
                        title: "SVG Preview Chart".into(),
                        chart_kind: ChartKind::Bar,
                        data_ref: "ext".into(),
                        data: None,
                        caption: Some("Preview caption".into()),
                        preview_svg: Some("mini.svg".into()),
                    },
                ),
                clipped_img,
                rich_tbl,
            ],
            connectors: Vec::new(),
            notes: None,
            footer: None,
            show_slide_number: false,
            transition: None,
            hidden: false,
        }],
    };
    let _ = deck.safe_rect_for(&deck.slides[0]);
    let _ = deck.background_for(&deck.slides[0]);
    let _ = deck.canvas.resolved_rect();
    let _ = deck.canvas.safe_rect();
    assert!(!deck.slides[0].nodes[0].is_background_decor());

    let mut assets = rust_pptx::assets::AssetStore::new();
    let lopts = LayoutOptions {
        base_dir: td.clone(),
        asset_root: Some(td.clone()),
    };
    let mut resolved = layout_deck_with_assets(&deck, &mut meas, &mut assets, &lopts).unwrap();
    // Attach per-cell dashed `CellBorders` (as parsed from PowerPoint `<a:tcPr>`) to exercise dashed table borders.
    let dashed_border = Some(Stroke {
        color: HexColor::from("#64748B"),
        width_pt: 1.0,
        dashed: true,
    });
    for n in &mut resolved.slides[0].nodes {
        if let rust_pptx::layout::ResolvedContent::Table { rows, .. } = &mut n.content {
            rows[0][0].borders = Some(CellBorders {
                top: dashed_border.clone(),
                bottom: dashed_border.clone(),
                left: dashed_border.clone(),
                right: dashed_border.clone(),
            });
        }
    }

    // Render with loaded assets (hits preview_svg, custom_path clip, rich bullet runs, dashed table borders).
    let mut cache = std::collections::HashMap::new();
    let pm = rust_pptx::render_png::render_slide_pixmap(
        &resolved.slides[0],
        &resolved.canvas,
        &resolved.theme,
        &mut meas,
        &assets,
        &mut cache,
        None,
        &RenderOptions::default(),
    )
    .unwrap();
    assert!(pm.width() > 0);
    let svg = export_slide_svg(
        &resolved.slides[0],
        &resolved.canvas,
        &resolved.theme,
        &mut meas,
        &assets,
        &SvgOptions::default(),
    );
    assert!(svg.contains("<svg"));
    let (pdf, _) =
        export_deck_pdf_bytes(&resolved, &mut meas, &assets, &PdfOptions::default()).unwrap();
    assert!(pdf.starts_with(b"%PDF-"));

    // Also render with an EMPTY AssetStore to hit missing-asset placeholder rectangles in PNG, SVG, and PDF!
    let empty_assets = rust_pptx::assets::AssetStore::new();
    let mut cache2 = std::collections::HashMap::new();
    let _ = rust_pptx::render_png::render_slide_pixmap(
        &resolved.slides[0],
        &resolved.canvas,
        &resolved.theme,
        &mut meas,
        &empty_assets,
        &mut cache2,
        None,
        &RenderOptions::default(),
    )
    .unwrap();
    let _ = export_slide_svg(
        &resolved.slides[0],
        &resolved.canvas,
        &resolved.theme,
        &mut meas,
        &empty_assets,
        &SvgOptions::default(),
    );
    let _ =
        export_deck_pdf_bytes(&resolved, &mut meas, &empty_assets, &PdfOptions::default()).unwrap();

    // 3. Exercise MCP `build_figure` (4 outputs + quantized PNG), `critique_figure`,
    //    `critique_deck` on `.pptx`, `fix_pptx` with `min_font_pt` + `min_caption_font_pt`,
    //    and `load_deck_arg` error branches.
    let cfg = McpConfig {
        fonts: FontConfig {
            allow_system_fonts: true,
            ..Default::default()
        },
        workspace_root: Some(td.clone()),
        max_line_bytes: 1024 * 1024,
    }
    .canonicalized()
    .unwrap();

    let fig_json = json!({
        "schema_version": "1.0.0",
        "id": "fig-cov",
        "canvas": { "width_pt": 480.0, "height_pt": 280.0 },
        "nodes": [{
            "id": "ft",
            "placement": { "mode": "absolute", "x_pt": 24.0, "y_pt": 24.0 },
            "width": { "pt": 400.0 },
            "height": { "pt": 40.0 },
            "kind": { "type": "title", "text": "MCP Figure 4-Out" }
        }]
    });
    let fig_pptx = td.join("fig.pptx");
    let r_fig = handle_json_line_with_config(
        &json!({
            "jsonrpc": "2.0",
            "id": 301,
            "method": "tools/call",
            "params": {
                "name": "build_figure",
                "arguments": {
                    "figure": fig_json,
                    "svg_path": td.join("fig.svg"),
                    "png_path": td.join("fig.png"),
                    "pdf_path": td.join("fig.pdf"),
                    "pptx_path": fig_pptx,
                    "quantize_png": true,
                    "auto_patch": true,
                    "system_fonts": true
                }
            }
        })
        .to_string(),
        &cfg,
    )
    .unwrap();
    assert_eq!(
        r_fig["result"]["isError"], false,
        "build_figure failed: {r_fig}"
    );
    assert!(
        td.join("fig.svg").exists() && td.join("fig.png").exists() && td.join("fig.pdf").exists()
    );

    let r_cf = handle_json_line_with_config(
        &json!({
            "jsonrpc": "2.0",
            "id": 302,
            "method": "tools/call",
            "params": {
                "name": "critique_figure",
                "arguments": { "figure": fig_json }
            }
        })
        .to_string(),
        &cfg,
    )
    .unwrap();
    assert_eq!(
        r_cf["result"]["isError"], false,
        "critique_figure failed: {r_cf}"
    );

    let r_cd_pptx = handle_json_line_with_config(
        &json!({
            "jsonrpc": "2.0",
            "id": 303,
            "method": "tools/call",
            "params": {
                "name": "critique_deck",
                "arguments": { "input_path": fig_pptx }
            }
        })
        .to_string(),
        &cfg,
    )
    .unwrap();
    assert_eq!(
        r_cd_pptx["result"]["isError"], false,
        "critique_deck pptx failed: {r_cd_pptx}"
    );

    let r_fix = handle_json_line_with_config(
        &json!({
            "jsonrpc": "2.0",
            "id": 304,
            "method": "tools/call",
            "params": {
                "name": "fix_pptx",
                "arguments": {
                    "input_path": fig_pptx,
                    "output_path": td.join("fig-fixed.pptx"),
                    "min_font_pt": 10.0,
                    "min_caption_font_pt": 8.0
                }
            }
        })
        .to_string(),
        &cfg,
    )
    .unwrap();
    assert_eq!(
        r_fix["result"]["isError"], false,
        "fix_pptx failed: {r_fix}"
    );

    // Also hit `load_deck_arg` error when neither `figure` nor `input_path` is provided.
    let r_err = handle_json_line_with_config(
        &json!({
            "jsonrpc": "2.0",
            "id": 305,
            "method": "tools/call",
            "params": { "name": "critique_figure", "arguments": {} }
        })
        .to_string(),
        &cfg,
    )
    .unwrap();
    assert_eq!(r_err["result"]["isError"], true);

    let _ = fs::remove_dir_all(&td);
}
