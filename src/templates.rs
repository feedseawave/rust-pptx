//! Built-in parameterized Studio Templates (`economist_spread`, `nature_multipanel`,
//! `linear_kpi_card`, `bauhaus_poster`, `cad_redline_spec`) so CLI users and AI agents
//! can produce publication-grade PPTX, SVG, PNG, and PDF outputs from concise data JSON
//! without authoring 250+ lines of raw absolute coordinates from scratch.

use crate::ir::{
    ChartAnnotation, ChartData, ChartSeries, Deck, HexColor, Node, NodeKind, TableCell,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;

const TPL_ECONOMIST: &str = include_str!("templates_data/economist_spread.json");
const TPL_NATURE: &str = include_str!("templates_data/nature_multipanel.json");
const TPL_LINEAR: &str = include_str!("templates_data/linear_kpi_card.json");
const TPL_BAUHAUS: &str = include_str!("templates_data/bauhaus_poster.json");
const TPL_CAD: &str = include_str!("templates_data/cad_redline_spec.json");

#[derive(Debug, Error)]
pub enum TemplateError {
    #[error(
        "unknown template '{0}' (available: economist_spread, nature_multipanel, linear_kpi_card, bauhaus_poster, cad_redline_spec)"
    )]
    UnknownTemplate(String),
    #[error("invalid template parameters: {0}")]
    InvalidParams(String),
    #[error("failed to parse built-in template '{0}': {1}")]
    InternalParse(String, String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TemplateParamDoc {
    pub key: &'static str,
    pub kind: &'static str,
    pub description: &'static str,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TemplateInfo {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub canvas_pt: [u32; 2],
    pub parameters: Vec<TemplateParamDoc>,
    pub example_params: Value,
}

/// Return metadata, parameter docs, and example payloads for all 5 built-in Studio Templates.
pub fn list_templates() -> Vec<TemplateInfo> {
    vec![
        TemplateInfo {
            id: "economist_spread",
            name: "Economist / FT Editorial Whitepaper Spread",
            description: "Warm archival editorial briefing spread with vermilion slug bar, Georgia serif headline, smooth forecast-band line chart + ceiling threshold, crimson pull-quote, horizontal bar chart, and Booktabs 3-line summary table.",
            canvas_pt: [760, 484],
            parameters: vec![
                TemplateParamDoc {
                    key: "kicker",
                    kind: "string",
                    description: "Uppercase top-left crimson section kicker.",
                },
                TemplateParamDoc {
                    key: "folio",
                    kind: "string",
                    description: "Top-right issue/date/page folio string.",
                },
                TemplateParamDoc {
                    key: "title",
                    kind: "string",
                    description: "Main Georgia Bold serif headline.",
                },
                TemplateParamDoc {
                    key: "subtitle",
                    kind: "string",
                    description: "Italic deck subtitle beneath the headline.",
                },
                TemplateParamDoc {
                    key: "chart_title",
                    kind: "string",
                    description: "Primary left-panel line chart title.",
                },
                TemplateParamDoc {
                    key: "y_axis_label",
                    kind: "string",
                    description: "Top-left Tufte Y-axis unit label.",
                },
                TemplateParamDoc {
                    key: "x_axis_label",
                    kind: "string",
                    description: "Centered X-axis label.",
                },
                TemplateParamDoc {
                    key: "categories",
                    kind: "string[]",
                    description: "X-axis category ticks for the primary line chart.",
                },
                TemplateParamDoc {
                    key: "series",
                    kind: "ChartSeries[]",
                    description: "Line series array (`{name, values, color?, dashed?, error_low?, error_high?}`).",
                },
                TemplateParamDoc {
                    key: "forecast_start",
                    kind: "number",
                    description: "0-based start index for shaded vertical forecast band.",
                },
                TemplateParamDoc {
                    key: "forecast_end",
                    kind: "number",
                    description: "0-based end index for shaded vertical forecast band.",
                },
                TemplateParamDoc {
                    key: "forecast_label",
                    kind: "string",
                    description: "Label centered at top of forecast band.",
                },
                TemplateParamDoc {
                    key: "ceiling_value",
                    kind: "number",
                    description: "Y-value for horizontal dashed threshold rule.",
                },
                TemplateParamDoc {
                    key: "ceiling_label",
                    kind: "string",
                    description: "Label above horizontal threshold rule.",
                },
                TemplateParamDoc {
                    key: "callout_metric",
                    kind: "string",
                    description: "Big crimson pull-quote hero number (e.g. `2.8×`).",
                },
                TemplateParamDoc {
                    key: "callout_label",
                    kind: "string",
                    description: "Short bold label next to pull-quote metric.",
                },
                TemplateParamDoc {
                    key: "callout_body",
                    kind: "string",
                    description: "Italic editorial takeaway paragraph beneath pull-quote.",
                },
                TemplateParamDoc {
                    key: "bar_title",
                    kind: "string",
                    description: "Right-column horizontal bar chart title.",
                },
                TemplateParamDoc {
                    key: "bar_categories",
                    kind: "string[]",
                    description: "Horizontal bar labels.",
                },
                TemplateParamDoc {
                    key: "bar_values",
                    kind: "number[]",
                    description: "Horizontal bar numeric values.",
                },
                TemplateParamDoc {
                    key: "table_headers",
                    kind: "string[]",
                    description: "Bottom-right Booktabs table column headers.",
                },
                TemplateParamDoc {
                    key: "table_rows",
                    kind: "string[][]",
                    description: "Bottom-right Booktabs table rows.",
                },
                TemplateParamDoc {
                    key: "source",
                    kind: "string",
                    description: "Bottom archival source & methodology footnote.",
                },
                TemplateParamDoc {
                    key: "node_overrides",
                    kind: "Record<string, string>",
                    description: "Optional raw `node_id -> text` overrides.",
                },
            ],
            example_params: json!({
                "kicker": "SPECIAL BRIEFING · CLOUD ECONOMICS",
                "title": "Inference Spend Overtakes Training Budgets",
                "subtitle": "Global enterprise LLM API expenditure by workload class ($B / yr, 2023–2029E)",
                "callout_metric": "3.4×",
                "callout_label": "inference share",
                "callout_body": "Production agent loops now account for 74% of frontier token volume across Fortune 500 deployments.",
                "bar_categories": ["US-East", "EU-West", "APAC", "Other"],
                "bar_values": [52, 29, 24, 11],
                "source": "Sources: Internal Telemetry Benchmark 2026; public quarterly disclosures."
            }),
        },
        TemplateInfo {
            id: "linear_kpi_card",
            name: "Linear / Stripe Dark Telemetry Card",
            description: "Dark obsidian benchmark card with radial ambient glow, architectural dot grid, 3 top KPI tiles, horizontal latency bar chart, and Booktabs telemetry matrix.",
            canvas_pt: [640, 416],
            parameters: vec![
                TemplateParamDoc {
                    key: "kicker",
                    kind: "string",
                    description: "Top-left monospace metadata kicker.",
                },
                TemplateParamDoc {
                    key: "badge",
                    kind: "string",
                    description: "Top-right hardware/config badge.",
                },
                TemplateParamDoc {
                    key: "title",
                    kind: "string",
                    description: "Main bold card title.",
                },
                TemplateParamDoc {
                    key: "kpis",
                    kind: "{label, value, unit?, sub?}[]",
                    description: "Up to 3 top KPI tiles.",
                },
                TemplateParamDoc {
                    key: "chart_title",
                    kind: "string",
                    description: "Bottom-left horizontal bar chart title.",
                },
                TemplateParamDoc {
                    key: "chart_categories",
                    kind: "string[]",
                    description: "Engine/variant labels for horizontal bar chart.",
                },
                TemplateParamDoc {
                    key: "chart_values",
                    kind: "number[]",
                    description: "Numeric metric values for horizontal bar chart.",
                },
                TemplateParamDoc {
                    key: "table_title",
                    kind: "string",
                    description: "Bottom-right telemetry matrix heading.",
                },
                TemplateParamDoc {
                    key: "table_headers",
                    kind: "string[]",
                    description: "Telemetry matrix column headers.",
                },
                TemplateParamDoc {
                    key: "table_rows",
                    kind: "string[][]",
                    description: "Telemetry matrix rows.",
                },
                TemplateParamDoc {
                    key: "footer",
                    kind: "string",
                    description: "Bottom benchmark methodology line.",
                },
                TemplateParamDoc {
                    key: "node_overrides",
                    kind: "Record<string, string>",
                    description: "Optional raw `node_id -> text` overrides.",
                },
            ],
            example_params: json!({
                "title": "Rust Layout Engine End-to-End Benchmark",
                "kpis": [
                    { "label": "MEDIAN BUILD", "value": "101", "unit": " ms", "sub": "4 formats: PPTX+SVG+PNG+PDF" },
                    { "label": "BINARY SIZE", "value": "7.5", "unit": " MiB", "sub": "Zero Python / LibreOffice" },
                    { "label": "AUTO-PATCH", "value": "16.8", "unit": " ms", "sub": "7 layout errors -> 0" }
                ],
                "chart_title": "4-Format Compile Latency (ms · lower is better)",
                "chart_categories": ["rust-pptx", "Playwright", "LibreOffice"],
                "chart_values": [141, 1850, 4600]
            }),
        },
        TemplateInfo {
            id: "nature_multipanel",
            name: "Nature / NeurIPS Multi-Panel Scientific Figure",
            description: "Publication-ready 3-panel scientific figure combining a top architecture flow diagram (a), smooth scaling curves with ±1σ confidence ribbons (b), grouped benchmark bars with error whiskers (c), and a serif journal caption.",
            canvas_pt: [620, 420],
            parameters: vec![
                TemplateParamDoc {
                    key: "panel_a_title",
                    kind: "string",
                    description: "Heading for top architecture panel (a).",
                },
                TemplateParamDoc {
                    key: "panel_b_title",
                    kind: "string",
                    description: "Title for bottom-left scaling curve chart (b).",
                },
                TemplateParamDoc {
                    key: "panel_c_title",
                    kind: "string",
                    description: "Title for bottom-right grouped bar chart (c).",
                },
                TemplateParamDoc {
                    key: "b_categories",
                    kind: "string[]",
                    description: "X-axis categories for panel (b).",
                },
                TemplateParamDoc {
                    key: "b_series",
                    kind: "ChartSeries[]",
                    description: "Series for panel (b) (`{name, values, error_low?, error_high?, color?, dashed?}`).",
                },
                TemplateParamDoc {
                    key: "c_categories",
                    kind: "string[]",
                    description: "X-axis benchmark names for panel (c).",
                },
                TemplateParamDoc {
                    key: "c_series",
                    kind: "ChartSeries[]",
                    description: "Series for panel (c) (`{name, values, error_low?, error_high?, color?}`).",
                },
                TemplateParamDoc {
                    key: "caption",
                    kind: "string",
                    description: "Full bottom journal figure caption.",
                },
                TemplateParamDoc {
                    key: "node_overrides",
                    kind: "Record<string, string>",
                    description: "Optional raw `node_id -> text` overrides (e.g. `tok-in`, `norm`, `router`, `exp-1`..`exp-4`, `tok-out`).",
                },
            ],
            example_params: json!({
                "panel_a_title": "Adaptive Speculative Decoding Pipeline (Draft=1.5B, Target=70B)",
                "panel_b_title": "Throughput Scaling Curve (±1σ, n = 5)",
                "panel_c_title": "Exact-Match Acceptance Rate (%)",
                "caption": "Fig. 1 | Speculative decoding architecture and throughput scaling across four reasoning benchmarks."
            }),
        },
        TemplateInfo {
            id: "bauhaus_poster",
            name: "Swiss International / Bauhaus A4 Poster",
            description: "Archival A4 exhibition poster featuring constructivist geometric composition, diagonal-hatch caption field, tight heavy display typography, and 3-column metadata + schedule table.",
            canvas_pt: [595, 842],
            parameters: vec![
                TemplateParamDoc {
                    key: "top_left",
                    kind: "string",
                    description: "Top-left venue/institution header.",
                },
                TemplateParamDoc {
                    key: "top_right",
                    kind: "string",
                    description: "Top-right edition/exhibition number.",
                },
                TemplateParamDoc {
                    key: "headline",
                    kind: "string",
                    description: "54pt tight heavy uppercase display title (supports `\\n`).",
                },
                TemplateParamDoc {
                    key: "subhead_left",
                    kind: "string",
                    description: "Italic serif subtitle left segment.",
                },
                TemplateParamDoc {
                    key: "subhead_right",
                    kind: "string",
                    description: "Crimson bold subtitle right segment.",
                },
                TemplateParamDoc {
                    key: "dates_title",
                    kind: "string",
                    description: "Column 1 heading (e.g. `DATES & VENUES`).",
                },
                TemplateParamDoc {
                    key: "dates_body",
                    kind: "string",
                    description: "Column 1 multiline schedule/address text.",
                },
                TemplateParamDoc {
                    key: "note_title",
                    kind: "string",
                    description: "Column 2 heading (e.g. `CURATORIAL NOTE`).",
                },
                TemplateParamDoc {
                    key: "note_body",
                    kind: "string",
                    description: "Column 2 curatorial statement text.",
                },
                TemplateParamDoc {
                    key: "program_headers",
                    kind: "string[]",
                    description: "Column 3 table headers.",
                },
                TemplateParamDoc {
                    key: "program_rows",
                    kind: "string[][]",
                    description: "Column 3 program table rows.",
                },
                TemplateParamDoc {
                    key: "footer_left",
                    kind: "string",
                    description: "Bottom-left opening hours / admission line.",
                },
                TemplateParamDoc {
                    key: "footer_right",
                    kind: "string",
                    description: "Bottom-right ISBN / colophon.",
                },
                TemplateParamDoc {
                    key: "node_overrides",
                    kind: "Record<string, string>",
                    description: "Optional raw `node_id -> text` overrides.",
                },
            ],
            example_params: json!({
                "top_left": "RUST SYSTEMS SYMPOSIUM · ZÜRICH",
                "top_right": "EDITION NO. 01 / 26",
                "headline": "ZERO COST\nABSTRACTION",
                "subhead_left": "SYSTEMS ARCHITECTURE & VECTOR ENGINES  ",
                "subhead_right": "—  ANNUAL TECHNICAL MONOGRAPH"
            }),
        },
        TemplateInfo {
            id: "cad_redline_spec",
            name: "CAD Engineering Redline Product Spec",
            description: "Blueprint cross-grid engineering spec framing a desktop observability shell with 3 KPI tiles, smooth spline latency stream, log table, crimson anchor-locked redline callouts, and engineering title block.",
            canvas_pt: [760, 484],
            parameters: vec![
                TemplateParamDoc {
                    key: "top_left",
                    kind: "string",
                    description: "Top-left specification banner text.",
                },
                TemplateParamDoc {
                    key: "top_right",
                    kind: "string",
                    description: "Top-right grid tolerance / projection metadata.",
                },
                TemplateParamDoc {
                    key: "window_title",
                    kind: "string",
                    description: "Mock desktop window titlebar text.",
                },
                TemplateParamDoc {
                    key: "kpis",
                    kind: "{label, value}[]",
                    description: "Up to 3 telemetry tiles inside the app shell (`kpi-p50`, `kpi-p99`, `kpi-err`).",
                },
                TemplateParamDoc {
                    key: "stream_title",
                    kind: "string",
                    description: "Title of the embedded spline chart.",
                },
                TemplateParamDoc {
                    key: "stream_values",
                    kind: "number[]",
                    description: "Primary time-series values for the embedded spline chart.",
                },
                TemplateParamDoc {
                    key: "table_headers",
                    kind: "string[]",
                    description: "Embedded log table column headers.",
                },
                TemplateParamDoc {
                    key: "table_rows",
                    kind: "string[][]",
                    description: "Embedded log table rows.",
                },
                TemplateParamDoc {
                    key: "drawing_no",
                    kind: "string",
                    description: "Bottom-right engineering drawing number.",
                },
                TemplateParamDoc {
                    key: "spec_subtitle",
                    kind: "string",
                    description: "Bottom-right titleblock subtitle.",
                },
                TemplateParamDoc {
                    key: "node_overrides",
                    kind: "Record<string, string>",
                    description: "Optional raw `node_id -> text` overrides (including callout IDs `dim-l-rail`, `dim-r-cmd`, `dim-r-chart`, `dim-r-tbl`).",
                },
            ],
            example_params: json!({
                "window_title": "PulseGrid  /  eu-central-1",
                "drawing_no": "DWG NO. PG-UI-09  |  REV 2.1",
                "spec_subtitle": "PRODUCTION TELEMETRY · REDLINE SPEC"
            }),
        },
    ]
}

/// Build a validated `Deck` from a named Studio Template and an optional JSON parameter object.
/// Any omitted parameter preserves the template's curated default content.
pub fn build_template(template_id: &str, params: &Value) -> Result<Deck, TemplateError> {
    let raw = match template_id {
        "economist_spread" => TPL_ECONOMIST,
        "nature_multipanel" => TPL_NATURE,
        "linear_kpi_card" => TPL_LINEAR,
        "bauhaus_poster" => TPL_BAUHAUS,
        "cad_redline_spec" => TPL_CAD,
        other => return Err(TemplateError::UnknownTemplate(other.to_string())),
    };

    if !params.is_null() && !params.is_object() {
        return Err(TemplateError::InvalidParams(
            "template params must be a JSON object".into(),
        ));
    }

    let mut deck = Deck::from_json_deck_or_figure(raw)
        .map_err(|e| TemplateError::InternalParse(template_id.to_string(), e.to_string()))?;

    let Some(map) = params.as_object() else {
        return Ok(deck);
    };

    if let Some(slide) = deck.slides.first_mut() {
        match template_id {
            "economist_spread" => apply_economist(&mut slide.nodes, map)?,
            "linear_kpi_card" => apply_linear(&mut slide.nodes, map)?,
            "nature_multipanel" => apply_nature(&mut slide.nodes, map)?,
            "bauhaus_poster" => apply_bauhaus(&mut slide.nodes, map)?,
            "cad_redline_spec" => apply_cad(&mut slide.nodes, map)?,
            _ => {}
        }

        if let Some(overrides) = map.get("node_overrides").and_then(Value::as_object) {
            for (nid, val) in overrides {
                if let Some(s) = val.as_str() {
                    set_node_text(&mut slide.nodes, nid, s);
                }
            }
        }
    }

    if let Some(t) = map.get("title").and_then(Value::as_str) {
        deck.meta.title = t.to_string();
    }

    Ok(deck)
}

fn find_node_mut<'a>(nodes: &'a mut [Node], id: &str) -> Option<&'a mut Node> {
    for n in nodes {
        if n.id == id {
            return Some(n);
        }
        if let NodeKind::Container { children, .. } = &mut n.kind
            && let Some(hit) = find_node_mut(children, id)
        {
            return Some(hit);
        }
    }
    None
}

