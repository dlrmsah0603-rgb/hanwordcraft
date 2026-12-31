//! Structural conversion from `wordcraft_doc::Document` to `rhwp` `.hwp` / `.hwpx` bytes.

use std::collections::HashMap;

use rhwp::model::Padding;
use rhwp::model::bin_data::{BinData, BinDataBytes, BinDataCompression, BinDataContent, BinDataStatus, BinDataType};
use rhwp::model::control::Control;
use rhwp::model::document::{DocInfo, Document as HwpDocument, Section, SectionDef};
use rhwp::model::header_footer::{Footer, Header, HeaderFooterApply};
use rhwp::model::image::Picture;
use rhwp::model::page::PageDef;
use rhwp::model::paragraph::{CharShapeRef, ColumnBreakType, Paragraph as HwpParagraph};
use rhwp::model::shape::{CommonObjAttr, HorzRelTo, ShapeComponentAttr, TextFlow, TextWrap, VertRelTo};
use rhwp::model::style::{
    Alignment, BorderFill, BorderLine, BorderLineType, CharShape, Fill, FillType, Font, LineSpacingType, ParaShape, SolidFill, UnderlineType,
    border_width_index,
};
use rhwp::model::table::{Cell as HwpCell, Table as HwpTable, TablePageBreak, VerticalAlign};
use wordcraft_doc::numbering::Counters;
use wordcraft_doc::para::{InlineObject, LINE_BREAK, OBJ};
use wordcraft_doc::props::{
    Align, Border, BorderStyle, Borders, CharProps, HeightRule, LineSpacing, ParaProps, TextColor, Underline, VAlign, VMerge, VertAlign,
};
use wordcraft_doc::resolve::{ResolvedChar, ResolvedPara};
use wordcraft_doc::styles::{PartSet, TablePart, TableStyleProps, part_borders};
use wordcraft_doc::table::{MAX_TABLE_DEPTH, Table};
use wordcraft_doc::{Block, Document, Paragraph, Rgb, SectionProps};

use crate::HwpImportError;
use crate::units::HWPUNIT_PER_PT;

const MAX_EXPORT_IMAGE_BYTES: usize = 32 * 1024 * 1024;
const DEFAULT_FONT_SIZE_HU: i32 = 1000;
const CTRL_CHAR_TBL: u32 = 11;
const CTRL_CHAR_GSO: u32 = 11;

// HWP5 ParaShape attr1 bit flags.
const PARA_ATTR1_WIDOW_ORPHAN: u32 = 1 << 16;
const PARA_ATTR1_KEEP_WITH_NEXT: u32 = 1 << 17;
const PARA_ATTR1_KEEP_LINES: u32 = 1 << 18;
const PARA_ATTR1_PAGE_BREAK_BEFORE: u32 = 1 << 19;

/// Export format for WordCraft → Hangul conversion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExportFormat {
    Hwp,
    Hwpx,
}

/// Convert a `wordcraft_doc::Document` to `.hwp` bytes.
pub(crate) fn write_hwp(doc: &Document) -> Result<Vec<u8>, HwpImportError> {
    write(doc, ExportFormat::Hwp)
}

/// Convert a `wordcraft_doc::Document` to `.hwpx` bytes.
pub(crate) fn write_hwpx(doc: &Document) -> Result<Vec<u8>, HwpImportError> {
    write(doc, ExportFormat::Hwpx)
}

pub(crate) fn write(doc: &Document, format: ExportFormat) -> Result<Vec<u8>, HwpImportError> {
    let mut core = rhwp::DocumentCore::new_empty();
    core.create_blank_document_native().map_err(|e| HwpImportError::Parse(e.to_string()))?;

    let mut base = core.document().clone();
    let mut exporter = Exporter::new(doc, &mut base);
    let sections = exporter.build_sections();
    base.doc_properties.section_count = sections.len() as u16;
    base.sections = sections;
    base.doc_info.raw_stream = None;
    base.doc_info.raw_stream_dirty = true;
    base.doc_info.raw_provenance = None;

    core.set_document(base);
    match format {
        ExportFormat::Hwpx => core.export_hwpx_native().map_err(|e| HwpImportError::Parse(e.to_string())),
        ExportFormat::Hwp => core.export_hwp_with_adapter().map_err(|e| HwpImportError::Parse(e.to_string())),
    }
}

fn rgb_to_colorref(rgb: Rgb) -> u32 {
    u32::from(rgb.0) | (u32::from(rgb.1) << 8) | (u32::from(rgb.2) << 16)
}

fn pt_to_hu_i32(pt: f32) -> i32 {
    if !pt.is_finite() {
        return 0;
    }
    (pt * HWPUNIT_PER_PT).round().clamp(i32::MIN as f32 / 2.0, i32::MAX as f32 / 2.0) as i32
}

fn pt_to_hu_u32(pt: f32) -> u32 {
    if !pt.is_finite() || pt <= 0.0 {
        return 0;
    }
    (pt * HWPUNIT_PER_PT).round().clamp(0.0, i32::MAX as f32 / 2.0) as u32
}

fn pt_to_hu_i16(pt: f32) -> i16 {
    pt_to_hu_i32(pt).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
}

fn pt_to_para_margin_stored(pt: f32) -> i32 {
    // Even value = HWPUNIT * 2 (odd is CHAR unit).
    pt_to_hu_i32(pt).saturating_mul(2)
}

