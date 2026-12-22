use crate::assets::{AssetError, AssetStore};
use crate::connectors::{ResolvedConnector, resolve_connectors};
use crate::ir::{
    AlignItems, Anchor, BoxStyle, BulletItem, BulletMarker, Canvas, CellBorders, ChartData,
    ChartKind, ContainerLayout, Deck, DecorRole, DecorShape, Dim, Edges, Fill, HexColor, ImageFit,
    IrError, JustifyContent, LayoutMode, LineSpacingMode, Node, NodeConstraints, NodeKind,
    Placement, Rect, Slide, SlideTransition, Stroke, SurfacePattern, TableCell, TableGridMode,
    TextAlign, TextRole, TextRun, TextStyle, TextStyleOverride, TextWrap, Theme, TrackSize,
    VerticalAlign,
};
use crate::measure::{
    EffectiveFontUsage, MissingGlyphRecord, TextMeasurer, TextMetrics, measure_bullet_list,
};
use crate::security::{MAX_CANVAS_PT, SecurityError, resolve_asset_path};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use taffy::prelude::{
    AvailableSpace, Dimension, Display, FlexDirection, LengthPercentage, LengthPercentageAuto,
    NodeId, Position, Size, Style, TaffyTree, auto, fr, length, percent, repeat,
};
use taffy::{
    AlignItems as TaffyAlignItems, GridTemplateComponent, JustifyContent as TaffyJustifyContent,
    LayoutInput, LayoutOutput, Rect as TaffyRect, RunMode, TaffyError,
};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum LayoutError {
    #[error(transparent)]
    Ir(#[from] IrError),
    #[error(transparent)]
    Security(#[from] SecurityError),
    #[error(transparent)]
    Asset(#[from] AssetError),
    #[error("slide index {0} out of bounds")]
    SlideOutOfBounds(usize),
    #[error("taffy layout error: {0}")]
    Taffy(#[from] TaffyError),
}

/// Optional filesystem context for loading `Image` and `Decor::Svg` assets during layout.
#[derive(Debug, Clone, Default)]
pub struct LayoutOptions {
    pub base_dir: PathBuf,
    pub asset_root: Option<PathBuf>,
}

/// Complete resolved presentation geometry shared by `critique`, `render_png`, and `export_pptx`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ResolvedDeck {
    pub schema_version: String,
    pub locale: String,
    pub title: String,
    pub canvas: Canvas,
    pub theme: Theme,
    pub line_spacing_mode: LineSpacingMode,
    pub slides: Vec<ResolvedSlide>,
    pub effective_fonts: Vec<EffectiveFontUsage>,
    pub missing_glyphs: Vec<MissingGlyphRecord>,
}

/// Single resolved slide with nodes sorted stably in paint / OOXML `<p:spTree>` order.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ResolvedSlide {
    pub id: String,
    pub index: usize,
    pub title: Option<String>,
    pub layout_name: Option<String>,
    pub background: Fill,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<SurfacePattern>,
    pub safe_rect: Rect,
    pub notes: Option<String>,
    pub transition: Option<SlideTransition>,
    pub hidden: bool,
    pub nodes: Vec<ResolvedNode>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub connectors: Vec<ResolvedConnector>,
}

impl ResolvedSlide {
    pub fn find_node(&self, id: &str) -> Option<&ResolvedNode> {
        self.nodes.iter().find(|n| n.id == id)
    }
}

/// Concrete geometry, resolved styling, and text measurement snapshots for one semantic node.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ResolvedNode {
    pub id: String,
    pub parent_id: Option<String>,
    pub ancestors: Vec<String>,
    pub tree_order: usize,
    pub z_index: i32,
    pub is_absolute: bool,
    pub has_fixed_height: bool,
    /// Outer border-box rectangle in slide-global points.
    pub rect: Rect,
    /// Effective visible bounding box: `rect` expanded by unclipped text overflow when `!clip_overflow`.
    pub visual_rect: Rect,
    /// Inner content rectangle after subtracting `style.padding`.
    pub content_rect: Rect,
    pub style: BoxStyle,
    pub constraints: NodeConstraints,
    pub content: ResolvedContent,
    /// Text-bearing slots measured at final solved width (used purely by `critique`).
    pub text_slots: Vec<MeasuredTextSlot>,
    /// Original OOXML `p:cNvPr/@id` when parsed from an existing `.pptx`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_shape_id: Option<u32>,
    /// Original OOXML slide part path when parsed from an existing `.pptx`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_part: Option<String>,
}

impl ResolvedNode {
    pub fn is_background(&self) -> bool {
        matches!(
            self.content,
            ResolvedContent::Decor {
                role: DecorRole::Background,
                ..
            }
        )
    }

    pub fn is_transparent_container(&self) -> bool {
        matches!(self.content, ResolvedContent::Container)
            && self.style.fill.is_none()
            && self.style.stroke.is_none()
    }

    pub fn is_ancestor_of(&self, other: &ResolvedNode) -> bool {
        other.ancestors.iter().any(|a| a == &self.id)
    }
}

/// Resolved table cell with normalized spans and merge continuation flags.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ResolvedTableCell {
    pub text: String,
    pub col_span: u16,
    pub row_span: u16,
    pub h_merge: bool,
    pub v_merge: bool,
    pub fill: Option<HexColor>,
    pub text_style: Option<TextStyleOverride>,
    pub align: Option<TextAlign>,
    pub valign: Option<VerticalAlign>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub borders: Option<CellBorders>,
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResolvedContent {
    Container,
    Text {
        role: TextRole,
        text: String,
        #[serde(default)]
        runs: Vec<TextRun>,
        style: TextStyle,
        resolved_latin: String,
        resolved_ea: String,
    },
    BulletList {
        items: Vec<BulletItem>,
        marker: BulletMarker,
        item_gap_pt: f32,
        indent_pt: f32,
        style: TextStyle,
        item_heights_pt: Vec<f32>,
        resolved_latin: String,
        resolved_ea: String,
    },
    Table {
        col_widths_pt: Vec<f32>,
        row_heights_pt: Vec<f32>,
        col_aligns: Vec<TextAlign>,
        headers: Vec<String>,
        rows: Vec<Vec<ResolvedTableCell>>,
        header_fill: HexColor,
        zebra_fill: Option<HexColor>,
        border_color: HexColor,
        header_style: TextStyle,
        cell_style: TextStyle,
        cell_padding: Edges,
        #[serde(default)]
        grid_lines: TableGridMode,
        resolved_latin: String,
        resolved_ea: String,
    },
    Image {
        asset_key: String,
        fit: ImageFit,
        alt: Option<String>,
        intrinsic_w: u32,
        intrinsic_h: u32,
        /// Optional asymmetric crop fractions `[left, top, right, bottom]` (`<a:srcRect>`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        crop: Option<[f32; 4]>,
        /// Optional preset shape mask (`<p:pic><p:spPr><a:prstGeom>`).
        #[serde(default)]
        clip_shape: DecorShape,
    },
    ChartSlot {
        title: String,
        chart_kind: ChartKind,
        data_ref: String,
        #[serde(default)]
        data: Option<ChartData>,
        caption: Option<String>,
        preview_svg: Option<String>,
    },
    Decor {
        role: DecorRole,
        shape: DecorShape,
        label: Option<String>,
        style: Option<TextStyle>,
        resolved_latin: Option<String>,
        resolved_ea: Option<String>,
        svg_key: Option<String>,
    },
}

/// Distinct foreground sample from a rich inline `TextRun` used by WCAG contrast checking.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct FgContrastSample {
    pub fg: HexColor,
    pub is_large: bool,
}

/// Resolve effective foreground color, additional distinct per-run contrast samples,
/// and the minimum explicit inline run font size across non-whitespace rich runs.
pub(crate) fn resolve_runs_contrast<'a>(
    runs: impl IntoIterator<Item = &'a TextRun>,
    base_style: &TextStyle,
    fallback_fg: &HexColor,
) -> (HexColor, Vec<FgContrastSample>, Option<f32>) {
    let base_bold = matches!(
        base_style.weight,
        crate::ir::FontWeight::SemiBold | crate::ir::FontWeight::Bold
    );
    let mut first_fg: Option<HexColor> = None;
    let mut extra: Vec<FgContrastSample> = Vec::new();
    let mut seen: Vec<(String, bool)> = Vec::new();
    let mut min_sz: Option<f32> = None;

    for run in runs {
        if run.text.trim().is_empty() {
            continue;
        }
        let sz = run.size_pt.unwrap_or(base_style.size_pt);
        min_sz = Some(min_sz.map_or(sz, |m| m.min(sz)));
        let bold = run.bold.unwrap_or(base_bold);
        let is_large = sz >= 18.0 || (bold && sz >= 14.0);
        let fg = run.color.as_ref().unwrap_or(fallback_fg);
        let key = (fg.as_str().to_ascii_uppercase(), is_large);
        if first_fg.is_none() {
            first_fg = Some(fg.clone());
            seen.push(key);
        } else if !seen.contains(&key) {
            seen.push(key);
            extra.push(FgContrastSample {
                fg: fg.clone(),
                is_large,
            });
        }
    }

    (
        first_fg.unwrap_or_else(|| fallback_fg.clone()),
        extra,
        min_sz,
    )
}

