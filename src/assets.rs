use crate::ir::{ImageFit, Rect};
#[cfg(feature = "svg")]
use crate::security::reject_xml_dtd_and_check_depth;
use crate::security::{
    MAX_ASSET_BYTES, MAX_IMAGE_DIM, MAX_IMAGE_PIXELS, SecurityError, read_file_bounded,
};
use png::{ColorType, Compression, Filter, Transformations};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Cursor;
use std::path::Path;
use thiserror::Error;
use tiny_skia::{Pixmap, PremultipliedColorU8};
use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

#[derive(Debug, Error)]
pub enum AssetError {
    #[error(transparent)]
    Security(#[from] SecurityError),
    #[error("unsupported image format (expected PNG, JPEG, or SVG)")]
    UnsupportedFormat,
    #[error("image dimensions {width}x{height} exceed safety limits ({MAX_IMAGE_DIM} max side / {MAX_IMAGE_PIXELS} pixels)")]
    DimensionsTooLarge { width: u32, height: u32 },
    #[error("PNG decode error: {0}")]
    PngDecode(String),
    #[error("PNG encode error: {0}")]
    PngEncode(String),
    #[error("JPEG decode error: {0}")]
    JpegDecode(String),
    #[error("SVG error: {0}")]
    Svg(String),
    #[error("SVG support disabled (compile with default feature `svg`)")]
    SvgDisabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AssetFormat {
    Png,
    Jpeg,
    Svg,
}

impl AssetFormat {
    pub fn extension(self) -> &'static str {
        match self {
            AssetFormat::Png => "png",
            AssetFormat::Jpeg => "jpg",
            AssetFormat::Svg => "svg",
        }
    }

    pub fn content_type(self) -> &'static str {
        match self {
            AssetFormat::Png => "image/png",
            AssetFormat::Jpeg => "image/jpeg",
            AssetFormat::Svg => "image/svg+xml",
        }
    }
}

/// Verified, deduplication-ready image asset held in memory.
#[derive(Debug, Clone)]
pub struct AssetData {
    pub format: AssetFormat,
    pub raw_bytes: Vec<u8>,
    pub sha256_hex: String,
    pub width_px: u32,
    pub height_px: u32,
}

/// Deduplicated asset store indexed by logical key (file path or OPC part path).
#[derive(Debug, Default, Clone)]
pub struct AssetStore {
    by_key: HashMap<String, String>,      // key -> sha256
    by_hash: HashMap<String, AssetData>,  // sha256 -> data
}

impl AssetStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert_bytes(&mut self, key: impl Into<String>, bytes: Vec<u8>) -> Result<&AssetData, AssetError> {
        let key = key.into();
        let data = load_asset_from_bytes(bytes)?;
        let hash = data.sha256_hex.clone();
        self.by_hash.entry(hash.clone()).or_insert(data);
        self.by_key.insert(key, hash.clone());
        Ok(&self.by_hash[&hash])
    }

    pub fn insert_file(&mut self, key: impl Into<String>, path: &Path) -> Result<&AssetData, AssetError> {
        let key = key.into();
        if let Some(h) = self.by_key.get(&key)
            && self.by_hash.contains_key(h)
        {
            return Ok(&self.by_hash[h]);
        }
        let bytes = read_file_bounded(path, MAX_ASSET_BYTES)?;
        self.insert_bytes(key, bytes)
    }

    pub fn get(&self, key: &str) -> Option<&AssetData> {
        let h = self.by_key.get(key)?;
        self.by_hash.get(h)
    }

    pub fn len_unique(&self) -> usize {
        self.by_hash.len()
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

pub fn detect_format(bytes: &[u8]) -> Option<AssetFormat> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some(AssetFormat::Png);
    }
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some(AssetFormat::Jpeg);
    }
    let head_len = bytes.len().min(512);
    if let Ok(head) = std::str::from_utf8(&bytes[..head_len]) {
        let t = head.trim_start();
        if t.starts_with("<svg") || (t.starts_with("<?xml") && t.contains("<svg")) {
            return Some(AssetFormat::Svg);
        }
    }
    None
}