fn set_node_text(nodes: &mut [Node], id: &str, value: &str) {
    let Some(n) = find_node_mut(nodes, id) else {
        return;
    };
    match &mut n.kind {
        NodeKind::Title { text, runs, .. }
        | NodeKind::Subtitle { text, runs, .. }
        | NodeKind::Body { text, runs, .. } => {
            *text = value.to_string();
            runs.clear();
        }
        NodeKind::Decor { label, .. } => {
            *label = Some(value.to_string());
        }
        _ => {}
    }
}

fn set_run_text(nodes: &mut [Node], id: &str, run_idx: usize, value: &str) {
    let Some(n) = find_node_mut(nodes, id) else {
        return;
    };
    let runs = match &mut n.kind {
        NodeKind::Title { runs, .. }
        | NodeKind::Subtitle { runs, .. }
        | NodeKind::Body { runs, .. } => runs,
        _ => return,
    };
    if let Some(r) = runs.get_mut(run_idx) {
        r.text = value.to_string();
    }
}

fn set_table_data(
    nodes: &mut [Node],
    id: &str,
    headers: Option<&Value>,
    rows: Option<&Value>,
) -> Result<(), TemplateError> {
    let Some(n) = find_node_mut(nodes, id) else {
        return Ok(());
    };
    let NodeKind::Table {
        headers: tbl_headers,
        rows: tbl_rows,
        ..
    } = &mut n.kind
    else {
        return Ok(());
    };
    if let Some(hval) = headers {
        let parsed: Vec<String> = serde_json::from_value(hval.clone())
            .map_err(|e| TemplateError::InvalidParams(format!("table_headers: {e}")))?;
        if !parsed.is_empty() {
            *tbl_headers = parsed;
        }
    }
    if let Some(rval) = rows {
        let parsed: Vec<Vec<String>> = serde_json::from_value(rval.clone())
            .map_err(|e| TemplateError::InvalidParams(format!("table_rows: {e}")))?;
        if !parsed.is_empty() {
            *tbl_rows = parsed
                .into_iter()
                .map(|r| r.into_iter().map(TableCell::Text).collect())
                .collect();
        }
    }
    Ok(())
}