/// Measured intrinsic text size vs allocated slot box (single source of truth for overflow/contrast).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct MeasuredTextSlot {
    pub role: String,
    pub style: TextStyle,
    pub slot_rect: Rect,
    pub box_width_pt: f32,
    pub box_height_pt: f32,
    pub measured: TextMetrics,
    /// Extra overflow observed when narrowing wrap width by `parity_buffer_pct` (cross-viewer warning).
    #[serde(default)]
    pub parity_overflow_pt: f32,
    pub check_vertical_overflow: bool,
    pub check_horizontal_overflow: bool,
    pub effective_fg: HexColor,
    /// Additional distinct `(fg, is_large)` pairs from rich inline runs (beyond `effective_fg`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_fg_samples: Vec<FgContrastSample>,
    /// Minimum explicit font size among non-whitespace inline runs, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_run_size_pt: Option<f32>,
    pub local_bg: Option<HexColor>,
}

enum LeafContext<'a> {
    RichText {
        text: String,
        runs: Vec<TextRun>,
        style: TextStyle,
        padding: Edges,
    },
    BulletList {
        items: Vec<BulletItem>,
        marker: BulletMarker,
        item_gap_pt: f32,
        indent_pt: f32,
        style: TextStyle,
        padding: Edges,
    },
    Table {
        columns: &'a [crate::ir::TableColumn],
        headers: &'a [String],
        rows: Vec<Vec<ResolvedTableCell>>,
        header_style: TextStyle,
        cell_style: TextStyle,
        cell_padding: Edges,
        padding: Edges,
    },
    Image {
        intrinsic_w: u32,
        intrinsic_h: u32,
        padding: Edges,
    },
    ChartSlot {
        title: &'a str,
        has_data: bool,
        padding: Edges,
    },
    Decor {
        label: Option<String>,
        style: Option<TextStyle>,
        intrinsic_w: u32,
        intrinsic_h: u32,
        padding: Edges,
    },
}

struct RegisteredNode<'a> {
    node: &'a Node,
    taffy_id: NodeId,
    taffy_ancestors: Vec<NodeId>,
    parent_id: Option<String>,
    ancestors: Vec<String>,
    tree_order: usize,
    effective_style: BoxStyle,
    is_absolute: bool,
    has_fixed_height: bool,
}

/// Convenience layout entry point when no external image/SVG files are referenced.
pub fn layout_deck(
    deck: &Deck,
    measurer: &mut dyn TextMeasurer,
) -> Result<ResolvedDeck, LayoutError> {
    let mut assets = AssetStore::new();
    layout_deck_with_assets(deck, measurer, &mut assets, &LayoutOptions::default())
}

/// Validate, load referenced image/SVG assets (within `opts.asset_root` if set), and compute coordinates.
pub fn layout_deck_with_assets(
    deck: &Deck,
    measurer: &mut dyn TextMeasurer,
    assets: &mut AssetStore,
    opts: &LayoutOptions,
) -> Result<ResolvedDeck, LayoutError> {
    deck.validate()?;
    preload_deck_assets(deck, assets, opts)?;
    measurer.reset_usage();

    let mut canvas = deck.canvas.materialized();
    let mut slides = Vec::with_capacity(deck.slides.len());
    let mut max_auto_h = 0.0f32;
    for idx in 0..deck.slides.len() {
        let (slide, solved_h) = layout_slide_inner(deck, canvas, idx, measurer, assets)?;
        max_auto_h = max_auto_h.max(solved_h);
        slides.push(slide);
    }
    if canvas.auto_height && max_auto_h > 0.0 {
        canvas.height_pt = max_auto_h;
        for s in &mut slides {
            let sm = deck
                .slides
                .get(s.index)
                .and_then(|src| src.safe_margin)
                .unwrap_or(canvas.safe_margin);
            s.safe_rect = sm.inset_rect(canvas.rect());
        }
    }

    Ok(ResolvedDeck {
        schema_version: deck.schema_version.clone(),
        locale: deck.meta.locale.clone(),
        title: deck.meta.title.clone(),
        canvas,
        theme: deck.theme.materialized(),
        line_spacing_mode: deck.line_spacing_mode,
        slides,
        effective_fonts: measurer.effective_fonts(),
        missing_glyphs: measurer.missing_glyphs(),
    })
}

pub fn layout_slide(
    deck: &Deck,
    slide_index: usize,
    measurer: &mut dyn TextMeasurer,
) -> Result<ResolvedSlide, LayoutError> {
    deck.validate()?;
    let assets = AssetStore::new();
    let canvas = deck.canvas.materialized();
    let (slide, _) = layout_slide_inner(deck, canvas, slide_index, measurer, &assets)?;
    Ok(slide)
}

fn preload_deck_assets(
    deck: &Deck,
    assets: &mut AssetStore,
    opts: &LayoutOptions,
) -> Result<(), LayoutError> {
    fn visit(
        node: &Node,
        assets: &mut AssetStore,
        opts: &LayoutOptions,
    ) -> Result<(), LayoutError> {
        match &node.kind {
            NodeKind::Container { children, .. } | NodeKind::Cards { children, .. } => {
                for c in children {
                    visit(c, assets, opts)?;
                }
            }
            NodeKind::Image { src, .. } => {
                let path = resolve_asset_path(src, &opts.base_dir, opts.asset_root.as_deref())?;
                assets.insert_file(src.clone(), &path)?;
            }
            NodeKind::Decor {
                svg_path: Some(src),
                ..
            } => {
                let path = resolve_asset_path(src, &opts.base_dir, opts.asset_root.as_deref())?;
                assets.insert_file(src.clone(), &path)?;
            }
            NodeKind::ChartSlot {
                data: None,
                preview_svg: Some(src),
                ..
            } => {
                let path = resolve_asset_path(src, &opts.base_dir, opts.asset_root.as_deref())?;
                assets.insert_file(src.clone(), &path)?;
            }
            _ => {}
        }
        Ok(())
    }
    for slide in &deck.slides {
        for node in &slide.nodes {
            visit(node, assets, opts)?;
        }
    }
    Ok(())
}

pub fn expand_tokens(s: &str, slide_num: usize, total_slides: usize) -> String {
    if !s.contains("{{") {
        return s.to_string();
    }
    s.replace("{{slide}}", &slide_num.to_string())
        .replace("{{total}}", &total_slides.to_string())
}

fn expand_runs(runs: &[TextRun], slide_num: usize, total_slides: usize) -> Vec<TextRun> {
    runs.iter()
        .map(|r| {
            let mut c = r.clone();
            c.text = expand_tokens(&c.text, slide_num, total_slides);
            c
        })
        .collect()
}

fn expand_bullets(items: &[BulletItem], slide_num: usize, total_slides: usize) -> Vec<BulletItem> {
    items
        .iter()
        .map(|it| match it {
            BulletItem::Text(s) => BulletItem::Text(expand_tokens(s, slide_num, total_slides)),
            BulletItem::Rich(r) => {
                let mut c = r.clone();
                c.text = expand_tokens(&c.text, slide_num, total_slides);
                c.runs = expand_runs(&c.runs, slide_num, total_slides);
                BulletItem::Rich(c)
            }
        })
        .collect()
}