fn check_dims(width: u32, height: u32) -> Result<(), AssetError> {
    let pixels = (width as u64).saturating_mul(height as u64);
    if width == 0 || height == 0 || width > MAX_IMAGE_DIM || height > MAX_IMAGE_DIM || pixels > MAX_IMAGE_PIXELS {
        return Err(AssetError::DimensionsTooLarge { width, height });
    }
    Ok(())
}

/// Inspect magic bytes and header dimensions without performing a full pixel decode.
pub fn load_asset_from_bytes(bytes: Vec<u8>) -> Result<AssetData, AssetError> {
    if bytes.len() as u64 > MAX_ASSET_BYTES {
        return Err(SecurityError::EntryTooLarge {
            name: "<asset>".to_string(),
            limit: MAX_ASSET_BYTES,
        }
        .into());
    }
    let format = detect_format(&bytes).ok_or(AssetError::UnsupportedFormat)?;
    let (width_px, height_px) = match format {
        AssetFormat::Png => {
            let mut dec = png::Decoder::new(Cursor::new(&bytes));
            dec.set_transformations(Transformations::EXPAND | Transformations::STRIP_16);
            let reader = dec
                .read_info()
                .map_err(|e| AssetError::PngDecode(e.to_string()))?;
            let info = reader.info();
            (info.width, info.height)
        }
        AssetFormat::Jpeg => {
            let mut dec = JpegDecoder::new(ZCursor::new(&bytes));
            dec.decode_headers()
                .map_err(|e| AssetError::JpegDecode(format!("{e:?}")))?;
            let info = dec
                .info()
                .ok_or_else(|| AssetError::JpegDecode("missing JPEG info".to_string()))?;
            (u32::from(info.width), u32::from(info.height))
        }
        AssetFormat::Svg => parse_svg_dimensions(&bytes)?,
    };
    check_dims(width_px, height_px)?;
    let hash = sha256_hex(&bytes);
    Ok(AssetData {
        format,
        raw_bytes: bytes,
        sha256_hex: hash,
        width_px,
        height_px,
    })
}

/// Decode a verified asset into a premultiplied `tiny_skia::Pixmap`.
/// For SVG assets, `target_w` / `target_h` pick the rasterization resolution (clamped to limits).
pub fn decode_to_pixmap(
    asset: &AssetData,
    target_w: u32,
    target_h: u32,
) -> Result<Pixmap, AssetError> {
    match asset.format {
        AssetFormat::Png => decode_png(&asset.raw_bytes),
        AssetFormat::Jpeg => decode_jpeg(&asset.raw_bytes),
        AssetFormat::Svg => rasterize_svg_pixmap(&asset.raw_bytes, target_w, target_h),
    }
}

fn decode_png(bytes: &[u8]) -> Result<Pixmap, AssetError> {
    let mut dec = png::Decoder::new(Cursor::new(bytes));
    dec.set_transformations(Transformations::EXPAND | Transformations::STRIP_16);
    let mut reader = dec
        .read_info()
        .map_err(|e| AssetError::PngDecode(e.to_string()))?;
    let (w, h, color) = {
        let info = reader.info();
        (info.width, info.height, info.color_type)
    };
    check_dims(w, h)?;
    let buf_size = reader
        .output_buffer_size()
        .ok_or_else(|| AssetError::PngDecode("buffer size overflow".to_string()))?;
    let mut buf = vec![0u8; buf_size];
    let frame = reader
        .next_frame(&mut buf)
        .map_err(|e| AssetError::PngDecode(e.to_string()))?;
    let data = &buf[..frame.buffer_size()];

    let mut pixmap = Pixmap::new(w, h).ok_or(AssetError::DimensionsTooLarge {
        width: w,
        height: h,
    })?;
    let dst = pixmap.pixels_mut();
    match color {
        ColorType::Rgba => {
            for (px, chunk) in dst.iter_mut().zip(data.as_chunks::<4>().0) {
                *px = premul(chunk[0], chunk[1], chunk[2], chunk[3]);
            }
        }
        ColorType::Rgb => {
            for (px, chunk) in dst.iter_mut().zip(data.as_chunks::<3>().0) {
                *px = premul(chunk[0], chunk[1], chunk[2], 255);
            }
        }
        ColorType::GrayscaleAlpha => {
            for (px, chunk) in dst.iter_mut().zip(data.as_chunks::<2>().0) {
                *px = premul(chunk[0], chunk[0], chunk[0], chunk[1]);
            }
        }
        ColorType::Grayscale => {
            for (px, &g) in dst.iter_mut().zip(data.iter()) {
                *px = premul(g, g, g, 255);
            }
        }
        ColorType::Indexed => {
            return Err(AssetError::PngDecode("unexpected unexpanded indexed PNG".to_string()));
        }
    }
    Ok(pixmap)
}

