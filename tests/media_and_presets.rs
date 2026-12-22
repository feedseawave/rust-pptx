mod common;

use rust_pptx::assets::{
    AssetFormat, AssetStore, decode_to_pixmap, detect_format, downsample_pixmap, encode_pixmap_png,
    load_asset_from_bytes,
};
use rust_pptx::export_pptx::{ExportOptions, export_pptx_to_bytes_with_assets};
use rust_pptx::export_svg::{SvgOptions, export_slide_svg};
use rust_pptx::ir::{
    BoxStyle, Canvas, ContainerLayout, Deck, DeckConstraints, DeckMeta, DensityPreset, Dim, Edges,
    Fill, HexColor, ImageFit, LayoutMode, Node, NodeConstraints, NodeKind, Placement, Slide, Theme,
};
use rust_pptx::layout::{LayoutOptions, layout_deck_with_assets};
use rust_pptx::mcp::{McpConfig, handle_json_line_with_config};
use rust_pptx::measure::{CosmicMeasurer, FontConfig};
use rust_pptx::ooxml_ops::{CleanOptions, clean_pptx_bytes_with_options, validate_pptx_bytes};
use rust_pptx::ooxml_read::read_pptx_bytes;
use rust_pptx::render_png::{RenderOptions, render_slide_pixmap};
use serde_json::json;
use std::collections::HashMap;
use std::fs;
use std::io::Cursor;
use std::path::PathBuf;
use std::process::Command;
use tiny_skia::{Pixmap, PremultipliedColorU8};
use zip::ZipArchive;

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

fn make_webp_bytes(w: u32, h: u32, with_alpha: bool) -> Vec<u8> {
    let mut out = Vec::new();
    let enc = image_webp::WebPEncoder::new(&mut out);
    if with_alpha {
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                let r = ((x * 255) / w.max(1)) as u8;
                let g = ((y * 255) / h.max(1)) as u8;
                let b = 180u8;
                let a = if x < w / 3 {
                    0
                } else if x < (2 * w) / 3 {
                    128
                } else {
                    255
                };
                rgba.extend_from_slice(&[r, g, b, a]);
            }
        }
        enc.encode(&rgba, w, h, image_webp::ColorType::Rgba8)
            .unwrap();
    } else {
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for y in 0..h {
            for x in 0..w {
                rgb.push(((x * 255) / w.max(1)) as u8);
                rgb.push(((y * 255) / h.max(1)) as u8);
                rgb.push(((x.wrapping_mul(31) ^ y.wrapping_mul(17)) & 0xFF) as u8);
            }
        }
        enc.encode(&rgb, w, h, image_webp::ColorType::Rgb8).unwrap();
    }
    out
}

