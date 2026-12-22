---
name: rust-pptx
description: Generate, audit, auto-fix, preview, and edit native editable `.pptx` presentations using the single-binary `rust-pptx` CLI or its built-in stdio MCP server (`rust-pptx mcp`). Use whenever creating slide decks from structured JSON (`Layout IR`), eliminating PowerPoint text overflow/overlap/line-spacing bloat, rendering fast PNG previews without LibreOffice, or modifying existing `.pptx` packages.
---

# rust-pptx Workflow

`rust-pptx` is a pure-Rust, single-binary presentation & 2D vector figure engine ("one core, four outputs + `--critique` audit loop"):
- **Layout & measure**: `taffy` (Flex/Grid, 12 publication/poster/wireframe canvas presets, `auto_height`, anchor-to-anchor Bezier/elbow/bracket connectors, declarative `DensityPreset`: `presentation` / `executive_dense` / `academic_figure`) + `cosmic-text` (deterministic explicit font mounting, CJK/Latin fallback, effective-font report).
- **Media pipeline**: PNG, JPEG, SVG, pure-Rust **WebP** (lossy, lossless, RGBA alpha), and **GIF** inputs auto-transcoded to universal OOXML/PDF/SVG formats; optional anti-aliased downsampling via `--max-image-dpi <dpi>` and `--image-quality <1..=100>` across `build`, `figure`, `template build`, `render`, `clean`, and MCP tools (preserves original lossless bytes when omitted).
- **Preview & Vector Export**:
  - **SVG** (`--svg` / `--svg-dir`): native vector SVG 1.1 with semantic layer IDs, pre-wrapped editable `<text><tspan>` or `--svg-text-to-path` exact glyph outlines via `ttf-parser`.
  - **PDF** (`--pdf`): pure-Rust font-subsetted vector PDF (`krilla` — Type0/CIDFontType2 + ToUnicode CMap, 100% Ctrl+F searchable & copyable CJK+Latin, IEEE/arXiv ready; `--pdf-outlined` optional).
  - **PNG** (`--png` / `--png-dir`): fast `tiny-skia` / `resvg` previews and contact-sheet thumbnails (`--balanced-png` or `--quantize-png`).
  - **PPTX** (`--pptx`): native editable ECMA-376 `.pptx` with `<a:spcPts>` exact line spacing, `<a:pattFill>` architectural surface patterns, publication chart OOXML (`<c:smooth>`, `<c:errBars>`, `<a:prstDash>`, dark/light theme `<c:txPr>`, `<c:manualLayout>` + native editable DrawingML forecast band/threshold overlays), embedded `.xlsx` chart workbooks, native `<a:custGeom>` connectors, dark-slide hyperlink color mapping, and template cloning.

## Font Mounting (Required for Deterministic Shaping)

By default, `rust-pptx` does **not** scan OS fonts. Pass `--font-dir <file-or-dir>` (repeatable) — or `--system-fonts` when exact portability is not needed:

```bash
# Example (Windows Latin + CJK):
--font-dir C:\Windows\Fonts\segoeui.ttf \
--font-dir C:\Windows\Fonts\segoeuib.ttf \
--font-dir C:\Windows\Fonts\msyh.ttc \
--font-dir C:\Windows\Fonts\msyhbd.ttc
```

## 1. Create a Deck from Scratch (Generate → Critique → Patch → Export)

1. Export or inspect the **4 frozen `v1.0.0` Draft 2020-12 JSON Schemas** (`layout-ir`, `figure`, `critique-report`, `pptx-edit-plan`) if you need exact field names:
   ```bash
   rust-pptx schema --out-dir schemas
   ```
   Key node `kind.type` values: `title`, `subtitle`, `body`, `bullet_list`, `cards`, `container`, `table`, `chart_slot`, `image`, `decor`.
2. Write a `Layout IR` JSON file (16:9 `960x540` pt default, `"schema_version": "1.0.0"`, backward-compatible with `"0.2.0"`). Prefer `"line_spacing_mode": "exact_pt"`.
3. Build, auto-patch monotonically, validate OPC/OOXML, and render previews:
   ```bash
   rust-pptx build deck.json \
     --font-dir ./fonts \
     --density-preset presentation \
     --max-image-dpi 220 \
     --auto-patch --emit-patched deck.patched.json \
     --critique critique.json --fail-on-critique \
     --png-dir ./previews --quantize-png \
     --thumbnail ./previews/grid.png \
     --pptx deck.pptx --validate-pptx
   ```
   - Use `--density-preset executive-dense` (or `"constraints": { "preset": "executive_dense" }` in IR JSON) for information-dense executive one-pagers (`8.5pt` body / `7.5pt` caption / `16pt` title / `25-90%` density), or `academic-figure` for compact scientific layouts. Per-field overrides in `constraints` take precedence over preset defaults.
   - Exit code `0`: passed (`error_count == 0`, or also `warning_count == 0` with `--strict`).
   - Exit code `2`: remaining critique errors (or warnings under `--strict`). Read `critique.json` (`TEXT_OVERFLOW`, `ELEMENT_OVERLAP`, `CLIPPED_SLIDE`, `FONT_TOO_SMALL`, `LOW_CONTRAST`, `DENSITY_TOO_HIGH`), shorten copy or adjust layout in `deck.patched.json`, and rebuild.
   - Visually inspect `./previews/grid.png` and individual slides whenever checking aesthetics, chart labels, or crops.