fn parse_str_array(val: &Value, field: &str) -> Result<Vec<String>, TemplateError> {
    serde_json::from_value(val.clone())
        .map_err(|e| TemplateError::InvalidParams(format!("{field}: {e}")))
}

fn parse_f64_array(val: &Value, field: &str) -> Result<Vec<f64>, TemplateError> {
    serde_json::from_value(val.clone())
        .map_err(|e| TemplateError::InvalidParams(format!("{field}: {e}")))
}

fn parse_series(val: &Value, field: &str) -> Result<Vec<ChartSeries>, TemplateError> {
    serde_json::from_value(val.clone())
        .map_err(|e| TemplateError::InvalidParams(format!("{field}: {e}")))
}

fn chart_data_mut<'a>(
    nodes: &'a mut [Node],
    id: &str,
) -> Option<(&'a mut String, &'a mut ChartData)> {
    let n = find_node_mut(nodes, id)?;
    if let NodeKind::ChartSlot {
        title,
        data: Some(d),
        ..
    } = &mut n.kind
    {
        Some((title, d))
    } else {
        None
    }
}

fn apply_economist(
    nodes: &mut [Node],
    map: &serde_json::Map<String, Value>,
) -> Result<(), TemplateError> {
    if let Some(s) = map.get("kicker").and_then(Value::as_str) {
        set_node_text(nodes, "kicker", s);
    }
    if let Some(s) = map.get("folio").and_then(Value::as_str) {
        set_node_text(nodes, "folio", s);
    }
    if let Some(s) = map.get("title").and_then(Value::as_str) {
        set_node_text(nodes, "headline", s);
    }
    if let Some(s) = map.get("subtitle").and_then(Value::as_str) {
        set_node_text(nodes, "deck", s);
    }
    if let Some(s) = map.get("source").and_then(Value::as_str) {
        set_node_text(nodes, "source-line", s);
    }
    if let Some(s) = map.get("callout_metric").and_then(Value::as_str) {
        set_run_text(nodes, "pull-quote", 0, &format!("{s} "));
    }
    if let Some(s) = map.get("callout_label").and_then(Value::as_str) {
        set_run_text(nodes, "pull-quote", 1, &format!(" {s}\n"));
    }
    if let Some(s) = map.get("callout_body").and_then(Value::as_str) {
        set_run_text(nodes, "pull-quote", 2, &format!("\n{s}"));
    }

    if let Some((ctitle, cdata)) = chart_data_mut(nodes, "hero-chart") {
        if let Some(s) = map.get("chart_title").and_then(Value::as_str) {
            *ctitle = s.to_string();
        }
        if let Some(s) = map.get("y_axis_label").and_then(Value::as_str) {
            cdata.y_axis_label = Some(s.to_string());
        }
        if let Some(s) = map.get("x_axis_label").and_then(Value::as_str) {
            cdata.x_axis_label = Some(s.to_string());
        }
        if let Some(v) = map.get("categories") {
            cdata.categories = parse_str_array(v, "categories")?;
        }
        if let Some(v) = map.get("series") {
            cdata.series = parse_series(v, "series")?;
            cdata.y_min = None;
            cdata.y_max = None;
        }
        let fs = map
            .get("forecast_start")
            .and_then(Value::as_f64)
            .map(|x| x as f32);
        let fe = map
            .get("forecast_end")
            .and_then(Value::as_f64)
            .map(|x| x as f32);
        let fl = map
            .get("forecast_label")
            .and_then(Value::as_str)
            .map(String::from);
        if fs.is_some() || fe.is_some() || fl.is_some() {
            for ann in &mut cdata.annotations {
                if let ChartAnnotation::VerticalBand {
                    start_index,
                    end_index,
                    label,
                    ..
                } = ann
                {
                    if let Some(s) = fs {
                        *start_index = s;
                    }
                    if let Some(e) = fe {
                        *end_index = e;
                    }
                    if let Some(ref l) = fl {
                        *label = Some(l.clone());
                    }
                }
            }
        }
        let cv = map.get("ceiling_value").and_then(Value::as_f64);
        let cl = map
            .get("ceiling_label")
            .and_then(Value::as_str)
            .map(String::from);
        if cv.is_some() || cl.is_some() {
            for ann in &mut cdata.annotations {
                if let ChartAnnotation::HorizontalLine { value, label, .. } = ann {
                    if let Some(v) = cv {
                        *value = v;
                    }
                    if let Some(ref l) = cl {
                        *label = Some(l.clone());
                    }
                }
            }
        }
    }

    if let Some((btitle, bdata)) = chart_data_mut(nodes, "region-bars") {
        if let Some(s) = map.get("bar_title").and_then(Value::as_str) {
            *btitle = s.to_string();
        }
        if let Some(v) = map.get("bar_categories") {
            bdata.categories = parse_str_array(v, "bar_categories")?;
        }
        if let Some(v) = map.get("bar_values") {
            let vals = parse_f64_array(v, "bar_values")?;
            if let Some(ser) = bdata.series.first_mut() {
                ser.values = vals;
            } else {
                bdata.series.push(ChartSeries {
                    name: "Value".into(),
                    values: vals,
                    color: Some(HexColor("#C83E2B".into())),
                    error_low: Vec::new(),
                    error_high: Vec::new(),
                    dashed: false,
                });
            }
            bdata.y_max = None;
        }
    }

    set_table_data(
        nodes,
        "tufte-tbl",
        map.get("table_headers"),
        map.get("table_rows"),
    )?;
    Ok(())
}

