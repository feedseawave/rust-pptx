//! Deterministic, zero-dependency mutational & adversarial fuzz smoke test for `ooxml_read`,
//! `ooxml_ops`, `assets`, `security`, and `ir` parsers. Runs inside `cargo test` in < 1-2 s.

use rust_pptx::assets::load_asset_from_bytes;
use rust_pptx::ir::Deck;
use rust_pptx::measure::{ApproximateMeasurer, CosmicMeasurer, FontConfig};
use rust_pptx::ooxml_ops::{
    FixOptions, ReplaceSpec, clean_pptx_bytes, fix_pptx_bytes, rearrange_pptx_bytes,
    replace_pptx_bytes, validate_pptx_bytes,
};
use rust_pptx::ooxml_read::read_pptx_bytes;
use rust_pptx::render_png::{RenderOptions, render_slide_pixmap};
use rust_pptx::security::{MAX_XML_DEPTH, reject_xml_dtd_and_check_depth};
use std::collections::{BTreeMap, HashMap};
use std::io::{Cursor, Read, Write};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

struct XorShift64(u64);
impl XorShift64 {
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

fn minimal_seed_pptx() -> Vec<u8> {
    let mut buf = Cursor::new(Vec::new());
    {
        let mut zw = ZipWriter::new(&mut buf);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        let files: &[(&str, &str)] = &[
            (
                "[Content_Types].xml",
                r#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/ppt/presentation.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml"/><Override PartName="/ppt/slides/slide1.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slide+xml"/></Types>"#,
            ),
            (
                "_rels/.rels",
                r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="ppt/presentation.xml"/></Relationships>"#,
            ),
            (
                "ppt/presentation.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?><p:presentation xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><p:sldIdLst><p:sldId id="256" r:id="rId1"/></p:sldIdLst><p:sldSz cx="12192000" cy="6858000"/></p:presentation>"#,
            ),
            (
                "ppt/_rels/presentation.xml.rels",
                r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide1.xml"/></Relationships>"#,
            ),
            (
                "ppt/slides/slide1.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?><p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><p:cSld><p:spTree><p:sp><p:nvSpPr><p:cNvPr id="2" name="s1"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr><p:spPr><a:xfrm rot="600000"><a:off x="1000" y="2000"/><a:ext cx="500000" cy="200000"/></a:xfrm><a:prstGeom prst="roundRect"><a:avLst/></a:prstGeom><a:solidFill><a:srgbClr val="2563EB"><a:tint val="50000"/></a:srgbClr></a:solidFill></p:spPr><p:txBody><a:bodyPr/><a:p><a:pPr><a:lnSpc><a:spcPct val="120000"/></a:lnSpc></a:pPr><a:r><a:rPr sz="1400"><a:highlight><a:srgbClr val="FFFF00"/></a:highlight></a:rPr><a:t>Hello {{k}}</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#,
            ),
        ];
        for (name, body) in files {
            zw.start_file(*name, opts).unwrap();
            zw.write_all(body.as_bytes()).unwrap();
        }
        zw.finish().unwrap();
    }
    buf.into_inner()
}

fn mutate_bytes(src: &[u8], rng: &mut XorShift64) -> Vec<u8> {
    let mut out = src.to_vec();
    let ops = 1 + rng.usize(6);
    for _ in 0..ops {
        if out.is_empty() {
            out.push((rng.next() & 0xff) as u8);
            continue;
        }
        match rng.usize(6) {
            0 => {
                let i = rng.usize(out.len());
                out[i] ^= 1u8 << rng.usize(8);
            }
            1 => {
                let i = rng.usize(out.len());
                out[i] = [0x00, 0xff, b'<', b'>', b'"', b'/', b'\\', b'!', b'?'][rng.usize(9)];
            }
            2 => {
                let new_len = rng.usize(out.len());
                out.truncate(new_len);
            }
            3 => {
                let i = rng.usize(out.len());
                let len = 1 + rng.usize(16.min(out.len() - i));
                let chunk = out[i..i + len].to_vec();
                let pos = rng.usize(out.len() + 1);
                if out.len() + chunk.len() < 512 * 1024 {
                    out.splice(pos..pos, chunk);
                }
            }
            4 => {
                let i = rng.usize(out.len());
                let len = 1 + rng.usize(24.min(out.len() - i));
                out.drain(i..i + len);
            }
            _ => {
                let tokens: &[&[u8]] = &[
                    b"<!DOCTYPE x [<!ENTITY a \"b\">]>",
                    b"99999999999999999999",
                    b"-99999999999999999999",
                    b"NaN",
                    b"Infinity",
                    b"../../../../etc/passwd",
                    b"\x00\x01\x02\xfe\xff",
                    b"<a:grpSp><a:grpSp>",
                    b"{{k}}{{k}}",
                ];
                let tok = tokens[rng.usize(tokens.len())];
                let pos = rng.usize(out.len() + 1);
                out.splice(pos..pos, tok.iter().copied());
            }
        }
    }
    out
}

fn mutate_inner_zip(seed: &[u8], rng: &mut XorShift64) -> Vec<u8> {
    let Ok(mut za) = ZipArchive::new(Cursor::new(seed)) else {
        return mutate_bytes(seed, rng);
    };
    let n = za.len();
    if n == 0 {
        return seed.to_vec();
    }
    let victim = rng.usize(n);
    let mut out = Cursor::new(Vec::new());
    {
        let mut zw = ZipWriter::new(&mut out);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for i in 0..n {
            let Ok(mut entry) = za.by_index(i) else { continue };
            let Ok(mut name) = entry.name().map(|s| s.into_owned()) else { continue };
            let mut data = Vec::new();
            let _ = entry.read_to_end(&mut data);
            if i == victim {
                if rng.usize(10) == 0 {
                    name = ["../evil.xml", "/abs.xml", "a\\b.xml", "C:x.xml"][rng.usize(4)].into();
                } else {
                    data = mutate_bytes(&data, rng);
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

fn exercise_all(data: &[u8], cosmic: Option<&mut CosmicMeasurer>) {
    let _ = validate_pptx_bytes(data);
    let _ = read_pptx_bytes(data, None);
    let mut meas = ApproximateMeasurer::new();
    if let Ok(loaded) = read_pptx_bytes(data, Some(&mut meas))
        && let (Some(cm), Some(slide)) = (cosmic, loaded.resolved.slides.first())
    {
        let mut cache = HashMap::new();
        let _ = render_slide_pixmap(
            slide,
            &loaded.resolved.canvas,
            &loaded.resolved.theme,
            cm,
            &loaded.assets,
            &mut cache,
            None,
            &RenderOptions {
                scale: 0.25,
                ..Default::default()
            },
        );
    }
    let _ = clean_pptx_bytes(data);
    let _ = rearrange_pptx_bytes(data, &[0, 0], false);
    let mut vars = BTreeMap::new();
    vars.insert("k".to_string(), "V".to_string());
    let spec = ReplaceSpec {
        variables: vars,
        shapes: BTreeMap::new(),
    };
    let _ = replace_pptx_bytes(data, &spec);
    let _ = fix_pptx_bytes(
        data,
        &mut meas,
        &FixOptions {
            max_iters: 2,
            ..Default::default()
        },
    );
}

#[test]
fn deterministic_mutational_and_adversarial_fuzz_smoke() {
    let mut cosmic = [r"C:\Windows\Fonts\segoeui.ttf"]
        .into_iter()
        .map(std::path::PathBuf::from)
        .filter(|p| p.exists())
        .collect::<Vec<_>>();
    let mut cm = if cosmic.is_empty() {
        None
    } else {
        CosmicMeasurer::new(FontConfig {
            font_dirs: std::mem::take(&mut cosmic),
            allow_system_fonts: false,
            locale: "zh-CN".into(),
            latin_fallbacks: Vec::new(),
            cjk_fallbacks: Vec::new(),
        })
        .ok()
    };
    let seed = minimal_seed_pptx();
    exercise_all(&seed, cm.as_mut());

    // Explicit adversarial payloads: empty, garbage, deep XML, huge numbers, DTD, oversized PNG.
    exercise_all(b"", cm.as_mut());
    exercise_all(b"PK\x03\x04\x00\x00\xff\xff", cm.as_mut());
    let deep_xml = format!("{}x{}", "<a>".repeat(MAX_XML_DEPTH + 10), "</a>".repeat(MAX_XML_DEPTH + 10));
    assert!(reject_xml_dtd_and_check_depth(&deep_xml, "deep.xml").is_err());
    assert!(load_asset_from_bytes(b"<!DOCTYPE svg><svg/>".to_vec()).is_err());

    // Build adversarial PPTX with huge gridSpan / rowSpan / off / ext / negative rot / NaN.
    let mut adv = Cursor::new(Vec::new());
    {
        let mut zw = ZipWriter::new(&mut adv);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        let mut za = ZipArchive::new(Cursor::new(&seed)).unwrap();
        for i in 0..za.len() {
            let mut e = za.by_index(i).unwrap();
            let nm = e.name().unwrap().into_owned();
            let mut d = Vec::new();
            e.read_to_end(&mut d).unwrap();
            if nm == "ppt/slides/slide1.xml" {
                d = br#"<?xml version="1.0"?><p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><p:cSld><p:spTree><p:grpSp><p:grpSpPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="0" cy="0"/><a:chOff x="0" y="0"/><a:chExt cx="0" cy="0"/></a:xfrm></p:grpSpPr><p:sp><p:nvSpPr><p:cNvPr id="9999999999" name="x"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr><p:spPr><a:xfrm rot="-2147483648"><a:off x="-999999999999" y="999999999999"/><a:ext cx="999999999999" cy="-500"/></a:xfrm><a:prstGeom prst="roundRect"><a:avLst><a:gd name="adj" fmla="val 99999999"/></a:avLst></a:prstGeom><a:solidFill><a:srgbClr val="ZZZZZZ"><a:lumMod val="999999999"/><a:lumOff val="-999999999"/></a:srgbClr></a:solidFill></p:spPr><p:txBody><a:bodyPr lIns="-99999999"/><a:p><a:r><a:rPr sz="0"/><a:t>hi</a:t></a:r></a:p></p:txBody></p:sp></p:grpSp></p:spTree></p:cSld></p:sld>"#.to_vec();
            }
            zw.start_file(&nm, opts).unwrap();
            zw.write_all(&d).unwrap();
        }
        zw.finish().unwrap();
    }
    exercise_all(&adv.into_inner(), cm.as_mut());

    // 400 deterministic structure-aware + raw byte mutations.
    let mut rng = XorShift64(0xDEAD_BEEF_CAFE_BABE);
    let sample_json = include_bytes!("../examples/sample_deck.json");
    for iter in 0..400 {
        let input = if iter % 3 == 0 {
            mutate_bytes(&seed, &mut rng)
        } else {
            mutate_inner_zip(&seed, &mut rng)
        };
        exercise_all(&input, cm.as_mut());
        let _ = load_asset_from_bytes(input);
        if iter % 4 == 0 {
            let jm = mutate_bytes(sample_json, &mut rng);
            if let Ok(s) = std::str::from_utf8(&jm) {
                let _ = reject_xml_dtd_and_check_depth(s, "j.xml");
                if let Ok(d) = serde_json::from_str::<Deck>(s) {
                    let _ = d.validate();
                }
            }
        }
    }
}
