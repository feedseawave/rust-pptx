use crate::ir::{CellBorders, HexColor, Rgba, Stroke};
use crate::ooxml_read::{ThemeContext, parse_color_node, parse_fill, parse_stroke};
use roxmltree::{Document, Node as XmlNode};
use std::collections::HashMap;

#[derive(Debug, Clone, Default)]
pub(crate) struct TableStyleBook {
    pub default_id: Option<String>,
    pub styles: HashMap<String, ParsedTableStyle>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ParsedTableStyle {
    pub whole_tbl: Option<TablePartStyle>,
    pub band1_h: Option<TablePartStyle>,
    pub band2_h: Option<TablePartStyle>,
    pub band1_v: Option<TablePartStyle>,
    pub band2_v: Option<TablePartStyle>,
    pub first_row: Option<TablePartStyle>,
    pub last_row: Option<TablePartStyle>,
    pub first_col: Option<TablePartStyle>,
    pub last_col: Option<TablePartStyle>,
    pub ne_cell: Option<TablePartStyle>,
    pub nw_cell: Option<TablePartStyle>,
    pub se_cell: Option<TablePartStyle>,
    pub sw_cell: Option<TablePartStyle>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct TablePartStyle {
    pub fill: Option<HexColor>,
    pub no_fill: bool,
    pub text_color: Option<HexColor>,
    pub bold: Option<bool>,
    pub italic: Option<bool>,
    pub borders: PartBorders,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct PartBorders {
    pub left: Option<BorderSpec>,
    pub right: Option<BorderSpec>,
    pub top: Option<BorderSpec>,
    pub bottom: Option<BorderSpec>,
    pub inside_h: Option<BorderSpec>,
    pub inside_v: Option<BorderSpec>,
}

#[derive(Debug, Clone)]
pub(crate) enum BorderSpec {
    Line(Stroke),
    None,
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct TableFlags {
    pub first_row: bool,
    pub last_row: bool,
    pub first_col: bool,
    pub last_col: bool,
    pub band_row: bool,
    pub band_col: bool,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ResolvedCellStyle {
    pub fill: Option<HexColor>,
    pub text_color: Option<HexColor>,
    pub bold: Option<bool>,
    pub italic: Option<bool>,
    pub borders: CellBorders,
}

pub(crate) fn parse_table_styles_doc(doc: &Document<'_>, theme: &ThemeContext) -> TableStyleBook {
    let mut book = TableStyleBook::default();
    if let Some(root) = doc
        .descendants()
        .find(|n| n.tag_name().name() == "tblStyleLst")
        && let Some(def) = root.attribute("def")
    {
        book.default_id = Some(def.trim().to_ascii_uppercase());
    }
    for ts in doc
        .descendants()
        .filter(|n| n.tag_name().name() == "tblStyle")
    {
        let Some(id) = ts.attribute("styleId") else {
            continue;
        };
        let mut parsed = ParsedTableStyle::default();
        for child in ts.children().filter(|n| n.is_element()) {
            let part = parse_part_style(child, theme);
            match child.tag_name().name() {
                "wholeTbl" => parsed.whole_tbl = Some(part),
                "band1H" => parsed.band1_h = Some(part),
                "band2H" => parsed.band2_h = Some(part),
                "band1V" => parsed.band1_v = Some(part),
                "band2V" => parsed.band2_v = Some(part),
                "firstRow" => parsed.first_row = Some(part),
                "lastRow" => parsed.last_row = Some(part),
                "firstCol" => parsed.first_col = Some(part),
                "lastCol" => parsed.last_col = Some(part),
                "neCell" => parsed.ne_cell = Some(part),
                "nwCell" => parsed.nw_cell = Some(part),
                "seCell" => parsed.se_cell = Some(part),
                "swCell" => parsed.sw_cell = Some(part),
                _ => {}
            }
        }
        book.styles.insert(id.trim().to_ascii_uppercase(), parsed);
    }
    book
}

impl TableStyleBook {
    pub(crate) fn lookup<'a>(
        &'a self,
        style_id: Option<&str>,
        theme: &ThemeContext,
    ) -> Option<std::borrow::Cow<'a, ParsedTableStyle>> {
        let key = style_id
            .map(|s| s.trim().to_ascii_uppercase())
            .or_else(|| self.default_id.clone())?;
        if let Some(custom) = self.styles.get(&key) {
            return Some(std::borrow::Cow::Borrowed(custom));
        }
        synthesize_builtin_style(&key, theme).map(std::borrow::Cow::Owned)
    }
}

/// Resolve the effective fill, text color, bold/italic, and 4-side borders for a single table cell
/// according to ISO/IEC 29500-1 §21.1.3.11 table-part layering precedence.
#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_cell_style(
    style: &ParsedTableStyle,
    flags: TableFlags,
    row: usize,
    col: usize,
    row_span: usize,
    col_span: usize,
    num_rows: usize,
    num_cols: usize,
) -> ResolvedCellStyle {
    let mut out = ResolvedCellStyle::default();
    let is_first_row = flags.first_row && row == 0;
    let is_last_row = flags.last_row && num_rows > 1 && row + row_span >= num_rows;
    let is_first_col = flags.first_col && col == 0;
    let is_last_col = flags.last_col && num_cols > 1 && col + col_span >= num_cols;

    let mut apply =
        |part: &TablePartStyle, at_top: bool, at_bottom: bool, at_left: bool, at_right: bool| {
            if part.no_fill {
                out.fill = None;
            } else if let Some(f) = &part.fill {
                out.fill = Some(f.clone());
            }
            if let Some(tc) = &part.text_color {
                out.text_color = Some(tc.clone());
            }
            if let Some(b) = part.bold {
                out.bold = Some(b);
            }
            if let Some(i) = part.italic {
                out.italic = Some(i);
            }
            apply_border(
                &mut out.borders.top,
                if at_top {
                    part.borders.top.as_ref()
                } else {
                    part.borders.inside_h.as_ref().or(part.borders.top.as_ref())
                },
            );
            apply_border(
                &mut out.borders.bottom,
                if at_bottom {
                    part.borders.bottom.as_ref()
                } else {
                    part.borders
                        .inside_h
                        .as_ref()
                        .or(part.borders.bottom.as_ref())
                },
            );
            apply_border(
                &mut out.borders.left,
                if at_left {
                    part.borders.left.as_ref()
                } else {
                    part.borders
                        .inside_v
                        .as_ref()
                        .or(part.borders.left.as_ref())
                },
            );
            apply_border(
                &mut out.borders.right,
                if at_right {
                    part.borders.right.as_ref()
                } else {
                    part.borders
                        .inside_v
                        .as_ref()
                        .or(part.borders.right.as_ref())
                },
            );
        };

    let tbl_top = row == 0;
    let tbl_bot = row + row_span >= num_rows;
    let tbl_left = col == 0;
    let tbl_right = col + col_span >= num_cols;

    // 1. Whole table base
    if let Some(p) = &style.whole_tbl {
        apply(p, tbl_top, tbl_bot, tbl_left, tbl_right);
    }

    // 2. Horizontal bands (body rows excluding firstRow/lastRow)
    if flags.band_row && !is_first_row && !is_last_row {
        let body_idx = if flags.first_row {
            row.saturating_sub(1)
        } else {
            row
        };
        let band = if body_idx.is_multiple_of(2) {
            style.band1_h.as_ref()
        } else {
            style.band2_h.as_ref()
        };
        if let Some(p) = band {
            apply(p, true, true, tbl_left, tbl_right);
        }
    }

    // 3. Vertical bands (body cols excluding firstCol/lastCol)
    if flags.band_col && !is_first_col && !is_last_col {
        let body_idx = if flags.first_col {
            col.saturating_sub(1)
        } else {
            col
        };
        let band = if body_idx.is_multiple_of(2) {
            style.band1_v.as_ref()
        } else {
            style.band2_v.as_ref()
        };
        if let Some(p) = band {
            apply(p, tbl_top, tbl_bot, true, true);
        }
    }

    // 4. First / last column
    if is_first_col && let Some(p) = &style.first_col {
        apply(p, tbl_top, tbl_bot, true, true);
    }
    if is_last_col && let Some(p) = &style.last_col {
        apply(p, tbl_top, tbl_bot, true, true);
    }

    // 5. First / last row
    if is_first_row && let Some(p) = &style.first_row {
        apply(p, true, true, tbl_left, tbl_right);
    }
    if is_last_row && let Some(p) = &style.last_row {
        apply(p, true, true, tbl_left, tbl_right);
    }

    // 6. Corner cells
    if is_first_row
        && is_first_col
        && let Some(p) = &style.nw_cell
    {
        apply(p, true, true, true, true);
    }
    if is_first_row
        && is_last_col
        && let Some(p) = &style.ne_cell
    {
        apply(p, true, true, true, true);
    }
    if is_last_row
        && is_first_col
        && let Some(p) = &style.sw_cell
    {
        apply(p, true, true, true, true);
    }
    if is_last_row
        && is_last_col
        && let Some(p) = &style.se_cell
    {
        apply(p, true, true, true, true);
    }

    out
}

fn apply_border(dst: &mut Option<Stroke>, spec: Option<&BorderSpec>) {
    match spec {
        Some(BorderSpec::Line(st)) => *dst = Some(st.clone()),
        Some(BorderSpec::None) => *dst = None,
        None => {}
    }
}

fn parse_part_style(part: XmlNode<'_, '_>, theme: &ThemeContext) -> TablePartStyle {
    let mut out = TablePartStyle::default();
    if let Some(tx) = part.children().find(|n| n.tag_name().name() == "tcTxStyle") {
        if let Some(b) = tx.attribute("b") {
            out.bold = match b {
                "on" | "1" | "true" => Some(true),
                "off" | "0" | "false" => Some(false),
                _ => None,
            };
        }
        if let Some(i) = tx.attribute("i") {
            out.italic = match i {
                "on" | "1" | "true" => Some(true),
                "off" | "0" | "false" => Some(false),
                _ => None,
            };
        }
        // Direct color child of `<a:tcTxStyle>` overrides `<a:fontRef>` color.
        out.text_color = parse_color_node(tx, theme).or_else(|| {
            tx.children()
                .find(|n| n.tag_name().name() == "fontRef")
                .and_then(|fr| parse_color_node(fr, theme))
        });
    }
    if let Some(st) = part.children().find(|n| n.tag_name().name() == "tcStyle") {
        if let Some(fill_el) = st.children().find(|n| n.tag_name().name() == "fill") {
            if fill_el.children().any(|n| n.tag_name().name() == "noFill") {
                out.no_fill = true;
            } else if let Some(f) = parse_fill(fill_el, theme) {
                out.fill = Some(HexColor(f.representative_rgba().to_hex()));
            }
        } else if let Some(fr) = st.children().find(|n| n.tag_name().name() == "fillRef")
            && fr.attribute("idx").is_some_and(|v| v != "0")
            && let Some(c) = parse_color_node(fr, theme)
        {
            out.fill = Some(c);
        }
        if let Some(bdr) = st.children().find(|n| n.tag_name().name() == "tcBdr") {
            out.borders.left = parse_bdr_side(bdr, "left", theme);
            out.borders.right = parse_bdr_side(bdr, "right", theme);
            out.borders.top = parse_bdr_side(bdr, "top", theme);
            out.borders.bottom = parse_bdr_side(bdr, "bottom", theme);
            out.borders.inside_h = parse_bdr_side(bdr, "insideH", theme);
            out.borders.inside_v = parse_bdr_side(bdr, "insideV", theme);
        }
    }
    out
}

fn parse_bdr_side(bdr: XmlNode<'_, '_>, side: &str, theme: &ThemeContext) -> Option<BorderSpec> {
    let el = bdr.children().find(|n| n.tag_name().name() == side)?;
    if let Some(ln) = el.children().find(|n| n.tag_name().name() == "ln") {
        if ln.children().any(|n| n.tag_name().name() == "noFill") {
            return Some(BorderSpec::None);
        }
        return parse_stroke(ln, theme).map(BorderSpec::Line);
    }
    if let Some(lr) = el.children().find(|n| n.tag_name().name() == "lnRef") {
        if lr.attribute("idx") == Some("0") {
            return Some(BorderSpec::None);
        }
        if let Some(c) = parse_color_node(lr, theme) {
            return Some(BorderSpec::Line(Stroke {
                color: c,
                width_pt: 0.75,
                dashed: false,
            }));
        }
    }
    None
}

#[derive(Clone, Copy)]
enum BuiltinFamily {
    NoGrid,
    Grid,
    Light1,
    Light2,
    Light3,
    Medium1,
    Medium2,
    Medium3,
    Medium4,
    Dark1,
    Dark2,
}

fn tint_hex(base: &HexColor, frac: f32) -> HexColor {
    let mut c = base.to_rgba_lossy();
    let t = frac.clamp(0.0, 1.0);
    let mix =
        |v: u8| -> u8 { ((v as f32 * t + 255.0 * (1.0 - t)).round().clamp(0.0, 255.0)) as u8 };
    c.r = mix(c.r);
    c.g = mix(c.g);
    c.b = mix(c.b);
    HexColor(c.to_hex())
}

fn shade_hex(base: &HexColor, frac: f32) -> HexColor {
    let mut c = base.to_rgba_lossy();
    let s = frac.clamp(0.0, 1.0);
    let mix = |v: u8| -> u8 { ((v as f32 * s).round().clamp(0.0, 255.0)) as u8 };
    c.r = mix(c.r);
    c.g = mix(c.g);
    c.b = mix(c.b);
    HexColor(c.to_hex())
}

fn solid_line(color: &HexColor, width_pt: f32) -> BorderSpec {
    BorderSpec::Line(Stroke {
        color: color.clone(),
        width_pt,
        dashed: false,
    })
}

fn all_borders(color: &HexColor, width_pt: f32) -> PartBorders {
    PartBorders {
        left: Some(solid_line(color, width_pt)),
        right: Some(solid_line(color, width_pt)),
        top: Some(solid_line(color, width_pt)),
        bottom: Some(solid_line(color, width_pt)),
        inside_h: Some(solid_line(color, width_pt)),
        inside_v: Some(solid_line(color, width_pt)),
    }
}

fn no_borders() -> PartBorders {
    PartBorders {
        left: Some(BorderSpec::None),
        right: Some(BorderSpec::None),
        top: Some(BorderSpec::None),
        bottom: Some(BorderSpec::None),
        inside_h: Some(BorderSpec::None),
        inside_v: Some(BorderSpec::None),
    }
}

/// Synthesize PowerPoint's predefined Office table styles when referenced by GUID without an inline
/// `<a:tblStyle>` body in `ppt/tableStyles.xml`.
fn synthesize_builtin_style(id_upper: &str, theme: &ThemeContext) -> Option<ParsedTableStyle> {
    use BuiltinFamily::*;
    let (family, scheme) = match id_upper {
        // No Style
        "{2D5ABB26-0587-4C30-8999-92F81FD0307C}" => (NoGrid, "dk1"),
        "{5940675A-B579-460E-94D1-54222C63F5DA}" => (Grid, "dk1"),
        // Light Style 1
        "{3C2FFA5D-87B4-456A-9821-1D502468CF0F}" => (Light1, "dk1"),
        "{284E427A-3D55-4303-BF80-6455036E1DE7}" => (Light1, "accent1"),
        "{69C7853C-536D-4A76-A0AE-DD22124D55A5}" => (Light1, "accent2"),
        "{775DCB02-9BB8-47FD-8907-85C794F793BA}" => (Light1, "accent3"),
        "{35758FB7-9AC5-4552-8A53-C91805E547FA}" => (Light1, "accent4"),
        "{08FB837D-C827-4EFA-A057-4D05807E0F7C}" => (Light1, "accent5"),
        "{69012ECD-51FC-41F1-AA8D-1B2483CD663E}" => (Light1, "accent6"),
        // Light Style 2
        "{2A488322-F2BA-4B5B-9748-0D474271808F}" => (Light2, "dk1"),
        "{D113A9D2-9D6B-4929-AA2D-F23B5EE8CBE7}" => (Light2, "accent1"),
        "{18603FDC-E32A-4AB5-989C-0864C3EAD2B8}" => (Light2, "accent2"),
        "{306799F8-075E-4A3A-A7F6-7FBC6576F1A4}" => (Light2, "accent3"),
        "{E269D01E-BC32-4047-B854-F69BD544348B}" => (Light2, "accent4"),
        "{327F97BB-C833-4FB7-BDE5-3F7075034690}" => (Light2, "accent5"),
        "{073A0DAA-6AF3-43AB-8588-CEC1D06C72B9}" => (Light2, "accent6"),
        // Light Style 3
        "{616DA210-FB5B-4158-B5E0-FEB733F419BA}" => (Light3, "dk1"),
        "{BC89EF96-8CEA-46FF-86C4-4CE0E7609802}" => (Light3, "accent1"),
        "{5DA37D80-6434-44D0-A028-1B22A696006F}" => (Light3, "accent2"),
        "{8799B23B-EC83-4686-B30A-512413B5E67A}" => (Light3, "accent3"),
        "{ED083AE6-46FA-4A59-8FB0-9F97EB10719F}" => (Light3, "accent4"),
        "{BDBED569-4797-4DF1-A0F4-6AAB3CD982D8}" => (Light3, "accent5"),
        "{E8B1032C-EA38-4F05-BA0D-38AFFFC7BED3}" => (Light3, "accent6"),
        // Medium Style 1
        "{793D81CF-94F2-401A-BA57-92F5A7B2D0C5}" => (Medium1, "dk1"),
        "{B301B821-A1FF-4177-AEE7-76D212191A09}" => (Medium1, "accent1"),
        "{9DCAF9ED-07DC-4A11-8D7F-57B35C25682E}" => (Medium1, "accent2"),
        "{1FECB4D8-DB02-4DC6-A0A2-4F2EBAE1DC90}" => (Medium1, "accent3"),
        "{1E171933-4619-4E11-9A3F-F7608DF75F80}" => (Medium1, "accent4"),
        "{FABFCF23-3B69-468F-B69F-88F6DE6A72F2}" => (Medium1, "accent5"),
        "{10A1B5D5-9B99-4C35-A422-299274C87663}" => (Medium1, "accent6"),
        // Medium Style 2
        "{F5AB1C69-6EDB-4FF4-983F-18BD219EF322}" => (Medium2, "dk1"),
        "{5C22544A-7EE6-4342-B048-85BDC9FD1C3A}" => (Medium2, "accent1"),
        "{21E4AEA4-8DFA-4A89-87EB-49C32662AFE0}" => (Medium2, "accent2"),
        "{93296810-A885-4BE3-A3E7-6D5BEEA58F35}" => (Medium2, "accent3"),
        "{C4B1156A-380E-4F78-BDF5-A606A8083BF9}" => (Medium2, "accent4"),
        "{22838BEF-8BB2-4498-84A7-C5851F593DF1}" => (Medium2, "accent5"),
        "{16D9F66E-5EB9-4882-86FB-DCBF35E3C3E4}" => (Medium2, "accent6"),
        // Medium Style 3
        "{8EC20E35-A176-4012-BC5E-935CFFF8708E}" => (Medium3, "dk1"),
        "{6E25E649-3F16-4E02-A733-19D2CDBF48F0}" => (Medium3, "accent1"),
        "{85BE263C-DBD7-4A20-BB59-AAB30ACAA65A}" => (Medium3, "accent2"),
        "{EB344D84-9AFB-497E-A393-DC336BA19D2E}" => (Medium3, "accent3"),
        "{EB9631B5-78F2-41C9-869B-9F39066F8104}" => (Medium3, "accent4"),
        "{74C1A8A3-306A-4EB7-A6B1-4F7E0EB9C5D6}" => (Medium3, "accent5"),
        "{7E9639D4-E3E2-4D34-9284-5A2195B3D0D7}" => (Medium3, "accent6"),
        // Medium Style 4
        "{D7AC3CCA-C797-4891-BE02-D94E43425B78}" => (Medium4, "dk1"),
        "{69CF1AB2-1976-4502-BF36-3FF5EA218861}" => (Medium4, "accent1"),
        "{8A107856-5554-42FB-B03E-39F5DBC370BA}" => (Medium4, "accent2"),
        "{0505E3EF-67EA-436B-97B2-0124C06EBD24}" => (Medium4, "accent3"),
        "{C083E6E3-FA7D-4D7B-A595-EF9225AFEA82}" => (Medium4, "accent4"),
        "{D27102A9-8310-4765-A935-A1911B00CA55}" => (Medium4, "accent5"),
        "{5FD0F851-EC5A-4D38-B0AD-8093EC10F338}" => (Medium4, "accent6"),
        // Dark Style 1 & 2
        "{0660B408-B3CF-4A94-85FC-2B1E0A45F4A2}" => (Dark1, "dk1"),
        "{91EBBBCC-DAD2-459C-BE2E-F6DE35CF9A28}" => (Dark1, "accent1"),
        "{46F890A9-2807-4EBB-B81D-B2AA78EC7F39}" => (Dark1, "accent2"),
        "{00A15C55-8517-42AA-B614-E9B94910E393}" => (Dark1, "accent3"),
        "{B72B79D0-1910-4D62-A78B-1AC6FA4CD5F4}" => (Dark1, "accent4"),
        "{F2DE63D5-997A-4646-A377-4702673A728D}" => (Dark1, "accent5"),
        "{17292A2E-F333-43FB-9621-5CBBE7FDCDCB}" => (Dark1, "accent6"),
        "{5A111915-BE36-4E01-A7E5-04B1672EAD32}" => (Dark2, "dk1"),
        "{912C8C85-51F0-491E-9774-3900AFEF0FD7}" => (Dark2, "accent1"),
        "{E8034E78-7F5D-4C2E-B375-FC64B27BC917}" => (Dark2, "accent3"),
        "{125E5076-3810-47DD-B79F-674D7AD40C01}" => (Dark2, "accent5"),
        _ => return None,
    };

    let dk1 = theme
        .resolve_scheme("dk1")
        .unwrap_or_else(|| HexColor::from("#000000"));
    let lt1 = theme
        .resolve_scheme("lt1")
        .unwrap_or_else(|| HexColor::from("#FFFFFF"));
    let accent = theme
        .resolve_scheme(scheme)
        .unwrap_or_else(|| HexColor::from("#4472C4"));
    let on_accent = if accent.to_rgba_lossy().relative_luminance() > 0.45 {
        dk1.clone()
    } else {
        lt1.clone()
    };

    let mut ts = ParsedTableStyle::default();
    match family {
        NoGrid => {
            ts.whole_tbl = Some(TablePartStyle {
                no_fill: true,
                text_color: Some(dk1),
                borders: no_borders(),
                ..Default::default()
            });
        }
        Grid => {
            ts.whole_tbl = Some(TablePartStyle {
                no_fill: true,
                text_color: Some(dk1.clone()),
                borders: all_borders(&dk1, 0.75),
                ..Default::default()
            });
        }
        Light1 => {
            ts.whole_tbl = Some(TablePartStyle {
                no_fill: true,
                text_color: Some(dk1.clone()),
                borders: PartBorders {
                    top: Some(solid_line(&accent, 1.0)),
                    bottom: Some(solid_line(&accent, 1.0)),
                    ..Default::default()
                },
                ..Default::default()
            });
            ts.band1_h = Some(TablePartStyle {
                fill: Some(tint_hex(&accent, 0.2)),
                ..Default::default()
            });
            ts.band1_v = Some(TablePartStyle {
                fill: Some(tint_hex(&accent, 0.2)),
                ..Default::default()
            });
            ts.first_row = Some(TablePartStyle {
                text_color: Some(accent.clone()),
                bold: Some(true),
                borders: PartBorders {
                    bottom: Some(solid_line(&accent, 1.5)),
                    ..Default::default()
                },
                ..Default::default()
            });
            ts.last_row = Some(TablePartStyle {
                bold: Some(true),
                borders: PartBorders {
                    top: Some(solid_line(&accent, 1.5)),
                    ..Default::default()
                },
                ..Default::default()
            });
            ts.first_col = Some(TablePartStyle {
                bold: Some(true),
                ..Default::default()
            });
            ts.last_col = Some(TablePartStyle {
                bold: Some(true),
                ..Default::default()
            });
        }
        Light2 => {
            ts.whole_tbl = Some(TablePartStyle {
                no_fill: true,
                text_color: Some(dk1.clone()),
                borders: PartBorders {
                    top: Some(solid_line(&accent, 1.0)),
                    bottom: Some(solid_line(&accent, 1.0)),
                    left: Some(solid_line(&accent, 1.0)),
                    right: Some(solid_line(&accent, 1.0)),
                    inside_h: Some(solid_line(&accent, 0.75)),
                    ..Default::default()
                },
                ..Default::default()
            });
            ts.band1_h = Some(TablePartStyle {
                fill: Some(tint_hex(&accent, 0.2)),
                ..Default::default()
            });
            ts.band1_v = Some(TablePartStyle {
                fill: Some(tint_hex(&accent, 0.2)),
                ..Default::default()
            });
            ts.first_row = Some(TablePartStyle {
                fill: Some(accent.clone()),
                text_color: Some(on_accent.clone()),
                bold: Some(true),
                ..Default::default()
            });
            ts.last_row = Some(TablePartStyle {
                bold: Some(true),
                borders: PartBorders {
                    top: Some(solid_line(&accent, 1.5)),
                    ..Default::default()
                },
                ..Default::default()
            });
            ts.first_col = Some(TablePartStyle {
                bold: Some(true),
                ..Default::default()
            });
            ts.last_col = Some(TablePartStyle {
                bold: Some(true),
                ..Default::default()
            });
        }
        Light3 => {
            ts.whole_tbl = Some(TablePartStyle {
                no_fill: true,
                text_color: Some(dk1.clone()),
                borders: all_borders(&accent, 0.75),
                ..Default::default()
            });
            ts.band1_h = Some(TablePartStyle {
                fill: Some(tint_hex(&accent, 0.2)),
                ..Default::default()
            });
            ts.band1_v = Some(TablePartStyle {
                fill: Some(tint_hex(&accent, 0.2)),
                ..Default::default()
            });
            ts.first_row = Some(TablePartStyle {
                fill: Some(accent.clone()),
                text_color: Some(on_accent.clone()),
                bold: Some(true),
                ..Default::default()
            });
            ts.last_row = Some(TablePartStyle {
                bold: Some(true),
                borders: PartBorders {
                    top: Some(solid_line(&accent, 1.5)),
                    ..Default::default()
                },
                ..Default::default()
            });
            ts.first_col = Some(TablePartStyle {
                bold: Some(true),
                ..Default::default()
            });
            ts.last_col = Some(TablePartStyle {
                bold: Some(true),
                ..Default::default()
            });
        }
        Medium1 | Medium2 | Medium3 | Medium4 => {
            let border_c = match family {
                Medium1 | Medium3 => tint_hex(&accent, 0.5),
                _ => lt1.clone(),
            };
            let whole_fill = match family {
                Medium1 | Medium3 => Some(lt1.clone()),
                _ => Some(tint_hex(&accent, 0.2)),
            };
            let band_fill = match family {
                Medium1 | Medium3 => tint_hex(&accent, 0.2),
                _ => tint_hex(&accent, 0.4),
            };
            let header_fill = match family {
                Medium3 => shade_hex(&accent, 0.75),
                _ => accent.clone(),
            };
            ts.whole_tbl = Some(TablePartStyle {
                fill: whole_fill,
                text_color: Some(dk1.clone()),
                borders: all_borders(&border_c, 1.0),
                ..Default::default()
            });
            ts.band1_h = Some(TablePartStyle {
                fill: Some(band_fill.clone()),
                ..Default::default()
            });
            ts.band1_v = Some(TablePartStyle {
                fill: Some(band_fill),
                ..Default::default()
            });
            ts.first_row = Some(TablePartStyle {
                fill: Some(header_fill.clone()),
                text_color: Some(on_accent.clone()),
                bold: Some(true),
                borders: PartBorders {
                    bottom: Some(solid_line(&lt1, 3.0)),
                    ..Default::default()
                },
                ..Default::default()
            });
            ts.last_row = Some(TablePartStyle {
                fill: Some(header_fill.clone()),
                text_color: Some(on_accent.clone()),
                bold: Some(true),
                borders: PartBorders {
                    top: Some(solid_line(&lt1, 3.0)),
                    ..Default::default()
                },
                ..Default::default()
            });
            ts.first_col = Some(TablePartStyle {
                fill: Some(header_fill.clone()),
                text_color: Some(on_accent.clone()),
                bold: Some(true),
                ..Default::default()
            });
            ts.last_col = Some(TablePartStyle {
                fill: Some(header_fill),
                text_color: Some(on_accent),
                bold: Some(true),
                ..Default::default()
            });
        }
        Dark1 | Dark2 => {
            let dark_base = shade_hex(&accent, 0.55);
            let dark_band = shade_hex(&accent, 0.42);
            let hdr_bg = if matches!(family, Dark2) {
                shade_hex(&accent, 0.3)
            } else {
                HexColor(
                    Rgba {
                        r: 24,
                        g: 24,
                        b: 27,
                        a: 255,
                    }
                    .to_hex(),
                )
            };
            ts.whole_tbl = Some(TablePartStyle {
                fill: Some(dark_base),
                text_color: Some(lt1.clone()),
                borders: all_borders(&lt1, 0.75),
                ..Default::default()
            });
            ts.band1_h = Some(TablePartStyle {
                fill: Some(dark_band.clone()),
                ..Default::default()
            });
            ts.band1_v = Some(TablePartStyle {
                fill: Some(dark_band),
                ..Default::default()
            });
            ts.first_row = Some(TablePartStyle {
                fill: Some(hdr_bg.clone()),
                text_color: Some(lt1.clone()),
                bold: Some(true),
                borders: PartBorders {
                    bottom: Some(solid_line(&lt1, 2.5)),
                    ..Default::default()
                },
                ..Default::default()
            });
            ts.last_row = Some(TablePartStyle {
                fill: Some(hdr_bg.clone()),
                text_color: Some(lt1.clone()),
                bold: Some(true),
                borders: PartBorders {
                    top: Some(solid_line(&lt1, 2.5)),
                    ..Default::default()
                },
                ..Default::default()
            });
            ts.first_col = Some(TablePartStyle {
                fill: Some(hdr_bg.clone()),
                text_color: Some(lt1.clone()),
                bold: Some(true),
                ..Default::default()
            });
            ts.last_col = Some(TablePartStyle {
                fill: Some(hdr_bg),
                text_color: Some(lt1),
                bold: Some(true),
                ..Default::default()
            });
        }
    }
    Some(ts)
}