fn decode_jpeg(bytes: &[u8]) -> Result<Pixmap, AssetError> {
    let opts = DecoderOptions::default()
        .jpeg_set_out_colorspace(ColorSpace::RGBA)
        .set_max_width(MAX_IMAGE_DIM as usize)
        .set_max_height(MAX_IMAGE_DIM as usize);
    let mut dec = JpegDecoder::new_with_options(ZCursor::new(bytes), opts);
    dec.decode_headers()
        .map_err(|e| AssetError::JpegDecode(format!("{e:?}")))?;
    let info = dec
        .info()
        .ok_or_else(|| AssetError::JpegDecode("missing JPEG info".to_string()))?;
    let w = u32::from(info.width);
    let h = u32::from(info.height);
    check_dims(w, h)?;
    let pixels = dec
        .decode()
        .map_err(|e| AssetError::JpegDecode(format!("{e:?}")))?;
    let mut pixmap = Pixmap::new(w, h).ok_or(AssetError::DimensionsTooLarge {
        width: w,
        height: h,
    })?;
    for (px, chunk) in pixmap.pixels_mut().iter_mut().zip(pixels.as_chunks::<4>().0) {
        *px = premul(chunk[0], chunk[1], chunk[2], chunk[3]);
    }
    Ok(pixmap)
}

#[cfg(feature = "svg")]
fn parse_svg_tree(bytes: &[u8]) -> Result<resvg::usvg::Tree, AssetError> {
    let text = std::str::from_utf8(bytes).map_err(|_| SecurityError::InvalidUtf8 {
        part: "<svg>".to_string(),
    })?;
    reject_xml_dtd_and_check_depth(text, "<svg>")?;
    let opt = resvg::usvg::Options {
        resources_dir: None,
        ..resvg::usvg::Options::default()
    };
    let resolvers = resvg::usvg::Resolvers {
        image_href: resvg::usvg::ImageHrefResolver {
            resolve_data: Box::new(|_, _, _, _| None),
            resolve_string: Box::new(|_, _, _| None),
        },
    };
    resvg::usvg::Tree::from_data(bytes, &opt, &resolvers)
        .map_err(|e| AssetError::Svg(e.to_string()))
}

#[cfg(feature = "svg")]
fn parse_svg_dimensions(bytes: &[u8]) -> Result<(u32, u32), AssetError> {
    let tree = parse_svg_tree(bytes)?;
    let sz = tree.size();
    let w = sz.width().ceil().clamp(1.0, MAX_IMAGE_DIM as f32) as u32;
    let h = sz.height().ceil().clamp(1.0, MAX_IMAGE_DIM as f32) as u32;
    Ok((w, h))
}

#[cfg(not(feature = "svg"))]
fn parse_svg_dimensions(_bytes: &[u8]) -> Result<(u32, u32), AssetError> {
    Err(AssetError::SvgDisabled)
}

#[cfg(feature = "svg")]
pub fn rasterize_svg_pixmap(bytes: &[u8], target_w: u32, target_h: u32) -> Result<Pixmap, AssetError> {
    let tree = parse_svg_tree(bytes)?;
    let sz = tree.size();
    let w = target_w.clamp(1, MAX_IMAGE_DIM);
    let h = target_h.clamp(1, MAX_IMAGE_DIM);
    check_dims(w, h)?;
    let mut pixmap = Pixmap::new(w, h).ok_or(AssetError::DimensionsTooLarge {
        width: w,
        height: h,
    })?;
    let sx = w as f32 / sz.width().max(1.0);
    let sy = h as f32 / sz.height().max(1.0);
    let tf = tiny_skia::Transform::from_scale(sx, sy);
    resvg::render(&tree, tf, &mut pixmap.as_mut());
    Ok(pixmap)
}

