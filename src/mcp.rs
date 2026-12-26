//! Zero-dependency stdio JSON-RPC 2.0 MCP (Model Context Protocol) server.
//!
//! Exposes `rust-pptx`'s core layout, audit, preview, export, and OOXML editing pipelines as
//! structured MCP tools so AI agents (Antigravity, Claude Code, Cursor, VS Code, etc.) can invoke
//! them over newline-delimited JSON without shelling out or installing Python/Node/LibreOffice.

use crate::assets::{AssetStore, encode_pixmap_png, encode_pixmap_png_quantized};
use crate::critique::{
    critique_json_schema, critique_resolved, figure_json_schema, layout_ir_json_schema,
};
#[cfg(feature = "pdf")]
use crate::export_pdf::{PdfOptions, export_deck_pdf, export_slide_pdf};
use crate::export_pptx::{ExportOptions, export_pptx_with_assets};
use crate::export_svg::{SvgOptions, export_deck_svgs, write_slide_svg};
use crate::ir::{Deck, DeckConstraints};
use crate::layout::{LayoutOptions, layout_deck_with_assets};
use crate::measure::{CosmicMeasurer, FontConfig};
use crate::ooxml_edit::{
    AutoFixScope, EditOptions, PptxEditPlan, edit_pptx, pptx_edit_plan_json_schema,
};
use crate::ooxml_ops::{FixOptions, ReplaceSpec, fix_pptx, replace_pptx, validate_pptx};
use crate::ooxml_read::{format_inventory_markdown, read_pptx};
use crate::pipeline::{LoopOptions, run_pipeline_with_assets};
use crate::render_png::{
    RenderOptions, ThumbnailOptions, render_deck_pngs, render_slide_pixmap, render_thumbnail_grid,
};
use crate::security::{
    MAX_XML_PART_BYTES, is_windows_reserved_name, read_file_bounded, write_file_atomic,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};

const PROTOCOL_VERSION: &str = "2024-11-05";

/// Default maximum size in bytes for a single newline-delimited JSON-RPC 2.0 MCP message (16 MiB).
pub const DEFAULT_MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

/// Configuration for the `rust-pptx` stdio MCP server.
#[derive(Debug, Clone)]
pub struct McpConfig {
    pub fonts: FontConfig,
    /// Optional workspace root confining all per-request file/directory paths (including `font_dirs`
    /// overrides and implicit `asset_root`). Server-startup `fonts.font_dirs` remain trusted.
    pub workspace_root: Option<PathBuf>,
    /// Hard upper bound on a single JSON-RPC request line (prevents unbounded-line OOM).
    pub max_line_bytes: usize,
}

impl McpConfig {
    pub fn new(fonts: FontConfig) -> Self {
        Self {
            fonts,
            workspace_root: None,
            max_line_bytes: DEFAULT_MAX_LINE_BYTES,
        }
    }

    pub fn canonicalized(mut self) -> io::Result<Self> {
        if let Some(root) = self.workspace_root {
            let canon = fs::canonicalize(&root).map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!("invalid MCP --root '{}': {e}", root.display()),
                )
            })?;
            if !canon.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("MCP --root '{}' is not a directory", canon.display()),
                ));
            }
            self.workspace_root = Some(canon);
        }
        if self.max_line_bytes == 0 {
            self.max_line_bytes = DEFAULT_MAX_LINE_BYTES;
        }
        Ok(self)
    }
}

/// Serve MCP requests on `stdin` / `stdout` using newline-delimited JSON-RPC 2.0.
/// Never writes diagnostic text to `stdout`.
pub fn serve_stdio(config: McpConfig) -> io::Result<()> {
    let config = config.canonicalized()?;
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = stdout.lock();
    serve_reader_writer_with_config(&mut reader, &mut writer, &config)
}

/// Serve MCP requests from arbitrary `BufRead` / `Write` streams (no workspace confinement, 16 MiB line cap).
pub fn serve_reader_writer<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
    default_fonts: &FontConfig,
) -> io::Result<()> {
    let cfg = McpConfig::new(default_fonts.clone());
    serve_reader_writer_with_config(reader, writer, &cfg)
}

/// Serve MCP requests from arbitrary `BufRead` / `Write` streams with explicit `McpConfig`.
pub fn serve_reader_writer_with_config<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
    config: &McpConfig,
) -> io::Result<()> {
    let max_bytes = config.max_line_bytes.max(1);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = reader
            .by_ref()
            .take((max_bytes as u64).saturating_add(1))
            .read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        if buf.len() > max_bytes && buf.last() != Some(&b'\n') {
            // Drain the remainder of the oversized line without buffering it in memory.
            loop {
                let avail = reader.fill_buf()?;
                if avail.is_empty() {
                    break;
                }
                if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
                    reader.consume(pos + 1);
                    break;
                }
                let take = avail.len();
                reader.consume(take);
            }
            let resp = jsonrpc_error(
                Value::Null,
                -32600,
                format!("request line exceeds maximum allowed size ({max_bytes} bytes)"),
            );
            write_jsonrpc_line(writer, &resp)?;
            continue;
        }
        let line = match std::str::from_utf8(&buf) {
            Ok(s) => s,
            Err(e) => {
                let resp = jsonrpc_error(Value::Null, -32700, format!("invalid UTF-8: {e}"));
                write_jsonrpc_line(writer, &resp)?;
                continue;
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(resp) = handle_json_line_with_config(trimmed, config) {
            write_jsonrpc_line(writer, &resp)?;
        }
    }
    Ok(())
}

fn write_jsonrpc_line<W: Write>(writer: &mut W, resp: &Value) -> io::Result<()> {
    let encoded = serde_json::to_string(resp).unwrap_or_else(|e| {
        format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":null,\"error\":{{\"code\":-32603,\"message\":{e:?}}}}}"
        )
    });
    writer.write_all(encoded.as_bytes())?;
    writer.write_all(b"\n")?;
    writer.flush()
}

/// Process a single JSON-RPC 2.0 message line without workspace confinement.
pub fn handle_json_line(line: &str, default_fonts: &FontConfig) -> Option<Value> {
    let cfg = McpConfig::new(default_fonts.clone());
    handle_json_line_with_config(line, &cfg)
}