fn layout_slide_inner(
    deck: &Deck,
    canvas: Canvas,
    slide_index: usize,
    measurer: &mut dyn TextMeasurer,
    assets: &AssetStore,
) -> Result<(ResolvedSlide, f32), LayoutError> {
    let slide = deck
        .slides
        .get(slide_index)
        .ok_or(LayoutError::SlideOutOfBounds(slide_index))?;
    let total_slides = deck.slides.len();
    let slide_num = slide_index + 1;
    let safe_margin = slide.safe_margin.unwrap_or(canvas.safe_margin);
    let mut safe_rect = safe_margin.inset_rect(canvas.rect());
    let materialized_theme = deck.theme.materialized();
    let theme = &materialized_theme;

    let mut tree: TaffyTree<LeafContext<'_>> = TaffyTree::new();
    tree.disable_rounding();

    let mut registered: Vec<RegisteredNode<'_>> = Vec::new();
    let mut absolute_root_children: Vec<NodeId> = Vec::new();
    let mut flow_root_children: Vec<NodeId> = Vec::new();
    let mut tree_counter: usize = 0;

    for node in &slide.nodes {
        let mut ctx = BuildCtx {
            tree: &mut tree,
            theme,
            assets,
            safe_rect,
            slide_num,
            total_slides,
            registered: &mut registered,
            absolute_root_children: &mut absolute_root_children,
            tree_counter: &mut tree_counter,
        };
        if let Some(child_id) = build_node(&mut ctx, node, None, &[], &[], None)? {
            flow_root_children.push(child_id);
        }
    }

    let mut safe_style = container_layout_to_style(&slide.layout);
    safe_style.size = Size {
        width: length(canvas.width_pt),
        height: if canvas.auto_height {
            auto()
        } else {
            length(canvas.height_pt)
        },
    };
    safe_style.padding = edges_to_lp(safe_margin);
    let safe_root = tree.new_with_children(safe_style, &flow_root_children)?;

    let mut canvas_children = vec![safe_root];
    canvas_children.extend(absolute_root_children.iter().copied());
    let canvas_style = Style {
        display: Display::Block,
        size: Size {
            width: length(canvas.width_pt),
            height: if canvas.auto_height {
                auto()
            } else {
                length(canvas.height_pt)
            },
        },
        ..Style::default()
    };
    let canvas_root = tree.new_with_children(canvas_style, &canvas_children)?;

    for reg in &mut registered {
        if reg.is_absolute {
            reg.taffy_ancestors.insert(0, canvas_root);
        } else {
            reg.taffy_ancestors.insert(0, safe_root);
            reg.taffy_ancestors.insert(0, canvas_root);
        }
    }

    let available = Size {
        width: AvailableSpace::Definite(canvas.width_pt),
        height: if canvas.auto_height {
            AvailableSpace::MaxContent
        } else {
            AvailableSpace::Definite(canvas.height_pt)
        },
    };
    tree.compute_layout_with_measure(canvas_root, available, |input, _id, ctx, _style| {
        if input.run_mode == RunMode::PerformLayout
            && let (Some(w), Some(h)) =
                (input.known_dimensions.width, input.known_dimensions.height)
        {
            return LayoutOutput::from_outer_size(Size {
                width: w,
                height: h,
            });
        }
        let Some(leaf) = ctx else {
            return LayoutOutput::from_outer_size(Size::ZERO);
        };
        measure_leaf(leaf, input, measurer, theme)
    })?;

    let parity_buf = if measurer.is_real_font_engine() {
        deck.constraints.parity_buffer_pct
    } else {
        0.0
    };

    let mut resolved_nodes = Vec::with_capacity(registered.len() + 2);
    for reg in &registered {
        let mut gx = 0.0f32;
        let mut gy = 0.0f32;
        for &anc in &reg.taffy_ancestors {
            let l = tree.layout(anc)?;
            gx += l.location.x;
            gy += l.location.y;
        }
        let l = tree.layout(reg.taffy_id)?;
        let rect = Rect::new(
            gx + l.location.x,
            gy + l.location.y,
            l.size.width,
            l.size.height,
        );
        let content_rect = reg.effective_style.padding.inset_rect(rect);

        let (content, text_slots) = finalize_node_content(
            slide,
            slide_num,
            total_slides,
            reg,
            content_rect,
            theme,
            assets,
            measurer,
            parity_buf,
        );

        let visual_rect =
            compute_visual_rect(rect, &text_slots, reg.node.constraints.clip_overflow);

        resolved_nodes.push(ResolvedNode {
            id: reg.node.id.clone(),
            parent_id: reg.parent_id.clone(),
            ancestors: reg.ancestors.clone(),
            tree_order: reg.tree_order,
            z_index: reg.node.z_index,
            is_absolute: reg.is_absolute,
            has_fixed_height: reg.has_fixed_height,
            rect,
            visual_rect,
            content_rect,
            style: reg.effective_style.clone(),
            constraints: reg.node.constraints.clone(),
            content,
            text_slots,
            source_shape_id: None,
            source_part: None,
        });
    }

    // Resolve anchor-to-anchor connectors & callouts against solved node rects.
    let connectors = resolve_connectors(
        &slide.connectors,
        &resolved_nodes,
        theme,
        &slide.id,
        measurer,
    );

    let solved_height = if canvas.auto_height {
        let mut max_b = safe_margin.top + 40.0;
        for n in &resolved_nodes {
            if !n.is_background() {
                max_b = max_b.max(n.visual_rect.bottom());
            }
        }
        for c in &connectors {
            max_b = max_b.max(c.bounds.bottom());
            if let Some(lbl) = &c.label {
                max_b = max_b.max(lbl.rect.bottom());
            }
        }
        let h = (max_b + safe_margin.bottom)
            .clamp(120.0, MAX_CANVAS_PT)
            .ceil();
        safe_rect = safe_margin.inset_rect(Rect::from_size(canvas.width_pt, h));
        h
    } else {
        canvas.height_pt
    };

    // Optional automatic footer & slide number chrome.
    let chrome_y = (solved_height - 24.0).max(safe_rect.bottom() + 2.0);
    if let Some(footer_tpl) = &slide.footer {
        let text = expand_tokens(footer_tpl, slide_num, total_slides);
        let mut ts = theme.typography.caption.clone();
        ts.size_pt = ts.size_pt.min(10.0);
        let m = measurer.measure_text(
            &text,
            &ts,
            theme,
            Some(safe_rect.width * 0.7),
            true,
            Some((&slide.id, "__footer")),
        );
        let rect = Rect::new(safe_rect.x, chrome_y, safe_rect.width * 0.7, 16.0);
        resolved_nodes.push(make_chrome_node(
            "__footer",
            tree_counter,
            rect,
            text,
            ts,
            m,
        ));
        tree_counter += 1;
    }
    if slide.show_slide_number {
        let text = format!("{slide_num} / {total_slides}");
        let mut ts = theme.typography.caption.clone();
        ts.size_pt = ts.size_pt.min(10.0);
        ts.align = TextAlign::Right;
        let m = measurer.measure_text(
            &text,
            &ts,
            theme,
            Some(100.0),
            true,
            Some((&slide.id, "__slide_number")),
        );
        let rect = Rect::new(safe_rect.right() - 100.0, chrome_y, 100.0, 16.0);
        resolved_nodes.push(make_chrome_node(
            "__slide_number",
            tree_counter,
            rect,
            text,
            ts,
            m,
        ));
    }

    // Stable sort by (z_index, tree_order) for consistent PNG paint order & OOXML `<p:spTree>` order.
    resolved_nodes.sort_by(|a, b| {
        a.z_index
            .cmp(&b.z_index)
            .then_with(|| a.tree_order.cmp(&b.tree_order))
    });

    Ok((
        ResolvedSlide {
            id: slide.id.clone(),
            index: slide_index,
            title: slide.title.clone(),
            layout_name: slide.layout_name.clone(),
            background: slide
                .background
                .clone()
                .unwrap_or_else(|| Fill::Solid(theme.background.clone())),
            pattern: slide.pattern.clone(),
            safe_rect,
            notes: slide
                .notes
                .as_deref()
                .map(|n| expand_tokens(n, slide_num, total_slides)),
            transition: slide.transition,
            hidden: slide.hidden,
            nodes: resolved_nodes,
            connectors,
        },
        solved_height,
    ))
}

fn make_chrome_node(
    id: &str,
    tree_order: usize,
    rect: Rect,
    text: String,
    style: TextStyle,
    m: TextMetrics,
) -> ResolvedNode {
    ResolvedNode {
        id: id.to_string(),
        parent_id: None,
        ancestors: Vec::new(),
        tree_order,
        z_index: 50,
        is_absolute: true,
        has_fixed_height: true,
        rect,
        visual_rect: rect,
        content_rect: rect,
        style: BoxStyle::default(),
        constraints: NodeConstraints {
            bleed: true,
            allow_overlap: true,
            min_font_pt: Some(8.0),
            ..Default::default()
        },
        content: ResolvedContent::Text {
            role: TextRole::Footnote,
            text,
            runs: Vec::new(),
            style,
            resolved_latin: m.resolved_latin,
            resolved_ea: m.resolved_ea,
        },
        text_slots: Vec::new(),
        source_shape_id: None,
        source_part: None,
    }
}

fn compute_visual_rect(rect: Rect, slots: &[MeasuredTextSlot], clip_overflow: bool) -> Rect {
    if clip_overflow {
        return rect;
    }
    let mut vis = rect;
    for slot in slots {
        if slot.check_vertical_overflow {
            let over_y = (slot.measured.height_pt - slot.box_height_pt).max(0.0);
            if over_y > 0.5 {
                let extra_bottom = slot.slot_rect.y + slot.measured.height_pt;
                if extra_bottom > vis.bottom() {
                    vis.height = extra_bottom - vis.y;
                }
            }
        }
        if slot.check_horizontal_overflow {
            let over_x = (slot.measured.max_line_width_pt - slot.box_width_pt).max(0.0);
            if over_x > 0.5 {
                let extra_right = slot.slot_rect.x + slot.measured.max_line_width_pt;
                if extra_right > vis.right() {
                    vis.width = extra_right - vis.x;
                }
            }
        }
    }
    vis
}