#[cfg(not(feature = "svg"))]
pub fn rasterize_svg_pixmap(_bytes: &[u8], _target_w: u32, _target_h: u32) -> Result<Pixmap, AssetError> {
    Err(AssetError::SvgDisabled)
}

/// Rasterize an SVG into crisp PNG bytes (used as universal fallback inside PPTX `<p:pic>`).
pub fn rasterize_svg_png(bytes: &[u8], target_w: u32, target_h: u32) -> Result<Vec<u8>, AssetError> {
    let pm = rasterize_svg_pixmap(bytes, target_w, target_h)?;
    encode_pixmap_png(&pm, false)
}

/// Encode a `tiny_skia::Pixmap` to PNG bytes. `fast = true` uses `fdeflate` (`Compression::Fast`) + `Sub` filter.
/// Fully opaque images (such as slide previews) emit 24-bit RGB instead of RGBA for faster encoding and smaller files.
pub fn encode_pixmap_png(pixmap: &Pixmap, fast: bool) -> Result<Vec<u8>, AssetError> {
    let w = pixmap.width();
    let h = pixmap.height();
    let pixels = pixmap.pixels();
    let all_opaque = pixels.iter().all(|px| px.alpha() == 255);
    let (color_type, buf) = if all_opaque {
        let mut rgb = Vec::with_capacity((w as usize) * (h as usize) * 3);
        for px in pixels {
            rgb.extend_from_slice(&[px.red(), px.green(), px.blue()]);
        }
        (ColorType::Rgb, rgb)
    } else {
        let mut rgba = Vec::with_capacity((w as usize) * (h as usize) * 4);
        for px in pixels {
            let a = px.alpha();
            if a == 255 {
                rgba.extend_from_slice(&[px.red(), px.green(), px.blue(), 255]);
            } else if a == 0 {
                rgba.extend_from_slice(&[0, 0, 0, 0]);
            } else {
                let af = 255.0 / a as f32;
                let r = (px.red() as f32 * af).round().clamp(0.0, 255.0) as u8;
                let g = (px.green() as f32 * af).round().clamp(0.0, 255.0) as u8;
                let b = (px.blue() as f32 * af).round().clamp(0.0, 255.0) as u8;
                rgba.extend_from_slice(&[r, g, b, a]);
            }
        }
        (ColorType::Rgba, rgba)
    };
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(color_type);
        enc.set_depth(png::BitDepth::Eight);
        if fast {
            enc.set_compression(Compression::Fast);
            enc.set_filter(Filter::Sub);
        } else {
            enc.set_compression(Compression::Balanced);
            enc.set_filter(Filter::Adaptive);
        }
        let mut writer = enc
            .write_header()
            .map_err(|e| AssetError::PngEncode(e.to_string()))?;
        writer
            .write_image_data(&buf)
            .map_err(|e| AssetError::PngEncode(e.to_string()))?;
    }
    Ok(out)
}