/// Process a single JSON-RPC 2.0 message line with explicit `McpConfig`.
/// Returns `None` for notifications (no `id`).
pub fn handle_json_line_with_config(line: &str, config: &McpConfig) -> Option<Value> {
    let req: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => {
            return Some(jsonrpc_error(
                Value::Null,
                -32700,
                format!("parse error: {e}"),
            ));
        }
    };
    let id = req.get("id").cloned();
    let Some(method) = req.get("method").and_then(Value::as_str) else {
        return id.map(|i| jsonrpc_error(i, -32600, "invalid request: missing method".into()));
    };
    let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

    match method {
        "initialize" => id.map(|i| {
            jsonrpc_ok(
                i,
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": {
                        "name": "rust-pptx",
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                }),
            )
        }),
        "notifications/initialized" | "notifications/cancelled" => None,
        "ping" => id.map(|i| jsonrpc_ok(i, json!({}))),
        "tools/list" => id.map(|i| jsonrpc_ok(i, json!({ "tools": tool_definitions() }))),
        "tools/call" => {
            let resp_id = id?;
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Some(jsonrpc_error(
                    resp_id,
                    -32602,
                    "invalid params: missing tool name".into(),
                ));
            };
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let tool_res = match dispatch_tool(name, args, config) {
                Ok(text) => json!({
                    "content": [{ "type": "text", "text": text }],
                    "isError": false
                }),
                Err(err) => json!({
                    "content": [{ "type": "text", "text": format!("error: {err}") }],
                    "isError": true
                }),
            };
            Some(jsonrpc_ok(resp_id, tool_res))
        }
        other => id.map(|i| jsonrpc_error(i, -32601, format!("method not found: {other}"))),
    }
}

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn jsonrpc_error(id: Value, code: i64, message: String) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn tool_definitions() -> Value {
    let font_props = json!({
        "font_dirs": { "type": "array", "items": { "type": "string" }, "description": "Optional font directories or font files to mount (overrides server defaults)." },
        "system_fonts": { "type": "boolean", "description": "Allow scanning OS system fonts when font_dirs is omitted." }
    });
    let mut build_props = json!({
        "deck": { "type": "object", "description": "Inline Layout IR JSON object (mutually exclusive with input_path)." },
        "input_path": { "type": "string", "description": "Path to a Layout IR JSON file (mutually exclusive with deck)." },
        "pptx_path": { "type": "string", "description": "Output path for exported native .pptx." },
        "svg_dir": { "type": "string", "description": "Optional output directory for per-slide native vector .svg files." },
        "svg_text_to_path": { "type": "boolean", "description": "Convert SVG text glyphs to exact vector <path> outlines." },
        "pdf_path": { "type": "string", "description": "Optional output path for multi-page font-subsetted vector .pdf." },
        "pdf_outlined": { "type": "boolean", "description": "Outline PDF text glyphs as paths instead of embedding subsetted fonts." },
        "png_dir": { "type": "string", "description": "Output directory for per-slide PNG previews." },
        "png_scale": { "type": "number", "description": "Preview scale relative to pt (default 1.5 = 1440x810)." },
        "balanced_png": { "type": "boolean", "description": "Use lossless balanced RGB24 PNG compression." },
        "quantize_png": { "type": "boolean", "description": "Use compact 8-bit indexed (<=256 color) PNG compression." },
        "thumbnail_path": { "type": "string", "description": "Optional labeled contact-sheet PNG path." },
        "template_path": { "type": "string", "description": "Optional .pptx template to clone masters/layouts/theme from." },
        "preserve_slides": { "type": "boolean", "description": "Keep existing template slides and append generated slides." },
        "layout_part": { "type": "string", "description": "Default layout part inside template_path." },
        "inline_chart_data": { "type": "boolean", "description": "Store chart data inline without embedded .xlsx workbooks." },
        "max_image_dpi": { "type": "number", "description": "Optional target DPI cap (e.g. 220) to anti-aliased downsample oversized raster images in PPTX/PDF/SVG." },
        "image_quality": { "type": "integer", "description": "JPEG quality (1..=100, default 85) used when re-encoding opaque downsampled images." },
        "auto_patch": { "type": "boolean", "description": "Iteratively apply safe heuristic patches monotonically." },
        "max_iters": { "type": "integer", "description": "Maximum auto-patch iterations (default 6)." },
        "validate_pptx": { "type": "boolean", "description": "Run OPC/OOXML structural validation after export." },
        "asset_root": { "type": "string", "description": "Optional root confining referenced image/SVG asset paths." }
    });
    merge_obj(&mut build_props, &font_props);

    let mut critique_props = json!({
        "deck": { "type": "object", "description": "Inline Layout IR JSON object." },
        "input_path": { "type": "string", "description": "Path to a Layout IR .json or existing .pptx file." },
        "asset_root": { "type": "string", "description": "Optional root confining referenced asset paths." }
    });
    merge_obj(&mut critique_props, &font_props);

    let mut fix_props = json!({
        "input_path": { "type": "string", "description": "Source .pptx path." },
        "output_path": { "type": "string", "description": "Destination .pptx path." },
        "max_iters": { "type": "integer", "description": "Maximum repair iterations (default 6)." },
        "keep_spc_pct": { "type": "boolean", "description": "Keep proportional <a:spcPct> instead of converting to <a:spcPts>." },
        "min_font_pt": { "type": "number", "description": "Minimum body/bullet font size in pt (default 12.0)." },
        "min_caption_font_pt": { "type": "number", "description": "Minimum caption/footnote/badge font size in pt (default 10.0)." }
    });
    merge_obj(&mut fix_props, &font_props);

    let mut render_props = json!({
        "input_path": { "type": "string", "description": "Path to a Layout IR .json, Figure .json, or .pptx file." },
        "png_dir": { "type": "string", "description": "Optional output directory for per-slide PNGs." },
        "svg_dir": { "type": "string", "description": "Optional output directory for per-slide native vector SVGs." },
        "svg_text_to_path": { "type": "boolean", "description": "Convert SVG text glyphs to exact vector <path> outlines." },
        "pdf_path": { "type": "string", "description": "Optional output path for multi-page font-subsetted vector PDF." },
        "pdf_outlined": { "type": "boolean" },
        "max_image_dpi": { "type": "number", "description": "Optional target DPI cap (e.g. 220) for embedded raster images in SVG/PDF." },
        "image_quality": { "type": "integer", "description": "JPEG quality (1..=100, default 85) when downsampling opaque photos." },
        "thumbnail_path": { "type": "string", "description": "Optional output path for contact-sheet thumbnail PNG." },
        "scale": { "type": "number", "description": "Render scale relative to pt (default 1.5)." },
        "balanced_png": { "type": "boolean" },
        "quantize_png": { "type": "boolean" },
        "debug_overlay": { "type": "boolean" }
    });
    merge_obj(&mut render_props, &font_props);

    let mut figure_build_props = json!({
        "figure": { "type": "object", "description": "Inline Figure or Deck Layout IR JSON object (mutually exclusive with input_path)." },
        "input_path": { "type": "string", "description": "Path to a Figure or Deck JSON file (mutually exclusive with figure)." },
        "svg_path": { "type": "string", "description": "Output path for standalone native vector .svg." },
        "svg_text_to_path": { "type": "boolean", "description": "Convert SVG text glyphs to exact vector <path> outlines (zero font dependency)." },
        "png_path": { "type": "string", "description": "Output path for raster .png preview." },
        "png_scale": { "type": "number", "description": "PNG scale relative to pt (default 2.0 = retina 2x)." },
        "balanced_png": { "type": "boolean" },
        "quantize_png": { "type": "boolean" },
        "debug_overlay": { "type": "boolean" },
        "pdf_path": { "type": "string", "description": "Output path for 1-page pure-Rust font-subsetted vector .pdf (Ctrl+F searchable)." },
        "pdf_outlined": { "type": "boolean" },
        "pptx_path": { "type": "string", "description": "Optional output path for 1-slide native editable .pptx." },
        "max_image_dpi": { "type": "number", "description": "Optional target DPI cap (e.g. 220) to anti-aliased downsample oversized raster images in PPTX/PDF/SVG." },
        "image_quality": { "type": "integer", "description": "JPEG quality (1..=100, default 85) used when re-encoding opaque downsampled images." },
        "auto_patch": { "type": "boolean", "description": "Iteratively repair LABEL_OVERLAP, ARROW_CROSSING, VIEWBOX_CROP, and text overflow." },
        "max_iters": { "type": "integer", "description": "Maximum auto-patch iterations (default 6)." },
        "asset_root": { "type": "string", "description": "Optional root confining referenced image/SVG asset paths." }
    });
    merge_obj(&mut figure_build_props, &font_props);

    let mut figure_critique_props = json!({
        "figure": { "type": "object", "description": "Inline Figure or Deck JSON object." },
        "input_path": { "type": "string", "description": "Path to a Figure or Deck JSON file." },
        "asset_root": { "type": "string", "description": "Optional root confining referenced asset paths." }
    });
    merge_obj(&mut figure_critique_props, &font_props);

    let mut replace_props = json!({
        "input_path": { "type": "string" },
        "output_path": { "type": "string" },
        "variables": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Global {{key}} -> value replacements (handles split runs)." },
        "shapes": { "type": "object", "description": "Per-slide shape paragraph map: slide-1 -> shape-name -> [paragraphs]." },
        "auto_fix": { "type": "boolean", "description": "Run anti-overlap/overflow auto-fix after replacing text." }
    });
    merge_obj(&mut replace_props, &font_props);

    let mut val_props = json!({
        "input_path": { "type": "string" },
        "critique": { "type": "boolean", "description": "Also run layout/typography critique." }
    });
    merge_obj(&mut val_props, &font_props);

    let mut edit_props = json!({
        "input_path": { "type": "string", "description": "Source .pptx presentation path." },
        "output_path": { "type": "string", "description": "Destination .pptx path (written atomically; untouched slides/animations preserved byte-for-byte)." },
        "plan": { "type": "object", "description": "Inline PptxEditPlan JSON object (call get_schemas with which='pptx-edit-plan' for full schema; mutually exclusive with ops_path)." },
        "ops_path": { "type": "string", "description": "Path to a PptxEditPlan JSON file (mutually exclusive with plan)." },
        "auto_fix_scope": { "type": "string", "enum": ["none", "modified", "slide"], "description": "Optional scoped post-edit reflow overriding plan.auto_fix_scope." },
        "max_image_dpi": { "type": "number", "description": "Optional target DPI cap (e.g. 220) for replaced/inserted raster images." },
        "image_quality": { "type": "integer", "description": "JPEG quality (1..=100, default 85) when downsampling opaque images." },
        "diff_dir": { "type": "string", "description": "Optional output directory for before/after and side-by-side diff PNGs of modified slides." },
        "diff_scale": { "type": "number", "description": "PNG render scale for diff_dir previews (default 1.5)." },
        "asset_root": { "type": "string", "description": "Optional root confining referenced image/SVG asset paths." },
        "min_font_pt": { "type": "number", "description": "Minimum body font size for scoped reflow/critique (default 12.0)." },
        "min_caption_font_pt": { "type": "number", "description": "Minimum caption font size for scoped reflow/critique (default 10.0)." },
        "max_iters": { "type": "integer", "description": "Maximum scoped reflow iterations (default 6)." }
    });
    merge_obj(&mut edit_props, &font_props);

    let mut template_build_props = json!({
        "template": {
            "type": "string",
            "enum": ["economist_spread", "linear_kpi_card", "nature_multipanel", "bauhaus_poster", "cad_redline_spec"],
            "description": "Built-in Studio Template ID (call list_templates for parameter docs and examples)."
        },
        "params": { "type": "object", "description": "Optional parameter overrides (omitted keys keep curated defaults)." },
        "svg_path": { "type": "string", "description": "Optional output path for native vector .svg." },
        "svg_text_to_path": { "type": "boolean", "description": "Outline SVG text glyphs as <path>." },
        "png_path": { "type": "string", "description": "Optional output path for raster .png preview." },
        "png_scale": { "type": "number", "description": "PNG scale relative to pt (default 2.0)." },
        "balanced_png": { "type": "boolean" },
        "quantize_png": { "type": "boolean" },
        "debug_overlay": { "type": "boolean" },
        "pdf_path": { "type": "string", "description": "Optional output path for font-subsetted searchable .pdf." },
        "pdf_outlined": { "type": "boolean" },
        "pptx_path": { "type": "string", "description": "Optional output path for native editable .pptx." },
        "auto_patch": { "type": "boolean", "description": "Run deterministic auto-patch loop (default true)." },
        "max_iters": { "type": "integer", "description": "Maximum auto-patch iterations (default 6)." }
    });
    merge_obj(&mut template_build_props, &font_props);

    json!([
        {
            "name": "get_schemas",
            "description": "Return Draft 2020-12 JSON Schemas for Layout IR, Figure IR, CritiqueReport, and/or PptxEditPlan.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "which": { "type": "string", "enum": ["layout-ir", "figure", "critique-report", "pptx-edit-plan", "both", "all"] }
                }
            }
        },
        {
            "name": "list_templates",
            "description": "List all 5 built-in parameterized Studio Templates (economist_spread, linear_kpi_card, nature_multipanel, bauhaus_poster, cad_redline_spec) with parameter docs and example JSON payloads.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "build_from_template",
            "description": "Populate a curated Studio Template with concise JSON data params, run layout + critique + auto-patch, and export native editable .pptx, .svg, 2x .png, and searchable .pdf.",
            "inputSchema": { "type": "object", "required": ["template"], "properties": template_build_props }
        },
        {
            "name": "build_figure",
            "description": "Layout a 2D vector Figure/Card/Poster/Wireframe (taffy + cosmic-text + anchor connectors), auto-patch LABEL_OVERLAP/ARROW_CROSSING/VIEWBOX_CROP, and export native SVG, PNG, font-subsetted PDF, and/or PPTX.",
            "inputSchema": { "type": "object", "properties": figure_build_props }
        },
        {
            "name": "critique_figure",
            "description": "Audit a 2D vector Figure/Card/Poster/Wireframe for LABEL_OVERLAP, ARROW_CROSSING, VIEWBOX_CROP, TEXT_OVERFLOW, ELEMENT_OVERLAP, FONT_TOO_SMALL, LOW_CONTRAST, and DENSITY_TOO_HIGH.",
            "inputSchema": { "type": "object", "properties": figure_critique_props }
        },
        {
            "name": "build_deck",
            "description": "Layout a Layout IR deck, optionally auto-patch monotonically, render PNG previews/thumbnail, export native editable .pptx, and validate.",
            "inputSchema": { "type": "object", "properties": build_props }
        },
        {
            "name": "critique_deck",
            "description": "Audit a Layout IR JSON object/file or an existing .pptx for overflow, overlap, clipping, small fonts, low contrast, and density.",
            "inputSchema": { "type": "object", "properties": critique_props }
        },
        {
            "name": "fix_pptx",
            "description": "Repair overlapping, overflowing, clipped shapes, and spcPct line-spacing bloat in place inside an existing .pptx.",
            "inputSchema": { "type": "object", "required": ["input_path", "output_path"], "properties": fix_props }
        },
        {
            "name": "render_pptx",
            "description": "Render per-slide PNG previews and/or a contact-sheet thumbnail grid from a Layout IR .json or .pptx without LibreOffice.",
            "inputSchema": { "type": "object", "required": ["input_path"], "properties": render_props }
        },
        {
            "name": "inspect_pptx",
            "description": "Dump slides, shapes, tables, charts, media, layouts, and speaker notes from a .pptx as JSON or Markdown.",
            "inputSchema": {
                "type": "object",
                "required": ["input_path"],
                "properties": {
                    "input_path": { "type": "string" },
                    "format": { "type": "string", "enum": ["json", "markdown"] }
                }
            }
        },
        {
            "name": "edit_pptx",
            "description": "Surgically and transactionally edit an existing .pptx (dual-synced charts+xlsx, tables with merge repair, aspect-safe image replacement, text/bounds/style, insert IR nodes/slides inheriting theme, timing-safe delete, notes, scoped auto-fix, before/after diff PNGs) while preserving untouched slides and animations byte-for-byte.",
            "inputSchema": { "type": "object", "required": ["input_path", "output_path"], "properties": edit_props }
        },
        {
            "name": "replace_pptx",
            "description": "Replace {{variables}} (including split runs) and/or per-shape paragraphs in a .pptx, with optional post-replace auto-fix.",
            "inputSchema": { "type": "object", "required": ["input_path", "output_path"], "properties": replace_props }
        },
        {
            "name": "validate_pptx",
            "description": "Validate OPC/OOXML structural integrity (relationships, content types, single-owner charts/notes/diagrams/comments) and optionally critique.",
            "inputSchema": { "type": "object", "required": ["input_path"], "properties": val_props }
        }
    ])
}