struct BuildCtx<'a, 'b> {
    tree: &'b mut TaffyTree<LeafContext<'a>>,
    theme: &'a Theme,
    assets: &'a AssetStore,
    safe_rect: Rect,
    slide_num: usize,
    total_slides: usize,
    registered: &'b mut Vec<RegisteredNode<'a>>,
    absolute_root_children: &'b mut Vec<NodeId>,
    tree_counter: &'b mut usize,
}

fn build_node<'a>(
    ctx: &mut BuildCtx<'a, '_>,
    node: &'a Node,
    parent_id: Option<&str>,
    ancestors: &[String],
    taffy_ancestors: &[NodeId],
    inherited_card_style: Option<&BoxStyle>,
) -> Result<Option<NodeId>, TaffyError> {
    let tree_order = *ctx.tree_counter;
    *ctx.tree_counter += 1;

    let effective_style =
        merge_card_style(&node.style, inherited_card_style, &node.kind, ctx.theme);
    let is_absolute = matches!(node.placement, Placement::Absolute { .. });
    let has_fixed_height =
        !matches!(node.height, Dim::Auto) || node.constraints.max_height.is_some();

    let mut style = Style::default();
    if let NodeKind::Container { layout, .. } = &node.kind {
        style = container_layout_to_style(layout);
    } else if let NodeKind::Cards {
        columns,
        gap_pt,
        row_gap_pt,
        ..
    } = &node.kind
    {
        style.display = Display::Grid;
        style.grid_template_columns = vec![repeat(*columns, vec![fr(1.0)])];
        style.gap = Size {
            width: length((*gap_pt).max(0.0)),
            height: length(row_gap_pt.unwrap_or(*gap_pt).max(0.0)),
        };
        style.align_items = TaffyAlignItems::STRETCH;
    }

    style.size = Size {
        width: dim_to_taffy(node.width),
        height: dim_to_taffy(node.height),
    };
    if let Some(mw) = node.constraints.min_width {
        style.min_size.width = dim_to_lpa(mw);
    } else if !is_absolute {
        style.min_size.width = length(0.0);
    }
    if let Some(xw) = node.constraints.max_width {
        style.max_size.width = dim_to_lpa(xw);
    }
    if let Some(mh) = node.constraints.min_height {
        style.min_size.height = dim_to_lpa(mh);
    }
    if let Some(xh) = node.constraints.max_height {
        style.max_size.height = dim_to_lpa(xh);
    }
    style.flex_grow = node.flex_grow.max(0.0);
    style.flex_shrink = node.flex_shrink.max(0.0);
    style.margin = edges_to_lpa(node.margin);
    style.padding = edges_to_lp(effective_style.padding);

    if let Placement::Absolute { anchor, x_pt, y_pt } = node.placement {
        style.position = Position::Absolute;
        let (ox, oy) = match anchor {
            Anchor::Slide => (0.0, 0.0),
            Anchor::SafeArea => (ctx.safe_rect.x, ctx.safe_rect.y),
        };
        style.inset = TaffyRect {
            left: length(ox + x_pt),
            top: length(oy + y_pt),
            right: auto(),
            bottom: auto(),
        };
    }

    let mut next_ancestors = ancestors.to_vec();
    next_ancestors.push(node.id.clone());

    let reg_taffy_ancestors = if is_absolute {
        Vec::new()
    } else {
        taffy_ancestors.to_vec()
    };

    let taffy_id = match &node.kind {
        NodeKind::Container { children, .. } => {
            let placeholder = ctx.tree.new_with_children(style, &[])?;
            let mut child_taffy_anc = reg_taffy_ancestors.clone();
            child_taffy_anc.push(placeholder);
            let mut child_ids = Vec::new();
            for ch in children {
                if let Some(cid) = build_node(
                    ctx,
                    ch,
                    Some(&node.id),
                    &next_ancestors,
                    &child_taffy_anc,
                    None,
                )? {
                    child_ids.push(cid);
                }
            }
            ctx.tree.set_children(placeholder, &child_ids)?;
            placeholder
        }
        NodeKind::Cards {
            card_style,
            children,
            ..
        } => {
            let placeholder = ctx.tree.new_with_children(style, &[])?;
            let mut child_taffy_anc = reg_taffy_ancestors.clone();
            child_taffy_anc.push(placeholder);
            let mut child_ids = Vec::new();
            let default_card = default_card_box_style(ctx.theme);
            let inherited = card_style.as_ref().unwrap_or(&default_card);
            for ch in children {
                if let Some(cid) = build_node(
                    ctx,
                    ch,
                    Some(&node.id),
                    &next_ancestors,
                    &child_taffy_anc,
                    Some(inherited),
                )? {
                    child_ids.push(cid);
                }
            }
            ctx.tree.set_children(placeholder, &child_ids)?;
            placeholder
        }
        NodeKind::Title {
            text,
            runs,
            text_style,
        } => {
            let ts = TextStyle::merged_over(text_style.as_ref(), &ctx.theme.typography.title);
            ctx.tree.new_leaf_with_context(
                style,
                LeafContext::RichText {
                    text: expand_tokens(text, ctx.slide_num, ctx.total_slides),
                    runs: expand_runs(runs, ctx.slide_num, ctx.total_slides),
                    style: ts,
                    padding: effective_style.padding,
                },
            )?
        }
        NodeKind::Subtitle {
            text,
            runs,
            text_style,
        } => {
            let ts = TextStyle::merged_over(text_style.as_ref(), &ctx.theme.typography.subtitle);
            ctx.tree.new_leaf_with_context(
                style,
                LeafContext::RichText {
                    text: expand_tokens(text, ctx.slide_num, ctx.total_slides),
                    runs: expand_runs(runs, ctx.slide_num, ctx.total_slides),
                    style: ts,
                    padding: effective_style.padding,
                },
            )?
        }
        NodeKind::Body {
            text,
            runs,
            role,
            text_style,
        } => {
            let base = base_style_for_role(*role, ctx.theme);
            let ts = TextStyle::merged_over(text_style.as_ref(), base);
            ctx.tree.new_leaf_with_context(
                style,
                LeafContext::RichText {
                    text: expand_tokens(text, ctx.slide_num, ctx.total_slides),
                    runs: expand_runs(runs, ctx.slide_num, ctx.total_slides),
                    style: ts,
                    padding: effective_style.padding,
                },
            )?
        }
        NodeKind::BulletList {
            items,
            marker,
            item_gap_pt,
            indent_pt,
            text_style,
        } => {
            let ts = TextStyle::merged_over(text_style.as_ref(), &ctx.theme.typography.body);
            ctx.tree.new_leaf_with_context(
                style,
                LeafContext::BulletList {
                    items: expand_bullets(items, ctx.slide_num, ctx.total_slides),
                    marker: *marker,
                    item_gap_pt: *item_gap_pt,
                    indent_pt: *indent_pt,
                    style: ts,
                    padding: effective_style.padding,
                },
            )?
        }
        NodeKind::Table {
            columns,
            headers,
            rows,
            header_text_style,
            cell_text_style,
            cell_padding,
            ..
        } => {
            let hs = TextStyle::merged_over(
                header_text_style.as_ref(),
                &ctx.theme.typography.table_header,
            );
            let cs =
                TextStyle::merged_over(cell_text_style.as_ref(), &ctx.theme.typography.table_cell);
            let cp = cell_padding.unwrap_or_else(|| Edges::hv(10.0, 7.0));
            let col_count = table_col_count(columns, headers, rows);
            let resolved_rows =
                normalize_table_rows(rows, col_count, ctx.slide_num, ctx.total_slides);
            ctx.tree.new_leaf_with_context(
                style,
                LeafContext::Table {
                    columns,
                    headers,
                    rows: resolved_rows,
                    header_style: hs,
                    cell_style: cs,
                    cell_padding: cp,
                    padding: effective_style.padding,
                },
            )?
        }
        NodeKind::Image { src, .. } => {
            let (iw, ih) = ctx
                .assets
                .get(src)
                .map(|a| (a.width_px, a.height_px))
                .unwrap_or((160, 90));
            ctx.tree.new_leaf_with_context(
                style,
                LeafContext::Image {
                    intrinsic_w: iw,
                    intrinsic_h: ih,
                    padding: effective_style.padding,
                },
            )?
        }
        NodeKind::ChartSlot { title, data, .. } => ctx.tree.new_leaf_with_context(
            style,
            LeafContext::ChartSlot {
                title,
                has_data: data.is_some(),
                padding: effective_style.padding,
            },
        )?,
        NodeKind::Decor {
            label,
            text_style,
            svg_path,
            ..
        } => {
            let ts = label.as_ref().map(|_| {
                TextStyle::merged_over(text_style.as_ref(), &ctx.theme.typography.caption)
            });
            let (iw, ih) = svg_path
                .as_deref()
                .and_then(|k| ctx.assets.get(k))
                .map(|a| (a.width_px, a.height_px))
                .unwrap_or((0, 0));
            ctx.tree.new_leaf_with_context(
                style,
                LeafContext::Decor {
                    label: label
                        .as_deref()
                        .map(|s| expand_tokens(s, ctx.slide_num, ctx.total_slides)),
                    style: ts,
                    intrinsic_w: iw,
                    intrinsic_h: ih,
                    padding: effective_style.padding,
                },
            )?
        }
    };

    ctx.registered.push(RegisteredNode {
        node,
        taffy_id,
        taffy_ancestors: reg_taffy_ancestors,
        parent_id: parent_id.map(str::to_string),
        ancestors: ancestors.to_vec(),
        tree_order,
        effective_style,
        is_absolute,
        has_fixed_height,
    });

    if is_absolute {
        ctx.absolute_root_children.push(taffy_id);
        Ok(None)
    } else {
        Ok(Some(taffy_id))
    }
}

