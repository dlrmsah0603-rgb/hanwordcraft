//! Conversion of HWP `DocInfo` styles, page definitions, character shapes, paragraph shapes,
//! and border/fill definitions into WordCraft document properties.

use rhwp::model::document::DocInfo;
use rhwp::model::page::PageDef;
use rhwp::model::style::{Alignment, BorderFill, BorderLine, BorderLineType, CharShape, FillType, LineSpacingType, ParaShape, UnderlineType};
use wordcraft_doc::props::{Align, Border, BorderStyle, Borders, CharProps, LineSpacing, ParaProps, TextColor, Underline, VertAlign};
use wordcraft_doc::{Rgb, SectionProps};

use crate::units::{border_width_pt, char_shade_to_rgb, colorref_to_rgb, hwpunit_to_pt, hwpunit_u32_to_pt, para_margin_to_pt};

const A4_WIDTH_PT: f32 = 595.28;
const A4_HEIGHT_PT: f32 = 841.88;

/// Convert an HWP `PageDef` into WordCraft `SectionProps`.
///
/// WordCraft stores `page_w` / `page_h` already oriented for landscape, whereas HWP stores the
/// portrait dimensions and flips them when `landscape` is true.
pub(crate) fn convert_page_def(pd: &PageDef) -> SectionProps {
    let (raw_w, raw_h) = if pd.landscape { (pd.height, pd.width) } else { (pd.width, pd.height) };
    let page_w = if raw_w > 0 { hwpunit_u32_to_pt(raw_w).clamp(72.0, 3600.0) } else { A4_WIDTH_PT };
    let page_h = if raw_h > 0 { hwpunit_u32_to_pt(raw_h).clamp(72.0, 3600.0) } else { A4_HEIGHT_PT };

    let margin_left = hwpunit_u32_to_pt(pd.margin_left).clamp(0.0, page_w * 0.45);
    let margin_right = hwpunit_u32_to_pt(pd.margin_right).clamp(0.0, page_w * 0.45);
    let margin_top = hwpunit_u32_to_pt(pd.margin_top).clamp(0.0, page_h * 0.45);
    let margin_bottom = hwpunit_u32_to_pt(pd.margin_bottom).clamp(0.0, page_h * 0.45);
    let header = hwpunit_u32_to_pt(pd.margin_header).clamp(0.0, page_h * 0.4);
    let footer = hwpunit_u32_to_pt(pd.margin_footer).clamp(0.0, page_h * 0.4);
    let gutter = hwpunit_u32_to_pt(pd.margin_gutter).clamp(0.0, page_w * 0.25);

    SectionProps {
        page_w,
        page_h,
        landscape: pd.landscape,
        margin_top,
        margin_bottom,
        margin_left,
        margin_right,
        header,
        footer,
        gutter,
        ..Default::default()
    }
}

