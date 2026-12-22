mod common;

use rust_pptx::assets::AssetStore;
use rust_pptx::critique::{critique_json_schema, figure_json_schema, layout_ir_json_schema};
use rust_pptx::export_pptx::{ExportOptions, export_pptx_to_bytes_with_assets};
use rust_pptx::layout::LayoutOptions;
use rust_pptx::mcp::{McpConfig, handle_json_line_with_config};
use rust_pptx::measure::{CosmicMeasurer, FontConfig};
use rust_pptx::ooxml_edit::pptx_edit_plan_json_schema;
use rust_pptx::ooxml_ops::validate_pptx_bytes;
use rust_pptx::pipeline::{LoopOptions, run_pipeline_with_assets};
use rust_pptx::templates::{TemplateError, build_template, list_templates};
use serde_json::{Value, json};
use std::fs;
use std::io::{Cursor, Read};
use std::path::PathBuf;
use std::process::Command;
use zip::ZipArchive;

fn normalize_lf(s: &str) -> String {
    s.replace("\r\n", "\n").trim_end().to_string()
}

fn mounted_measurer() -> Option<CosmicMeasurer> {
    let dirs = common::discover_test_font_paths();
    if dirs.is_empty() {
        return None;
    }
    CosmicMeasurer::new(FontConfig {
        font_dirs: dirs,
        allow_system_fonts: false,
        locale: "en-US".into(),
        ..Default::default()
    })
    .ok()
}

#[test]
fn committed_json_schemas_match_generated_schemas_zero_drift() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("schemas");
    let expected = [
        (
            "layout-ir.schema.json",
            serde_json::to_string_pretty(&layout_ir_json_schema()).unwrap(),
        ),
        (
            "figure.schema.json",
            serde_json::to_string_pretty(&figure_json_schema()).unwrap(),
        ),
        (
            "critique-report.schema.json",
            serde_json::to_string_pretty(&critique_json_schema()).unwrap(),
        ),
        (
            "pptx-edit-plan.schema.json",
            serde_json::to_string_pretty(&pptx_edit_plan_json_schema()).unwrap(),
        ),
    ];
    for (file, generated) in expected {
        let on_disk = fs::read_to_string(root.join(file))
            .unwrap_or_else(|e| panic!("missing schemas/{file}: {e}"));
        assert_eq!(
            normalize_lf(&on_disk),
            normalize_lf(&generated),
            "schemas/{file} is out of date — run `rust-pptx schema --out-dir schemas`"
        );
    }
}

#[test]
fn studio_templates_list_and_error_handling() {
    let list = list_templates();
    assert_eq!(list.len(), 5);
    let ids: Vec<&str> = list.iter().map(|t| t.id).collect();
    assert!(ids.contains(&"economist_spread"));
    assert!(ids.contains(&"linear_kpi_card"));
    assert!(ids.contains(&"nature_multipanel"));
    assert!(ids.contains(&"bauhaus_poster"));
    assert!(ids.contains(&"cad_redline_spec"));
    for t in &list {
        assert!(!t.parameters.is_empty());
        assert!(t.example_params.is_object());
        // Example params must parse cleanly into a valid Deck.
        let deck = build_template(t.id, &t.example_params)
            .unwrap_or_else(|e| panic!("template {} example_params failed: {e}", t.id));
        deck.validate()
            .unwrap_or_else(|e| panic!("template {} validation failed: {e}", t.id));
    }

    assert!(matches!(
        build_template("does_not_exist", &json!({})),
        Err(TemplateError::UnknownTemplate(_))
    ));
    assert!(matches!(
        build_template("economist_spread", &json!("not-an-object")),
        Err(TemplateError::InvalidParams(_))
    ));
}