fn measure_leaf(
    leaf: &LeafContext<'_>,
    input: LayoutInput,
    measurer: &mut dyn TextMeasurer,
    theme: &Theme,
) -> LayoutOutput {
    let inner_max_w = |pad: Edges| -> Option<f32> {
        if let Some(kw) = input.known_dimensions.width {
            Some((kw - pad.horizontal()).max(1.0))
        } else {
            match input.available_space.width {
                AvailableSpace::Definite(w) => Some((w - pad.horizontal()).max(1.0)),
                AvailableSpace::MinContent => Some(1.0),
                AvailableSpace::MaxContent => None,
            }
        }
    };

    let (intrinsic_w, intrinsic_h, pad) = match leaf {
        LeafContext::RichText {
            text,
            runs,
            style,
            padding,
        } => {
            let m = if runs.is_empty() {
                measurer.measure_text(text, style, theme, inner_max_w(*padding), false, None)
            } else {
                measurer.measure_runs(runs, style, theme, inner_max_w(*padding), false, None)
            };
            (m.width_pt, m.height_pt, *padding)
        }
        LeafContext::BulletList {
            items,
            marker,
            item_gap_pt,
            indent_pt,
            style,
            padding,
        } => {
            let (m, _) = measure_bullet_list(
                measurer,
                items,
                *marker,
                *item_gap_pt,
                *indent_pt,
                style,
                theme,
                inner_max_w(*padding),
                false,
                None,
            );
            (m.width_pt, m.height_pt, *padding)
        }
        LeafContext::Table {
            columns,
            headers,
            rows,
            header_style,
            cell_style,
            cell_padding,
            padding,
        } => {
            let col_count = columns
                .len()
                .max(headers.len())
                .max(rows.first().map(Vec::len).unwrap_or(0));
            let avail_w = inner_max_w(*padding).unwrap_or((col_count.max(1) as f32) * 140.0);
            let col_widths = resolve_table_columns(columns, col_count, avail_w);
            let row_heights = compute_table_row_heights(
                measurer,
                headers,
                rows,
                &col_widths,
                header_style,
                cell_style,
                *cell_padding,
                theme,
                false,
                None,
            );
            let total_h: f32 = row_heights.iter().sum();
            (avail_w, total_h, *padding)
        }
        LeafContext::Image {
            intrinsic_w,
            intrinsic_h,
            padding,
        } => {
            let iw = (*intrinsic_w).max(1) as f32;
            let ih = (*intrinsic_h).max(1) as f32;
            let ar = iw / ih;
            match (input.known_dimensions.width, input.known_dimensions.height) {
                (Some(kw), None) => {
                    let w = (kw - padding.horizontal()).max(1.0);
                    (w, w / ar, *padding)
                }
                (None, Some(kh)) => {
                    let h = (kh - padding.vertical()).max(1.0);
                    (h * ar, h, *padding)
                }
                _ => {
                    let w = inner_max_w(*padding).unwrap_or(iw.min(320.0)).min(iw);
                    (w, w / ar, *padding)
                }
            }
        }
        LeafContext::ChartSlot {
            title,
            has_data,
            padding,
        } => {
            let min_w =
                inner_max_w(*padding).unwrap_or(if title.is_empty() { 240.0 } else { 300.0 });
            let min_h = if *has_data { 180.0 } else { 150.0 };
            (min_w, min_h, *padding)
        }
        LeafContext::Decor {
            label,
            style,
            intrinsic_w,
            intrinsic_h,
            padding,
        } => {
            if let (Some(text), Some(ts)) = (label, style) {
                let m = measurer.measure_text(text, ts, theme, inner_max_w(*padding), false, None);
                (m.width_pt, m.height_pt, *padding)
            } else if *intrinsic_w > 0 && *intrinsic_h > 0 {
                (
                    (*intrinsic_w as f32).min(200.0),
                    (*intrinsic_h as f32).min(200.0),
                    *padding,
                )
            } else {
                (0.0, 0.0, *padding)
            }
        }
    };

    let width = input
        .known_dimensions
        .width
        .unwrap_or(intrinsic_w + pad.horizontal());
    let height = input
        .known_dimensions
        .height
        .unwrap_or(intrinsic_h + pad.vertical());
    LayoutOutput::from_outer_size(Size { width, height })
}