/// Resolve a font family name from `DocInfo::font_faces` for a language slot (`0` = Hangul, `1` = English).
pub(crate) fn resolve_font_name(doc_info: &DocInfo, lang_slot: usize, font_id: u16) -> Option<String> {
    let font = doc_info.font_faces.get(lang_slot)?.get(usize::from(font_id))?;
    let name = font.name.trim();
    if !name.is_empty() {
        return Some(name.to_string());
    }
    if let Some(subst) = font.subst_font.as_ref().map(|s| s.face.trim()).filter(|s| !s.is_empty()) {
        return Some(subst.to_string());
    }
    font.alt_name.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

fn convert_underline(cs: &CharShape) -> Option<Underline> {
    if cs.underline_type == UnderlineType::None {
        return None;
    }
    Some(match cs.underline_shape {
        1 | 6 => Underline::Dash,
        2 | 3 | 7 => Underline::Dotted,
        4 => Underline::DotDash,
        5 => Underline::DotDotDash,
        8 => Underline::Double,
        12 => Underline::Wave,
        13 => Underline::DoubleWave,
        _ => Underline::Single,
    })
}

/// Convert an HWP `CharShape` to WordCraft `CharProps`.
pub(crate) fn convert_char_shape(doc_info: &DocInfo, cs: &CharShape) -> CharProps {
    let font_ea = resolve_font_name(doc_info, 0, cs.font_ids[0]);
    let font_en = resolve_font_name(doc_info, 1, cs.font_ids[1]);
    let font = font_en.or_else(|| font_ea.clone());

    let size = (cs.base_size > 0).then(|| {
        let rel = if cs.relative_sizes[0] > 0 { f32::from(cs.relative_sizes[0]) / 100.0 } else { 1.0 };
        (hwpunit_to_pt(cs.base_size) * rel).clamp(1.0, 1638.0)
    });

    let underline = convert_underline(cs);
    let underline_color = underline.and_then(|_| (cs.underline_color != 0).then(|| colorref_to_rgb(cs.underline_color)).flatten());

    let vert_align = if cs.superscript {
        Some(VertAlign::Superscript)
    } else if cs.subscript {
        Some(VertAlign::Subscript)
    } else {
        None
    };

    let color = colorref_to_rgb(cs.text_color).map(TextColor::Rgb);
    let shading = char_shade_to_rgb(cs.shade_color);
    let scale = (cs.ratios[0] != 100 && (50..=200).contains(&cs.ratios[0])).then(|| f32::from(cs.ratios[0]));
    let lang_ea = font_ea.as_ref().map(|_| "ko-KR".to_string());

    CharProps {
        font,
        font_ea,
        size,
        bold: cs.bold.then_some(true),
        italic: cs.italic.then_some(true),
        underline,
        underline_color,
        strike: cs.strikethrough.then_some(true),
        color,
        shading,
        vert_align,
        scale,
        outline: cs.outline_type.ne(&0).then_some(true),
        shadow: cs.shadow_type.ne(&0).then_some(true),
        emboss: cs.emboss.then_some(true),
        engrave: cs.engrave.then_some(true),
        lang_ea,
        ..Default::default()
    }
}

fn convert_alignment(alignment: Alignment) -> Align {
    match alignment {
        Alignment::Left => Align::Left,
        Alignment::Center => Align::Center,
        Alignment::Right => Align::Right,
        Alignment::Justify => Align::Justify,
        Alignment::Distribute | Alignment::Split => Align::Distribute,
    }
}

fn convert_line_spacing(ps: &ParaShape) -> Option<LineSpacing> {
    if ps.line_spacing <= 0 {
        return None;
    }
    match ps.line_spacing_type {
        LineSpacingType::Percent => Some(LineSpacing::Multiple((ps.line_spacing as f32 / 100.0).clamp(0.5, 10.0))),
        LineSpacingType::Fixed => Some(LineSpacing::Exactly((hwpunit_to_pt(ps.line_spacing) / 2.0).clamp(1.0, 1584.0))),
        LineSpacingType::Minimum => Some(LineSpacing::AtLeast((hwpunit_to_pt(ps.line_spacing) / 2.0).clamp(1.0, 1584.0))),
        LineSpacingType::SpaceOnly => None,
    }
}

/// Convert an HWP `ParaShape` to WordCraft `ParaProps`.
pub(crate) fn convert_para_shape(doc_info: &DocInfo, ps: &ParaShape, char_unit_hu: f64) -> ParaProps {
    let (borders, shading) = convert_border_fill(doc_info, ps.border_fill_id);

    ParaProps {
        align: Some(convert_alignment(ps.alignment)),
        indent_left: Some(para_margin_to_pt(ps.margin_left, char_unit_hu).clamp(0.0, 1584.0)),
        indent_right: Some(para_margin_to_pt(ps.margin_right, char_unit_hu).clamp(0.0, 1584.0)),
        indent_first: Some(para_margin_to_pt(ps.indent, char_unit_hu).clamp(-1584.0, 1584.0)),
        space_before: Some(para_margin_to_pt(ps.spacing_before, char_unit_hu).clamp(0.0, 1584.0)),
        space_after: Some(para_margin_to_pt(ps.spacing_after, char_unit_hu).clamp(0.0, 1584.0)),
        line_spacing: convert_line_spacing(ps),
        keep_next: ((ps.attr1 >> 17) & 1 != 0).then_some(true),
        keep_lines: ((ps.attr1 >> 18) & 1 != 0).then_some(true),
        widow_control: ((ps.attr1 >> 16) & 1 != 0).then_some(true),
        borders,
        shading,
        ..Default::default()
    }
}

fn convert_border_style(line_type: BorderLineType) -> BorderStyle {
    match line_type {
        BorderLineType::None => BorderStyle::None,
        BorderLineType::Solid => BorderStyle::Single,
        BorderLineType::Dash | BorderLineType::LongDash => BorderStyle::Dashed,
        BorderLineType::Dot | BorderLineType::Circle => BorderStyle::Dotted,
        BorderLineType::DashDot | BorderLineType::DashDotDot => BorderStyle::DotDash,
        BorderLineType::Double => BorderStyle::Double,
        BorderLineType::ThinThickDouble => BorderStyle::ThinThickSmallGap,
        BorderLineType::ThickThinDouble => BorderStyle::ThickThinSmallGap,
        BorderLineType::ThinThickThinTriple => BorderStyle::Triple,
        BorderLineType::Wave | BorderLineType::DoubleWave => BorderStyle::Wave,
        BorderLineType::Thick3D | BorderLineType::Thick3DReverse => BorderStyle::Thick,
        BorderLineType::Thin3D | BorderLineType::Thin3DReverse => BorderStyle::Single,
    }
}

fn convert_border_line(line: &BorderLine) -> Border {
    let style = convert_border_style(line.line_type);
    if style == BorderStyle::None {
        return Border { style: BorderStyle::None, width: 0.0, color: None, space: 0.0 };
    }
    Border { style, width: border_width_pt(line.width), color: colorref_to_rgb(line.color), space: 0.0 }
}

/// Convert a 1-based HWP `border_fill_id` (`0` = none) into optional `Borders` and background `Rgb`.
pub(crate) fn convert_border_fill(doc_info: &DocInfo, border_fill_id: u16) -> (Option<Borders>, Option<Rgb>) {
    let Some(bf) = lookup_border_fill(doc_info, border_fill_id) else {
        return (None, None);
    };

    // `BorderFill::borders` order in HWP is [left, right, top, bottom].
    let borders = Borders {
        left: Some(convert_border_line(&bf.borders[0])),
        right: Some(convert_border_line(&bf.borders[1])),
        top: Some(convert_border_line(&bf.borders[2])),
        bottom: Some(convert_border_line(&bf.borders[3])),
        between: None,
        inside_v: None,
    };
    let borders_opt = borders.any_visible().then_some(borders);

    let shading =
        if bf.fill.fill_type == FillType::Solid { bf.fill.solid.as_ref().and_then(|solid| colorref_to_rgb(solid.background_color)) } else { None };

    (borders_opt, shading)
}

fn lookup_border_fill(doc_info: &DocInfo, border_fill_id: u16) -> Option<&BorderFill> {
    let idx = border_fill_id.checked_sub(1)?;
    doc_info.border_fills.get(usize::from(idx))
}
