mod common;

use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_rust-pptx"))
}

fn temp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("rust-pptx-cli-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

fn font_args() -> Vec<String> {
    let mut out = Vec::new();
    for c in common::discover_basic_font_paths() {
        out.push("--font-dir".into());
        out.push(c.to_string_lossy().into_owned());
    }
    out
}

#[test]
fn cli_all_14_subcommands_and_exit_codes() {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let td = temp_dir("all");
    let fargs = font_args();
    if fargs.is_empty() {
        return;
    }

    // 1. schema
    let schemas_dir = td.join("schemas");
    let st = bin()
        .args(["schema", "--out-dir"])
        .arg(&schemas_dir)
        .status()
        .unwrap();
    assert!(st.success());
    assert!(schemas_dir.join("layout-ir.schema.json").exists());
    assert!(schemas_dir.join("critique-report.schema.json").exists());

    // 2. build (full flags on sample_deck: --fail-on-critique returns exit 2!)
    let sample_json = manifest.join("examples/sample_deck.json");
    let sample_pptx = td.join("sample.pptx");
    let sample_crit = td.join("sample-crit.json");
    let sample_patched_json = td.join("sample-patched.json");
    let out = bin()
        .arg("build")
        .arg(&sample_json)
        .args(&fargs)
        .args(["--png-dir"])
        .arg(td.join("s-png"))
        .args([
            "--png-scale",
            "0.5",
            "--debug-overlay",
            "--print-fonts",
            "--validate-pptx",
            "--parity-buffer",
            "0.02",
        ])
        .arg("--thumbnail")
        .arg(td.join("s-grid.png"))
        .arg("--pptx")
        .arg(&sample_pptx)
        .arg("--critique")
        .arg(&sample_crit)
        .arg("--fail-on-critique")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(sample_pptx.exists());

    // build with --patch + --auto-patch + --emit-patched + --balanced-png + --inline-chart-data
    let patch_file = td.join("p.json");
    fs::write(&patch_file, r#"{"version":"0.2.0","ops":[{"op":"set_font_size","slide_id":"slide-02-overflow","node_id":"s2-tiny-footnote","size_pt":11.0}]}"#).unwrap();
    let rich_json = manifest.join("examples/rich_showcase.json");
    let rich_pptx = td.join("rich.pptx");
    let rich_inline = td.join("rich-inline.pptx");
    assert!(
        bin()
            .arg("build")
            .arg(&sample_json)
            .args(&fargs)
            .arg("--patch")
            .arg(&patch_file)
            .arg("--auto-patch")
            .args(["--max-iters", "3"])
            .arg("--emit-patched")
            .arg(&sample_patched_json)
            .arg("--pptx")
            .arg(td.join("sample-p.pptx"))
            .status()
            .unwrap()
            .success()
    );
    assert!(sample_patched_json.exists());

    assert!(
        bin()
            .arg("build")
            .arg(&rich_json)
            .arg("--asset-root")
            .arg(manifest.join("examples"))
            .args(&fargs)
            .arg("--balanced-png")
            .args(["--png-scale", "0.5"])
            .arg("--png-dir")
            .arg(td.join("r-png"))
            .arg("--pptx")
            .arg(&rich_pptx)
            .arg("--validate-pptx")
            .arg("--critique") // default '-' stdout
            .arg("--fail-on-critique")
            .arg("--strict")
            .status()
            .unwrap()
            .success()
    );

    assert!(
        bin()
            .arg("build")
            .arg(&rich_json)
            .arg("--asset-root")
            .arg(manifest.join("examples"))
            .args(&fargs)
            .arg("--inline-chart-data")
            .arg("--pptx")
            .arg(&rich_inline)
            .arg("--validate-pptx")
            .status()
            .unwrap()
            .success()
    );

    // build with --template --preserve-slides
    assert!(
        bin()
            .arg("build")
            .arg(&sample_json)
            .arg("--template")
            .arg(&rich_pptx)
            .arg("--preserve-slides")
            .args(&fargs)
            .arg("--pptx")
            .arg(td.join("tpl-out.pptx"))
            .arg("--validate-pptx")
            .status()
            .unwrap()
            .success()
    );

    // 3. critique (on JSON and PPTX, with --min-font-pt / --min-caption-font-pt / --strict)
    let c_out = bin()
        .arg("critique")
        .arg(&sample_pptx)
        .args(&fargs)
        .args([
            "--min-font-pt",
            "12",
            "--min-caption-font-pt",
            "10",
            "--print-fonts",
            "--fail-on-critique",
            "--strict",
        ])
        .arg("-o")
        .arg(td.join("c.json"))
        .output()
        .unwrap();
    assert_eq!(c_out.status.code(), Some(2));
    assert!(
        bin()
            .arg("critique")
            .arg(&rich_json)
            .arg("--asset-root")
            .arg(manifest.join("examples"))
            .args(&fargs)
            .arg("--fail-on-critique")
            .arg("--strict")
            .status()
            .unwrap()
            .success()
    );

    // 4. fix (default 12/10 + --keep-spc-pct + --report + --print-fonts)
    let fixed_pptx = td.join("fixed.pptx");
    assert!(
        bin()
            .arg("fix")
            .arg(&sample_pptx)
            .arg("-o")
            .arg(&fixed_pptx)
            .args(&fargs)
            .args([
                "--min-font-pt",
                "12",
                "--min-caption-font-pt",
                "10",
                "--gap-pt",
                "8",
                "--margin-pt",
                "12",
                "--max-iters",
                "5",
                "--print-fonts"
            ])
            .arg("--report")
            .arg(td.join("fix-rep.json"))
            .status()
            .unwrap()
            .success()
    );
    assert!(
        bin()
            .arg("fix")
            .arg(&sample_pptx)
            .arg("-o")
            .arg(td.join("fixed-keep.pptx"))
            .args(&fargs)
            .arg("--keep-spc-pct")
            .status()
            .unwrap()
            .success()
    );

    // 5. render (on PPTX with --debug-overlay, --balanced-png, --min-font-pt)
    assert!(
        bin()
            .arg("render")
            .arg(&fixed_pptx)
            .arg("--png-dir")
            .arg(td.join("ren"))
            .args(&fargs)
            .args([
                "--scale",
                "0.5",
                "--balanced-png",
                "--debug-overlay",
                "--min-font-pt",
                "12",
                "--min-caption-font-pt",
                "10"
            ])
            .status()
            .unwrap()
            .success()
    );

    // 6. thumbnail (on PPTX)
    assert!(
        bin()
            .arg("thumbnail")
            .arg(&rich_pptx)
            .arg("-o")
            .arg(td.join("th.png"))
            .args(&fargs)
            .args(["--cols", "2", "--thumb-width", "200"])
            .status()
            .unwrap()
            .success()
    );

    // 7. inspect (json + markdown)
    assert!(
        bin()
            .arg("inspect")
            .arg(&rich_pptx)
            .args(["--format", "json", "-o"])
            .arg(td.join("inv.json"))
            .status()
            .unwrap()
            .success()
    );
    assert!(
        bin()
            .arg("inspect")
            .arg(&rich_pptx)
            .args(["--format", "markdown", "-o"])
            .arg(td.join("inv.md"))
            .status()
            .unwrap()
            .success()
    );

    // 8. replace (split run + --auto-fix on full_matrix.pptx)
    let matrix_pptx = td.join("matrix.pptx");
    assert!(
        bin()
            .arg("build")
            .arg(manifest.join("examples/full_matrix.json"))
            .arg("--asset-root")
            .arg(manifest.join("examples"))
            .args(&fargs)
            .arg("--pptx")
            .arg(&matrix_pptx)
            .arg("--validate-pptx")
            .status()
            .unwrap()
            .success()
    );
    let repl_json = td.join("repl.json");
    fs::write(&repl_json, r#"{"variables":{"project":"CLI-Replaced"}}"#).unwrap();
    let repl_pptx = td.join("matrix-repl.pptx");
    assert!(
        bin()
            .arg("replace")
            .arg(&matrix_pptx)
            .arg("--replacements")
            .arg(&repl_json)
            .arg("-o")
            .arg(&repl_pptx)
            .arg("--auto-fix")
            .args(&fargs)
            .status()
            .unwrap()
            .success()
    );

    // 9. rearrange (0-based + --one-based)
    assert!(
        bin()
            .arg("rearrange")
            .arg(&rich_pptx)
            .args(["--slides", "1,0,1", "-o"])
            .arg(td.join("re0.pptx"))
            .status()
            .unwrap()
            .success()
    );
    assert!(
        bin()
            .arg("rearrange")
            .arg(&rich_pptx)
            .args(["--slides", "2,1", "--one-based", "-o"])
            .arg(td.join("re1.pptx"))
            .status()
            .unwrap()
            .success()
    );

    // 10. add-slide (--layout by index/name/part + --duplicate --at)
    assert!(
        bin()
            .arg("add-slide")
            .arg(&rich_pptx)
            .args(["--layout", "0", "-o"])
            .arg(td.join("a1.pptx"))
            .status()
            .unwrap()
            .success()
    );
    assert!(
        bin()
            .arg("add-slide")
            .arg(&rich_pptx)
            .args(["--layout", "Blank", "--at", "0", "-o"])
            .arg(td.join("a2.pptx"))
            .status()
            .unwrap()
            .success()
    );
    assert!(
        bin()
            .arg("add-slide")
            .arg(&rich_pptx)
            .args(["--duplicate", "1", "--at", "2", "-o"])
            .arg(td.join("a3.pptx"))
            .status()
            .unwrap()
            .success()
    );

    // 11. unpack & 12. pack (with and without --no-validate)
    let unpacked = td.join("unpacked");
    assert!(
        bin()
            .arg("unpack")
            .arg(&rich_pptx)
            .arg(&unpacked)
            .status()
            .unwrap()
            .success()
    );
    let repacked = td.join("repacked.pptx");
    assert!(
        bin()
            .arg("pack")
            .arg(&unpacked)
            .arg(&repacked)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        bin()
            .arg("pack")
            .arg(&unpacked)
            .arg(td.join("repacked-nv.pptx"))
            .arg("--no-validate")
            .status()
            .unwrap()
            .success()
    );

    // 13. clean
    assert!(
        bin()
            .arg("clean")
            .arg(&repacked)
            .arg("-o")
            .arg(td.join("cleaned.pptx"))
            .status()
            .unwrap()
            .success()
    );

    // 14. validate (with --critique --strict on clean rich.pptx and failing sample.pptx)
    assert!(
        bin()
            .arg("validate")
            .arg(&rich_pptx)
            .arg("--critique")
            .arg("--strict")
            .args(&fargs)
            .status()
            .unwrap()
            .success()
    );
    let v_fail = bin()
        .arg("validate")
        .arg(&sample_pptx)
        .arg("--critique")
        .args(&fargs)
        .output()
        .unwrap();
    assert_eq!(v_fail.status.code(), Some(2));

    // Error path: missing input returns exit code 1
    let bad = bin()
        .arg("validate")
        .arg(td.join("missing.pptx"))
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(1));

    let _ = fs::remove_dir_all(&td);
}