#[allow(clippy::too_many_arguments)]
fn finalize_node_content(
    slide: &Slide,
    slide_num: usize,
    total_slides: usize,
    reg: &RegisteredNode<'_>,
    content_rect: Rect,
    theme: &Theme,
    assets: &AssetStore,
    measurer: &mut dyn TextMeasurer,
    parity_buf: f32,
) -> (ResolvedContent, Vec<MeasuredTextSlot>) {
    let ctx = Some((slide.id.as_str(), reg.node.id.as_str()));
    let mut slots = Vec::new();
    let max_w = if content_rect.width > 0.0 {
        Some(content_rect.width)
    } else {
        None
    };

    let probe_parity_text = |measurer: &mut dyn TextMeasurer,
                             text: &str,
                             runs: &[TextRun],
                             ts: &TextStyle,
                             exact_h: f32|
     -> f32 {
        if !reg.has_fixed_height || parity_buf <= 0.0 || ts.wrap != TextWrap::Word {
            return 0.0;
        }
        if exact_h > content_rect.height {
            return 0.0;
        }
        let Some(w) = max_w else { return 0.0 };
        let narrow = (w * (1.0 - parity_buf)).max(1.0);
        let pm = if runs.is_empty() {
            measurer.measure_text(text, ts, theme, Some(narrow), false, None)
        } else {
            measurer.measure_runs(runs, ts, theme, Some(narrow), false, None)
        };
        (pm.height_pt - content_rect.height).max(0.0)
    };

    let content = match &reg.node.kind {
        NodeKind::Container { .. } | NodeKind::Cards { .. } => ResolvedContent::Container,
        NodeKind::Title {
            text,
            runs,
            text_style,
        } => {
            let text_exp = expand_tokens(text, slide_num, total_slides);
            let runs_exp = expand_runs(runs, slide_num, total_slides);
            let ts = TextStyle::merged_over(text_style.as_ref(), &theme.typography.title);
            let m = if runs_exp.is_empty() {
                measurer.measure_text(&text_exp, &ts, theme, max_w, true, ctx)
            } else {
                measurer.measure_runs(&runs_exp, &ts, theme, max_w, true, ctx)
            };
            let parity = probe_parity_text(measurer, &text_exp, &runs_exp, &ts, m.height_pt);
            let base_fg = ts
                .color
                .clone()
                .unwrap_or_else(|| theme.text_primary.clone());
            let (fg, extra_fg_samples, min_run_size_pt) =
                resolve_runs_contrast(&runs_exp, &ts, &base_fg);
            slots.push(MeasuredTextSlot {
                role: "title".to_string(),
                style: ts.clone(),
                slot_rect: content_rect,
                box_width_pt: content_rect.width,
                box_height_pt: content_rect.height,
                measured: m.clone(),
                parity_overflow_pt: parity,
                check_vertical_overflow: true,
                check_horizontal_overflow: true,
                effective_fg: fg,
                extra_fg_samples,
                min_run_size_pt,
                local_bg: None,
            });
            ResolvedContent::Text {
                role: TextRole::Title,
                text: text_exp,
                runs: runs_exp,
                style: ts,
                resolved_latin: m.resolved_latin,
                resolved_ea: m.resolved_ea,
            }
        }
        NodeKind::Subtitle {
            text,
            runs,
            text_style,
        } => {
            let text_exp = expand_tokens(text, slide_num, total_slides);
            let runs_exp = expand_runs(runs, slide_num, total_slides);
            let ts = TextStyle::merged_over(text_style.as_ref(), &theme.typography.subtitle);
            let m = if runs_exp.is_empty() {
                measurer.measure_text(&text_exp, &ts, theme, max_w, true, ctx)
            } else {
                measurer.measure_runs(&runs_exp, &ts, theme, max_w, true, ctx)
            };
            let parity = probe_parity_text(measurer, &text_exp, &runs_exp, &ts, m.height_pt);
            let base_fg = ts.color.clone().unwrap_or_else(|| theme.text_muted.clone());
            let (fg, extra_fg_samples, min_run_size_pt) =
                resolve_runs_contrast(&runs_exp, &ts, &base_fg);
            slots.push(MeasuredTextSlot {
                role: "subtitle".to_string(),
                style: ts.clone(),
                slot_rect: content_rect,
                box_width_pt: content_rect.width,
                box_height_pt: content_rect.height,
                measured: m.clone(),
                parity_overflow_pt: parity,
                check_vertical_overflow: true,
                check_horizontal_overflow: true,
                effective_fg: fg,
                extra_fg_samples,
                min_run_size_pt,
                local_bg: None,
            });
            ResolvedContent::Text {
                role: TextRole::Subtitle,
                text: text_exp,
                runs: runs_exp,
                style: ts,
                resolved_latin: m.resolved_latin,
                resolved_ea: m.resolved_ea,
            }
        }
        NodeKind::Body {
            text,
            runs,
            role,
            text_style,
        } => {
            let text_exp = expand_tokens(text, slide_num, total_slides);
            let runs_exp = expand_runs(runs, slide_num, total_slides);
            let base = base_style_for_role(*role, theme);
            let ts = TextStyle::merged_over(text_style.as_ref(), base);
            let m = if runs_exp.is_empty() {
                measurer.measure_text(&text_exp, &ts, theme, max_w, true, ctx)
            } else {
                measurer.measure_runs(&runs_exp, &ts, theme, max_w, true, ctx)
            };
            let parity = probe_parity_text(measurer, &text_exp, &runs_exp, &ts, m.height_pt);
            let base_fg = ts
                .color
                .clone()
                .unwrap_or_else(|| theme.text_primary.clone());
            let (fg, extra_fg_samples, min_run_size_pt) =
                resolve_runs_contrast(&runs_exp, &ts, &base_fg);
            slots.push(MeasuredTextSlot {
                role: role_to_str(*role).to_string(),
                style: ts.clone(),
                slot_rect: content_rect,
                box_width_pt: content_rect.width,
                box_height_pt: content_rect.height,
                measured: m.clone(),
                parity_overflow_pt: parity,
                check_vertical_overflow: true,
                check_horizontal_overflow: true,
                effective_fg: fg,
                extra_fg_samples,
                min_run_size_pt,
                local_bg: None,
            });
            ResolvedContent::Text {
                role: *role,
                text: text_exp,
                runs: runs_exp,
                style: ts,
                resolved_latin: m.resolved_latin,
                resolved_ea: m.resolved_ea,
            }
        }
        NodeKind::BulletList {
            items,
            marker,
            item_gap_pt,
            indent_pt,
            text_style,
        } => {
            let items_exp = expand_bullets(items, slide_num, total_slides);
            let ts = TextStyle::merged_over(text_style.as_ref(), &theme.typography.body);
            let (m, item_heights) = measure_bullet_list(
                measurer,
                &items_exp,
                *marker,
                *item_gap_pt,
                *indent_pt,
                &ts,
                theme,
                max_w,
                true,
                ctx,
            );
            let parity =
                if reg.has_fixed_height && parity_buf > 0.0 && m.height_pt <= content_rect.height {
                    if let Some(w) = max_w {
                        let narrow = (w * (1.0 - parity_buf)).max(1.0);
                        let (pm, _) = measure_bullet_list(
                            measurer,
                            &items_exp,
                            *marker,
                            *item_gap_pt,
                            *indent_pt,
                            &ts,
                            theme,
                            Some(narrow),
                            false,
                            None,
                        );
                        (pm.height_pt - content_rect.height).max(0.0)
                    } else {
                        0.0
                    }
                } else {
                    0.0
                };
            let base_fg = ts
                .color
                .clone()
                .unwrap_or_else(|| theme.text_primary.clone());
            let all_rich =
                !items_exp.is_empty() && items_exp.iter().all(|it| !it.runs().is_empty());
            let (fg, extra_fg_samples, min_run_size_pt) = if all_rich {
                resolve_runs_contrast(
                    items_exp.iter().flat_map(|it| it.runs().iter()),
                    &ts,
                    &base_fg,
                )
            } else {
                let (rfg, mut extra, min_sz) = resolve_runs_contrast(
                    items_exp.iter().flat_map(|it| it.runs().iter()),
                    &ts,
                    &base_fg,
                );
                if rfg.as_str().eq_ignore_ascii_case(base_fg.as_str()) {
                    (base_fg, extra, min_sz)
                } else {
                    extra.push(FgContrastSample {
                        fg: rfg,
                        is_large: ts.is_wcag_large(),
                    });
                    (base_fg, extra, min_sz)
                }
            };
            slots.push(MeasuredTextSlot {
                role: "bullet".to_string(),
                style: ts.clone(),
                slot_rect: content_rect,
                box_width_pt: content_rect.width,
                box_height_pt: content_rect.height,
                measured: m.clone(),
                parity_overflow_pt: parity,
                check_vertical_overflow: true,
                check_horizontal_overflow: true,
                effective_fg: fg,
                extra_fg_samples,
                min_run_size_pt,
                local_bg: None,
            });
            ResolvedContent::BulletList {
                items: items_exp,
                marker: *marker,
                item_gap_pt: *item_gap_pt,
                indent_pt: *indent_pt,
                style: ts,
                item_heights_pt: item_heights,
                resolved_latin: m.resolved_latin,
                resolved_ea: m.resolved_ea,
            }
        }
        NodeKind::Table {
            columns,
            headers,
            rows,
            header_fill,
            header_text_style,
            cell_text_style,
            zebra_fill,
            border_color,
            cell_padding,
            grid_lines,
        } => {
            let hs =
                TextStyle::merged_over(header_text_style.as_ref(), &theme.typography.table_header);
            let cs = TextStyle::merged_over(cell_text_style.as_ref(), &theme.typography.table_cell);
            let cp = cell_padding.unwrap_or_else(|| Edges::hv(10.0, 7.0));
            let col_count = table_col_count(columns, headers, rows);
            let resolved_rows = normalize_table_rows(rows, col_count, slide_num, total_slides);
            let headers_exp: Vec<String> = headers
                .iter()
                .map(|h| expand_tokens(h, slide_num, total_slides))
                .collect();
            let col_widths = resolve_table_columns(columns, col_count, content_rect.width);
            let row_heights = compute_table_row_heights(
                measurer,
                &headers_exp,
                &resolved_rows,
                &col_widths,
                &hs,
                &cs,
                cp,
                theme,
                true,
                ctx,
            );
            let (resolved_latin, resolved_ea) = measurer.resolve_typefaces(&cs, theme);
            let h_fill = header_fill
                .clone()
                .unwrap_or_else(|| HexColor::from("#E2E8F0"));
            let b_color = border_color.clone().unwrap_or_else(|| theme.border.clone());
            let col_aligns: Vec<TextAlign> = (0..col_count)
                .map(|i| columns.get(i).map(|c| c.align).unwrap_or(TextAlign::Left))
                .collect();

            let total_table_h: f32 = row_heights.iter().sum();
            let header_fg = hs
                .color
                .clone()
                .unwrap_or_else(|| theme.text_primary.clone());
            if !headers_exp.is_empty() {
                let hh = row_heights.first().copied().unwrap_or(0.0);
                slots.push(MeasuredTextSlot {
                    role: "table_header".to_string(),
                    style: hs.clone(),
                    slot_rect: Rect::new(content_rect.x, content_rect.y, content_rect.width, hh),
                    box_width_pt: content_rect.width,
                    box_height_pt: content_rect.height,
                    measured: TextMetrics {
                        width_pt: content_rect.width,
                        height_pt: total_table_h,
                        line_count: 1,
                        max_line_width_pt: content_rect.width,
                        resolved_latin: resolved_latin.clone(),
                        resolved_ea: resolved_ea.clone(),
                    },
                    parity_overflow_pt: 0.0,
                    check_vertical_overflow: true,
                    check_horizontal_overflow: false,
                    effective_fg: header_fg,
                    extra_fg_samples: Vec::new(),
                    min_run_size_pt: None,
                    local_bg: Some(h_fill.clone()),
                });
            }
            if !resolved_rows.is_empty() {
                let cell_fg = cs
                    .color
                    .clone()
                    .unwrap_or_else(|| theme.text_primary.clone());
                let row_y = content_rect.y
                    + if headers_exp.is_empty() {
                        0.0
                    } else {
                        row_heights.first().copied().unwrap_or(0.0)
                    };
                let rh = row_heights
                    .get(usize::from(!headers_exp.is_empty()))
                    .copied()
                    .unwrap_or(0.0);
                let default_even_bg = match grid_lines {
                    crate::ir::TableGridMode::All => Some(theme.surface.clone()),
                    _ => None,
                };
                let cell_local_bg = resolved_rows
                    .first()
                    .and_then(|r| {
                        r.iter()
                            .find(|c| {
                                !c.h_merge
                                    && !c.v_merge
                                    && c.text_style
                                        .as_ref()
                                        .and_then(|ts| ts.color.as_ref())
                                        .is_none()
                            })
                            .and_then(|c| c.fill.clone().or_else(|| default_even_bg.clone()))
                    })
                    .or(default_even_bg);
                slots.push(MeasuredTextSlot {
                    role: "table_cell".to_string(),
                    style: cs.clone(),
                    slot_rect: Rect::new(content_rect.x, row_y, content_rect.width, rh),
                    box_width_pt: content_rect.width,
                    box_height_pt: content_rect.height,
                    measured: TextMetrics {
                        width_pt: content_rect.width,
                        height_pt: total_table_h,
                        line_count: resolved_rows.len(),
                        max_line_width_pt: content_rect.width,
                        resolved_latin: resolved_latin.clone(),
                        resolved_ea: resolved_ea.clone(),
                    },
                    parity_overflow_pt: 0.0,
                    check_vertical_overflow: headers_exp.is_empty(),
                    check_horizontal_overflow: false,
                    effective_fg: cell_fg,
                    extra_fg_samples: Vec::new(),
                    min_run_size_pt: None,
                    local_bg: cell_local_bg,
                });
            }

            ResolvedContent::Table {
                col_widths_pt: col_widths,
                row_heights_pt: row_heights,
                col_aligns,
                headers: headers_exp,
                rows: resolved_rows,
                header_fill: h_fill,
                zebra_fill: zebra_fill.clone(),
                border_color: b_color,
                header_style: hs,
                cell_style: cs,
                cell_padding: cp,
                grid_lines: *grid_lines,
                resolved_latin,
                resolved_ea,
            }
        }
        NodeKind::Image {
            src,
            fit,
            alt,
            crop,
        } => {
            let (iw, ih) = assets
                .get(src)
                .map(|a| (a.width_px, a.height_px))
                .unwrap_or((1, 1));
            ResolvedContent::Image {
                asset_key: src.clone(),
                fit: *fit,
                alt: alt.clone(),
                intrinsic_w: iw,
                intrinsic_h: ih,
                crop: *crop,
                clip_shape: DecorShape::Rect,
            }
        }
        NodeKind::ChartSlot {
            title,
            chart_kind,
            data_ref,
            data,
            caption,
            preview_svg,
        } => {
            let title_exp = expand_tokens(title, slide_num, total_slides);
            let ts = theme.typography.card_title.clone();
            let _ = measurer.measure_text(&title_exp, &ts, theme, max_w, true, ctx);
            if let Some(cap) = caption {
                let _ =
                    measurer.measure_text(cap, &theme.typography.caption, theme, max_w, true, ctx);
            }
            if let Some(d) = data {
                for cat in &d.categories {
                    let _ = measurer.measure_text(
                        cat,
                        &theme.typography.caption,
                        theme,
                        None,
                        true,
                        ctx,
                    );
                }
                for s in &d.series {
                    let _ = measurer.measure_text(
                        &s.name,
                        &theme.typography.caption,
                        theme,
                        None,
                        true,
                        ctx,
                    );
                }
            }
            ResolvedContent::ChartSlot {
                title: title_exp,
                chart_kind: *chart_kind,
                data_ref: data_ref.clone(),
                data: data.clone(),
                caption: caption
                    .as_deref()
                    .map(|c| expand_tokens(c, slide_num, total_slides)),
                preview_svg: preview_svg.clone(),
            }
        }
        NodeKind::Decor {
            role,
            shape,
            label,
            text_style,
            svg_path,
        } => {
            let label_exp = label
                .as_deref()
                .map(|s| expand_tokens(s, slide_num, total_slides));
            let (style_opt, rl, re) = if let Some(text) = &label_exp {
                let ts = TextStyle::merged_over(text_style.as_ref(), &theme.typography.caption);
                let m = measurer.measure_text(text, &ts, theme, max_w, true, ctx);
                let parity = probe_parity_text(measurer, text, &[], &ts, m.height_pt);
                let fg = ts
                    .color
                    .clone()
                    .unwrap_or_else(|| theme.text_primary.clone());
                slots.push(MeasuredTextSlot {
                    role: "badge".to_string(),
                    style: ts.clone(),
                    slot_rect: content_rect,
                    box_width_pt: content_rect.width,
                    box_height_pt: content_rect.height,
                    measured: m.clone(),
                    parity_overflow_pt: parity,
                    check_vertical_overflow: content_rect.height > 0.0,
                    check_horizontal_overflow: content_rect.width > 0.0,
                    effective_fg: fg,
                    extra_fg_samples: Vec::new(),
                    min_run_size_pt: None,
                    local_bg: None,
                });
                (Some(ts), Some(m.resolved_latin), Some(m.resolved_ea))
            } else {
                (None, None, None)
            };
            ResolvedContent::Decor {
                role: *role,
                shape: *shape,
                label: label_exp,
                style: style_opt,
                resolved_latin: rl,
                resolved_ea: re,
                svg_key: svg_path.clone(),
            }
        }
    };

    (content, slots)
}