fn convert_section_props_to_page_def(sp: &SectionProps) -> PageDef {
    let (w_pt, h_pt) = if sp.landscape { (sp.page_h, sp.page_w) } else { (sp.page_w, sp.page_h) };
    PageDef {
        width: pt_to_hu_u32(w_pt).max(7200),
        height: pt_to_hu_u32(h_pt).max(7200),
        margin_left: pt_to_hu_u32(sp.margin_left),
        margin_right: pt_to_hu_u32(sp.margin_right),
        margin_top: pt_to_hu_u32(sp.margin_top),
        margin_bottom: pt_to_hu_u32(sp.margin_bottom),
        margin_header: pt_to_hu_u32(sp.header),
        margin_footer: pt_to_hu_u32(sp.footer),
        margin_gutter: pt_to_hu_u32(sp.gutter),
        landscape: sp.landscape,
        ..PageDef::default()
    }
}

fn convert_border_line(b: Option<&Border>) -> BorderLine {
    let Some(b) = b else {
        return BorderLine { line_type: BorderLineType::None, width: 0, color: 0 };
    };
    let line_type = match b.style {
        BorderStyle::None => BorderLineType::None,
        BorderStyle::Dashed => BorderLineType::Dash,
        BorderStyle::Dotted => BorderLineType::Dot,
        BorderStyle::DotDash => BorderLineType::DashDot,
        BorderStyle::Double | BorderStyle::Triple => BorderLineType::Double,
        _ => BorderLineType::Solid,
    };
    if line_type == BorderLineType::None {
        return BorderLine { line_type: BorderLineType::None, width: 0, color: 0 };
    }
    let mm = f64::from(b.width.max(0.1)) * 25.4 / 72.0;
    let width = border_width_index(mm);
    let color = b.color.map(rgb_to_colorref).unwrap_or(0);
    BorderLine { line_type, width, color }
}

fn convert_borders_to_border_fill(borders: Option<&Borders>, shading: Option<Rgb>) -> BorderFill {
    let mut bf = BorderFill::default();
    if let Some(bs) = borders {
        bf.borders = [
            convert_border_line(bs.left.as_ref()),
            convert_border_line(bs.right.as_ref()),
            convert_border_line(bs.top.as_ref()),
            convert_border_line(bs.bottom.as_ref()),
        ];
    } else {
        let none = BorderLine { line_type: BorderLineType::None, width: 0, color: 0 };
        bf.borders = [none; 4];
    }
    if let Some(rgb) = shading {
        bf.fill = Fill {
            fill_type: FillType::Solid,
            solid: Some(SolidFill { background_color: rgb_to_colorref(rgb), pattern_color: 0, pattern_type: -1 }),
            ..Fill::default()
        };
    }
    bf
}

fn borders_has_any_side(b: &Borders) -> bool {
    b.top.is_some() || b.bottom.is_some() || b.left.is_some() || b.right.is_some() || b.between.is_some() || b.inside_v.is_some()
}

fn table_borders_for_cell(tb: &Borders, ri: usize, nrows: usize, first_g: bool, last_g: bool) -> Borders {
    Borders {
        top: if ri == 0 { tb.top } else { tb.between },
        bottom: if ri + 1 == nrows { tb.bottom } else { tb.between },
        left: if first_g { tb.left } else { tb.inside_v },
        right: if last_g { tb.right } else { tb.inside_v },
        between: None,
        inside_v: None,
    }
}

#[derive(Hash, PartialEq, Eq)]
struct CharKey {
    font_en: String,
    font_ea: String,
    size_hu: i32,
    bold: bool,
    italic: bool,
    underline: u8,
    underline_shape: u8,
    underline_color: u32,
    strike: bool,
    text_color: u32,
    shade_color: u32,
    superscript: bool,
    subscript: bool,
    ratio: u8,
    spacing: i8,
}

#[derive(Hash, PartialEq, Eq)]
struct ParaKey {
    alignment: u8,
    margin_left: i32,
    margin_right: i32,
    indent: i32,
    spacing_before: i32,
    spacing_after: i32,
    line_spacing: i32,
    line_spacing_type: u8,
    attr1: u32,
    border_fill_id: u16,
}

#[derive(Hash, PartialEq, Eq)]
struct BorderFillKey {
    borders: [(u8, u8, u32); 4],
    shading: Option<u32>,
}

struct Exporter<'a> {
    src: &'a Document,
    dst_info: &'a mut DocInfo,
    dst_bin_data: &'a mut Vec<BinDataContent>,
    base_section_def: SectionDef,
    counters: Counters,
    font_cache: HashMap<(usize, String), u16>,
    char_cache: HashMap<CharKey, u16>,
    para_cache: HashMap<ParaKey, u16>,
    bf_cache: HashMap<BorderFillKey, u16>,
    media_bin_ids: HashMap<String, u16>,
    next_instance_id: u32,
    default_border_fill_id: u16,
    table_border_fill_id: u16,
}