/// Encode an opaque `Pixmap` as a compact 8-bit indexed (`PLTE`) PNG with at most `max_colors`
/// entries (`2..=256`). Uses exact lossless indexing when the image has `<= max_colors` unique RGB
/// colors, and a fast 5-bit `range * sqrt(count)` median-cut quantizer (preserving small crisp text
/// and accent hues) otherwise. Images containing transparent pixels fall back to balanced RGBA PNG.
pub fn encode_pixmap_png_quantized(pixmap: &Pixmap, max_colors: usize) -> Result<Vec<u8>, AssetError> {
    let w = pixmap.width();
    let h = pixmap.height();
    let pixels = pixmap.pixels();
    let limit = max_colors.clamp(2, 256);
    if pixels.is_empty() || pixels.iter().any(|px| px.alpha() < 255) {
        return encode_pixmap_png(pixmap, false);
    }

    // Fast lossless path when unique RGB count <= limit (common on flat text/chart slides).
    let mut exact: HashMap<u32, u8> = HashMap::with_capacity(limit.min(256));
    let mut palette: Vec<u8> = Vec::with_capacity(limit * 3);
    let mut indices: Vec<u8> = Vec::with_capacity(pixels.len());
    let mut overflowed = false;
    for px in pixels {
        let key = ((px.red() as u32) << 16) | ((px.green() as u32) << 8) | (px.blue() as u32);
        if let Some(&idx) = exact.get(&key) {
            indices.push(idx);
        } else if exact.len() < limit {
            let idx = exact.len() as u8;
            exact.insert(key, idx);
            palette.extend_from_slice(&[px.red(), px.green(), px.blue()]);
            indices.push(idx);
        } else {
            overflowed = true;
            break;
        }
    }

    if overflowed {
        #[derive(Clone, Copy, Default)]
        struct Bin {
            count: u64,
            sr: u64,
            sg: u64,
            sb: u64,
        }
        const BINS: usize = 32 * 32 * 32;
        let mut hist = vec![Bin::default(); BINS];
        for px in pixels {
            let r = px.red();
            let g = px.green();
            let b = px.blue();
            let bi = (((r as usize) >> 3) << 10) | (((g as usize) >> 3) << 5) | ((b as usize) >> 3);
            let slot = &mut hist[bi];
            slot.count += 1;
            slot.sr += r as u64;
            slot.sg += g as u64;
            slot.sb += b as u64;
        }

        let active: Vec<u16> = hist
            .iter()
            .enumerate()
            .filter_map(|(i, b)| (b.count > 0).then_some(i as u16))
            .collect();

        struct BoxBucket {
            bins: Vec<u16>,
            count: u64,
            axis: u8,
            priority: f64,
        }
        let build_bucket = |bins: Vec<u16>, hist: &[Bin]| -> BoxBucket {
            let (mut r0, mut r1) = (31u8, 0u8);
            let (mut g0, mut g1) = (31u8, 0u8);
            let (mut b0, mut b1) = (31u8, 0u8);
            let mut count = 0u64;
            for &bi in &bins {
                let r = ((bi >> 10) & 31) as u8;
                let g = ((bi >> 5) & 31) as u8;
                let b = (bi & 31) as u8;
                r0 = r0.min(r);
                r1 = r1.max(r);
                g0 = g0.min(g);
                g1 = g1.max(g);
                b0 = b0.min(b);
                b1 = b1.max(b);
                count += hist[bi as usize].count;
            }
            let dr = (r1 - r0) as u32;
            let dg = (g1 - g0) as u32;
            let db = (b1 - b0) as u32;
            // Weight green slightly higher (perceptual luminance) and count by sqrt so crisp small text stays distinct.
            let (axis, span) = if dg * 6 >= dr * 5 && dg * 6 >= db * 4 {
                (1u8, dg as f64)
            } else if dr * 5 >= db * 4 {
                (0u8, dr as f64)
            } else {
                (2u8, db as f64)
            };
            let priority = if bins.len() <= 1 || span == 0.0 {
                0.0
            } else {
                span * (count as f64).sqrt()
            };
            BoxBucket { bins, count, axis, priority }
        };

        let mut buckets = Vec::with_capacity(limit);
        buckets.push(build_bucket(active, &hist));
        while buckets.len() < limit {
            let Some((best_i, best)) = buckets
                .iter()
                .enumerate()
                .max_by(|a, b| a.1.priority.total_cmp(&b.1.priority))
            else {
                break;
            };
            if best.priority <= 0.0 || best.bins.len() <= 1 {
                break;
            }
            let mut cur = buckets.swap_remove(best_i);
            let axis = cur.axis;
            cur.bins.sort_unstable_by_key(|&bi| match axis {
                0 => (bi >> 10) & 31,
                1 => (bi >> 5) & 31,
                _ => bi & 31,
            });
            let half = cur.count / 2;
            let mut acc = 0u64;
            let mut split = 1usize;
            for (i, &bi) in cur.bins.iter().enumerate() {
                acc += hist[bi as usize].count;
                if acc >= half {
                    split = (i + 1).clamp(1, cur.bins.len() - 1);
                    break;
                }
            }
            let right_bins = cur.bins.split_off(split);
            buckets.push(build_bucket(cur.bins, &hist));
            buckets.push(build_bucket(right_bins, &hist));
        }

        palette.clear();
        let mut lut = vec![0u8; BINS];
        for (pi, bucket) in buckets.iter().enumerate() {
            let (mut sr, mut sg, mut sb, mut cnt) = (0u64, 0u64, 0u64, 0u64);
            for &bi in &bucket.bins {
                lut[bi as usize] = pi as u8;
                let h = hist[bi as usize];
                sr += h.sr;
                sg += h.sg;
                sb += h.sb;
                cnt += h.count;
            }
            let d = cnt.max(1);
            palette.push(((sr + d / 2) / d).min(255) as u8);
            palette.push(((sg + d / 2) / d).min(255) as u8);
            palette.push(((sb + d / 2) / d).min(255) as u8);
        }

        indices.clear();
        for px in pixels {
            let bi = (((px.red() as usize) >> 3) << 10)
                | (((px.green() as usize) >> 3) << 5)
                | ((px.blue() as usize) >> 3);
            indices.push(lut[bi]);
        }
    }

    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(ColorType::Indexed);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_palette(palette);
        enc.set_compression(Compression::Balanced);
        enc.set_filter(Filter::NoFilter);
        let mut writer = enc
            .write_header()
            .map_err(|e| AssetError::PngEncode(e.to_string()))?;
        writer
            .write_image_data(&indices)
            .map_err(|e| AssetError::PngEncode(e.to_string()))?;
    }
    Ok(out)
}