fn default_card_box_style(theme: &Theme) -> BoxStyle {
    BoxStyle {
        fill: Some(Fill::Solid(theme.surface.clone())),
        stroke: Some(Stroke {
            color: theme.border.clone(),
            width_pt: 1.0,
            dashed: false,
        }),
        radius_pt: 8.0,
        padding: Edges::uniform(16.0),
        opacity: 1.0,
        shadow: None,
        rotation_deg: 0.0,
        ..BoxStyle::default()
    }
}

fn merge_card_style(
    own: &BoxStyle,
    inherited: Option<&BoxStyle>,
    kind: &NodeKind,
    theme: &Theme,
) -> BoxStyle {
    let mut out = own.clone();
    if let Some(base) = inherited {
        if out.fill.is_none() {
            out.fill = base.fill.clone();
        }
        if out.stroke.is_none() {
            out.stroke = base.stroke.clone();
        }
        if out.radius_pt == 0.0 {
            out.radius_pt = base.radius_pt;
        }
        if out.padding == Edges::default() {
            out.padding = base.padding;
        }
        if out.shadow.is_none() {
            out.shadow = base.shadow.clone();
        }
    }
    if let NodeKind::ChartSlot { data, .. } = kind {
        let is_minimal = data.as_ref().is_some_and(|d| d.minimal_axes);
        if !is_minimal {
            if out.fill.is_none() {
                out.fill = Some(Fill::Solid(HexColor::from(if data.is_some() {
                    "#FFFFFF"
                } else {
                    "#F1F5F9"
                })));
            }
            if out.stroke.is_none() {
                out.stroke = Some(Stroke {
                    color: theme.border.clone(),
                    width_pt: if data.is_some() { 1.0 } else { 1.2 },
                    dashed: data.is_none(),
                });
            }
            if out.radius_pt == 0.0 {
                out.radius_pt = 8.0;
            }
            if out.padding == Edges::default() {
                out.padding = Edges::uniform(14.0);
            }
        }
    }
    out
}

fn base_style_for_role(role: TextRole, theme: &Theme) -> &TextStyle {
    match role {
        TextRole::Title => &theme.typography.title,
        TextRole::Subtitle => &theme.typography.subtitle,
        TextRole::Body => &theme.typography.body,
        TextRole::CardTitle => &theme.typography.card_title,
        TextRole::Caption | TextRole::Footnote => &theme.typography.caption,
    }
}

fn role_to_str(role: TextRole) -> &'static str {
    match role {
        TextRole::Title => "title",
        TextRole::Subtitle => "subtitle",
        TextRole::Body => "body",
        TextRole::CardTitle => "card_title",
        TextRole::Caption => "caption",
        TextRole::Footnote => "footnote",
    }
}

fn table_col_count(
    columns: &[crate::ir::TableColumn],
    headers: &[String],
    rows: &[Vec<TableCell>],
) -> usize {
    let max_row = rows.iter().map(Vec::len).max().unwrap_or(0);
    columns.len().max(headers.len()).max(max_row)
}

