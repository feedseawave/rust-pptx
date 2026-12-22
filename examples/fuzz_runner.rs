//! Multi-threaded, structure-aware mutational fuzz runner seeded from real-world `.pptx` files.
//!
//! Run in release mode on Windows/macOS/Linux (complements `fuzz/` `cargo-fuzz` libFuzzer targets):
//! ```bash
//! cargo run --release --example fuzz_runner -- --seed-dir out/corpus --iters 15000
//! ```

use rust_pptx::assets::load_asset_from_bytes;
use rust_pptx::measure::{ApproximateMeasurer, CosmicMeasurer, FontConfig};
use rust_pptx::ooxml_ops::{
    FixOptions, ReplaceSpec, clean_pptx_bytes, fix_pptx_bytes, rearrange_pptx_bytes,
    replace_pptx_bytes, validate_pptx_bytes,
};
use rust_pptx::ooxml_read::read_pptx_bytes;
use rust_pptx::render_png::{RenderOptions, render_slide_pixmap};
use std::collections::{BTreeMap, HashMap};
use std::env;
use std::fs;
use std::io::{Cursor, Read, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn usize(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next() as usize) % n
        }
    }
}

fn mutate_bytes(src: &[u8], rng: &mut Rng) -> Vec<u8> {
    let mut out = src.to_vec();
    let ops = 1 + rng.usize(8);
    for _ in 0..ops {
        if out.is_empty() {
            out.push(rng.next() as u8);
            continue;
        }
        match rng.usize(7) {
            0 => {
                let i = rng.usize(out.len());
                out[i] ^= 1u8 << rng.usize(8);
            }
            1 => {
                let i = rng.usize(out.len());
                out[i] =
                    [0x00, 0x01, 0x7f, 0xff, b'<', b'>', b'"', b'&', b'/', b'\\'][rng.usize(10)];
            }
            2 => out.truncate(rng.usize(out.len())),
            3 => {
                let i = rng.usize(out.len());
                let len = 1 + rng.usize(32.min(out.len() - i));
                out.drain(i..i + len);
            }
            4 => {
                let i = rng.usize(out.len());
                let len = 1 + rng.usize(32.min(out.len() - i));
                if out.len() + len <= 2 * 1024 * 1024 {
                    let chunk = out[i..i + len].to_vec();
                    let pos = rng.usize(out.len() + 1);
                    out.splice(pos..pos, chunk);
                }
            }
            5 => {
                let tokens: &[&[u8]] = &[
                    b"<!DOCTYPE foo [<!ENTITY xxe SYSTEM \"file:///etc/passwd\">]>",
                    b"<!ENTITY a \"b\">",
                    b"999999999999999999999999",
                    b"-2147483648",
                    b"NaN",
                    b"Infinity",
                    b"0",
                    b"../../..",
                    b"javascript:alert(1)",
                    b"\x00\xfe\xff",
                    b"{{k}}",
                    b"<a:p>",
                    b"</a:p>",
                ];
                let t = tokens[rng.usize(tokens.len())];
                let pos = rng.usize(out.len() + 1);
                out.splice(pos..pos, t.iter().copied());
            }
            _ => {
                // Repeat `<a/>` or `<a>` moderately to probe depth/budget guards.
                let pos = rng.usize(out.len() + 1);
                let burst = if rng.usize(2) == 0 {
                    "<a>".repeat(160)
                } else {
                    "A".repeat(4096)
                };
                if out.len() + burst.len() <= 2 * 1024 * 1024 {
                    out.splice(pos..pos, burst.bytes());
                }
            }
        }
    }
    out
}