fn make_gif_bytes(w: u16, h: u16) -> Vec<u8> {
    let palette = [
        255u8, 255, 255, // 0: white
        29, 78, 216, // 1: blue
        220, 38, 38, // 2: red
        5, 150, 105, // 3: green
    ];
    let mut out = Vec::new();
    {
        let mut enc = gif::Encoder::new(&mut out, w, h, &palette).unwrap();
        let mut pixels = vec![0u8; usize::from(w) * usize::from(h)];
        for y in 0..usize::from(h) {
            for x in 0..usize::from(w) {
                pixels[y * usize::from(w) + x] = ((x / 16 + y / 16) % 4) as u8;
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

/// Build a detailed synthetic 4K-ish opaque raster PNG whose lossless size is genuinely large (~1+ MiB).
fn make_large_photo_png(w: u32, h: u32) -> Vec<u8> {
    let mut pm = Pixmap::new(w, h).unwrap();
    let mut seed: u32 = 0x1234_5678;
    for (idx, px) in pm.pixels_mut().iter_mut().enumerate() {
        let x = (idx as u32) % w;
        let y = (idx as u32) / w;
        // Deterministic LCG micro-texture + smooth gradient (mimics a real noisy camera photo).
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let noise = ((seed >> 24) & 0x1F) as u8;
        let r = (((x * 200) / w) as u8).saturating_add(noise);
        let g = (((y * 190) / h) as u8).saturating_add(noise >> 1);
        let b = ((((x + y) * 160) / (w + h)) as u8).saturating_add(noise);
        *px = PremultipliedColorU8::from_rgba(r, g, b, 255).unwrap();
    }
    encode_pixmap_png(&pm, true).unwrap()
}

fn image_deck(files: &[(&str, f32, f32)]) -> Deck {
    let mut nodes = Vec::new();
    for (i, (src, w, h)) in files.iter().enumerate() {
        nodes.push(Node {
            id: format!("img-{i}"),
            placement: Placement::Absolute {
                anchor: rust_pptx::ir::Anchor::Slide,
                x_pt: 40.0 + (i as f32) * 200.0,
                y_pt: 80.0,
            },
            width: Dim::Pt(*w),
            height: Dim::Pt(*h),
            z_index: 1,
            flex_grow: 0.0,
            flex_shrink: 1.0,
            margin: Edges::default(),
            style: BoxStyle::default(),
            constraints: NodeConstraints::default(),
            kind: NodeKind::Image {
                src: (*src).to_string(),
                fit: ImageFit::Cover,
                alt: Some(format!("Asset {i}")),
                crop: None,
            },
        });
    }
    Deck {
        schema_version: "0.2.0".to_string(),
        meta: DeckMeta {
            title: "v0.4 Media Test".to_string(),
            author: None,
            locale: "en-US".to_string(),
            theme_name: None,
        },
        canvas: Canvas::widescreen_16_9(),
        theme: Theme::default(),
        constraints: DeckConstraints::default(),
        line_spacing_mode: Default::default(),
        slides: vec![Slide {
            id: "s1".to_string(),
            title: Some("Media".to_string()),
            background: Some(Fill::Solid(HexColor::from("#FFFFFF"))),
            pattern: None,
            safe_margin: None,
            layout_name: None,
            layout: ContainerLayout {
                mode: LayoutMode::Column,
                gap_pt: 12.0,
                ..Default::default()
            },
            nodes,
            connectors: Vec::new(),
            notes: None,
            footer: None,
            show_slide_number: false,
            transition: None,
            hidden: false,
        }],
    }
}

#[test]
fn webp_and_gif_end_to_end_four_formats_and_malformed_guards() {
    let Some(mut meas) = test_measurer() else {
        return;
    };
    let td = std::env::temp_dir().join(format!("rust-pptx-webp-gif-{}", std::process::id()));
    let _ = fs::remove_dir_all(&td);
    fs::create_dir_all(&td).unwrap();

    let webp_rgb = make_webp_bytes(160, 100, false);
    let webp_rgba = make_webp_bytes(120, 120, true);
    let gif_bytes = make_gif_bytes(140, 90);

    assert_eq!(detect_format(&webp_rgb), Some(AssetFormat::Webp));
    assert_eq!(detect_format(&webp_rgba), Some(AssetFormat::Webp));
    assert_eq!(detect_format(&gif_bytes), Some(AssetFormat::Gif));

    // Verify alpha channel preservation on transparent WebP.
    let asset_alpha = load_asset_from_bytes(webp_rgba.clone()).unwrap();
    assert_eq!((asset_alpha.width_px, asset_alpha.height_px), (120, 120));
    let pm_alpha = decode_to_pixmap(&asset_alpha, 120, 120).unwrap();
    assert!(
        pm_alpha.pixels()[0].alpha() == 0,
        "left third should stay transparent"
    );
    assert!(
        pm_alpha.pixels()[119].alpha() == 255,
        "right third should stay opaque"
    );

    // Malformed / truncated WebP & GIF must return Err cleanly (zero panics).
    assert!(load_asset_from_bytes(b"RIFF\x10\x00\x00\x00WEBPVP8 ".to_vec()).is_err());
    assert!(load_asset_from_bytes(b"GIF89a\x00\x00".to_vec()).is_err());

    fs::write(td.join("opaque.webp"), &webp_rgb).unwrap();
    fs::write(td.join("alpha.webp"), &webp_rgba).unwrap();
    fs::write(td.join("anim.gif"), &gif_bytes).unwrap();

    let deck = image_deck(&[
        ("opaque.webp", 160.0, 100.0),
        ("alpha.webp", 120.0, 120.0),
        ("anim.gif", 140.0, 90.0),
    ]);
    let mut assets = AssetStore::new();
    let resolved = layout_deck_with_assets(
        &deck,
        &mut meas,
        &mut assets,
        &LayoutOptions {
            base_dir: td.clone(),
            asset_root: Some(td.clone()),
        },
    )
    .unwrap();

    // 1. PNG preview renders cleanly.
    let mut dec_cache = HashMap::new();
    let pm = render_slide_pixmap(
        &resolved.slides[0],
        &resolved.canvas,
        &resolved.theme,
        &mut meas,
        &assets,
        &mut dec_cache,
        None,
        &RenderOptions::default(),
    )
    .unwrap();
    assert!(pm.width() > 0 && pm.height() > 0);

    // 2. SVG embeds transcoded universal PNG/JPEG data URIs (not raw webp/gif).
    let svg = export_slide_svg(
        &resolved.slides[0],
        &resolved.canvas,
        &resolved.theme,
        &mut meas,
        &assets,
        &SvgOptions::default(),
    );
    assert!(svg.contains("data:image/png;base64,") || svg.contains("data:image/jpeg;base64,"));
    assert!(!svg.contains("data:image/webp"));
    assert!(!svg.contains("data:image/gif"));

    // 3. PDF embeds cleanly.
    #[cfg(feature = "pdf")]
    {
        let (pdf_bytes, rep) = rust_pptx::export_pdf::export_slide_pdf_bytes(
            &resolved.slides[0],
            &resolved.canvas,
            &resolved.theme,
            "WebP+GIF",
            &mut meas,
            &assets,
            &rust_pptx::export_pdf::PdfOptions::default(),
        )
        .unwrap();
        assert!(pdf_bytes.starts_with(b"%PDF-"));
        assert_eq!(rep.pages, 1);
    }

    // 4. PPTX embeds universal .png/.jpg (never raw .webp/.gif), validates strictly, and round-trips.
    let (pptx_bytes, erep) =
        export_pptx_to_bytes_with_assets(&resolved, &assets, &ExportOptions::default()).unwrap();
    assert_eq!(erep.media_written, 3);
    let val = validate_pptx_bytes(&pptx_bytes).unwrap();
    assert!(val.valid, "PPTX with WebP+GIF invalid: {:?}", val.errors);

    let mut zip = ZipArchive::new(Cursor::new(&pptx_bytes)).unwrap();
    let mut media_names = Vec::new();
    for i in 0..zip.len() {
        let name = zip.by_index(i).unwrap().name().unwrap().into_owned();
        if name.starts_with("ppt/media/") {
            assert!(
                name.ends_with(".png") || name.ends_with(".jpg"),
                "unexpected non-universal media part: {name}"
            );
            media_names.push(name);
        }
    }
    assert_eq!(media_names.len(), 3);

    let reloaded = read_pptx_bytes(&pptx_bytes, Some(&mut meas)).unwrap();
    assert_eq!(reloaded.resolved.slides.len(), 1);

    let _ = fs::remove_dir_all(&td);
}

#[test]
fn max_image_dpi_downsamples_large_photo_across_pptx_pdf_svg_and_clean() {
    let Some(mut meas) = test_measurer() else {
        return;
    };
    let td = std::env::temp_dir().join(format!("rust-pptx-dpi-{}", std::process::id()));
    let _ = fs::remove_dir_all(&td);
    fs::create_dir_all(&td).unwrap();

    // Synthesize a high-resolution 2400x1600 noisy photo PNG (~3+ MiB raw) placed in a 150x90 pt card.
    let big_png = make_large_photo_png(2400, 1600);
    assert!(
        big_png.len() > 1_000_000,
        "expected large synthetic photo > 1 MiB, got {} bytes",
        big_png.len()
    );
    fs::write(td.join("hero_4k.png"), &big_png).unwrap();

    let deck = image_deck(&[("hero_4k.png", 150.0, 90.0)]);
    let mut assets = AssetStore::new();
    let resolved = layout_deck_with_assets(
        &deck,
        &mut meas,
        &mut assets,
        &LayoutOptions {
            base_dir: td.clone(),
            asset_root: Some(td.clone()),
        },
    )
    .unwrap();

    // 1. Lossless default PPTX embeds original bytes untouched.
    let (pptx_lossless, _) =
        export_pptx_to_bytes_with_assets(&resolved, &assets, &ExportOptions::default()).unwrap();
    assert!(pptx_lossless.len() >= big_png.len());

    // 2. Downsampled PPTX (`max_image_dpi = 220`) shrinks by >= 85% and validates cleanly.
    let (pptx_slim, _) = export_pptx_to_bytes_with_assets(
        &resolved,
        &assets,
        &ExportOptions {
            max_image_dpi: Some(220.0),
            image_quality: 85,
            ..Default::default()
        },
    )
    .unwrap();
    let val = validate_pptx_bytes(&pptx_slim).unwrap();
    assert!(val.valid, "downsampled PPTX invalid: {:?}", val.errors);
    assert!(
        pptx_slim.len() * 100 < pptx_lossless.len() * 15,
        "expected >= 85% PPTX reduction, lossless={} slim={}",
        pptx_lossless.len(),
        pptx_slim.len()
    );

    // 3. `clean --max-image-dpi 220` shrinks the existing bloated lossless PPTX by >= 85%!
    let (cleaned_bytes, clean_rep) = clean_pptx_bytes_with_options(
        &pptx_lossless,
        &CleanOptions {
            max_image_dpi: Some(220.0),
            image_quality: 85,
        },
    )
    .unwrap();
    assert_eq!(clean_rep.images_downsampled, 1);
    assert!(
        clean_rep.bytes_after * 100 < clean_rep.bytes_before * 15,
        "expected >= 85% clean reduction, before={} after={}",
        clean_rep.bytes_before,
        clean_rep.bytes_after
    );
    let val_clean = validate_pptx_bytes(&cleaned_bytes).unwrap();
    assert!(
        val_clean.valid,
        "cleaned downsampled PPTX invalid: {:?}",
        val_clean.errors
    );
    let reloaded = read_pptx_bytes(&cleaned_bytes, Some(&mut meas)).unwrap();
    assert_eq!(reloaded.resolved.slides.len(), 1);

    // 4. SVG and PDF also shrink dramatically under max_image_dpi = 220.
    let svg_full = export_slide_svg(
        &resolved.slides[0],
        &resolved.canvas,
        &resolved.theme,
        &mut meas,
        &assets,
        &SvgOptions::default(),
    );
    let svg_slim = export_slide_svg(
        &resolved.slides[0],
        &resolved.canvas,
        &resolved.theme,
        &mut meas,
        &assets,
        &SvgOptions {
            max_image_dpi: Some(220.0),
            image_quality: 85,
            ..Default::default()
        },
    );
    assert!(
        svg_slim.len() * 100 < svg_full.len() * 15,
        "expected >= 85% SVG reduction, full={} slim={}",
        svg_full.len(),
        svg_slim.len()
    );

    #[cfg(feature = "pdf")]
    {
        let (pdf_full, _) = rust_pptx::export_pdf::export_slide_pdf_bytes(
            &resolved.slides[0],
            &resolved.canvas,
            &resolved.theme,
            "Full",
            &mut meas,
            &assets,
            &rust_pptx::export_pdf::PdfOptions::default(),
        )
        .unwrap();
        let (pdf_slim, _) = rust_pptx::export_pdf::export_slide_pdf_bytes(
            &resolved.slides[0],
            &resolved.canvas,
            &resolved.theme,
            "Slim",
            &mut meas,
            &assets,
            &rust_pptx::export_pdf::PdfOptions {
                max_image_dpi: Some(220.0),
                image_quality: 85,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            pdf_slim.len() * 100 < pdf_full.len() * 20,
            "expected >= 80% PDF reduction, full={} slim={}",
            pdf_full.len(),
            pdf_slim.len()
        );
    }

    // 5. Area-averaging downsampler preserves uniform color & alpha accurately.
    let mut uniform = Pixmap::new(100, 100).unwrap();
    for px in uniform.pixels_mut() {
        *px = PremultipliedColorU8::from_rgba(60, 120, 180, 200).unwrap();
    }
    let small = downsample_pixmap(&uniform, 25, 25).unwrap();
    assert_eq!((small.width(), small.height()), (25, 25));
    let sample = small.pixels()[12 * 25 + 12];
    assert_eq!(
        (sample.red(), sample.green(), sample.blue(), sample.alpha()),
        (60, 120, 180, 200)
    );

    let _ = fs::remove_dir_all(&td);
}

#[test]
fn density_presets_json_cli_and_mcp_e2e() {
    // 1. JSON deserialization of presets + field overrides.
    let exec: DeckConstraints = serde_json::from_value(json!({
        "preset": "executive_dense"
    }))
    .unwrap();
    assert_eq!(exec.preset, Some(DensityPreset::ExecutiveDense));
    assert_eq!(exec.min_font_pt, 8.5);
    assert_eq!(exec.min_caption_font_pt, 7.5);
    assert_eq!(exec.min_title_font_pt, 16.0);
    assert_eq!(exec.density_target_range, [25.0, 90.0]);

    let exec_override: DeckConstraints = serde_json::from_value(json!({
        "preset": "executive_dense",
        "min_font_pt": 9.5
    }))
    .unwrap();
    assert_eq!(exec_override.min_font_pt, 9.5);
    assert_eq!(exec_override.density_target_range, [25.0, 90.0]);

    let acad: DeckConstraints = serde_json::from_value(json!({
        "preset": "academic_figure"
    }))
    .unwrap();
    assert_eq!(acad.min_font_pt, 7.5);
    assert_eq!(acad.density_target_range, [15.0, 95.0]);

    let def: DeckConstraints = serde_json::from_value(json!({})).unwrap();
    assert_eq!(def.preset, None);
    assert_eq!(def.min_font_pt, 12.0);
    assert_eq!(def.density_target_range, [25.0, 72.0]);

    // 2. CLI + MCP end-to-end with `--density-preset executive-dense` and `--max-image-dpi 200`.
    let font_paths = common::discover_basic_font_paths();
    if font_paths.is_empty() {
        return;
    }
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_rust-pptx"));
    let td = std::env::temp_dir().join(format!("rust-pptx-preset-cli-{}", std::process::id()));
    let _ = fs::remove_dir_all(&td);
    fs::create_dir_all(&td).unwrap();

    fs::write(td.join("photo.webp"), make_webp_bytes(640, 400, false)).unwrap();
    let deck_json = json!({
        "schema_version": "0.2.0",
        "meta": { "title": "Dense Brief", "locale": "en-US" },
        "constraints": { "preset": "executive_dense" },
        "slides": [{
            "id": "s1",
            "background": "#FFFFFF",
            "layout": { "mode": "column", "gap_pt": 10 },
            "nodes": [
                {
                    "id": "t1",
                    "kind": { "type": "title", "text": "Executive One-Pager", "text_style": { "size_pt": 17.0 } }
                },
                {
                    "id": "b1",
                    "kind": { "type": "body", "text": "Compact 9pt briefing paragraph passes executive_dense cleanly.", "text_style": { "size_pt": 9.0 } }
                },
                {
                    "id": "pic1",
                    "width": { "pt": 180 },
                    "height": { "pt": 112 },
                    "style": { "padding": Edges::uniform(0.0) },
                    "kind": { "type": "image", "src": "photo.webp", "fit": "cover" }
                }
            ]
        }]
    });
    let deck_path = td.join("dense.json");
    fs::write(
        &deck_path,
        serde_json::to_string_pretty(&deck_json).unwrap(),
    )
    .unwrap();

    let pptx_out = td.join("dense.pptx");
    let mut cmd = Command::new(&bin);
    cmd.args(["build", deck_path.to_str().unwrap()]);
    for fp in &font_paths {
        cmd.arg("--font-dir").arg(fp);
    }
    cmd.args([
        "--density-preset",
        "executive-dense",
        "--max-image-dpi",
        "200",
        "--strict",
        "--fail-on-critique",
        "--pptx",
        pptx_out.to_str().unwrap(),
        "--validate-pptx",
    ]);
    let status = cmd.status().unwrap();
    assert!(
        status.success(),
        "CLI build with executive-dense + WebP + max-image-dpi failed"
    );

    let cleaned_out = td.join("cleaned.pptx");
    let clean_status = Command::new(&bin)
        .args([
            "clean",
            pptx_out.to_str().unwrap(),
            "-o",
            cleaned_out.to_str().unwrap(),
            "--max-image-dpi",
            "150",
        ])
        .status()
        .unwrap();
    assert!(clean_status.success(), "CLI clean --max-image-dpi failed");

    // 3. MCP build_deck with max_image_dpi.
    let mut cfg = McpConfig::new(FontConfig {
        font_dirs: font_paths,
        allow_system_fonts: false,
        locale: "en-US".to_string(),
        ..Default::default()
    });
    cfg.workspace_root = Some(td.clone());
    let mcp_pptx = td.join("mcp_slim.pptx");
    let req = json!({
        "jsonrpc": "2.0",
        "id": 9,
        "method": "tools/call",
        "params": {
            "name": "build_deck",
            "arguments": {
                "input_path": deck_path,
                "pptx_path": mcp_pptx,
                "max_image_dpi": 200,
                "image_quality": 80,
                "validate_pptx": true
            }
        }
    });
    let resp = handle_json_line_with_config(&req.to_string(), &cfg).unwrap();
    assert_eq!(
        resp["result"]["isError"], false,
        "MCP build_deck failed: {resp}"
    );
    assert!(mcp_pptx.exists());

    let _ = fs::remove_dir_all(&td);
}