impl<'a> Exporter<'a> {
    fn new(src: &'a Document, dst: &'a mut HwpDocument) -> Self {
        let base_section_def = dst.sections.first().map(|s| s.section_def.clone()).unwrap_or_default();
        let default_border_fill_id = 1;
        let mut exp = Self {
            src,
            dst_info: &mut dst.doc_info,
            dst_bin_data: &mut dst.bin_data_content,
            base_section_def,
            counters: Counters::default(),
            font_cache: HashMap::new(),
            char_cache: HashMap::new(),
            para_cache: HashMap::new(),
            bf_cache: HashMap::new(),
            media_bin_ids: HashMap::new(),
            next_instance_id: 1,
            default_border_fill_id,
            table_border_fill_id: default_border_fill_id,
        };
        for (slot, faces) in exp.dst_info.font_faces.iter().enumerate() {
            for (idx, f) in faces.iter().enumerate() {
                if let Ok(id) = u16::try_from(idx) {
                    exp.font_cache.entry((slot, f.name.clone())).or_insert(id);
                }
            }
        }
        let default_solid = BorderLine { line_type: BorderLineType::Solid, width: border_width_index(0.12), color: 0 };
        let bf = BorderFill { borders: [default_solid; 4], ..BorderFill::default() };
        exp.table_border_fill_id = exp.register_border_fill(bf);
        exp
    }

    fn alloc_instance_id(&mut self) -> u32 {
        let id = self.next_instance_id;
        self.next_instance_id = self.next_instance_id.saturating_add(1);
        id
    }

