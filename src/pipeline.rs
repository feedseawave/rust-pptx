use crate::assets::AssetStore;
use crate::critique::{CritiqueReport, critique_deck, critique_score};
use crate::ir::Deck;
use crate::layout::{LayoutError, LayoutOptions, ResolvedDeck, layout_deck_with_assets};
use crate::measure::{EffectiveFontUsage, LoadedFontSummary, MissingGlyphRecord, TextMeasurer};
use crate::patch::{PatchError, PatchOp, apply_patches, suggest_patches};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum PipelineError {
    #[error(transparent)]
    Layout(#[from] LayoutError),
    #[error(transparent)]
    Patch(#[from] PatchError),
}

#[derive(Debug, Clone)]
pub struct LoopOptions {
    pub auto_patch: bool,
    pub max_iters: usize,
    pub stop_on_zero_errors: bool,
}

impl Default for LoopOptions {
    fn default() -> Self {
        Self {
            auto_patch: false,
            max_iters: 6,
            stop_on_zero_errors: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LoopResult {
    pub deck: Deck,
    pub resolved: ResolvedDeck,
    pub report: CritiqueReport,
    pub iterations: usize,
    pub applied_patches: Vec<PatchOp>,
}

/// Convenience wrapper running without external assets.
pub fn run_pipeline(
    deck: Deck,
    measurer: &mut dyn TextMeasurer,
    opts: &LoopOptions,
) -> Result<LoopResult, PipelineError> {
    let mut assets = AssetStore::new();
    run_pipeline_with_assets(deck, measurer, &mut assets, &LayoutOptions::default(), opts)
}

/// Run `layout -> critique`, optionally looping with `suggest_patches -> apply_patches`.
/// Enforces strict `critique_score` monotonicity (never commits a patch batch that regresses).
pub fn run_pipeline_with_assets(
    mut deck: Deck,
    measurer: &mut dyn TextMeasurer,
    assets: &mut AssetStore,
    layout_opts: &LayoutOptions,
    opts: &LoopOptions,
) -> Result<LoopResult, PipelineError> {
    let max_iters = opts.max_iters.max(1);
    let mut applied = Vec::new();
    let mut iterations = 1usize;

    let mut resolved = layout_deck_with_assets(&deck, measurer, assets, layout_opts)?;
    let mut report = critique_deck(&deck, &resolved);
    let mut cur_score = critique_score(&report);

    while opts.auto_patch
        && iterations < max_iters
        && !report.issues.is_empty()
        && !(opts.stop_on_zero_errors && report.summary.error_count == 0)
    {
        let proposed = suggest_patches(&deck, &resolved, &report);
        if proposed.is_empty() {
            break;
        }

        // Try the full batch first; if it doesn't strictly improve score, cherry-pick improving ops.
        let mut progressed = false;
        if let Ok(candidate_deck) = apply_patches(&deck, &proposed)
            && serde_json::to_string(&candidate_deck).ok() != serde_json::to_string(&deck).ok()
        {
            let cand_res = layout_deck_with_assets(&candidate_deck, measurer, assets, layout_opts)?;
            let cand_rep = critique_deck(&candidate_deck, &cand_res);
            let cand_score = critique_score(&cand_rep);
            if cand_score < cur_score - 1e-3 {
                deck = candidate_deck;
                resolved = cand_res;
                report = cand_rep;
                cur_score = cand_score;
                applied.extend(proposed);
                iterations += 1;
                progressed = true;
            }
        }

        if !progressed {
            let proposed = suggest_patches(&deck, &resolved, &report);
            for op in proposed {
                let Ok(candidate_deck) = apply_patches(&deck, std::slice::from_ref(&op)) else {
                    continue;
                };
                if serde_json::to_string(&candidate_deck).ok() == serde_json::to_string(&deck).ok()
                {
                    continue;
                }
                let cand_res =
                    layout_deck_with_assets(&candidate_deck, measurer, assets, layout_opts)?;
                let cand_rep = critique_deck(&candidate_deck, &cand_res);
                let cand_score = critique_score(&cand_rep);
                if cand_score < cur_score - 1e-3 {
                    deck = candidate_deck;
                    resolved = cand_res;
                    report = cand_rep;
                    cur_score = cand_score;
                    applied.push(op);
                    progressed = true;
                }
            }
            if progressed {
                iterations += 1;
            } else {
                break;
            }
        }
    }

    Ok(LoopResult {
        deck,
        resolved,
        report,
        iterations,
        applied_patches: applied,
    })
}

/// Format a concise, audit-friendly summary of loaded and effectively used font faces.
pub fn format_font_report(
    summary: &LoadedFontSummary,
    effective: &[EffectiveFontUsage],
    missing: &[MissingGlyphRecord],
) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "Loaded fonts: {} faces ({} families), system_fonts={}, default_sans={}\n",
        summary.total_faces,
        summary.unique_families,
        summary.system_fonts_enabled,
        summary.default_sans_serif.as_deref().unwrap_or("<none>")
    ));
    for dir in &summary.dirs_loaded {
        out.push_str(&format!("  mounted: {}\n", dir.display()));
    }
    if effective.is_empty() {
        out.push_str("Effective fonts: (none recorded)\n");
    } else {
        out.push_str("Effective fonts:\n");
        for f in effective {
            let tag = if f.is_fallback { "fallback" } else { "primary" };
            out.push_str(&format!(
                "  - {} (weight={}, {}, ps={}, glyphs={}, {}) <- {}\n",
                f.family, f.weight, f.style, f.post_script_name, f.glyph_count, tag, f.source
            ));
        }
    }
    if !missing.is_empty() {
        out.push_str(&format!("Missing glyphs (.notdef): {}\n", missing.len()));
        for m in missing.iter().take(20) {
            out.push_str(&format!(
                "  ! '{}' ({}) requested='{}' slide={:?} node={:?}\n",
                m.character, m.codepoint, m.requested_family, m.slide_id, m.node_id
            ));
        }
    }
    out
}