fn apply_linear(
    nodes: &mut [Node],
    map: &serde_json::Map<String, Value>,
) -> Result<(), TemplateError> {
    if let Some(s) = map.get("kicker").and_then(Value::as_str) {
        set_node_text(nodes, "kicker", s);
    }
    if let Some(s) = map.get("badge").and_then(Value::as_str) {
        set_node_text(nodes, "hw-tag", s);
    }
    if let Some(s) = map.get("title").and_then(Value::as_str) {
        set_node_text(nodes, "title", s);
    }
    if let Some(s) = map.get("table_title").and_then(Value::as_str) {
        set_node_text(nodes, "tbl-title", s);
    }
    if let Some(s) = map.get("footer").and_then(Value::as_str) {
        set_node_text(nodes, "foot-note", s);
    }
    if let Some(kpis) = map.get("kpis").and_then(Value::as_array) {
        let ids = ["kpi-1", "kpi-2", "kpi-3"];
        for (i, item) in kpis.iter().take(3).enumerate() {
            if let Some(lbl) = item.get("label").and_then(Value::as_str) {
                set_run_text(nodes, ids[i], 0, &format!("{lbl}\n"));
            }
            if let Some(val) = item.get("value").and_then(Value::as_str) {
                set_run_text(nodes, ids[i], 1, val);
            }
            if let Some(unit) = item.get("unit").and_then(Value::as_str) {
                set_run_text(nodes, ids[i], 2, &format!("{unit}\n"));
            }
            if let Some(sub) = item.get("sub").and_then(Value::as_str) {
                set_run_text(nodes, ids[i], 3, sub);
            }
        }
    }
    if let Some((ctitle, cdata)) = chart_data_mut(nodes, "chart-panel") {
        if let Some(s) = map.get("chart_title").and_then(Value::as_str) {
            *ctitle = s.to_string();
        }
        if let Some(v) = map.get("chart_categories") {
            cdata.categories = parse_str_array(v, "chart_categories")?;
        }
        if let Some(v) = map.get("chart_values") {
            let vals = parse_f64_array(v, "chart_values")?;
            if let Some(ser) = cdata.series.first_mut() {
                ser.values = vals;
            }
            cdata.y_max = None;
        }
    }
    set_table_data(
        nodes,
        "tbl-bench",
        map.get("table_headers"),
        map.get("table_rows"),
    )?;
    Ok(())
}