    fn ensure_font(&mut self, slot: usize, name: &str) -> u16 {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return 0;
        }
        if let Some(&id) = self.font_cache.get(&(slot, trimmed.to_string())) {
            return id;
        }
        while self.dst_info.font_faces.len() <= slot {
            self.dst_info.font_faces.push(Vec::new());
        }
        let faces = &mut self.dst_info.font_faces[slot];
        let Ok(id) = u16::try_from(faces.len()) else {
            return 0;
        };
        faces.push(Font { name: trimmed.to_string(), alt_type: 1, ..Font::default() });
        self.font_cache.insert((slot, trimmed.to_string()), id);
        id
    }

    fn intern_resolved_char(&mut self, rc: &ResolvedChar) -> u16 {
        let size_hu = pt_to_hu_i32(rc.draw_size()).max(100).clamp(100, 163_800);
        let bold = rc.bold;
        let italic = rc.italic;
        let (underline_type, underline_shape) = match rc.underline {
            Underline::None => (UnderlineType::None, 0u8),
            Underline::Single | Underline::Words | Underline::Thick => (UnderlineType::Bottom, 0),
            Underline::Dash => (UnderlineType::Bottom, 1),
            Underline::Dotted => (UnderlineType::Bottom, 2),
            Underline::DotDash => (UnderlineType::Bottom, 4),
            Underline::DotDotDash => (UnderlineType::Bottom, 5),
            Underline::Double => (UnderlineType::Bottom, 8),
            Underline::Wave => (UnderlineType::Bottom, 12),
            Underline::DoubleWave => (UnderlineType::Bottom, 13),
        };
        let underline_u8 = match underline_type {
            UnderlineType::None => 0,
            UnderlineType::Bottom => 1,
            UnderlineType::Top => 2,
            UnderlineType::Center => 3,
        };
        let underline_color = rc.underline_color.map(rgb_to_colorref).unwrap_or(0);
        let strike = rc.strike || rc.double_strike;
        let text_color = match rc.color {
            TextColor::Rgb(rgb) => rgb_to_colorref(rgb),
            TextColor::Auto => 0,
        };
        let shade_color = rc.highlight.or(rc.shading).map(rgb_to_colorref).unwrap_or(0xFFFF_FFFF);
        let superscript = rc.vert_align == VertAlign::Superscript;
        let subscript = rc.vert_align == VertAlign::Subscript;
        let ratio = rc.scale.round().clamp(50.0, 200.0) as u8;
        let spacing = if rc.size > 0.0 && rc.spacing.is_finite() { (rc.spacing / rc.size * 100.0).round().clamp(-50.0, 50.0) as i8 } else { 0 };

        let font_en = rc.font.trim().to_string();
        let font_ea = rc.font_ea.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or(&font_en).to_string();

        let key = CharKey {
            font_en: font_en.clone(),
            font_ea: font_ea.clone(),
            size_hu,
            bold,
            italic,
            underline: underline_u8,
            underline_shape,
            underline_color,
            strike,
            text_color,
            shade_color,
            superscript,
            subscript,
            ratio,
            spacing,
        };
        if let Some(&id) = self.char_cache.get(&key) {
            return id;
        }

        let font_en_id = self.ensure_font(1, &font_en);
        let font_ea_id = if font_ea.is_empty() { font_en_id } else { self.ensure_font(0, &font_ea) };
        let font_ids = [font_ea_id, font_en_id, font_ea_id, font_ea_id, font_en_id, font_en_id, font_en_id];

        let mut cs = CharShape {
            base_size: if size_hu > 0 { size_hu } else { DEFAULT_FONT_SIZE_HU },
            font_ids,
            ratios: [ratio; 7],
            spacings: [spacing; 7],
            relative_sizes: [100; 7],
            char_offsets: [0; 7],
            bold,
            italic,
            underline_type,
            underline_shape,
            underline_color,
            strike_shape: if strike { 1 } else { 0 },
            strike_color: if strike { text_color } else { 0 },
            text_color,
            shade_color,
            superscript,
            subscript,
            border_fill_id: self.default_border_fill_id,
            ..CharShape::default()
        };
        cs.raw_data = None;

        let Ok(id) = u16::try_from(self.dst_info.char_shapes.len()) else {
            return 0;
        };
        self.dst_info.char_shapes.push(cs);
        self.char_cache.insert(key, id);
        id
    }

    fn intern_resolved_para(&mut self, rp: &ResolvedPara, extra_left_pt: f32, extra_first_pt: f32) -> u16 {
        let alignment = match rp.align {
            Align::Left => Alignment::Left,
            Align::Right => Alignment::Right,
            Align::Center => Alignment::Center,
            Align::Justify => Alignment::Justify,
            Align::Distribute => Alignment::Distribute,
        };
        let alignment_u8 = match alignment {
            Alignment::Justify => 0,
            Alignment::Left => 1,
            Alignment::Right => 2,
            Alignment::Center => 3,
            Alignment::Distribute => 4,
            Alignment::Split => 5,
        };
        let (vis_left, vis_right) = rp.visual_indents();
        let left_pt = if vis_left == 0.0 { extra_left_pt } else { vis_left };
        let first_pt = if rp.indent_first == 0.0 { extra_first_pt } else { rp.indent_first };
        let margin_left = pt_to_para_margin_stored(left_pt.max(0.0));
        let margin_right = pt_to_para_margin_stored(vis_right.max(0.0));
        let indent = pt_to_para_margin_stored(first_pt);
        let spacing_before = pt_to_para_margin_stored(rp.space_before.max(0.0));
        let spacing_after = pt_to_para_margin_stored(rp.space_after.max(0.0));
        let (line_spacing_type, line_spacing) = match rp.line_spacing {
            LineSpacing::Multiple(m) => {
                // Keep exact 1:1 symmetry with `style::convert_line_spacing` (`line_spacing / 100.0`)
                // so repeated Word ↔ HWP round-trips never compound line spacing.
                let pct = (m * 100.0).round().clamp(50.0, 500.0) as i32;
                (LineSpacingType::Percent, pct)
            }
            LineSpacing::Exactly(pt) => (LineSpacingType::Fixed, pt_to_para_margin_stored(pt).max(200)),
            LineSpacing::AtLeast(pt) => (LineSpacingType::Minimum, pt_to_para_margin_stored(pt).max(200)),
        };
        let line_spacing_type_u8 = match line_spacing_type {
            LineSpacingType::Percent => 0,
            LineSpacingType::Fixed => 1,
            LineSpacingType::SpaceOnly => 2,
            LineSpacingType::Minimum => 3,
        };
        let mut attr1 = 0u32;
        if rp.widow_control {
            attr1 |= PARA_ATTR1_WIDOW_ORPHAN;
        }
        if rp.keep_next {
            attr1 |= PARA_ATTR1_KEEP_WITH_NEXT;
        }
        if rp.keep_lines {
            attr1 |= PARA_ATTR1_KEEP_LINES;
        }
        if rp.page_break_before {
            attr1 |= PARA_ATTR1_PAGE_BREAK_BEFORE;
        }

        let border_fill_id = if rp.borders.is_some() || rp.shading.is_some() {
            let bf = convert_borders_to_border_fill(rp.borders.as_ref(), rp.shading);
            self.register_border_fill(bf)
        } else {
            self.default_border_fill_id
        };

        let key = ParaKey {
            alignment: alignment_u8,
            margin_left,
            margin_right,
            indent,
            spacing_before,
            spacing_after,
            line_spacing,
            line_spacing_type: line_spacing_type_u8,
            attr1,
            border_fill_id,
        };
        if let Some(&id) = self.para_cache.get(&key) {
            return id;
        }

        let mut ps = ParaShape {
            attr1,
            alignment,
            margin_left,
            margin_right,
            indent,
            spacing_before,
            spacing_after,
            line_spacing,
            line_spacing_type,
            border_fill_id,
            ..ParaShape::default()
        };
        ps.raw_data = None;

        let Ok(id) = u16::try_from(self.dst_info.para_shapes.len()) else {
            return 0;
        };
        self.dst_info.para_shapes.push(ps);
        self.para_cache.insert(key, id);
        id
    }

    fn register_border_fill(&mut self, bf: BorderFill) -> u16 {
        let key = BorderFillKey {
            borders: [
                (bf.borders[0].line_type as u8, bf.borders[0].width, bf.borders[0].color),
                (bf.borders[1].line_type as u8, bf.borders[1].width, bf.borders[1].color),
                (bf.borders[2].line_type as u8, bf.borders[2].width, bf.borders[2].color),
                (bf.borders[3].line_type as u8, bf.borders[3].width, bf.borders[3].color),
            ],
            shading: bf.fill.solid.as_ref().map(|s| s.background_color),
        };
        if let Some(&id) = self.bf_cache.get(&key) {
            return id;
        }
        // HWP BorderFill IDs are 1-based.
        self.dst_info.border_fills.push(bf);
        let id = u16::try_from(self.dst_info.border_fills.len()).unwrap_or(1);
        self.bf_cache.insert(key, id);
        id
    }

    fn intern_media(&mut self, media_id: &str) -> Option<(u16, String)> {
        let bytes = self.src.media.get(media_id)?;
        if bytes.is_empty() || bytes.len() > MAX_EXPORT_IMAGE_BYTES {
            return None;
        }
        let ext =
            media_id.rsplit_once('.').map(|(_, e)| e.trim().to_ascii_lowercase()).filter(|e| !e.is_empty()).unwrap_or_else(|| "png".to_string());
        if let Some(&bin_id) = self.media_bin_ids.get(media_id) {
            return Some((bin_id, ext));
        }
        let next_id = u16::try_from(self.dst_bin_data.len().saturating_add(1)).ok()?;
        let bytes_vec = bytes.as_ref().clone();
        self.dst_info.bin_data_list.push(BinData {
            raw_data: None,
            attr: 0x0101, // EMBEDDING + Success
            data_type: BinDataType::Embedding,
            compression: BinDataCompression::Default,
            status: BinDataStatus::Success,
            abs_path: None,
            rel_path: None,
            storage_id: next_id,
            extension: Some(ext.clone()),
        });
        self.dst_bin_data.push(BinDataContent { id: next_id, data: BinDataBytes::from(bytes_vec), extension: ext.clone() });
        self.media_bin_ids.insert(media_id.to_string(), next_id);
        Some((next_id, ext))
    }

    fn build_sections(&mut self) -> Vec<Section> {
        let mut sections: Vec<Section> = Vec::new();
        let mut cur_blocks: Vec<&Block> = Vec::new();

        for block in &self.src.body {
            cur_blocks.push(block.as_ref());
            if let Block::Para(p) = block.as_ref()
                && let Some(sp) = p.section.as_ref()
            {
                let sec = self.build_section(&cur_blocks, sp.as_ref());
                sections.push(sec);
                cur_blocks.clear();
                self.counters.section_break(&self.src.numbering);
            }
        }

        if !cur_blocks.is_empty() || sections.is_empty() {
            let sec = self.build_section(&cur_blocks, &self.src.last_section);
            sections.push(sec);
        }

        sections
    }

    fn convert_part_blocks(&mut self, part_id: u32) -> Option<Vec<HwpParagraph>> {
        let part = self.src.parts.get(&part_id)?;
        let mut paras: Vec<HwpParagraph> = Vec::new();
        for block in &part.blocks {
            match block.as_ref() {
                Block::Para(p) => paras.push(self.convert_paragraph_in(p, None, None)),
                Block::Table(tbl) => paras.push(self.wrap_table_in_paragraph(tbl, 0)),
            }
        }
        let has_content = paras.iter().any(|p| !p.text.is_empty() || !p.controls.is_empty());
        has_content.then_some(paras)
    }

    fn build_section(&mut self, blocks: &[&Block], sp: &SectionProps) -> Section {
        let mut section_def = self.base_section_def.clone();
        section_def.page_def = convert_section_props_to_page_def(sp);

        let mut paragraphs: Vec<HwpParagraph> = Vec::new();
        for block in blocks {
            match block {
                Block::Para(p) => {
                    let hp = self.convert_paragraph_in(p, None, None);
                    paragraphs.push(hp);
                }
                Block::Table(tbl) => {
                    let hp = self.wrap_table_in_paragraph(tbl, 0);
                    paragraphs.push(hp);
                }
            }
        }
        if paragraphs.is_empty() {
            paragraphs.push(HwpParagraph::default());
        }

        // Attach section header / footer controls to the first paragraph when present.
        let mut hf_controls: Vec<Control> = Vec::new();
        if let Some(hid) = sp.headers.default
            && let Some(hp) = self.convert_part_blocks(hid)
        {
            hf_controls.push(Control::Header(Box::new(Header { apply_to: HeaderFooterApply::Both, paragraphs: hp, ..Header::default() })));
        }
        if let Some(fid) = sp.footers.default
            && let Some(fp) = self.convert_part_blocks(fid)
        {
            hf_controls.push(Control::Footer(Box::new(Footer { apply_to: HeaderFooterApply::Both, paragraphs: fp, ..Footer::default() })));
        }
        if !hf_controls.is_empty()
            && let Some(first) = paragraphs.first_mut()
        {
            attach_header_footer_controls(first, hf_controls);
        }

        Section { section_def, paragraphs, trailing_lists: None, raw_stream: None, raw_provenance: None }
    }

    fn convert_paragraph_in(&mut self, para: &Paragraph, table_para: Option<&ParaProps>, table_chr: Option<&CharProps>) -> HwpParagraph {
        let mut rp = self.src.styles.resolve_para_in(&para.props, table_para);
        let para_style = para.props.style.as_deref();

        // Resolve list bullet/numbering label when present.
        let list_prefix = rp.numbering.filter(|nr| nr.num != 0).and_then(|nr| self.counters.next_label(&self.src.numbering, nr.num, nr.level));

        let (extra_left_pt, extra_first_pt) = match &list_prefix {
            Some((_, lvl)) => (lvl.indent, -lvl.hanging),
            None => (0.0, 0.0),
        };

        // Ensure character-unit indents use the paragraph mark's actual resolved size.
        let mark_rc = self.src.styles.resolve_char_in(para_style, table_chr, &para.mark);
        if rp.indent_chars.iter().any(|c| *c != 0.0) {
            rp.set_char_unit(mark_rc.size);
        }

        let para_shape_id = self.intern_resolved_para(&rp, extra_left_pt, extra_first_pt);
        let default_cs_id = self.intern_resolved_char(&mark_rc);
        let column_type = if rp.page_break_before { ColumnBreakType::Page } else { ColumnBreakType::None };

        let mut out_text = String::new();
        let mut char_offsets: Vec<u32> = Vec::new();
        let mut char_shapes: Vec<CharShapeRef> = Vec::new();
        let mut controls: Vec<Control> = Vec::new();
        let mut utf16_pos: u32 = 0;
        let mut last_cs: Option<u16> = None;

        // Emit list bullet/number prefix if non-empty.
        if let Some((label, lvl)) = list_prefix
            && !label.is_empty()
        {
            let lbl_rc = self.src.styles.resolve_char_in(para_style, table_chr, &lvl.chr);
            let lbl_cs = self.intern_resolved_char(&lbl_rc);
            char_shapes.push(CharShapeRef { start_pos: utf16_pos, char_shape_id: u32::from(lbl_cs) });
            last_cs = Some(lbl_cs);
            for ch in label.chars().chain(std::iter::once(' ')) {
                out_text.push(ch);
                char_offsets.push(utf16_pos);
                utf16_pos = utf16_pos.saturating_add(ch.len_utf16() as u32);
            }
        }

        let mut run_ranges: Vec<(usize, usize, u16)> = Vec::new();
        let mut byte_cursor = 0usize;
        for run in &para.runs {
            let end = byte_cursor.saturating_add(run.len);
            let rc = self.src.styles.resolve_char_in(para_style, table_chr, &run.props);
            let cs_id = self.intern_resolved_char(&rc);
            run_ranges.push((byte_cursor, end, cs_id));
            byte_cursor = end;
        }
        let cs_at = |byte_off: usize| -> u16 {
            run_ranges.iter().find(|&&(s, e, _)| byte_off >= s && byte_off < e).map(|&(_, _, id)| id).unwrap_or(default_cs_id)
        };

        let mut obj_idx = 0usize;

        for (byte_off, ch) in para.text.char_indices() {
            let cs = cs_at(byte_off);
            if last_cs != Some(cs) {
                char_shapes.push(CharShapeRef { start_pos: utf16_pos, char_shape_id: u32::from(cs) });
                last_cs = Some(cs);
            }

            if ch == OBJ {
                let maybe_obj = para.objects.get(obj_idx);
                obj_idx = obj_idx.saturating_add(1);
                if let Some(InlineObject::Image { media, w, h, .. }) = maybe_obj
                    && let Some(pic) = self.build_picture(media, *w, *h)
                {
                    out_text.push(char::from_u32(CTRL_CHAR_GSO).unwrap_or('\u{000B}'));
                    char_offsets.push(utf16_pos);
                    utf16_pos = utf16_pos.saturating_add(8);
                    controls.push(Control::Picture(Box::new(pic)));
                }
                continue;
            }

            if ch == LINE_BREAK {
                out_text.push('\n');
                char_offsets.push(utf16_pos);
                utf16_pos = utf16_pos.saturating_add(1);
                continue;
            }

            out_text.push(ch);
            char_offsets.push(utf16_pos);
            utf16_pos = utf16_pos.saturating_add(ch.len_utf16() as u32);
        }

        if char_shapes.is_empty() {
            char_shapes.push(CharShapeRef { start_pos: 0, char_shape_id: u32::from(default_cs_id) });
        }

        HwpParagraph {
            char_count: utf16_pos.saturating_add(1),
            control_mask: 0,
            para_shape_id,
            style_id: 0,
            column_type,
            raw_break_type: 0,
            page_break_synthesized: false,
            text: out_text,
            char_offsets,
            char_shapes,
            controls,
            ..HwpParagraph::default()
        }
    }

    fn build_picture(&mut self, media_id: &str, w_pt: f32, h_pt: f32) -> Option<Picture> {
        let (bin_id, _ext) = self.intern_media(media_id)?;
        let width_hu = pt_to_hu_u32(w_pt).max(100);
        let height_hu = pt_to_hu_u32(h_pt).max(100);
        let px_w = (w_pt * 96.0 / 72.0).round().max(1.0) as u32;
        let px_h = (h_pt * 96.0 / 72.0).round().max(1.0) as u32;
        let img_dim = (px_w.saturating_mul(75), px_h.saturating_mul(75));
        let common = CommonObjAttr {
            width: width_hu,
            height: height_hu,
            treat_as_char: true,
            text_wrap: TextWrap::TopAndBottom,
            text_flow: TextFlow::BothSides,
            horz_rel_to: HorzRelTo::Para,
            vert_rel_to: VertRelTo::Para,
            instance_id: self.alloc_instance_id(),
            ..CommonObjAttr::default()
        };
        let mut pic = Picture {
            common,
            shape_attr: ShapeComponentAttr {
                original_width: width_hu,
                original_height: height_hu,
                current_width: width_hu,
                current_height: height_hu,
                local_file_version: 1,
                render_sx: 1.0,
                render_sy: 1.0,
                ..ShapeComponentAttr::default()
            },
            img_dim,
            instance_id: self.alloc_instance_id(),
            ..Picture::default()
        };
        pic.image_attr.bin_data_id = bin_id;
        pic.crop.right = img_dim.0 as i32;
        pic.crop.bottom = img_dim.1 as i32;
        pic.border_x = [0, 0, width_hu as i32, 0];
        pic.border_y = [width_hu as i32, height_hu as i32, 0, height_hu as i32];
        Some(pic)
    }

    fn wrap_table_in_paragraph(&mut self, tbl: &Table, depth: usize) -> HwpParagraph {
        let default_rc = self.src.styles.resolve_char(None, &CharProps::default());
        let default_cs_id = self.intern_resolved_char(&default_rc);
        let hwp_table = self.convert_table(tbl, depth);
        HwpParagraph {
            char_count: 9,
            control_mask: 0,
            para_shape_id: 0,
            style_id: 0,
            text: char::from_u32(CTRL_CHAR_TBL).unwrap_or('\u{000B}').to_string(),
            char_offsets: vec![0],
            char_shapes: vec![CharShapeRef { start_pos: 0, char_shape_id: u32::from(default_cs_id) }],
            controls: vec![Control::Table(Box::new(hwp_table))],
            ..HwpParagraph::default()
        }
    }

    fn convert_table(&mut self, tbl: &Table, depth: usize) -> HwpTable {
        let row_count = tbl.rows.len();
        let col_count = tbl
            .grid
            .len()
            .max(tbl.cols())
            .max(tbl.rows.iter().map(|r| r.cells.iter().map(|c| c.props.span.max(1) as usize).sum::<usize>()).max().unwrap_or(1));

        let table_style: Option<TableStyleProps> = tbl.props.style.as_deref().and_then(|id| self.src.styles.table_style(id));
        let row_band_size = table_style.as_ref().and_then(|ts| ts.parts.band_size).unwrap_or(0);
        let col_band_size = table_style.as_ref().and_then(|ts| ts.parts.col_band_size).unwrap_or(0);
        let has_styled_borders = table_style.as_ref().is_some_and(|ts| {
            ts.parts.borders.as_ref().is_some_and(borders_has_any_side)
                || ts.parts.header_borders.as_ref().is_some_and(borders_has_any_side)
                || ts.parts.band_borders.as_ref().is_some_and(borders_has_any_side)
                || ts.parts.total_borders.as_ref().is_some_and(borders_has_any_side)
        }) || tbl.props.borders.as_ref().is_some_and(borders_has_any_side);

        let mut col_widths: Vec<u32> = Vec::with_capacity(col_count);
        for i in 0..col_count {
            let w_pt = tbl.grid.get(i).copied().unwrap_or(72.0);
            col_widths.push(pt_to_hu_u32(w_pt).max(500));
        }

        let mut cell_grid: Vec<Option<usize>> = vec![None; row_count.saturating_mul(col_count)];
        let mut cells: Vec<HwpCell> = Vec::new();
        let mut row_sizes: Vec<i16> = Vec::with_capacity(row_count);
        let mut total_height: u32 = 0;
        let vmerge_spans = compute_vmerge_spans(tbl);

        for (r, row) in tbl.rows.iter().enumerate() {
            let row_h_hu = match (row.props.height, row.props.height_rule) {
                (Some(h), HeightRule::Exact | HeightRule::AtLeast) => pt_to_hu_u32(h).max(300),
                (Some(h), _) => pt_to_hu_u32(h).max(300),
                (None, _) => 1500,
            };
            total_height = total_height.saturating_add(row_h_hu);
            let mut cells_in_row: i16 = 0;
            let mut c_cursor = 0usize;

            for cell in &row.cells {
                let c_span = (cell.props.span.max(1) as usize).min(col_count.saturating_sub(c_cursor).max(1));
                if cell.props.vmerge == VMerge::Continue {
                    c_cursor = c_cursor.saturating_add(c_span);
                    continue;
                }
                let r_span = vmerge_spans.get(&(r, c_cursor)).copied().unwrap_or(1).min((row_count.saturating_sub(r)) as u16).max(1);
                let cell_w: u32 = col_widths.get(c_cursor..c_cursor.saturating_add(c_span)).map(|s| s.iter().copied().sum()).unwrap_or(7200).max(500);

                // Resolve conditional table style parts for this cell.
                let first_g = c_cursor == 0;
                let last_g = c_cursor.saturating_add(c_span) >= col_count;
                let mut cell_chr = CharProps::default();
                let mut cell_para = ParaProps::default();
                let mut style_fill: Option<Rgb> = None;
                let mut style_valign: Option<VAlign> = None;
                let mut part_border_list: Vec<(TablePart, Borders)> = Vec::new();

                if let Some(ts) = &table_style {
                    cell_chr.overlay(&ts.chr);
                    cell_para.overlay(&ts.para);
                    let parts = PartSet::of_cell(&tbl.props.look, (row_band_size, col_band_size), (r, row_count), (c_cursor, c_span, col_count));
                    for part in parts.iter() {
                        let pf = ts.parts.part(part);
                        cell_chr.overlay(&pf.chr);
                        if let Some(align) = pf.align {
                            cell_para.align = Some(align);
                        }
                        if let Some(fill) = pf.fill {
                            style_fill = Some(fill);
                        }
                        if let Some(va) = pf.v_align {
                            style_valign = Some(va);
                        }
                        if let Some(b) = pf.borders {
                            part_border_list.push((part, b));
                        }
                    }
                }

                let resolved_shading = cell.props.shading.or(style_fill).or(tbl.props.shading);
                let bf_id = if has_styled_borders || cell.props.borders.is_some() || resolved_shading.is_some() {
                    let mut eff_borders = part_borders(&part_border_list, (r, row_count), (first_g, last_g));
                    if let Some(tb) = tbl.props.borders.as_ref() {
                        let mapped = table_borders_for_cell(tb, r, row_count, first_g, last_g);
                        eff_borders.overlay(&mapped);
                    }
                    if let Some(cb) = cell.props.borders.as_ref() {
                        eff_borders.overlay(cb);
                    }
                    let bf = convert_borders_to_border_fill(Some(&eff_borders), resolved_shading);
                    self.register_border_fill(bf)
                } else {
                    self.table_border_fill_id
                };

                // Cell margins: cell direct > table direct > table style > default.
                // Note: CellProps::margins is [top, right, bottom, left], TableStyleParts::cell_margins is [top, left, bottom, right].
                let padding = if let Some([top, right, bottom, left]) = cell.props.margins {
                    Padding { left: pt_to_hu_i16(left), right: pt_to_hu_i16(right), top: pt_to_hu_i16(top), bottom: pt_to_hu_i16(bottom) }
                } else if let Some([top, right, bottom, left]) = tbl.props.cell_margins {
                    Padding { left: pt_to_hu_i16(left), right: pt_to_hu_i16(right), top: pt_to_hu_i16(top), bottom: pt_to_hu_i16(bottom) }
                } else if let Some([top, left, bottom, right]) = table_style.as_ref().and_then(|ts| ts.parts.cell_margins) {
                    Padding { left: pt_to_hu_i16(left), right: pt_to_hu_i16(right), top: pt_to_hu_i16(top), bottom: pt_to_hu_i16(bottom) }
                } else {
                    Padding { left: 540, right: 540, top: 280, bottom: 280 }
                };

                let mut cell_paras: Vec<HwpParagraph> = Vec::new();
                for block in &cell.blocks {
                    match block.as_ref() {
                        Block::Para(p) => cell_paras.push(self.convert_paragraph_in(p, Some(&cell_para), Some(&cell_chr))),
                        Block::Table(nested) if depth < MAX_TABLE_DEPTH => {
                            cell_paras.push(self.wrap_table_in_paragraph(nested, depth + 1));
                        }
                        _ => {}
                    }
                }
                if cell_paras.is_empty() {
                    cell_paras.push(HwpParagraph::default());
                }

                let cell_idx = cells.len();
                for dr in 0..usize::from(r_span) {
                    for dc in 0..c_span {
                        let rr = r.saturating_add(dr);
                        let cc = c_cursor.saturating_add(dc);
                        if rr < row_count && cc < col_count {
                            cell_grid[rr * col_count + cc] = Some(cell_idx);
                        }
                    }
                }

                let vertical_align = match cell.props.valign.or(style_valign) {
                    Some(VAlign::Center) => VerticalAlign::Center,
                    Some(VAlign::Bottom) => VerticalAlign::Bottom,
                    _ => VerticalAlign::Top,
                };

                cells.push(HwpCell {
                    col: c_cursor as u16,
                    row: r as u16,
                    col_span: c_span as u16,
                    row_span: r_span,
                    width: cell_w,
                    height: row_h_hu.saturating_mul(u32::from(r_span)),
                    padding,
                    border_fill_id: bf_id,
                    paragraphs: cell_paras,
                    vertical_align,
                    ..HwpCell::default()
                });
                cells_in_row = cells_in_row.saturating_add(1);
                c_cursor = c_cursor.saturating_add(c_span);
            }
            row_sizes.push(cells_in_row);
        }

        let total_width: u32 = col_widths.iter().copied().sum::<u32>().max(500);
        let common = CommonObjAttr {
            width: total_width,
            height: total_height.max(500),
            treat_as_char: true,
            text_wrap: TextWrap::TopAndBottom,
            text_flow: TextFlow::BothSides,
            horz_rel_to: HorzRelTo::Para,
            vert_rel_to: VertRelTo::Para,
            instance_id: self.alloc_instance_id(),
            ..CommonObjAttr::default()
        };

        HwpTable {
            row_count: row_count as u16,
            col_count: col_count as u16,
            row_sizes,
            border_fill_id: if has_styled_borders { self.default_border_fill_id } else { self.table_border_fill_id },
            cells,
            cell_grid,
            page_break: TablePageBreak::CellBreak,
            repeat_header: tbl.rows.first().is_some_and(|r| r.props.header),
            common,
            ..HwpTable::default()
        }
    }
}

