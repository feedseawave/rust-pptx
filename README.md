# rust-pptx

**A single 7.56 MiB pure-Rust layout, audit, and export engine for native `.pptx`, `.svg`, `.png`, and searchable `.pdf` — built for AI agents and deterministic publishing.**

[English](README.md) | [简体中文](README.zh-CN.md)

[![npm](https://img.shields.io/npm/v/rust-pptx.svg)](https://www.npmjs.com/package/rust-pptx)
[![Rust 1.89+](https://img.shields.io/badge/rust-1.89%2B-orange.svg)](#1-install-or-run)
[![unsafe forbidden](https://img.shields.io/badge/unsafe-forbid-brightgreen.svg)](Cargo.toml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-blue.svg)](LICENSE-MIT)
[![MCP Ready](https://img.shields.io/badge/MCP-10%20tools%20built--in-6366f1.svg)](#mcp-server-claude-desktop--cursor)

---

<p align="center">
  <img src="docs/assets/hero-gallery.png" alt="Five publication- and studio-grade outputs compiled by rust-pptx" width="100%"/>
</p>

> **Zero Figma. Zero headless Chrome. Zero LibreOffice. Zero Python.**
> Every piece above — starting with an *Economist*-style editorial whitepaper spread (`101 ms`) and a Swiss Bauhaus A4 poster (`141 ms`), alongside a *Nature*-style multi-panel figure, a *Linear*-style dark telemetry card, and a CAD redline UI spec — compiles from structured JSON IR to **native editable PPTX + SVG + 2× PNG + Ctrl+F searchable PDF** in **101–212 ms** using a single 7.56 MiB binary.

---

## Why This Exists

When LLMs generate slides with `python-pptx` or blind-write raw SVG, the same failures happen over and over:

1. **Text overflows and collides across shapes** — LLMs guess bounding boxes without measuring real CJK + Latin font metrics, and PowerPoint's proportional line spacing (`spcPct`) drifts silently across Windows, macOS, WPS, and LibreOffice.
2. **Arrows pierce unrelated boxes & labels overlap lines** — raw SVG has no constraint solver or geometric routing check.
3. **Heavyweight toolchains** — previewing `.pptx` via LibreOffice + Poppler or calling Figma Desktop MCP requires 1–2 GB of runtime dependencies, desktop auth, and multi-second latency per iteration.

`rust-pptx` replaces that pipeline with **one deterministic core, four outputs, and a `--critique` / `--auto-patch` self-healing loop**:

<p align="center">
  <img src="docs/assets/critique-before-after.png" alt="Deterministic critique and auto-patch healing 7 layout errors in 19.2ms" width="100%"/>
</p>

In the real run above, `rust-pptx` detected **7 errors** (`TEXT_OVERFLOW`, `ELEMENT_OVERLAP`, `ARROW_CROSSING`, `LABEL_OVERLAP` ×2, `CLIPPED_SLIDE`, `VIEWBOX_CROP`) and repaired all 7 to **0 errors, 0 warnings** in **19.2 ms** across 3 deterministic passes — rerouting the connector cleanly over the obstacle, scaling the overflowing bilingual paragraph, and expanding the canvas `viewBox`.

---

## Comparison

| Capability | `rust-pptx` | `python-pptx` + LibreOffice | Figma Desktop MCP | Raw LLM SVG |
|---|---|---|---|---|
| **Runtime footprint** | **7.56 MiB** single binary | ~1.5 GB (Python + LO + JVM/fonts) | Heavy desktop app + OAuth | None, but no layout engine |
| **End-to-end 4-format export** | **101–212 ms** (SVG + 2× PNG + PDF + PPTX) | 3–12 s (cold headless LO) | Seconds + network round-trips | Unmeasured |
| **Anti-overlap & self-healing** | **`--critique` (9 issue codes) + `--auto-patch`** | None | Manual | None |
| **CJK + Latin exact shaping** | `cosmic-text` + explicit `--font-dir` + missing-glyph report | OS-dependent drift | Desktop fonts only | Guessed char widths |
| **Editable `.pptx` + Searchable `.pdf`** | Native OOXML + Type0/CID subsetted PDF | PPTX only (LO PDF drifts) | Export-only | SVG only |
| **AI Agent interface** | **10 built-in stdio MCP tools** + Draft 2020-12 JSON Schemas | Custom glue code | Desktop-bound | Prompt-only |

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

Or download a standalone binary from [GitHub Releases](../../releases) (Linux x64, macOS arm64/x64, Windows x64), or build from source (Rust 1.89+):

```bash
cargo build --release --bin rust-pptx
```

### 2. Render a Publication Figure to All 4 Formats

By default `rust-pptx` never silently scans OS fonts so builds are reproducible across CI and containers. Mount explicit font files/dirs with `--font-dir`, or opt into OS fonts with `--system-fonts`:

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

### 3. Build, Audit & Self-Heal a Presentation Deck

```bash
rust-pptx build examples/sample_deck.json \
  --system-fonts \
  --auto-patch --emit-patched out/patched.json \
  --critique out/report.json --debug-overlay \
  --png-dir out/previews --quantize-png \
  --thumbnail out/grid.png \
  --pptx out/deck.pptx --validate-pptx
```

### 4. Inspect, Fix, or Edit an Existing `.pptx`

```bash
# Audit and repair an existing PowerPoint deck in place (fixes overlap, overflow, spcPct drift)
rust-pptx fix broken.pptx -o fixed.pptx --system-fonts

# Replace {{variables}} (works across split XML <a:r> runs) + auto-fix any new overflow
rust-pptx replace template.pptx --replacements vars.json -o filled.pptx --auto-fix --system-fonts

# Reorder/duplicate slides (clones single-owner charts, xlsx, notes, SmartArt, comments safely)
rust-pptx rearrange deck.pptx --slides 0,2,2,1 -o reordered.pptx

# Unpack, clean orphan media/parts, repack, and validate OPC + OOXML structure
rust-pptx clean deck.pptx -o slim.pptx
rust-pptx validate slim.pptx --critique --strict --system-fonts
```

---

## MCP Server (Claude Desktop / Cursor / Agents)

`rust-pptx` ships a zero-dependency stdio JSON-RPC 2.0 MCP server exposing **10 structured tools** (`get_schemas`, `build_figure`, `critique_figure`, `build_deck`, `critique_deck`, `fix_pptx`, `render_pptx`, `inspect_pptx`, `replace_pptx`, `validate_pptx`):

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
- Export Draft 2020-12 JSON Schemas for prompt grounding via `rust-pptx schema --out-dir schemas`.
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
- **Editorial Surface & Typography**: Linear & radial gradients (`Fill::Radial`), 4 architectural surface patterns (`dot_grid`, `line_grid`, `cross_grid`, `diagonal_hatch`), pure safe-Rust 3-pass separable Gaussian blur drop shadows, per-side editorial borders (`BoxStyle.borders`), horizontal-only Booktabs/Tufte tables (`grid_lines: "horizontal"`), letter-spacing tracking (`letter_spacing_pt`), `FontWeight::Black`, and 5 curated non-slop theme presets (`nature_academic`, `swiss_editorial`, `linear_obsidian`, `blueprint_spec`, `warm_monocle`).
- **Publication Vector Charts**: Bar, HorizontalBar, Line, Area, Pie, Doughnut, Scatter, and Combo — with Fritsch–Carlson monotone cubic splines (`smooth`), `±1σ` shaded confidence ribbons, whisker error bars, vertical alpha gradient washes, vertical forecast bands, auto-avoiding horizontal reference lines, direct end-of-line series labels, and embedded `.xlsx` workbooks in `.pptx`.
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

- **Memory safety & panic discipline**: `#![forbid(unsafe_code)]` crate-wide; **0** `.unwrap()`, `.expect()`, or `unsafe` blocks across `src/*.rs`.
- **Test & coverage**: 35/35 integration & unit tests passing; **93.05% line coverage / 90.57% region coverage** via `llvm-cov` across all 20 executable `src/*.rs` modules (every module ≥ 85.99% lines).
- **Fuzzing**: 10,000-iteration 16-thread fuzz harness (`examples/fuzz_runner.rs`) across 36 real-world + mutated PPTX seeds (`2,718 exec/s`, 0 crashes).
- **Cross-viewer verification**: PowerPoint 16.0 COM open checks with 0 repair prompts; pure-Rust PDFs verified for Type0/CIDFontType2 + ToUnicode CMap Ctrl+F text extraction across Latin + CJK.
- **Minimal feature build**: `cargo check --no-default-features` compiles cleanly with 0 warnings (disabling optional `svg`/`pdf` crates when only PPTX + PNG are needed).

---

## Honest Limitations

- **Preview parity vs. PowerPoint**: PNG/SVG/PDF rendering is designed for publication figures and fast layout verification — it does not emulate slide animations, embedded audio/video, 3D bevels/perspectives, or complex WordArt effects.
- **Font availability**: On headless Linux containers, mount a Latin + CJK font pack (e.g., Noto Sans / Noto Serif / DejaVu) via `--font-dir`; `.pptx` does not embed font binaries into the archive (matching standard PowerPoint defaults), whereas `.pdf` automatically subsets and embeds used TrueType/OpenType glyphs.
- **SmartArt & arbitrary third-party PPTX**: Existing SmartArt `drawing*.xml` fallback trees, nested `grpSp` transforms, `custGeom`, and `tableStyles.xml` are parsed for reading/previewing, though exotic legacy DrawingML extensions may still simplify during preview.

---

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