4. To reuse a corporate template/master/theme:
   ```bash
   rust-pptx build deck.json --template brand.pptx --layout-part ppt/slideLayouts/slideLayout1.xml --pptx out.pptx --font-dir ./fonts
   ```
   Add `--preserve-slides` to append generated slides after existing slides.

## 2. Fast Path: Populate a Built-In Studio Template (`template`)

Instead of hand-writing a 300-line JSON IR, populate one of the 5 built-in publication/studio templates (`economist_spread`, `linear_kpi_card`, `nature_multipanel`, `bauhaus_poster`, `cad_redline_spec`) with a concise params JSON (all omitted keys keep curated defaults; any node can also be targeted via `node_overrides`):

```bash
# Inspect template IDs, canvas dimensions, and parameter docs
rust-pptx template list --json

# Render a parameterized template to SVG + 2x PNG + PDF + editable PPTX
rust-pptx template build economist_spread \
  --params params.json \
  --system-fonts --auto-patch --strict --fail-on-critique \
  --svg out.svg --png out.png --pdf out.pdf --pptx out.pptx
```

## 3. Create Custom 2D Vector Figures, Cards, Posters & UI Wireframes (`figure`)

Replaces Figma MCP + blind hand-written SVG for academic figures (`ieee_single`, `ieee_double`, `neurips`, `nature_double`), comparison cards (`card` + `auto_height: true`), posters (`poster_a4`), UI wireframes (`wireframe_desktop`, `wireframe_mobile`, `browser_frame`, `phone_frame`, `badge_circle`), and technical whitepaper diagrams:

```bash
rust-pptx figure fig.json \
  --font-dir ./fonts \
  --auto-patch --critique critique.json --fail-on-critique \
  --svg out.svg \
  --png out.png --png-scale 2.0 \
  --pdf out.pdf \
  --pptx out.pptx
```

- Audits & auto-repairs `LABEL_OVERLAP`, `ARROW_CROSSING` (`edge_edge` & `edge_node`), and `VIEWBOX_CROP` in addition to `TEXT_OVERFLOW`, `ELEMENT_OVERLAP`, `CLIPPED_SLIDE`, `FONT_TOO_SMALL`, `LOW_CONTRAST`, and `DENSITY_TOO_HIGH`.
- Add `--svg-text-to-path` for zero-font-dependency SVGs (outlines every glyph via `ttf-parser`).
- Exported `.pdf` embeds subsetted TrueType/OpenType fonts so Chinese + English text is Ctrl+F searchable and copyable.

## 4. PNG Compression Modes

- Default (fast `fdeflate` RGB24): fastest preview during rapid iterations.
- `--balanced-png`: lossless RGB24 DEFLATE — much smaller with minimal extra wall time (parallel encoding).
- `--quantize-png`: 8-bit indexed `PLTE` (`<= 256` colors, lossless when unique colors `<= 256`, median-cut otherwise) — smallest PNG files, ideal when sending slide previews to vision LLMs or archiving.

## 5. Surgically Edit, Audit & Fix Existing `.pptx` Files (`v1.0.0`)

Use `rust-pptx edit` (or the `edit_pptx` MCP tool) for transactional, surgical XML patching on existing corporate decks — untouched slides, themes, masters, `<p:timing>` animations, `<p:transition>`, comments, and `<p:extLst>` stay **byte-for-byte identical**:

```bash
# Transactional surgical edit plan (`schemas/pptx-edit-plan.schema.json`):
# Supports 11 atomic ops: update_text, set_bounds (incl. z_order & rotation), set_style,
# update_table (cells, style-cloned append/insert rows, rowSpan/vMerge-safe delete_rows, col_widths_pt),
# update_chart (chart XML + embedded .xlsx workbook dual-sync), replace_image (aspect-safe srcRect + WebP/GIF),
# insert_node (theme inheritance + automatic largest-free-space placement), insert_slide_from_ir,
# delete_shape (prunes dangling <p:timing> spTgt refs), delete_slide, update_notes.
rust-pptx edit deck.pptx \
  --ops plan.json \
  -o deck.edited.pptx \
  --auto-fix-scope modified \
  --diff-dir ./diffs \
  --report edit_report.json \
  --font-dir ./fonts

# One-liner aspect-ratio-safe image swap (cover / contain / stretch, preserves shared media on other slides)
rust-pptx replace-image deck.pptx --slide 0 --shape-name "HeroImage" --image new.webp --fit cover --max-image-dpi 220 -o out.pptx

# Inspect slides, shapes, tables, charts, media, and notes (json or markdown)
rust-pptx inspect deck.pptx --format markdown

# Audit an existing .pptx (including PowerPoint-authored decks)
rust-pptx critique deck.pptx --font-dir ./fonts --output report.json

# In-place fix for overlap, overflow, canvas clip, and spcPct inflation
rust-pptx fix deck.pptx -o deck.fixed.pptx --font-dir ./fonts

# Replace {{variables}} (works across split XML runs) and/or per-shape text
rust-pptx replace deck.pptx --replacements vars.json -o out.pptx --auto-fix --font-dir ./fonts

# Reorder / duplicate / drop slides (0-based; add --one-based for 1-based)
# Automatically clones single-owner notes, charts, embedded .xlsx, SmartArt diagrams, and comments
rust-pptx rearrange deck.pptx --slides 0,2,2,1 -o reordered.pptx

# Add a slide from layout (index/name/part) or duplicate an existing slide
rust-pptx add-slide deck.pptx --layout Blank --at 1 -o added.pptx
rust-pptx add-slide deck.pptx --duplicate 0 --at 2 -o dup.pptx

# Unpack, edit raw XML, repack, clean orphans/duplicate media (and optionally downsample oversized photos), and validate
rust-pptx unpack deck.pptx ./unpacked
rust-pptx pack ./unpacked repacked.pptx
rust-pptx clean repacked.pptx -o cleaned.pptx --max-image-dpi 220
rust-pptx validate cleaned.pptx --critique --strict --font-dir ./fonts
```

## 6. MCP Server Integration (Zero-Dependency Stdio JSON-RPC 2.0)

`rust-pptx` includes a built-in MCP server so agents can call structured tools directly without shelling out:

```json
{
  "mcpServers": {
    "rust-pptx": {
      "command": "npx",
      "args": ["-y", "rust-pptx", "mcp", "--root", "./workspace", "--system-fonts"]
    }
  }
}
```

Or invoke the standalone binary directly (`"command": "rust-pptx"`, `"args": ["mcp", "--root", "./workspace", "--system-fonts"]`).

Pass `--root <dir>` when serving untrusted prompts so every per-request file/directory path (and inline asset reference) is strictly confined to `<dir>` (server-startup `--font-dir` flags remain trusted; JSON-RPC lines are capped at 16 MiB). Pass `--font-dir <path>` instead of `--system-fonts` for deterministic containerized setups. Exposed tools (13):
- `get_schemas` — return frozen `v1.0.0` `layout-ir`, `figure`, `critique-report`, and/or `pptx-edit-plan` JSON Schemas.
- `list_templates` — list the 5 built-in parameterized Studio Templates, parameter docs, and example payloads.
- `build_from_template` — populate a built-in Studio Template with concise JSON `params`, run `--critique` / `auto_patch`, optional `max_image_dpi`/`image_quality`, and export `.svg`, `.png`, `.pdf`, and/or `.pptx`.
- `build_figure` — layout a 2D vector Figure/Card/Poster/Wireframe, auto-patch `LABEL_OVERLAP`/`ARROW_CROSSING`/`VIEWBOX_CROP`, optional `max_image_dpi`/`image_quality`, and export `.svg`, `.png`, font-subsetted `.pdf`, and/or `.pptx`.
- `critique_figure` — audit a Figure/Card/Poster/Wireframe JSON object or file.
- `build_deck` — layout, optional `auto_patch` and `max_image_dpi`/`image_quality`, render PNGs/SVGs/PDF/thumbnail, export `.pptx`, and validate.
- `critique_deck` — critique a `Layout IR` JSON object or an existing `.json`/`.pptx` file.
- `edit_pptx` — execute a transactional surgical `PptxEditPlan` (`plan` object or `ops_path`) with dual-synced charts+xlsx, merge-safe tables, aspect-safe image replacement, theme-inheriting IR node/slide insertion, timing-safe deletion, `auto_fix_scope` (`none|modified|slide`), and optional `diff_dir` before/after PNGs.
- `fix_pptx` — repair overlaps, overflows, clips, and `spcPct` inflation in place.
- `render_pptx` — render `.json` or `.pptx` slides to PNGs, SVGs, vector PDF (with optional `max_image_dpi`/`image_quality`), and/or thumbnail grid.
- `inspect_pptx` — dump structured inventory as JSON or Markdown.
- `replace_pptx` — substitute `{{variables}}` / shape paragraphs (with optional `auto_fix`).
- `validate_pptx` — OPC/OOXML structural validation (with optional `critique`).

## 7. Common Pitfalls

- `render` uses `--scale` (not `--png-scale`, which is `build`'s flag); `render` uses `--png-dir` (not `--out-dir`).
- For `replace`, `vars.json` shape is `{"variables": {"key": "value"}, "shapes": {"slide-1": {"shape-name": ["paragraph 1"]}}}`.
- `ChartKind::Combo` exports the first `n - 1` series as bars (`<c:barChart>`) and the final series as a line overlay (`<c:lineChart>`) sharing the same axes (falls back to `<c:barChart>` when given a single series).
- Use `--inline-chart-data` when distributing read-only decks where tiny size matters more than double-clicking charts to open embedded Excel sheets.