fn normalize_table_rows(
    rows: &[Vec<TableCell>],
    col_count: usize,
    slide_num: usize,
    total_slides: usize,
) -> Vec<Vec<ResolvedTableCell>> {
    let row_count = rows.len();
    let mut out: Vec<Vec<ResolvedTableCell>> = (0..row_count)
        .map(|_| {
            (0..col_count)
                .map(|_| ResolvedTableCell {
                    text: String::new(),
                    col_span: 1,
                    row_span: 1,
                    h_merge: false,
                    v_merge: false,
                    fill: None,
                    text_style: None,
                    align: None,
                    valign: None,
                    borders: None,
                })
                .collect()
        })
        .collect();

    let mut covered: HashMap<(usize, usize), (bool, bool)> = HashMap::new();
    for (ri, row) in rows.iter().enumerate() {
        for (ci, cell) in row.iter().enumerate() {
            if ci >= col_count {
                break;
            }
            if covered.contains_key(&(ri, ci)) {
                continue;
            }
            match cell {
                TableCell::Text(s) => {
                    out[ri][ci].text = expand_tokens(s, slide_num, total_slides);
                }
                TableCell::Rich(rc) => {
                    let cs = (rc.col_span.max(1) as usize).min(col_count - ci) as u16;
                    let rs = (rc.row_span.max(1) as usize).min(row_count - ri) as u16;
                    out[ri][ci] = ResolvedTableCell {
                        text: expand_tokens(&rc.text, slide_num, total_slides),
                        col_span: cs,
                        row_span: rs,
                        h_merge: false,
                        v_merge: false,
                        fill: rc.fill.clone(),
                        text_style: rc.text_style.clone(),
                        align: rc.align,
                        valign: rc.valign.or(Some(VerticalAlign::Middle)),
                        borders: None,
                    };
                    for dr in 0..(rs as usize) {
                        for dc in 0..(cs as usize) {
                            if dr == 0 && dc == 0 {
                                continue;
                            }
                            covered.insert((ri + dr, ci + dc), (dc > 0, dr > 0));
                        }
                    }
                }
            }
        }
    }
    for ((ri, ci), (hm, vm)) in covered {
        if ri < row_count && ci < col_count {
            out[ri][ci].h_merge = hm;
            out[ri][ci].v_merge = vm;
            out[ri][ci].text.clear();
        }
    }
    out
}

pub fn resolve_table_columns(
    columns: &[crate::ir::TableColumn],
    col_count: usize,
    total_width: f32,
) -> Vec<f32> {
    if col_count == 0 {
        return Vec::new();
    }
    let mut fixed_sum = 0.0f32;
    let mut fr_sum = 0.0f32;
    let tracks: Vec<TrackSize> = (0..col_count)
        .map(|i| {
            columns
                .get(i)
                .map(|c| c.width)
                .unwrap_or(TrackSize::Fr(1.0))
        })
        .collect();
    for t in &tracks {
        match *t {
            TrackSize::Pt(v) => fixed_sum += v.max(0.0),
            TrackSize::Fr(v) => fr_sum += v.max(0.01),
            TrackSize::Auto => fr_sum += 1.0,
        }
    }
    let rem = (total_width - fixed_sum).max(0.0);
    tracks
        .into_iter()
        .map(|t| match t {
            TrackSize::Pt(v) => v.max(0.0),
            TrackSize::Fr(v) => {
                if fr_sum > 0.0 {
                    rem * (v.max(0.01) / fr_sum)
                } else {
                    0.0
                }
            }
            TrackSize::Auto => {
                if fr_sum > 0.0 {
                    rem * (1.0 / fr_sum)
                } else {
                    0.0
                }
            }
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn compute_table_row_heights(
    measurer: &mut dyn TextMeasurer,
    headers: &[String],
    rows: &[Vec<ResolvedTableCell>],
    col_widths: &[f32],
    header_style: &TextStyle,
    cell_style: &TextStyle,
    cell_padding: Edges,
    theme: &Theme,
    record_usage: bool,
    context: Option<(&str, &str)>,
) -> Vec<f32> {
    let mut heights = Vec::new();
    if !headers.is_empty() {
        let mut h = header_style.size_pt * header_style.line_height + cell_padding.vertical();
        for (i, text) in headers.iter().enumerate() {
            let cw = col_widths.get(i).copied().unwrap_or(80.0);
            let inner = (cw - cell_padding.horizontal()).max(8.0);
            let m = measurer.measure_text(
                text,
                header_style,
                theme,
                Some(inner),
                record_usage,
                context,
            );
            h = h.max(m.height_pt + cell_padding.vertical());
        }
        heights.push(h);
    }
    for row in rows {
        let mut h = cell_style.size_pt * cell_style.line_height + cell_padding.vertical();
        for (i, cell) in row.iter().enumerate() {
            if cell.h_merge || cell.v_merge || cell.row_span > 1 {
                continue;
            }
            let span_w: f32 = (0..(cell.col_span as usize))
                .filter_map(|dc| col_widths.get(i + dc).copied())
                .sum();
            let cw = if span_w > 0.0 { span_w } else { 80.0 };
            let inner = (cw - cell_padding.horizontal()).max(8.0);
            let st = TextStyle::merged_over(cell.text_style.as_ref(), cell_style);
            let m =
                measurer.measure_text(&cell.text, &st, theme, Some(inner), record_usage, context);
            h = h.max(m.height_pt + cell_padding.vertical());
        }
        heights.push(h);
    }
    // Second pass: ensure row-spanning cells fit across the sum of their spanned rows.
    let offset = usize::from(!headers.is_empty());
    for (ri, row) in rows.iter().enumerate() {
        for (ci, cell) in row.iter().enumerate() {
            if cell.h_merge || cell.v_merge || cell.row_span <= 1 {
                continue;
            }
            let span_w: f32 = (0..(cell.col_span as usize))
                .filter_map(|dc| col_widths.get(ci + dc).copied())
                .sum();
            let inner = (span_w - cell_padding.horizontal()).max(8.0);
            let st = TextStyle::merged_over(cell.text_style.as_ref(), cell_style);
            let m =
                measurer.measure_text(&cell.text, &st, theme, Some(inner), record_usage, context);
            let needed = m.height_pt + cell_padding.vertical();
            let rs = cell.row_span as usize;
            let cur: f32 = (0..rs)
                .filter_map(|dr| heights.get(offset + ri + dr).copied())
                .sum();
            if needed > cur && rs > 0 {
                let extra = (needed - cur) / rs as f32;
                for dr in 0..rs {
                    if let Some(slot) = heights.get_mut(offset + ri + dr) {
                        *slot += extra;
                    }
                }
            }
        }
    }
    heights
}

fn container_layout_to_style(layout: &ContainerLayout) -> Style {
    let mut s = Style {
        gap: Size {
            width: length(layout.gap_pt.max(0.0)),
            height: length(layout.row_gap_pt.unwrap_or(layout.gap_pt).max(0.0)),
        },
        align_items: match layout.align_items {
            AlignItems::Start => TaffyAlignItems::FLEX_START,
            AlignItems::Center => TaffyAlignItems::CENTER,
            AlignItems::End => TaffyAlignItems::FLEX_END,
            AlignItems::Stretch => TaffyAlignItems::STRETCH,
        },
        justify_content: match layout.justify_content {
            JustifyContent::Start => TaffyJustifyContent::FLEX_START,
            JustifyContent::Center => TaffyJustifyContent::CENTER,
            JustifyContent::End => TaffyJustifyContent::FLEX_END,
            JustifyContent::SpaceBetween => TaffyJustifyContent::SPACE_BETWEEN,
            JustifyContent::SpaceEvenly => TaffyJustifyContent::SPACE_EVENLY,
        },
        ..Style::default()
    };
    match layout.mode {
        LayoutMode::Column => {
            s.display = Display::Flex;
            s.flex_direction = FlexDirection::Column;
        }
        LayoutMode::Row => {
            s.display = Display::Flex;
            s.flex_direction = FlexDirection::Row;
        }
        LayoutMode::Grid => {
            s.display = Display::Grid;
            s.grid_template_columns = layout
                .columns
                .iter()
                .map(|t| match *t {
                    TrackSize::Fr(v) => GridTemplateComponent::Single(fr(v.max(0.01))),
                    TrackSize::Pt(v) => GridTemplateComponent::Single(length(v.max(0.0))),
                    TrackSize::Auto => GridTemplateComponent::Single(auto()),
                })
                .collect();
        }
    }
    s
}

fn dim_to_taffy(d: Dim) -> Dimension {
    match d {
        Dim::Auto => auto(),
        Dim::Pt(v) => length(v.max(0.0)),
        Dim::Pct(p) => percent(p / 100.0),
    }
}

fn dim_to_lpa(d: Dim) -> LengthPercentageAuto {
    match d {
        Dim::Auto => auto(),
        Dim::Pt(v) => length(v.max(0.0)),
        Dim::Pct(p) => percent(p / 100.0),
    }
}

fn edges_to_lp(e: Edges) -> TaffyRect<LengthPercentage> {
    TaffyRect {
        top: length(e.top.max(0.0)),
        right: length(e.right.max(0.0)),
        bottom: length(e.bottom.max(0.0)),
        left: length(e.left.max(0.0)),
    }
}

fn edges_to_lpa(e: Edges) -> TaffyRect<LengthPercentageAuto> {
    TaffyRect {
        top: length(e.top),
        right: length(e.right),
        bottom: length(e.bottom),
        left: length(e.left),
    }
}