fn merge_obj(dst: &mut Value, src: &Value) {
    if let (Some(dm), Some(sm)) = (dst.as_object_mut(), src.as_object()) {
        for (k, v) in sm {
            dm.insert(k.clone(), v.clone());
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct FontOverrides {
    #[serde(default)]
    font_dirs: Vec<PathBuf>,
    system_fonts: Option<bool>,
}

fn reject_windows_reserved_components(path: &Path) -> Result<(), String> {
    for comp in path.components() {
        if let Component::Normal(seg) = comp
            && let Some(s) = seg.to_str()
            && is_windows_reserved_name(s)
        {
            return Err(format!(
                "path '{}' contains a reserved Windows device name ('{}')",
                path.display(),
                s
            ));
        }
    }
    Ok(())
}

fn confine_path(raw: &Path, root: Option<&Path>) -> Result<PathBuf, String> {
    reject_windows_reserved_components(raw)?;
    let Some(root) = root else {
        return Ok(raw.to_path_buf());
    };
    let canon_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let joined = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        canon_root.join(raw)
    };
    let mut norm = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::Prefix(p) => norm.push(p.as_os_str()),
            Component::RootDir => norm.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::Normal(s) => norm.push(s),
            Component::ParentDir => {
                if !norm.pop() {
                    return Err(format!("path '{}' escapes workspace root", raw.display()));
                }
            }
        }
    }
    if let Ok(canon) = fs::canonicalize(&norm) {
        if canon.starts_with(&canon_root) {
            return Ok(canon);
        }
        return Err(format!(
            "path '{}' escapes configured MCP workspace root",
            raw.display()
        ));
    }
    let mut cur = norm;
    let mut tail = Vec::new();
    while !cur.exists() {
        let Some(name) = cur.file_name().map(|s| s.to_os_string()) else {
            return Err(format!(
                "path '{}' escapes configured MCP workspace root",
                raw.display()
            ));
        };
        tail.push(name);
        if !cur.pop() {
            return Err(format!(
                "path '{}' escapes configured MCP workspace root",
                raw.display()
            ));
        }
    }
    let mut resolved = fs::canonicalize(&cur).map_err(|e| e.to_string())?;
    for seg in tail.into_iter().rev() {
        resolved.push(seg);
    }
    if !resolved.starts_with(&canon_root) {
        return Err(format!(
            "path '{}' escapes configured MCP workspace root",
            raw.display()
        ));
    }
    Ok(resolved)
}