#[inline]
fn premul(r: u8, g: u8, b: u8, a: u8) -> PremultipliedColorU8 {
    if a == 255 {
        return PremultipliedColorU8::from_rgba(r, g, b, 255)
            .unwrap_or(PremultipliedColorU8::TRANSPARENT);
    }
    let af = a as f32 / 255.0;
    let pr = ((r as f32 * af).round() as u8).min(a);
    let pg = ((g as f32 * af).round() as u8).min(a);
    let pb = ((b as f32 * af).round() as u8).min(a);
    PremultipliedColorU8::from_rgba(pr, pg, pb, a).unwrap_or(PremultipliedColorU8::TRANSPARENT)
}

/// Compute normalized `(src_uv_rect, dst_rect)` for `Contain | Cover | Stretch`.
/// `src_uv_rect` coordinates are in `[0.0, 1.0]` (matching OOXML `<a:srcRect l/t/r/b>`).
pub fn compute_fit_rects(src_w: u32, src_h: u32, dst: Rect, fit: ImageFit) -> (Rect, Rect) {
    let sw = src_w.max(1) as f32;
    let sh = src_h.max(1) as f32;
    let dw = dst.width.max(1e-3);
    let dh = dst.height.max(1e-3);
    let src_ar = sw / sh;
    let dst_ar = dw / dh;

    match fit {
        ImageFit::Stretch => (Rect::new(0.0, 0.0, 1.0, 1.0), dst),
        ImageFit::Contain => {
            if src_ar > dst_ar {
                let h = dw / src_ar;
                let y = dst.y + (dh - h) * 0.5;
                (Rect::new(0.0, 0.0, 1.0, 1.0), Rect::new(dst.x, y, dw, h))
            } else {
                let w = dh * src_ar;
                let x = dst.x + (dw - w) * 0.5;
                (Rect::new(0.0, 0.0, 1.0, 1.0), Rect::new(x, dst.y, w, dh))
            }
        }
        ImageFit::Cover => {
            if src_ar > dst_ar {
                let visible_w = dst_ar / src_ar;
                let offset_x = (1.0 - visible_w) * 0.5;
                (Rect::new(offset_x, 0.0, visible_w, 1.0), dst)
            } else {
                let visible_h = src_ar / dst_ar;
                let offset_y = (1.0 - visible_h) * 0.5;
                (Rect::new(0.0, offset_y, 1.0, visible_h), dst)
            }
        }
    }
}