fn compute_vmerge_spans(tbl: &Table) -> HashMap<(usize, usize), u16> {
    let row_count = tbl.rows.len();
    let mut spans: HashMap<(usize, usize), u16> = HashMap::new();
    for r in 0..row_count {
        let mut c_cursor = 0usize;
        for cell in &tbl.rows[r].cells {
            let c_span = cell.props.span.max(1) as usize;
            if cell.props.vmerge == VMerge::Restart {
                let mut span = 1u16;
                for nr in (r + 1)..row_count {
                    let mut nc_cursor = 0usize;
                    let mut found = false;
                    for ncell in &tbl.rows[nr].cells {
                        let nc_span = ncell.props.span.max(1) as usize;
                        if nc_cursor == c_cursor && ncell.props.vmerge == VMerge::Continue {
                            span = span.saturating_add(1);
                            found = true;
                            break;
                        }
                        nc_cursor = nc_cursor.saturating_add(nc_span);
                    }
                    if !found {
                        break;
                    }
                }
                spans.insert((r, c_cursor), span);
            }
            c_cursor = c_cursor.saturating_add(c_span);
        }
    }
    spans
}

fn attach_header_footer_controls(para: &mut HwpParagraph, new_controls: Vec<Control>) {
    let shift = (new_controls.len() as u32).saturating_mul(8);
    if shift == 0 {
        return;
    }
    para.controls.extend(new_controls);
    para.align_ctrl_data_records();
    para.char_count = para.char_count.saturating_add(shift);
}