fn confine_opt(raw: Option<PathBuf>, root: Option<&Path>) -> Result<Option<PathBuf>, String> {
    raw.map(|p| confine_path(&p, root)).transpose()
}

fn build_font_config(
    config: &McpConfig,
    overrides: &FontOverrides,
    locale: Option<String>,
) -> Result<FontConfig, String> {
    let mut cfg = config.fonts.clone();
    if !overrides.font_dirs.is_empty() {
        let mut confined = Vec::with_capacity(overrides.font_dirs.len());
        for d in &overrides.font_dirs {
            confined.push(confine_path(d, config.workspace_root.as_deref())?);
        }
        cfg.font_dirs = confined;
    }
    if let Some(sys) = overrides.system_fonts
        && (config.workspace_root.is_none() || config.fonts.allow_system_fonts || !sys)
    {
        cfg.allow_system_fonts = sys;
    }
    if let Some(loc) = locale {
        cfg.locale = loc;
    }
    Ok(cfg)
}

fn is_pptx_path(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "pptx" | "potx"))
}

fn load_deck_arg(
    deck_val: Option<Value>,
    input_path: Option<&Path>,
    root: Option<&Path>,
) -> Result<(Deck, PathBuf), String> {
    match (deck_val, input_path) {
        (Some(v), None) => {
            let text = serde_json::to_string(&v).map_err(|e| format!("invalid deck: {e}"))?;
            let deck =
                Deck::from_json_deck_or_figure(&text).map_err(|e| format!("invalid deck: {e}"))?;
            deck.validate().map_err(|e| e.to_string())?;
            let base = root
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("."));
            Ok((deck, base))
        }
        (None, Some(p)) => {
            let cp = confine_path(p, root)?;
            let raw = read_file_bounded(&cp, MAX_XML_PART_BYTES).map_err(|e| e.to_string())?;
            let text = String::from_utf8(raw).map_err(|e| e.to_string())?;
            let deck =
                Deck::from_json_deck_or_figure(&text).map_err(|e| format!("invalid deck: {e}"))?;
            deck.validate().map_err(|e| e.to_string())?;
            let base = cp
                .parent()
                .filter(|d| !d.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf();
            Ok((deck, base))
        }
        (Some(_), Some(_)) => Err("provide either 'deck' or 'input_path', not both".into()),
        (None, None) => Err("missing required 'deck' or 'input_path'".into()),
    }
}

fn effective_asset_root(
    requested: Option<PathBuf>,
    root: Option<&Path>,
) -> Result<Option<PathBuf>, String> {
    match confine_opt(requested, root)? {
        Some(p) => Ok(Some(p)),
        None => Ok(root.map(Path::to_path_buf)),
    }
}

fn default_true_mcp() -> bool {
    true
}

type ToolResult<T = String> = Result<T, Box<dyn std::error::Error>>;

