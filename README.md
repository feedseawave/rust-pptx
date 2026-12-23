# rust-pptx

**A single ~8.6 MiB pure-Rust layout, audit, surgical `.pptx` edit, and 4-format export engine for native `.pptx`, `.svg`, `.png`, and searchable `.pdf` — built for AI agents and deterministic publishing.**

[English](README.md) | [简体中文](README.zh-CN.md)

[![npm](https://img.shields.io/npm/v/rust-pptx.svg)](https://www.npmjs.com/package/rust-pptx)
[![Rust 1.89+](https://img.shields.io/badge/rust-1.89%2B-orange.svg)](#1-install-or-run)
[![unsafe forbidden](https://img.shields.io/badge/unsafe-forbid-brightgreen.svg)](Cargo.toml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-blue.svg)](LICENSE-MIT)
[![MCP Ready](https://img.shields.io/badge/MCP-13%20tools%20built--in-6366f1.svg)](#mcp-server-claude-desktop--cursor)
[![rust-pptx MCP server – quality and maintenance score on Glama](https://glama.ai/mcp/servers/feedseawave/rust-pptx/badges/score.svg)](https://glama.ai/mcp/servers/feedseawave/rust-pptx)

---

<p align="center">
  <img src="docs/assets/hero-gallery.png" alt="Five publication- and studio-grade outputs compiled by rust-pptx" width="100%"/>
</p>

> **Zero Figma. Zero headless Chrome. Zero LibreOffice. Zero Python.**
> Every piece above — starting with an *Economist*-style editorial whitepaper spread and a Swiss Bauhaus A4 poster, alongside a *Nature*-style multi-panel figure, a *Linear*-style dark telemetry card, and a CAD redline UI spec — is also built right into the binary as a **parameterized Studio Template** (`rust-pptx template build`) and compiles to **native editable PPTX + SVG + 2× PNG + Ctrl+F searchable PDF** in **~100–350 ms** using a single ~7–9 MiB binary (8.57 MiB on Windows x64).

---

## Why This Exists

When LLMs generate slides with `python-pptx`, edit existing corporate decks, or blind-write raw SVG, the same failures happen over and over:

1. **Text overflows and collides across shapes** — LLMs guess bounding boxes without measuring real CJK + Latin font metrics, and PowerPoint's proportional line spacing (`spcPct`) drifts silently across Windows, macOS, WPS, and LibreOffice.
2. **Editing existing `.pptx` decks breaks them** — naive XML scripts desync chart caches from embedded `.xlsx` workbooks, corrupt `rowSpan`/`vMerge` tables, stretch replacement images, leave dangling `<p:timing>` animation references that trigger PowerPoint repair dialogs, or wipe untouched masters and transitions.
3. **Arrows pierce unrelated boxes & labels overlap lines** — raw SVG has no constraint solver or geometric routing check.
4. **Heavyweight toolchains** — previewing `.pptx` via LibreOffice + Poppler or calling Figma Desktop MCP requires 1–2 GB of runtime dependencies, desktop auth, and multi-second latency per iteration.

`rust-pptx` replaces that pipeline with **one deterministic core, four outputs, transactional surgical `.pptx` editing, and a `--critique` / `--auto-patch` self-healing loop**:

<p align="center">
  <img src="docs/assets/critique-before-after.png" alt="Deterministic critique and auto-patch healing 7 layout errors in 16.8ms" width="100%"/>
</p>

In the real run above, `rust-pptx` detected **7 errors** (`TEXT_OVERFLOW`, `ELEMENT_OVERLAP`, `ARROW_CROSSING`, `LABEL_OVERLAP` ×2, `CLIPPED_SLIDE`, `VIEWBOX_CROP`) and repaired all 7 to **0 errors, 0 warnings** in **16.8 ms** across 4 deterministic passes — rerouting the connector cleanly over the obstacle, scaling the overflowing paragraph, and expanding the canvas `viewBox`.

---

## Comparison

| Capability | `rust-pptx` | `python-pptx` + LibreOffice | Figma Desktop MCP | Raw LLM SVG |
|---|---|---|---|---|
| **Runtime footprint** | **~7–9 MiB** single binary (8.57 MiB win64) | ~1.5 GB (Python + LO + JVM/fonts) | Heavy desktop app + OAuth | None, but no layout engine |
| **End-to-end 4-format export** | **~100–350 ms** (SVG + 2× PNG + PDF + PPTX) | 3–12 s (cold headless LO) | Seconds + network round-trips | Unmeasured |
| **Anti-overlap & self-healing** | **`--critique` (9 issue codes) + `--auto-patch` + scoped reflow** | None | Manual | None |
| **CJK + Latin exact shaping** | `cosmic-text` + explicit `--font-dir` + cross-OS font aliases | OS-dependent drift | Desktop fonts only | Guessed char widths |
| **Editable `.pptx` + Surgical Editing** | Native OOXML + **transactional `rust-pptx edit`** (charts+Excel dual-sync, merge-safe tables, byte-exact untouched slides) + subsetted PDF | PPTX only (manual XML hacks break Excel/merges) | Export-only | SVG only |
| **AI Agent interface** | **13 built-in stdio MCP tools** + 5 Studio Templates + 4 frozen `v1.0.0` JSON Schemas | Custom glue code | Desktop-bound | Prompt-only |

---

## Quick Start

### 1. Install or Run

Run directly via **npm / `npx`** (ships prebuilt binaries via platform `optionalDependencies` — zero `postinstall` scripts, Sigstore provenance):

```bash
# Run directly without installing
npx -y rust-pptx --help

# Or install globally
npm install -g rust-pptx
```

Or download a standalone binary from [GitHub Releases](../../releases) (Linux x64/arm64, macOS arm64/x64, Windows x64), or build from source (Rust 1.89+):

```bash
cargo build --release --bin rust-pptx
```

### 2. Populate a Built-In Studio Template (Zero Hand-Written IR)

Generate any of the 5 flagship studio layouts (`economist_spread`, `linear_kpi_card`, `nature_multipanel`, `bauhaus_poster`, `cad_redline_spec`) with a tiny JSON payload — omitted fields keep curated defaults:

```bash
# Discover all 5 built-in templates and their parameter schemas
rust-pptx template list --json

# Render Economist-style spread to all 4 formats with custom overrides (or omit --params for defaults)
rust-pptx template build economist_spread \
  --params my_briefing.json \
  --system-fonts --auto-patch --strict --fail-on-critique \
  --svg out/spread.svg --png out/spread.png --pdf out/spread.pdf --pptx out/spread.pptx
```

### 3. Render a Custom Figure IR to All 4 Formats

By default `rust-pptx` never silently scans OS fonts so builds are reproducible across CI and containers. Mount explicit font files/dirs with `--font-dir`, or opt into OS fonts with `--system-fonts` (metric-compatible aliases automatically map Windows/macOS/Linux sans, serif, mono, and CJK families across platforms):

```bash
# Compile Nature-style MoE figure -> SVG + 2x PNG + searchable PDF + editable PPTX + critique
rust-pptx figure examples/fig_paper_ieee.json \
  --system-fonts \
  --auto-patch --strict --fail-on-critique \
  --svg out/fig1.svg \
  --png out/fig1.png --png-scale 2.0 \
  --pdf out/fig1.pdf \
  --pptx out/fig1.pptx \
  --critique out/fig1.critique.json
```

Pass `--svg-text-to-path` to outline every glyph via `ttf-parser` for zero-font-dependency SVGs.

### 4. Build, Audit & Self-Heal a Presentation Deck

```bash
rust-pptx build examples/sample_deck.json \
  --system-fonts \
  --density-preset presentation \
  --max-image-dpi 220 \
  --auto-patch --emit-patched out/patched.json \
  --critique out/report.json --debug-overlay \
  --png-dir out/previews --quantize-png \
  --thumbnail out/grid.png \
  --pptx out/deck.pptx --validate-pptx
```

For information-dense one-pagers or dashboards, use `--density-preset executive-dense` (or `"constraints": { "preset": "executive_dense" }` in JSON — allows `8.5pt` body, `7.5pt` caption, `16pt` title, and `25–90%` density while still rejecting overlaps/overflows) or `academic-figure`. Omit `--max-image-dpi` to preserve original lossless image bytes verbatim.

### 5. Surgically Edit, Fix, or Inspect an Existing `.pptx` (`v1.0.0`)

`rust-pptx edit` executes a declarative, transactional **`PptxEditPlan`** (`schemas/pptx-edit-plan.schema.json`) directly on any existing corporate or PowerPoint-authored `.pptx` via **Surgical XML Patching** — untouched slides, themes, masters, `<p:timing>` animations, `<p:transition>` effects, comments, and `<p:extLst>` vendor extensions are preserved **byte-for-byte**:

```bash
# Transactional surgical edit: dual-sync charts + embedded Excel, mutate merged tables,
# replace images (WebP/GIF/PNG/JPEG/SVG), insert theme-inheriting IR nodes/slides,
# delete animated shapes safely, run scoped reflow, and render before/after diff PNGs
rust-pptx edit corp_deck.pptx \
  --ops edit_plan.json \
  -o corp_deck.updated.pptx \
  --auto-fix-scope modified \
  --diff-dir out/diffs \
  --report out/edit_report.json \
  --system-fonts

# One-liner aspect-ratio-safe image replacement (auto-recomputes <a:srcRect>, preserves shared media)
rust-pptx replace-image deck.pptx --slide 0 --shape-name "HeroImage" --image hero.webp --fit cover --max-image-dpi 220 -o out.pptx

# Audit and repair an existing PowerPoint deck in place (fixes overlap, overflow, spcPct drift)
rust-pptx fix broken.pptx -o fixed.pptx --system-fonts

# Replace {{variables}} (works across split XML <a:r> runs) + auto-fix any new overflow
rust-pptx replace template.pptx --replacements vars.json -o filled.pptx --auto-fix --system-fonts

# Reorder/duplicate slides (clones single-owner charts, xlsx, notes, SmartArt, comments safely)
rust-pptx rearrange deck.pptx --slides 0,2,2,1 -o reordered.pptx

# Clean orphan media/parts, optionally downsample oversized embedded photos, and validate OPC + OOXML
rust-pptx clean deck.pptx -o slim.pptx --max-image-dpi 220
rust-pptx validate slim.pptx --critique --strict --system-fonts
```

Supported atomic `PptxEditPlan` operations (11): `update_text` (style-preserving + cross-run `{{vars}}`), `set_bounds` (coords, rotation, `z_order`), `set_style`, `update_table` (cells, style-cloned row append/insert, `rowSpan`/`vMerge`-safe row deletion, column widths), `update_chart` (chart XML + **embedded `.xlsx` workbook dual-sync**), `replace_image` (aspect-safe `<a:srcRect>` + WebP/GIF), `insert_node` (theme inheritance + automatic largest-free-space placement), `insert_slide_from_ir`, `delete_shape` (prunes dangling `<p:timing>` `<p:spTgt>` animation refs), `delete_slide`, and `update_notes` (auto-synthesizes `notesMaster` + dedicated `theme2.xml`). Targets support `shape_id`, `shape_name`, `placeholder_type`, `text_contains`, `kind`, nested `group_path` (`<p:grpSp>`), and `occurrence`.

---

## MCP Server (Claude Desktop / Cursor / Agents)

`rust-pptx` ships a zero-dependency stdio JSON-RPC 2.0 MCP server exposing **13 structured tools** (`get_schemas`, `list_templates`, `build_from_template`, `build_figure`, `critique_figure`, `build_deck`, `critique_deck`, `edit_pptx`, `fix_pptx`, `render_pptx`, `inspect_pptx`, `replace_pptx`, `validate_pptx`):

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

*(If you installed the standalone Rust binary on `PATH`, set `"command": "rust-pptx"` and omit `"-y", "rust-pptx"`.)*

- `--root <dir>` strictly jails every per-request file path and asset reference inside `<dir>` (traversal, symlink escapes, and oversized JSON-RPC frames > 16 MiB are rejected).
- Export all **4 frozen `v1.0.0` Draft 2020-12 JSON Schemas** (`layout-ir`, `figure`, `critique-report`, `pptx-edit-plan`) for prompt grounding via `rust-pptx schema --out-dir schemas`.
- See [skills/rust-pptx/SKILL.md](skills/rust-pptx/SKILL.md) for a drop-in Agent Skill definition.

---

## Architecture

```text
  Layout IR / Figure JSON (or existing .pptx)
                      │
                      ▼
    ┌────────────────────────────────────┐
    │  taffy (Flex / Grid / 12 presets)  │  ← layout.rs, connectors.rs
    │  + cosmic-text (CJK/Latin shaping) │  ← measure.rs (explicit font mounting)
    └─────────────────┬──────────────────┘
                      │
                      ▼
    ┌────────────────────────────────────┐
    │  --critique (9 structural checks)  │  ← critique.rs
    │  ⇄ --auto-patch (monotonic solver) │  ← patch.rs, pipeline.rs
    └─────────────────┬──────────────────┘
                      │
        ┌─────────────┼─────────────┬─────────────┐
        ▼             ▼             ▼             ▼
   export_pptx    export_svg    render_png    export_pdf
   (ECMA-376 +    (SVG 1.1 +    (tiny-skia +  (krilla Type0/
   embedded xlsx  ttf-parser    3-pass blur   CIDFontType2
   + templates)   path mode)    + PLTE PNG)   subsetted PDF)
```

### Visual Primitives Built Into All Four Backends

- **Layout & Connectors**: Flex/Grid + absolute positioning, 12 canvas presets (`16:9`, `4:3`, `ieee_single`, `ieee_double`, `neurips`, `nature_double`, `poster_a4`, `card` with `auto_height`, `wireframe_desktop`, `wireframe_mobile`), straight / elbow / cubic Bezier / bracket connectors with anchor routing and automatic obstacle avoidance.
- **Editorial Surface & Typography**: Linear & radial gradients (`Fill::Radial`), 4 architectural surface patterns (`dot_grid`, `line_grid`, `cross_grid`, `diagonal_hatch` — exported to SVG, PNG, PDF, and native OOXML `<a:pattFill>`), soft Gaussian drop shadows in PNG/SVG/PDF/PPTX, per-side editorial borders (`BoxStyle.borders`), horizontal-only Booktabs/Tufte tables (`grid_lines: "horizontal"`), letter-spacing tracking (`letter_spacing_pt`), `FontWeight::Black`, cross-OS metric-compatible font family aliasing, and 5 curated non-slop theme presets (`nature_academic`, `swiss_editorial`, `linear_obsidian`, `blueprint_spec`, `warm_monocle`).
- **Publication Vector Charts**: Bar, HorizontalBar, Line, Area, Pie, Doughnut, Scatter, and Combo — with Fritsch–Carlson monotone cubic splines (`<c:smooth>`), `±1σ` shaded confidence ribbons & custom OOXML `<c:errBars>`, dashed `<a:prstDash>` series, theme-aware dark/light chart typography (`<c:txPr>`), plot-locked `<c:manualLayout>` + native editable DrawingML vertical forecast bands and horizontal threshold rules, editorial first-bar highlight on `HorizontalBar`, direct end-of-line series labels, and embedded `.xlsx` workbooks in `.pptx`.
- **Multi-Format Media, DPI Downsampling & Density Presets**: Pure-Rust **PNG, JPEG, SVG, WebP** (lossy, lossless, RGBA transparency), and **GIF** ingestion (up to 16,384 px side / 64 MP) auto-transcoded to universal PowerPoint/PDF/SVG assets; opt-in anti-aliased area-weighted downsampling (`--max-image-dpi`, `--image-quality`) across `build`, `figure`, `template build`, `render`, `clean`, and MCP tools (cuts 4K photo decks by >95% while never bloating small images); declarative `DensityPreset` (`presentation`, `executive_dense`, `academic_figure`) with per-field overrides.
- **Real-World OOXML Hardening**:
  - Exact `<a:spcPts>` line spacing to eliminate cross-viewer vertical bloat.
  - Dedicated `theme2.xml` for `notesMaster` (prevents PowerPoint's notorious `0x80070570` shared-theme corruption).
  - Omits zero `lIns/rIns` inside table cell `<a:bodyPr/>` so WPS Office respects `<a:tcPr marL..marB>`.
  - Strict ZIP bomb, XXE/DTD, XML depth, hyperlink scheme, and path-traversal guards (`src/security.rs`).

---

## Showcase Gallery (Full Resolution)

All 5 source JSONs live in `examples/` and pass `--strict --fail-on-critique` with `0 errors, 0 warnings, 0 missing glyphs`:

| # | Style & Subject | Preview | IR Source | 4-Format Build Time |
|---|---|---|---|---|
| 01 | Economist / FT Editorial Whitepaper Spread | [fig_whitepaper.png](docs/assets/fig_whitepaper.png) | [fig_whitepaper.json](examples/fig_whitepaper.json) | 101.0 ms |
| 02 | Swiss International / Bauhaus A4 Poster | [fig_poster.png](docs/assets/fig_poster.png) | [fig_poster.json](examples/fig_poster.json) | 140.9 ms |
| 03 | Nature / NeurIPS Multi-Panel Scientific Figure | [fig_paper_ieee.png](docs/assets/fig_paper_ieee.png) | [fig_paper_ieee.json](examples/fig_paper_ieee.json) | 211.7 ms |
| 04 | Linear / Stripe Dark Telemetry Card | [fig_comparison_card.png](docs/assets/fig_comparison_card.png) | [fig_comparison_card.json](examples/fig_comparison_card.json) | 189.2 ms |
| 05 | CAD Engineering Redline Product Spec | [fig_ui_wireframe.png](docs/assets/fig_ui_wireframe.png) | [fig_ui_wireframe.json](examples/fig_ui_wireframe.json) | 188.3 ms |

---

## Engineering Verification

- **Memory safety & panic discipline**: `#![forbid(unsafe_code)]` crate-wide; **0** `.unwrap()`, `.expect()`, or `unsafe` blocks across `src/**/*.rs`.
- **Test suite, LLVM coverage & 3-OS release gate**: **58/58** integration & unit tests passing with `RUST_PPTX_REQUIRE_FONTS=1` enforced on Ubuntu (Liberation/DejaVu/Noto/Noto-CJK installed), macOS, and Windows (**94.47% LLVM line coverage** / **91.48% region** / **91.48% function**, with all 26/26 modules >= `91.2%`), zero silently skipped font tests, automated byte-for-byte JSON Schema drift checks across all 4 frozen `v1.0.0` schemas (`schemas/*.json`), and a mandatory 3-OS `verify` gate in `.github/workflows/release.yml` that blocks any binary or npm release unless every OS passes `--locked` Clippy, tests, and npm smoke checks.
- **Fuzzing**: 10,000-iteration 16-thread fuzz harness (`examples/fuzz_runner.rs`) across 36 real-world + mutated PPTX seeds (`2,718 exec/s`, 0 crashes).
- **Real PowerPoint 16.0 COM visual & round-trip parity**: All 5 built-in Studio Templates, WebP/GIF/`--max-image-dpi 220` decks, AND a **5-slide, 150→155-shape, 12-chart+Excel, 35-op surgical torture test** covering all 11 `EditOp` types (SHA-256 byte-exact untouched control slide, 12 dual-synced `.xlsx` workbooks, merged-table anchor deletion & row insertion, 4K→220 DPI 98.6% image compression, transparent WebP/GIF replacement, `<p:timing>`-safe shape deletion, theme-inheriting IR node/slide insertion, notes synthesis, and scoped `modified`-only reflow) reopened and PNG-exported via PowerPoint 16.0 COM with **0 repair prompts**; pure-Rust PDFs verified for Type0/CIDFontType2 + ToUnicode CMap Ctrl+F text extraction across Latin + CJK.
- **Minimal feature & clean crate packaging**: `cargo check --no-default-features` compiles cleanly with 0 warnings, and `Cargo.toml` excludes docs/scripts/fixtures (`cargo package --list` ships 70 core files).

---

## Honest Limitations

- **Preview parity vs. PowerPoint**: PNG/SVG/PDF rendering is designed for publication figures and fast layout verification — it does not emulate slide animations, embedded audio/video, 3D bevels/perspectives, or complex WordArt effects.
- **Font availability**: On headless Linux containers, mount a Latin + CJK font pack (e.g., Noto Sans / Noto Serif / DejaVu) via `--font-dir`; `.pptx` does not embed font binaries into the archive (matching standard PowerPoint defaults), whereas `.pdf` automatically subsets and embeds used TrueType/OpenType glyphs.
- **SmartArt & arbitrary third-party PPTX**: Existing SmartArt `drawing*.xml` fallback trees, nested `grpSp` transforms, `custGeom`, and `tableStyles.xml` are parsed for reading/previewing, though exotic legacy DrawingML extensions may still simplify during preview.

---

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