fn apply_nature(
    nodes: &mut [Node],
    map: &serde_json::Map<String, Value>,
) -> Result<(), TemplateError> {
    if let Some(s) = map.get("panel_a_title").and_then(Value::as_str) {
        set_node_text(nodes, "hdr-a", s);
    }
    if let Some((ctitle, cdata)) = chart_data_mut(nodes, "chart-b") {
        if let Some(s) = map.get("panel_b_title").and_then(Value::as_str) {
            *ctitle = s.to_string();
        }
        if let Some(v) = map.get("b_categories") {
            cdata.categories = parse_str_array(v, "b_categories")?;
        }
        if let Some(v) = map.get("b_series") {
            cdata.series = parse_series(v, "b_series")?;
            cdata.y_min = None;
            cdata.y_max = None;
        }
    }
    if let Some((ctitle, cdata)) = chart_data_mut(nodes, "chart-c") {
        if let Some(s) = map.get("panel_c_title").and_then(Value::as_str) {
            *ctitle = s.to_string();
        }
        if let Some(v) = map.get("c_categories") {
            cdata.categories = parse_str_array(v, "c_categories")?;
        }
        if let Some(v) = map.get("c_series") {
            cdata.series = parse_series(v, "c_series")?;
            cdata.y_min = None;
            cdata.y_max = None;
        }
    }
    if let Some(s) = map.get("caption").and_then(Value::as_str) {
        set_node_text(nodes, "fig-caption", s);
    }
    Ok(())
}