fn dispatch_tool(name: &str, args: Value, config: &McpConfig) -> ToolResult {
    let root = config.workspace_root.as_deref();
    match name {
        "get_schemas" => {
            let which = args.get("which").and_then(Value::as_str).unwrap_or("both");
            let val = match which {
                "layout-ir" => serde_json::to_value(layout_ir_json_schema())?,
                "figure" => serde_json::to_value(figure_json_schema())?,
                "critique-report" => serde_json::to_value(critique_json_schema())?,
                "pptx-edit-plan" => serde_json::to_value(pptx_edit_plan_json_schema())?,
                "both" => json!({
                    "layout_ir": layout_ir_json_schema(),
                    "critique_report": critique_json_schema(),
                }),
                "all" => json!({
                    "layout_ir": layout_ir_json_schema(),
                    "figure": figure_json_schema(),
                    "critique_report": critique_json_schema(),
                    "pptx_edit_plan": pptx_edit_plan_json_schema(),
                }),
                other => return Err(format!("unknown schema '{other}'").into()),
            };
            Ok(serde_json::to_string(&val)?)
        }
        "list_templates" => {
            let list = crate::templates::list_templates();
            Ok(serde_json::to_string(&json!({ "templates": list }))?)
        }
        "build_from_template" => {
            #[derive(Deserialize)]
            struct Args {
                template: String,
                #[serde(default)]
                params: Value,
                svg_path: Option<PathBuf>,
                #[serde(default)]
                svg_text_to_path: bool,
                png_path: Option<PathBuf>,
                png_scale: Option<f32>,
                #[serde(default)]
                balanced_png: bool,
                #[serde(default)]
                quantize_png: bool,
                #[serde(default)]
                debug_overlay: bool,
                pdf_path: Option<PathBuf>,
                #[serde(default)]
                pdf_outlined: bool,
                pptx_path: Option<PathBuf>,
                max_image_dpi: Option<f32>,
                image_quality: Option<u8>,
                #[serde(default = "default_true_mcp")]
                auto_patch: bool,
                max_iters: Option<usize>,
                #[serde(flatten)]
                fonts: FontOverrides,
            }
            let a: Args = serde_json::from_value(args)?;
            let deck = crate::templates::build_template(&a.template, &a.params)?;
            let deck_val = serde_json::to_value(&deck)?;
            let mut forwarded = json!({
                "figure": deck_val,
                "svg_path": a.svg_path,
                "svg_text_to_path": a.svg_text_to_path,
                "png_path": a.png_path,
                "png_scale": a.png_scale,
                "balanced_png": a.balanced_png,
                "quantize_png": a.quantize_png,
                "debug_overlay": a.debug_overlay,
                "pdf_path": a.pdf_path,
                "pdf_outlined": a.pdf_outlined,
                "pptx_path": a.pptx_path,
                "max_image_dpi": a.max_image_dpi,
                "image_quality": a.image_quality,
                "auto_patch": a.auto_patch,
                "max_iters": a.max_iters,
                "font_dirs": a.fonts.font_dirs,
            });
            if let Some(sf) = a.fonts.system_fonts
                && let Some(obj) = forwarded.as_object_mut()
            {
                obj.insert("system_fonts".into(), json!(sf));
            }
            dispatch_tool("build_figure", forwarded, config)
        }
        "build_figure" => {
            #[derive(Deserialize)]
            struct Args {
                figure: Option<Value>,
                input_path: Option<PathBuf>,
                svg_path: Option<PathBuf>,
                #[serde(default)]
                svg_text_to_path: bool,
                png_path: Option<PathBuf>,
                png_scale: Option<f32>,
                #[serde(default)]
                balanced_png: bool,
                #[serde(default)]
                quantize_png: bool,
                #[serde(default)]
                debug_overlay: bool,
                pdf_path: Option<PathBuf>,
                #[serde(default)]
                pdf_outlined: bool,
                pptx_path: Option<PathBuf>,
                max_image_dpi: Option<f32>,
                image_quality: Option<u8>,
                #[serde(default)]
                auto_patch: bool,
                max_iters: Option<usize>,
                asset_root: Option<PathBuf>,
                #[serde(flatten)]
                fonts: FontOverrides,
            }
            let a: Args = serde_json::from_value(args)?;
            let svg_path = confine_opt(a.svg_path, root)?;
            let png_path = confine_opt(a.png_path, root)?;
            let pdf_path = confine_opt(a.pdf_path, root)?;
            let pptx_path = confine_opt(a.pptx_path, root)?;
            let asset_root = effective_asset_root(a.asset_root, root)?;
            let (deck, base_dir) = load_deck_arg(a.figure, a.input_path.as_deref(), root)?;
            let fcfg = build_font_config(config, &a.fonts, Some(deck.meta.locale.clone()))?;
            let mut meas = CosmicMeasurer::new(fcfg)?;
            let mut assets = AssetStore::new();
            let lopts = LayoutOptions {
                base_dir,
                asset_root,
            };
            let loop_opts = LoopOptions {
                auto_patch: a.auto_patch,
                max_iters: a.max_iters.unwrap_or(6),
                stop_on_zero_errors: false,
            };
            let res = run_pipeline_with_assets(deck, &mut meas, &mut assets, &lopts, &loop_opts)?;
            let slide = res
                .resolved
                .slides
                .first()
                .ok_or("figure produced 0 artboards")?;

            let mut svg_out = None;
            if let Some(sp) = svg_path {
                write_slide_svg(
                    slide,
                    &res.resolved.canvas,
                    &res.resolved.theme,
                    &mut meas,
                    &assets,
                    &sp,
                    &SvgOptions {
                        text_to_path: a.svg_text_to_path,
                        embed_images: true,
                        max_image_dpi: a.max_image_dpi,
                        image_quality: a.image_quality.unwrap_or(85),
                    },
                )?;
                svg_out = Some(sp.display().to_string());
            }

            let mut png_out = None;
            if let Some(pp) = png_path {
                let mut decoded = std::collections::HashMap::new();
                let filtered: Vec<&crate::critique::CritiqueIssue> = res
                    .report
                    .issues
                    .iter()
                    .filter(|i| i.slide_id == slide.id)
                    .collect();
                let pm = render_slide_pixmap(
                    slide,
                    &res.resolved.canvas,
                    &res.resolved.theme,
                    &mut meas,
                    &assets,
                    &mut decoded,
                    Some(&filtered),
                    &RenderOptions {
                        scale: a.png_scale.unwrap_or(2.0),
                        draw_safe_margin: a.debug_overlay,
                        draw_critique_overlay: a.debug_overlay,
                        fast_png: !a.balanced_png,
                        quantize_png: a.quantize_png,
                    },
                )?;
                let bytes = if a.quantize_png {
                    encode_pixmap_png_quantized(&pm, 256)
                } else {
                    encode_pixmap_png(&pm, !a.balanced_png)
                }?;
                write_file_atomic(&pp, &bytes)?;
                png_out = Some(pp.display().to_string());
            }

            let mut pdf_out = None;
            if let Some(pdfp) = pdf_path {
                pdf_out = Some(export_pdf_slide_mcp(
                    slide,
                    &res.resolved.canvas,
                    &res.resolved.theme,
                    &res.resolved.title,
                    &mut meas,
                    &assets,
                    &pdfp,
                    a.pdf_outlined,
                    a.max_image_dpi,
                    a.image_quality.unwrap_or(85),
                )?);
            }

            let mut export_rep = None;
            if let Some(pptx_p) = pptx_path {
                let rep = export_pptx_with_assets(
                    &res.resolved,
                    &assets,
                    &pptx_p,
                    &ExportOptions {
                        max_image_dpi: a.max_image_dpi,
                        image_quality: a.image_quality.unwrap_or(85),
                        ..Default::default()
                    },
                )?;
                export_rep = Some(rep);
            }

            Ok(serde_json::to_string(&json!({
                "canvas_pt": [res.resolved.canvas.width_pt, res.resolved.canvas.height_pt],
                "iterations": res.iterations,
                "applied_patches": res.applied_patches,
                "report": res.report,
                "svg": svg_out,
                "png": png_out,
                "pdf": pdf_out,
                "pptx": export_rep,
            }))?)
        }
        "critique_figure" => {
            #[derive(Deserialize)]
            struct Args {
                figure: Option<Value>,
                input_path: Option<PathBuf>,
                asset_root: Option<PathBuf>,
                #[serde(flatten)]
                fonts: FontOverrides,
            }
            let a: Args = serde_json::from_value(args)?;
            let asset_root = effective_asset_root(a.asset_root, root)?;
            let (deck, base_dir) = load_deck_arg(a.figure, a.input_path.as_deref(), root)?;
            let fcfg = build_font_config(config, &a.fonts, Some(deck.meta.locale.clone()))?;
            let mut meas = CosmicMeasurer::new(fcfg)?;
            let mut assets = AssetStore::new();
            let lopts = LayoutOptions {
                base_dir,
                asset_root,
            };
            let resolved = layout_deck_with_assets(&deck, &mut meas, &mut assets, &lopts)?;
            let rep = crate::critique::critique_deck(&deck, &resolved);
            Ok(serde_json::to_string(&rep)?)
        }
        "build_deck" => {
            #[derive(Deserialize)]
            struct Args {
                deck: Option<Value>,
                input_path: Option<PathBuf>,
                pptx_path: Option<PathBuf>,
                svg_dir: Option<PathBuf>,
                #[serde(default)]
                svg_text_to_path: bool,
                pdf_path: Option<PathBuf>,
                #[serde(default)]
                pdf_outlined: bool,
                png_dir: Option<PathBuf>,
                png_scale: Option<f32>,
                #[serde(default)]
                balanced_png: bool,
                #[serde(default)]
                quantize_png: bool,
                thumbnail_path: Option<PathBuf>,
                template_path: Option<PathBuf>,
                #[serde(default)]
                preserve_slides: bool,
                layout_part: Option<String>,
                #[serde(default)]
                inline_chart_data: bool,
                max_image_dpi: Option<f32>,
                image_quality: Option<u8>,
                #[serde(default)]
                auto_patch: bool,
                max_iters: Option<usize>,
                #[serde(default)]
                validate_pptx: bool,
                asset_root: Option<PathBuf>,
                #[serde(flatten)]
                fonts: FontOverrides,
            }
            let a: Args = serde_json::from_value(args)?;
            let png_dir = confine_opt(a.png_dir, root)?;
            let svg_dir = confine_opt(a.svg_dir, root)?;
            let pdf_path = confine_opt(a.pdf_path, root)?;
            let thumbnail_path = confine_opt(a.thumbnail_path, root)?;
            let pptx_path = confine_opt(a.pptx_path, root)?;
            let template_path = confine_opt(a.template_path, root)?;
            let asset_root = effective_asset_root(a.asset_root, root)?;
            let (deck, base_dir) = load_deck_arg(a.deck, a.input_path.as_deref(), root)?;
            let fcfg = build_font_config(config, &a.fonts, Some(deck.meta.locale.clone()))?;
            let mut meas = CosmicMeasurer::new(fcfg)?;
            let mut assets = AssetStore::new();
            let lopts = LayoutOptions {
                base_dir,
                asset_root,
            };
            let loop_opts = LoopOptions {
                auto_patch: a.auto_patch,
                max_iters: a.max_iters.unwrap_or(6),
                stop_on_zero_errors: false,
            };
            let res = run_pipeline_with_assets(deck, &mut meas, &mut assets, &lopts, &loop_opts)?;

            let mut png_paths = Vec::new();
            if let Some(dir) = png_dir {
                let paths = render_deck_pngs(
                    &res.resolved,
                    &mut meas,
                    &assets,
                    Some(&res.report),
                    &dir,
                    &RenderOptions {
                        scale: a.png_scale.unwrap_or(1.5),
                        fast_png: !a.balanced_png,
                        quantize_png: a.quantize_png,
                        ..Default::default()
                    },
                )?;
                png_paths = paths.into_iter().map(|p| p.display().to_string()).collect();
            }
            let mut thumb_out = None;
            if let Some(tp) = thumbnail_path {
                let bytes = render_thumbnail_grid(
                    &res.resolved,
                    &mut meas,
                    &assets,
                    &ThumbnailOptions {
                        fast_png: !a.balanced_png,
                        quantize_png: a.quantize_png,
                        ..Default::default()
                    },
                )?;
                write_file_atomic(&tp, &bytes)?;
                thumb_out = Some(tp.display().to_string());
            }
            let mut export_rep = None;
            let mut val_rep = None;
            if let Some(pp) = pptx_path {
                let mut eopts = ExportOptions {
                    template_pptx: template_path,
                    preserve_existing_slides: a.preserve_slides,
                    embed_chart_workbooks: !a.inline_chart_data,
                    max_image_dpi: a.max_image_dpi,
                    image_quality: a.image_quality.unwrap_or(85),
                    ..Default::default()
                };
                if let Some(lp) = a.layout_part {
                    eopts.default_layout_part = lp;
                }
                let rep = export_pptx_with_assets(&res.resolved, &assets, &pp, &eopts)?;
                if a.validate_pptx {
                    val_rep = Some(validate_pptx(&pp)?);
                }
                export_rep = Some(rep);
            }
            let mut svg_paths = Vec::new();
            if let Some(sdir) = svg_dir {
                let paths = export_deck_svgs(
                    &res.resolved,
                    &mut meas,
                    &assets,
                    &sdir,
                    &SvgOptions {
                        text_to_path: a.svg_text_to_path,
                        embed_images: true,
                        max_image_dpi: a.max_image_dpi,
                        image_quality: a.image_quality.unwrap_or(85),
                    },
                )?;
                svg_paths = paths.into_iter().map(|p| p.display().to_string()).collect();
            }
            let mut pdf_out = None;
            if let Some(pdfp) = pdf_path {
                pdf_out = Some(export_pdf_deck_mcp(
                    &res.resolved,
                    &mut meas,
                    &assets,
                    &pdfp,
                    a.pdf_outlined,
                    a.max_image_dpi,
                    a.image_quality.unwrap_or(85),
                )?);
            }
            Ok(serde_json::to_string(&json!({
                "iterations": res.iterations,
                "applied_patches": res.applied_patches,
                "report": res.report,
                "png_paths": png_paths,
                "svg_paths": svg_paths,
                "pdf": pdf_out,
                "thumbnail": thumb_out,
                "export": export_rep,
                "validation": val_rep,
            }))?)
        }
        "critique_deck" => {
            #[derive(Deserialize)]
            struct Args {
                deck: Option<Value>,
                input_path: Option<PathBuf>,
                asset_root: Option<PathBuf>,
                #[serde(flatten)]
                fonts: FontOverrides,
            }
            let a: Args = serde_json::from_value(args)?;
            let asset_root = effective_asset_root(a.asset_root, root)?;
            if let Some(p) = a.input_path.as_deref()
                && a.deck.is_none()
                && is_pptx_path(p)
            {
                let cp = confine_path(p, root)?;
                let fcfg = build_font_config(config, &a.fonts, None)?;
                let mut meas = CosmicMeasurer::new(fcfg)?;
                let loaded = read_pptx(&cp, Some(&mut meas))?;
                let c = DeckConstraints {
                    check_safe_margin: false,
                    ..Default::default()
                };
                let rep = critique_resolved(&c, &loaded.resolved);
                return Ok(serde_json::to_string(&rep)?);
            }
            let (deck, base_dir) = load_deck_arg(a.deck, a.input_path.as_deref(), root)?;
            let fcfg = build_font_config(config, &a.fonts, Some(deck.meta.locale.clone()))?;
            let mut meas = CosmicMeasurer::new(fcfg)?;
            let mut assets = AssetStore::new();
            let lopts = LayoutOptions {
                base_dir,
                asset_root,
            };
            let resolved = layout_deck_with_assets(&deck, &mut meas, &mut assets, &lopts)?;
            let rep = crate::critique::critique_deck(&deck, &resolved);
            Ok(serde_json::to_string(&rep)?)
        }
        "fix_pptx" => {
            #[derive(Deserialize)]
            struct Args {
                input_path: PathBuf,
                output_path: PathBuf,
                max_iters: Option<usize>,
                #[serde(default)]
                keep_spc_pct: bool,
                min_font_pt: Option<f32>,
                min_caption_font_pt: Option<f32>,
                #[serde(flatten)]
                fonts: FontOverrides,
            }
            let a: Args = serde_json::from_value(args)?;
            let in_p = confine_path(&a.input_path, root)?;
            let out_p = confine_path(&a.output_path, root)?;
            let fcfg = build_font_config(config, &a.fonts, None)?;
            let mut meas = CosmicMeasurer::new(fcfg)?;
            let mut fopts = FixOptions {
                max_iters: a.max_iters.unwrap_or(6),
                normalize_line_spacing: !a.keep_spc_pct,
                ..Default::default()
            };
            if let Some(m) = a.min_font_pt {
                fopts.min_font_pt = m;
            }
            if let Some(m) = a.min_caption_font_pt {
                fopts.min_caption_font_pt = m;
            }
            let rep = fix_pptx(&in_p, &out_p, &mut meas, &fopts)?;
            Ok(serde_json::to_string(&rep)?)
        }
        "render_pptx" => {
            #[derive(Deserialize)]
            struct Args {
                input_path: PathBuf,
                png_dir: Option<PathBuf>,
                svg_dir: Option<PathBuf>,
                #[serde(default)]
                svg_text_to_path: bool,
                pdf_path: Option<PathBuf>,
                #[serde(default)]
                pdf_outlined: bool,
                thumbnail_path: Option<PathBuf>,
                scale: Option<f32>,
                #[serde(default)]
                balanced_png: bool,
                #[serde(default)]
                quantize_png: bool,
                #[serde(default)]
                debug_overlay: bool,
                max_image_dpi: Option<f32>,
                image_quality: Option<u8>,
                #[serde(flatten)]
                fonts: FontOverrides,
            }
            let a: Args = serde_json::from_value(args)?;
            if a.png_dir.is_none()
                && a.svg_dir.is_none()
                && a.pdf_path.is_none()
                && a.thumbnail_path.is_none()
            {
                return Err(
                    "provide at least one of 'png_dir', 'svg_dir', 'pdf_path', or 'thumbnail_path'"
                        .into(),
                );
            }
            let in_p = confine_path(&a.input_path, root)?;
            let png_dir = confine_opt(a.png_dir, root)?;
            let svg_dir = confine_opt(a.svg_dir, root)?;
            let pdf_path = confine_opt(a.pdf_path, root)?;
            let thumbnail_path = confine_opt(a.thumbnail_path, root)?;
            let (resolved, assets, constraints, mut meas) = if is_pptx_path(&in_p) {
                let fcfg = build_font_config(config, &a.fonts, None)?;
                let mut meas = CosmicMeasurer::new(fcfg)?;
                let loaded = read_pptx(&in_p, Some(&mut meas))?;
                let c = DeckConstraints {
                    check_safe_margin: false,
                    ..Default::default()
                };
                (loaded.resolved, loaded.assets, c, meas)
            } else {
                let (deck, base_dir) = load_deck_arg(None, Some(&in_p), root)?;
                let fcfg = build_font_config(config, &a.fonts, Some(deck.meta.locale.clone()))?;
                let mut meas = CosmicMeasurer::new(fcfg)?;
                let mut assets = AssetStore::new();
                let res = layout_deck_with_assets(
                    &deck,
                    &mut meas,
                    &mut assets,
                    &LayoutOptions {
                        base_dir,
                        asset_root: root.map(Path::to_path_buf),
                    },
                )?;
                (res, assets, deck.constraints, meas)
            };
            let report = a
                .debug_overlay
                .then(|| critique_resolved(&constraints, &resolved));
            let mut png_paths = Vec::new();
            if let Some(dir) = png_dir {
                let paths = render_deck_pngs(
                    &resolved,
                    &mut meas,
                    &assets,
                    report.as_ref(),
                    &dir,
                    &RenderOptions {
                        scale: a.scale.unwrap_or(1.5),
                        draw_safe_margin: a.debug_overlay,
                        draw_critique_overlay: a.debug_overlay,
                        fast_png: !a.balanced_png,
                        quantize_png: a.quantize_png,
                    },
                )?;
                png_paths = paths.into_iter().map(|p| p.display().to_string()).collect();
            }
            let mut thumb_out = None;
            if let Some(tp) = thumbnail_path {
                let bytes = render_thumbnail_grid(
                    &resolved,
                    &mut meas,
                    &assets,
                    &ThumbnailOptions {
                        fast_png: !a.balanced_png,
                        quantize_png: a.quantize_png,
                        ..Default::default()
                    },
                )?;
                write_file_atomic(&tp, &bytes)?;
                thumb_out = Some(tp.display().to_string());
            }
            let mut svg_paths = Vec::new();
            if let Some(sdir) = svg_dir {
                let paths = export_deck_svgs(
                    &resolved,
                    &mut meas,
                    &assets,
                    &sdir,
                    &SvgOptions {
                        text_to_path: a.svg_text_to_path,
                        embed_images: true,
                        max_image_dpi: a.max_image_dpi,
                        image_quality: a.image_quality.unwrap_or(85),
                    },
                )?;
                svg_paths = paths.into_iter().map(|p| p.display().to_string()).collect();
            }
            let mut pdf_out = None;
            if let Some(pdfp) = pdf_path {
                pdf_out = Some(export_pdf_deck_mcp(
                    &resolved,
                    &mut meas,
                    &assets,
                    &pdfp,
                    a.pdf_outlined,
                    a.max_image_dpi,
                    a.image_quality.unwrap_or(85),
                )?);
            }
            Ok(serde_json::to_string(&json!({
                "png_paths": png_paths,
                "svg_paths": svg_paths,
                "pdf": pdf_out,
                "thumbnail": thumb_out,
            }))?)
        }
        "inspect_pptx" => {
            let path = args
                .get("input_path")
                .and_then(Value::as_str)
                .ok_or("missing 'input_path'")?;
            let cp = confine_path(Path::new(path), root)?;
            let fmt = args.get("format").and_then(Value::as_str).unwrap_or("json");
            let loaded = read_pptx(&cp, None)?;
            if fmt == "markdown" {
                Ok(format_inventory_markdown(&loaded.inventory))
            } else {
                Ok(serde_json::to_string(&loaded.inventory)?)
            }
        }
        "replace_pptx" => {
            #[derive(Deserialize)]
            struct Args {
                input_path: PathBuf,
                output_path: PathBuf,
                #[serde(default)]
                variables: BTreeMap<String, String>,
                #[serde(default)]
                shapes: BTreeMap<String, BTreeMap<String, Vec<String>>>,
                #[serde(default)]
                auto_fix: bool,
                #[serde(flatten)]
                fonts: FontOverrides,
            }
            let a: Args = serde_json::from_value(args)?;
            let in_p = confine_path(&a.input_path, root)?;
            let out_p = confine_path(&a.output_path, root)?;
            let spec = ReplaceSpec {
                variables: a.variables,
                shapes: a.shapes,
            };
            let rep = replace_pptx(&in_p, &out_p, &spec)?;
            let mut fix_rep = None;
            if a.auto_fix {
                let fcfg = build_font_config(config, &a.fonts, None)?;
                let mut meas = CosmicMeasurer::new(fcfg)?;
                fix_rep = Some(fix_pptx(&out_p, &out_p, &mut meas, &FixOptions::default())?);
            }
            Ok(serde_json::to_string(
                &json!({ "replace": rep, "fix": fix_rep }),
            )?)
        }
        "validate_pptx" => {
            #[derive(Deserialize)]
            struct Args {
                input_path: PathBuf,
                #[serde(default)]
                critique: bool,
                #[serde(flatten)]
                fonts: FontOverrides,
            }
            let a: Args = serde_json::from_value(args)?;
            let in_p = confine_path(&a.input_path, root)?;
            let val = validate_pptx(&in_p)?;
            let mut crep = None;
            if a.critique {
                let fcfg = build_font_config(config, &a.fonts, None)?;
                let mut meas = CosmicMeasurer::new(fcfg)?;
                let loaded = read_pptx(&in_p, Some(&mut meas))?;
                let c = DeckConstraints {
                    check_safe_margin: false,
                    ..Default::default()
                };
                crep = Some(critique_resolved(&c, &loaded.resolved));
            }
            Ok(serde_json::to_string(
                &json!({ "validation": val, "critique": crep }),
            )?)
        }
        "edit_pptx" => {
            #[derive(Deserialize)]
            struct Args {
                input_path: PathBuf,
                output_path: PathBuf,
                plan: Option<Value>,
                ops_path: Option<PathBuf>,
                auto_fix_scope: Option<AutoFixScope>,
                max_image_dpi: Option<f32>,
                image_quality: Option<u8>,
                diff_dir: Option<PathBuf>,
                diff_scale: Option<f32>,
                asset_root: Option<PathBuf>,
                min_font_pt: Option<f32>,
                min_caption_font_pt: Option<f32>,
                max_iters: Option<usize>,
                #[serde(flatten)]
                fonts: FontOverrides,
            }
            let a: Args = serde_json::from_value(args)?;
            let inp = confine_path(&a.input_path, root)?;
            let outp = confine_path(&a.output_path, root)?;
            let diff_dir = confine_opt(a.diff_dir, root)?;
            let asset_root = effective_asset_root(a.asset_root, root)?;
            let (plan, base_dir): (PptxEditPlan, PathBuf) = match (a.plan, a.ops_path) {
                (Some(v), None) => {
                    let p: PptxEditPlan =
                        serde_json::from_value(v).map_err(|e| format!("invalid edit plan: {e}"))?;
                    let base = root
                        .map(Path::to_path_buf)
                        .unwrap_or_else(|| PathBuf::from("."));
                    (p, base)
                }
                (None, Some(op_file)) => {
                    let cop = confine_path(&op_file, root)?;
                    let raw = read_file_bounded(&cop, MAX_XML_PART_BYTES)?;
                    let text = String::from_utf8(raw)?;
                    let p: PptxEditPlan = serde_json::from_str(&text)
                        .map_err(|e| format!("invalid edit plan: {e}"))?;
                    let base = cop
                        .parent()
                        .filter(|d| !d.as_os_str().is_empty())
                        .unwrap_or_else(|| Path::new("."))
                        .to_path_buf();
                    (p, base)
                }
                (Some(_), Some(_)) => {
                    return Err("provide either 'plan' or 'ops_path', not both".into());
                }
                (None, None) => {
                    return Err("missing required 'plan' or 'ops_path'".into());
                }
            };

            let fcfg = build_font_config(config, &a.fonts, None)?;
            let mut meas = CosmicMeasurer::new(fcfg)?;
            let eopts = EditOptions {
                base_dir,
                asset_root,
                auto_fix_scope_override: a.auto_fix_scope,
                max_image_dpi_override: a.max_image_dpi,
                image_quality_override: a.image_quality,
                diff_dir,
                diff_scale: a.diff_scale.unwrap_or(1.5),
                min_font_pt: a.min_font_pt.unwrap_or(12.0),
                min_caption_font_pt: a.min_caption_font_pt.unwrap_or(10.0),
                max_fix_iters: a.max_iters.unwrap_or(6),
            };
            let rep = edit_pptx(&inp, &outp, &plan, Some(&mut meas), &eopts)?;
            Ok(serde_json::to_string(&rep)?)
        }
        other => Err(format!("unknown tool '{other}'").into()),
    }
}