fn mutate_zip(seed: &[u8], rng: &mut Rng) -> Vec<u8> {
    let Ok(mut za) = ZipArchive::new(Cursor::new(seed)) else {
        return mutate_bytes(seed, rng);
    };
    let n = za.len();
    if n == 0 {
        return mutate_bytes(seed, rng);
    }
    let victim = rng.usize(n);
    let mut out = Cursor::new(Vec::new());
    {
        let mut zw = ZipWriter::new(&mut out);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        for i in 0..n {
            let Ok(mut e) = za.by_index(i) else { continue };
            let Ok(mut name) = e.name().map(|s| s.into_owned()) else {
                continue;
            };
            let mut data = Vec::new();
            if e.read_to_end(&mut data).is_err() {
                continue;
            }
            if i == victim {
                match rng.usize(8) {
                    0 => continue, // drop a required part
                    1 => {
                        name = ["../escape.xml", "/root.xml", "ppt\\evil.xml", "D:bad.xml"]
                            [rng.usize(4)]
                        .into();
                    }
                    _ => data = mutate_bytes(&data, rng),
                }
            }
            if zw.start_file(&name, opts).is_ok() {
                let _ = zw.write_all(&data);
            }
        }
        let _ = zw.finish();
    }
    out.into_inner()
}

fn main() {
    let mut seed_dir = PathBuf::from("out/corpus");
    let mut iters: usize = 10_000;
    let mut crash_dir = PathBuf::from("out/_fuzz_crash");
    let mut args = env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--seed-dir" => {
                if let Some(v) = args.next() {
                    seed_dir = PathBuf::from(v);
                }
            }
            "--iters" => {
                if let Some(v) = args.next()
                    && let Ok(n) = v.parse::<usize>()
                {
                    iters = n;
                }
            }
            "--crash-dir" => {
                if let Some(v) = args.next() {
                    crash_dir = PathBuf::from(v);
                }
            }
            _ => {}
        }
    }

    let mut seeds: Vec<(String, Vec<u8>)> = Vec::new();
    if let Ok(rd) = fs::read_dir(&seed_dir) {
        for ent in rd.flatten() {
            let p = ent.path();
            if p.extension().is_some_and(|e| e == "pptx")
                && let Ok(b) = fs::read(&p)
                && b.len() <= 1024 * 1024
            {
                seeds.push((p.display().to_string(), b));
            }
        }
    }
    for extra in ["out/v2-matrix.pptx", "out/v2-rich.pptx", "out/ext-ppt.pptx"] {
        if let Ok(b) = fs::read(extra) {
            seeds.push((extra.to_string(), b));
        }
    }
    if seeds.is_empty() {
        eprintln!("no seeds found in {}", seed_dir.display());
        std::process::exit(1);
    }

    let threads = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(4)
        .clamp(1, 16);
    let done = AtomicUsize::new(0);
    let crashes = AtomicUsize::new(0);
    let ops_ok = AtomicUsize::new(0);
    let renders_ok = AtomicUsize::new(0);
    let font_dirs: Vec<PathBuf> = [
        r"C:\Windows\Fonts\segoeui.ttf",
        r"C:\Windows\Fonts\msyh.ttc",
    ]
    .into_iter()
    .map(PathBuf::from)
    .filter(|p| p.exists())
    .collect();
    let t0 = Instant::now();

    std::thread::scope(|s| {
        for tid in 0..threads {
            let seeds_ref = &seeds;
            let done_ref = &done;
            let crashes_ref = &crashes;
            let ok_ref = &ops_ok;
            let ren_ref = &renders_ok;
            let crash_ref = &crash_dir;
            let fdirs = font_dirs.clone();
            s.spawn(move || {
                let mut rng =
                    Rng(0x9E37_79B9_7F4A_7C15u64 ^ ((tid as u64 + 1) * 0xBF58_476D_1CE4_E5B9));
                let mut meas = ApproximateMeasurer::new();
                let mut cosmic = if fdirs.is_empty() {
                    None
                } else {
                    CosmicMeasurer::new(FontConfig {
                        font_dirs: fdirs,
                        allow_system_fonts: false,
                        locale: "zh-CN".into(),
                        latin_fallbacks: Vec::new(),
                        cjk_fallbacks: Vec::new(),
                    })
                    .ok()
                };
                let mut decoded_cache = HashMap::new();
                let ropts = RenderOptions {
                    scale: 0.25,
                    draw_safe_margin: false,
                    draw_critique_overlay: false,
                    fast_png: true,
                    quantize_png: false,
                };
                let mut vars = BTreeMap::new();
                vars.insert("k".to_string(), "V".to_string());
                let spec = ReplaceSpec {
                    variables: vars,
                    shapes: BTreeMap::new(),
                };
                let fopts = FixOptions {
                    max_iters: 2,
                    ..Default::default()
                };
                loop {
                    let idx = done_ref.fetch_add(1, Ordering::Relaxed);
                    if idx >= iters {
                        break;
                    }
                    let (_, seed) = &seeds_ref[rng.usize(seeds_ref.len())];
                    let data = match rng.usize(4) {
                        0 => mutate_bytes(seed, &mut rng),
                        1 => {
                            let len = rng.usize(2048);
                            (0..len).map(|_| rng.next() as u8).collect()
                        }
                        _ => mutate_zip(seed, &mut rng),
                    };
                    let res = catch_unwind(AssertUnwindSafe(|| {
                        let mut ok = 0usize;
                        if validate_pptx_bytes(&data).is_ok() {
                            ok += 1;
                        }
                        let mut rendered = 0usize;
                        if let Ok(loaded) = read_pptx_bytes(&data, Some(&mut meas)) {
                            ok += 1;
                            if let (Some(cm), Some(slide)) =
                                (cosmic.as_mut(), loaded.resolved.slides.first())
                                && render_slide_pixmap(
                                    slide,
                                    &loaded.resolved.canvas,
                                    &loaded.resolved.theme,
                                    cm,
                                    &loaded.assets,
                                    &mut decoded_cache,
                                    None,
                                    &ropts,
                                )
                                .is_ok()
                            {
                                rendered = 1;
                                if decoded_cache.len() > 64 {
                                    decoded_cache.clear();
                                }
                            }
                        }
                        if clean_pptx_bytes(&data).is_ok() {
                            ok += 1;
                        }
                        if rearrange_pptx_bytes(&data, &[0, 0], false).is_ok() {
                            ok += 1;
                        }
                        if replace_pptx_bytes(&data, &spec).is_ok() {
                            ok += 1;
                        }
                        if fix_pptx_bytes(&data, &mut meas, &fopts).is_ok() {
                            ok += 1;
                        }
                        let _ = load_asset_from_bytes(data.clone());
                        (ok, rendered)
                    }));
                    match res {
                        Ok((ok, rendered)) => {
                            ok_ref.fetch_add(ok, Ordering::Relaxed);
                            if rendered > 0 {
                                ren_ref.fetch_add(rendered, Ordering::Relaxed);
                            }
                        }
                        Err(_) => {
                            let c = crashes_ref.fetch_add(1, Ordering::SeqCst);
                            let _ = fs::create_dir_all(crash_ref);
                            let _ = fs::write(crash_ref.join(format!("crash-{c}.bin")), &data);
                            eprintln!("CRASH #{c} saved (iter={idx}, len={})", data.len());
                        }
                    }
                }
            });
        }
    });

    let secs = t0.elapsed().as_secs_f64();
    let total_crashes = crashes.load(Ordering::SeqCst);
    println!(
        "fuzz_runner done: seeds={} threads={} iters={} elapsed={:.2}s exec_per_s={:.0} ok_calls={} renders_ok={} crashes={}",
        seeds.len(),
        threads,
        iters,
        secs,
        iters as f64 / secs.max(1e-6),
        ops_ok.load(Ordering::Relaxed),
        renders_ok.load(Ordering::Relaxed),
        total_crashes
    );
    if total_crashes > 0 {
        std::process::exit(1);
    }
}