fn apply_bauhaus(
    nodes: &mut [Node],
    map: &serde_json::Map<String, Value>,
) -> Result<(), TemplateError> {
    if let Some(s) = map.get("top_left").and_then(Value::as_str) {
        set_node_text(nodes, "meta-left", s);
    }
    if let Some(s) = map.get("top_right").and_then(Value::as_str) {
        set_node_text(nodes, "meta-right", s);
    }
    if let Some(s) = map.get("headline").and_then(Value::as_str) {
        set_node_text(nodes, "hero-title", s);
    }
    if let Some(s) = map.get("subhead_left").and_then(Value::as_str) {
        set_run_text(nodes, "hero-cn-sub", 0, s);
    }
    if let Some(s) = map.get("subhead_right").and_then(Value::as_str) {
        set_run_text(nodes, "hero-cn-sub", 1, s);
    }
    if let Some(s) = map.get("dates_title").and_then(Value::as_str) {
        set_run_text(nodes, "col-dates", 0, &format!("{s}\n"));
    }
    if let Some(s) = map.get("dates_body").and_then(Value::as_str) {
        set_node_text(nodes, "col-dates", s);
    }
    if let Some(s) = map.get("note_title").and_then(Value::as_str) {
        set_run_text(nodes, "col-statement", 0, &format!("{s}\n"));
    }
    if let Some(s) = map.get("note_body").and_then(Value::as_str) {
        set_run_text(nodes, "col-statement", 1, &format!("\n{s}"));
        set_run_text(nodes, "col-statement", 2, "");
    }
    if let Some(s) = map.get("footer_left").and_then(Value::as_str) {
        set_node_text(nodes, "footer-left", s);
    }
    if let Some(s) = map.get("footer_right").and_then(Value::as_str) {
        set_node_text(nodes, "footer-right", s);
    }
    set_table_data(
        nodes,
        "col-program",
        map.get("program_headers"),
        map.get("program_rows"),
    )?;
    Ok(())
}