#[cfg(feature = "pdf")]
#[allow(clippy::too_many_arguments)]
fn export_pdf_deck_mcp(
    resolved: &crate::layout::ResolvedDeck,
    meas: &mut CosmicMeasurer,
    assets: &AssetStore,
    pdf_path: &Path,
    outlined_text: bool,
    max_image_dpi: Option<f32>,
    image_quality: u8,
) -> ToolResult<Value> {
    let rep = export_deck_pdf(
        resolved,
        meas,
        assets,
        pdf_path,
        &PdfOptions {
            outlined_text,
            max_image_dpi,
            image_quality,
        },
    )?;
    Ok(json!({
        "path": pdf_path.display().to_string(),
        "pages": rep.pages,
        "bytes": rep.bytes,
        "fonts_embedded": rep.fonts_embedded,
    }))
}

#[cfg(not(feature = "pdf"))]
#[allow(clippy::too_many_arguments)]
fn export_pdf_deck_mcp(
    _resolved: &crate::layout::ResolvedDeck,
    _meas: &mut CosmicMeasurer,
    _assets: &AssetStore,
    _pdf_path: &Path,
    _outlined_text: bool,
    _max_image_dpi: Option<f32>,
    _image_quality: u8,
) -> ToolResult<Value> {
    Err("PDF export requires the `pdf` feature (enabled by default)".into())
}