#[test]
fn pptx_visual_parity_patterns_smooth_errbars_annotations_and_templates() {
    let Some(mut meas) = mounted_measurer() else {
        return;
    };

    // 1. Verify economist_spread exports smooth curves, error bars, horizontal bar axis orientation,
    //    forecast VerticalBand overlay, and HorizontalLine ceiling overlay in valid PPTX.
    let econ = build_template(
        "economist_spread",
        &json!({
            "title": "Inference Spend Overtakes Training",
            "callout_metric": "3.4x",
            "callout_label": "inference share",
            "callout_body": "Production agent loops now dominate enterprise token consumption.",
            "bar_categories": ["US-East", "EU-West", "APAC", "Other"],
            "bar_values": [52, 29, 24, 11],
            "table_headers": ["Metric", "2025", "2030E"],
            "table_rows": [["PUE", "1.38", "1.14"], ["Liquid", "18%", "64%"]]
        }),
    )
    .unwrap();
    let mut assets = AssetStore::new();
    let res = run_pipeline_with_assets(
        econ,
        &mut meas,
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
        "issues: {:?}",
        res.report.issues
    );
    assert!(
        res.report.missing_glyphs.is_empty(),
        "missing glyphs: {:?}",
        res.report.missing_glyphs
    );

    let (pptx_bytes, _) =
        export_pptx_to_bytes_with_assets(&res.resolved, &assets, &ExportOptions::default())
            .unwrap();
    let val = validate_pptx_bytes(&pptx_bytes).unwrap();
    assert!(val.valid, "economist PPTX invalid: {:?}", val.errors);

    let mut zip = ZipArchive::new(Cursor::new(&pptx_bytes)).unwrap();
    let mut slide1 = String::new();
    zip.by_name("ppt/slides/slide1.xml")
        .unwrap()
        .read_to_string(&mut slide1)
        .unwrap();
    assert!(
        slide1.contains("hero-chart-ann-band-"),
        "missing forecast band overlay in PPTX"
    );
    assert!(
        slide1.contains("hero-chart-ann-line-"),
        "missing ceiling threshold line overlay in PPTX"
    );

    let mut chart1 = String::new();
    zip.by_name("ppt/charts/chart1.xml")
        .unwrap()
        .read_to_string(&mut chart1)
        .unwrap();
    assert!(
        chart1.contains("<c:smooth val=\"1\"/>"),
        "missing smooth spline flag in chart1.xml"
    );
    assert!(
        chart1.contains("<a:prstDash val=\"dash\"/>"),
        "missing dashed line style in chart1.xml"
    );
    assert!(
        chart1.contains("<c:errBars>"),
        "missing custom error bars in chart1.xml"
    );

    assert!(
        chart1.contains("<c:manualLayout>"),
        "missing plotArea manualLayout aligning PowerPoint chart with annotation overlays"
    );
    assert!(
        chart1.contains("<c:txPr>"),
        "missing theme-aware chart text properties"
    );

    let mut chart2 = String::new();
    zip.by_name("ppt/charts/chart2.xml")
        .unwrap()
        .read_to_string(&mut chart2)
        .unwrap();
    assert!(
        chart2.contains("<c:barDir val=\"bar\"/>"),
        "expected horizontal barDir=bar"
    );
    assert!(
        chart2.contains("<c:orientation val=\"maxMin\"/>"),
        "expected reversed category axis on HorizontalBar"
    );
    assert!(
        chart2.contains("<c:dPt>"),
        "expected per-bar editorial emphasis dPt on single-series HorizontalBar"
    );
    assert!(
        chart2.contains("<c:dLblPos val=\"outEnd\"/>"),
        "expected outEnd data labels on HorizontalBar"
    );

    // 2. Verify SurfacePattern exports native `<a:pattFill>` on slide background & nodes.
    for (tpl_id, expected_prst) in [
        ("bauhaus_poster", "ltUpDiag"),
        ("linear_kpi_card", "pct5"),
        ("cad_redline_spec", "lgGrid"),
    ] {
        let deck = build_template(tpl_id, &json!({})).unwrap();
        let mut a2 = AssetStore::new();
        let r2 = run_pipeline_with_assets(
            deck,
            &mut meas,
            &mut a2,
            &LayoutOptions::default(),
            &LoopOptions {
                auto_patch: true,
                max_iters: 6,
                stop_on_zero_errors: false,
            },
        )
        .unwrap();
        assert_eq!(
            r2.report.summary.error_count, 0,
            "{tpl_id} errors: {:?}",
            r2.report.issues
        );
        let (bytes, _) =
            export_pptx_to_bytes_with_assets(&r2.resolved, &a2, &ExportOptions::default()).unwrap();
        let v2 = validate_pptx_bytes(&bytes).unwrap();
        assert!(v2.valid, "{tpl_id} PPTX invalid: {:?}", v2.errors);
        let mut z2 = ZipArchive::new(Cursor::new(&bytes)).unwrap();
        let mut s1 = String::new();
        z2.by_name("ppt/slides/slide1.xml")
            .unwrap()
            .read_to_string(&mut s1)
            .unwrap();
        assert!(
            s1.contains(&format!("<a:pattFill prst=\"{expected_prst}\">")),
            "{tpl_id} missing <a:pattFill prst=\"{expected_prst}\"> in slide1.xml"
        );
    }
}