fn apply_cad(
    nodes: &mut [Node],
    map: &serde_json::Map<String, Value>,
) -> Result<(), TemplateError> {
    if let Some(s) = map.get("top_left").and_then(Value::as_str) {
        set_node_text(nodes, "spec-header-l", s);
    }
    if let Some(s) = map.get("top_right").and_then(Value::as_str) {
        set_node_text(nodes, "spec-header-r", s);
    }
    if let Some(s) = map.get("window_title").and_then(Value::as_str) {
        set_node_text(nodes, "app-title", s);
    }
    if let Some(kpis) = map.get("kpis").and_then(Value::as_array) {
        let ids = ["kpi-p50", "kpi-p99", "kpi-err"];
        for (i, item) in kpis.iter().take(3).enumerate() {
            if let Some(lbl) = item.get("label").and_then(Value::as_str) {
                set_run_text(nodes, ids[i], 0, &format!("{lbl}\n"));
            }
            if let Some(val) = item.get("value").and_then(Value::as_str) {
                set_run_text(nodes, ids[i], 1, val);
            }
        }
    }
    if let Some((stitle, sdata)) = chart_data_mut(nodes, "ui-sparkline") {
        if let Some(s) = map.get("stream_title").and_then(Value::as_str) {
            *stitle = s.to_string();
        }
        if let Some(v) = map.get("stream_values") {
            let vals = parse_f64_array(v, "stream_values")?;
            if let Some(ser) = sdata.series.first_mut() {
                ser.values = vals;
            }
            sdata.y_max = None;
        }
    }
    if let Some(s) = map.get("drawing_no").and_then(Value::as_str) {
        set_run_text(nodes, "title-block", 0, &format!("{s}\n"));
    }
    if let Some(s) = map.get("spec_subtitle").and_then(Value::as_str) {
        set_run_text(nodes, "title-block", 1, s);
    }
    set_table_data(
        nodes,
        "ui-log-table",
        map.get("table_headers"),
        map.get("table_rows"),
    )?;
    Ok(())
}