#[cfg(feature = "pdf")]
#[allow(clippy::too_many_arguments)]
fn export_pdf_slide_mcp(
    slide: &crate::layout::ResolvedSlide,
    canvas: &crate::ir::Canvas,
    theme: &crate::ir::Theme,
    title: &str,
    meas: &mut CosmicMeasurer,
    assets: &AssetStore,
    pdf_path: &Path,
    outlined_text: bool,
    max_image_dpi: Option<f32>,
    image_quality: u8,
) -> ToolResult<Value> {
    let rep = export_slide_pdf(
        slide,
        canvas,
        theme,
        title,
        meas,
        assets,
        pdf_path,
        &PdfOptions {
            outlined_text,
            max_image_dpi,
            image_quality,
        },
    )?;
    Ok(json!({
        "path": pdf_path.display().to_string(),
        "pages": rep.pages,
        "bytes": rep.bytes,
        "fonts_embedded": rep.fonts_embedded,
    }))
}

#[cfg(not(feature = "pdf"))]
#[allow(clippy::too_many_arguments)]
fn export_pdf_slide_mcp(
    _slide: &crate::layout::ResolvedSlide,
    _canvas: &crate::ir::Canvas,
    _theme: &crate::ir::Theme,
    _title: &str,
    _meas: &mut CosmicMeasurer,
    _assets: &AssetStore,
    _pdf_path: &Path,
    _outlined_text: bool,
    _max_image_dpi: Option<f32>,
    _image_quality: u8,
) -> ToolResult<Value> {
    Err("PDF export requires the `pdf` feature (enabled by default)".into())
}

#[cfg(test)]
mod tests {
    use super::confine_path;
    use std::path::Path;

    #[test]
    fn confine_path_rejects_windows_reserved_device_names() {
        let root = std::env::temp_dir();
        for bad in ["CON", "nul", "PRN.pptx", "sub/COM1.png", "a/LPT9.pdf"] {
            assert!(
                confine_path(Path::new(bad), None).is_err(),
                "expected '{bad}' to be rejected without root"
            );
            assert!(
                confine_path(Path::new(bad), Some(&root)).is_err(),
                "expected '{bad}' to be rejected with root"
            );
        }
        assert!(confine_path(Path::new("out/report.pptx"), None).is_ok());
        assert!(confine_path(Path::new("report.pptx"), Some(&root)).is_ok());
    }
}