#[test]
fn cli_and_mcp_template_tools_end_to_end() {
    let font_paths = common::discover_test_font_paths();
    if font_paths.is_empty() {
        return;
    }
    let td = std::env::temp_dir().join(format!("rust-pptx-tpl-{}", std::process::id()));
    let _ = fs::remove_dir_all(&td);
    fs::create_dir_all(&td).unwrap();

    // 1. CLI `template list --json`
    let list_out = Command::new(env!("CARGO_BIN_EXE_rust-pptx"))
        .args(["template", "list", "--json"])
        .output()
        .unwrap();
    assert!(list_out.status.success());
    let listed: Value = serde_json::from_slice(&list_out.stdout).unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 5);

    // 2. CLI `template build linear_kpi_card --params ...` -> SVG + PNG + PDF + PPTX
    let params_path = td.join("params.json");
    fs::write(
        &params_path,
        serde_json::to_string_pretty(&json!({
            "title": "CI Template Smoke Benchmark",
            "kpis": [
                { "label": "BUILD", "value": "110", "unit": " ms", "sub": "4 native formats" },
                { "label": "SIZE", "value": "7.5", "unit": " MiB", "sub": "Single Rust binary" },
                { "label": "ERRORS", "value": "0", "unit": "", "sub": "Deterministic critique" }
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rust-pptx"));
    cmd.args(["template", "build", "linear_kpi_card", "--params"])
        .arg(&params_path)
        .args(["--auto-patch", "--fail-on-critique"]);
    for fp in &font_paths {
        cmd.arg("--font-dir").arg(fp);
    }
    cmd.arg("--svg")
        .arg(td.join("tpl.svg"))
        .arg("--png")
        .arg(td.join("tpl.png"))
        .arg("--pdf")
        .arg(td.join("tpl.pdf"))
        .arg("--pptx")
        .arg(td.join("tpl.pptx"));
    let st = cmd.status().unwrap();
    assert!(st.success(), "CLI template build failed");
    assert!(td.join("tpl.svg").exists());
    assert!(td.join("tpl.png").exists());
    assert!(td.join("tpl.pdf").exists());
    assert!(td.join("tpl.pptx").exists());

    // 3. MCP `list_templates` + `build_from_template`
    let mut cfg = McpConfig::new(FontConfig {
        font_dirs: font_paths,
        allow_system_fonts: false,
        locale: "en-US".into(),
        ..Default::default()
    });
    cfg.workspace_root = Some(td.clone());
    let req_list = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": "list_templates", "arguments": {} }
    });
    let resp_list = handle_json_line_with_config(&req_list.to_string(), &cfg).unwrap();
    assert_eq!(resp_list["result"]["isError"], false);
    let txt = resp_list["result"]["content"][0]["text"].as_str().unwrap();
    let parsed: Value = serde_json::from_str(txt).unwrap();
    assert_eq!(parsed["templates"].as_array().unwrap().len(), 5);

    let req_build = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "build_from_template",
            "arguments": {
                "template": "nature_multipanel",
                "params": { "panel_a_title": "MCP Generated Multi-Panel Architecture" },
                "svg_path": "mcp_tpl.svg",
                "png_path": "mcp_tpl.png",
                "pdf_path": "mcp_tpl.pdf",
                "pptx_path": "mcp_tpl.pptx"
            }
        }
    });
    let resp_build = handle_json_line_with_config(&req_build.to_string(), &cfg).unwrap();
    assert_eq!(resp_build["result"]["isError"], false, "resp={resp_build}");
    assert!(td.join("mcp_tpl.svg").exists());
    assert!(td.join("mcp_tpl.png").exists());
    assert!(td.join("mcp_tpl.pdf").exists());
    assert!(td.join("mcp_tpl.pptx").exists());

    let _ = fs::remove_dir_all(&td);
}
