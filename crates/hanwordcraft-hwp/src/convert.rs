//! Structural conversion from `rhwp::model::document::Document` to `wordcraft_doc::Document`.

use std::collections::HashMap;
use std::sync::Arc;

use rhwp::model::bin_data::BinDataContent;
use rhwp::model::control::Control;
use rhwp::model::document::Document as HwpDocument;
use rhwp::model::image::Picture;
use rhwp::model::paragraph::{ColumnBreakType, Paragraph as HwpParagraph};
use rhwp::model::shape::{HorzAlign, HorzRelTo, ShapeObject, SizeCriterion, TextFlow, TextWrap, VertAlign, VertRelTo};
use rhwp::model::table::{Cell as HwpCell, Table as HwpTable, VerticalAlign};
use wordcraft_doc::para::{Anchor, Float, FloatAlign, LINE_BREAK, OBJ, Wrap, WrapText};
use wordcraft_doc::props::{Borders, CellProps, CharProps, HeightRule, ParaProps, RowProps, TableProps, VAlign, VMerge};
use wordcraft_doc::table::{Cell, MAX_COLS, MAX_ROWS, MAX_TABLE_DEPTH, Row, Table};
use wordcraft_doc::{Block, Blocks, Document, InlineObject, MissingPicture, MissingPictureReason, Paragraph, Run, para_block};

use crate::style::{convert_border_fill, convert_char_shape, convert_page_def, convert_para_shape};
use crate::units::{hwpunit_to_pt, hwpunit_u32_to_pt, para_margin_char_unit_hu};

const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;
const SUPPORTED_IMAGE_EXTS: &[&str] = &["png", "jpg", "jpeg", "gif", "bmp", "tif", "tiff", "webp", "wmf", "emf"];

/// Convert a parsed `rhwp` document into a `wordcraft_doc::Document`.
pub(crate) fn convert_document(rhwp_doc: &HwpDocument) -> Document {
    let char_unit_hu = para_margin_char_unit_hu(&rhwp_doc.doc_info);
    let mut conv = Converter { rhwp_doc, doc: Document::new(), char_unit_hu, media_by_bin_id: HashMap::new(), table_depth: 0 };
    conv.convert_all();
    conv.doc.ensure_nonempty();
    conv.doc.normalize_runs();
    conv.doc
}

struct Converter<'a> {
    rhwp_doc: &'a HwpDocument,
    doc: Document,
    char_unit_hu: f64,
    media_by_bin_id: HashMap<u16, String>,
    table_depth: usize,
}

impl<'a> Converter<'a> {
    fn convert_all(&mut self) {
        let mut body: Blocks = Vec::new();
        let sections = &self.rhwp_doc.sections;
        if sections.is_empty() {
            self.doc.body = vec![para_block(Paragraph::new())];
            return;
        }

        for (idx, section) in sections.iter().enumerate() {
            let mut section_blocks: Blocks = Vec::new();
            for para in &section.paragraphs {
                self.convert_paragraph_into(para, &mut section_blocks);
            }
            let section_props = convert_page_def(&section.section_def.page_def);
            let is_last = idx + 1 == sections.len();
            if is_last {
                self.doc.last_section = section_props;
            } else {
                attach_section_break(&mut section_blocks, section_props);
            }
            body.extend(section_blocks);
        }

        self.doc.body = body;
    }

    fn convert_paragraph_into(&mut self, hwp_para: &HwpParagraph, out: &mut Blocks) {
        let mut props = self
            .rhwp_doc
            .doc_info
            .para_shapes
            .get(usize::from(hwp_para.para_shape_id))
            .map(|ps| convert_para_shape(&self.rhwp_doc.doc_info, ps, self.char_unit_hu))
            .unwrap_or_default();

        if hwp_para.column_type == ColumnBreakType::Page && !hwp_para.page_break_synthesized {
            props.page_break_before = Some(true);
        }

        let mut para = self.build_text_paragraph(hwp_para, props);
        let mut tables = Vec::new();

        for control in &hwp_para.controls {
            match control {
                Control::Picture(pic) => self.append_picture(&mut para, pic),
                Control::Shape(shape) => self.append_shape_pictures(&mut para, shape, 0),
                Control::Table(tbl) => {
                    if let Some(table) = self.convert_table(tbl) {
                        tables.push(table);
                    }
                }
                Control::SectionDef(_) | Control::ColumnDef(_) => {}
                other => log_ignored_control(other),
            }
        }

        if tables.is_empty() {
            out.push(para_block(para));
            return;
        }

        if !para.text.is_empty() || !para.objects.is_empty() || para.props.page_break_before == Some(true) {
            out.push(para_block(para));
        }
        for table in tables {
            out.push(Arc::new(Block::Table(table)));
        }
    }

    fn build_text_paragraph(&self, hwp_para: &HwpParagraph, props: ParaProps) -> Paragraph {
        let mut para = Paragraph::new();
        para.props = props;

        let default_cs_id = hwp_para.char_shapes.first().map_or(0, |r| r.char_shape_id);
        para.mark = self.char_props_for_id(default_cs_id);

        let mut current_props: Option<CharProps> = None;
        let mut current_len = 0usize;

        for (char_idx, ch) in hwp_para.text.chars().enumerate() {
            let Some(out_ch) = sanitize_char(ch) else {
                continue;
            };
            let utf16_pos = hwp_para.char_offsets.get(char_idx).copied().unwrap_or(char_idx as u32);
            let cs_id = char_shape_at(&hwp_para.char_shapes, utf16_pos, default_cs_id);
            let char_props = self.char_props_for_id(cs_id);

            para.text.push(out_ch);
            let byte_len = out_ch.len_utf8();

            match &current_props {
                Some(prev) if *prev == char_props => {
                    current_len += byte_len;
                }
                Some(prev) => {
                    para.runs.push(Run { len: current_len, props: prev.clone() });
                    current_props = Some(char_props);
                    current_len = byte_len;
                }
                None => {
                    current_props = Some(char_props);
                    current_len = byte_len;
                }
            }
        }

        if let Some(last_props) = current_props
            && current_len > 0
        {
            para.runs.push(Run { len: current_len, props: last_props });
        }

        para
    }

    fn char_props_for_id(&self, char_shape_id: u32) -> CharProps {
        self.rhwp_doc.doc_info.char_shapes.get(char_shape_id as usize).map(|cs| convert_char_shape(&self.rhwp_doc.doc_info, cs)).unwrap_or_default()
    }

    fn append_shape_pictures(&mut self, para: &mut Paragraph, shape: &ShapeObject, depth: usize) {
        if depth >= 16 {
            return;
        }
        match shape {
            ShapeObject::Picture(pic) => self.append_picture(para, pic),
            ShapeObject::Group(group) => {
                for child in &group.children {
                    self.append_shape_pictures(para, child, depth + 1);
                }
            }
            _ => log::debug!("hwp import: ignoring unsupported shape object"),
        }
    }

    fn append_picture(&mut self, para: &mut Paragraph, pic: &Picture) {
        let Some(media) = self.resolve_picture_media(pic) else {
            return;
        };
        let (w, h) = picture_display_size_pt(pic);
        let crop = picture_crop_fractions(pic);
        let float = picture_float(pic);

        let obj = InlineObject::Image { media, w, h, alt: pic.common.description.clone(), float, crop, fx: Default::default(), ole: None };
        para.text.push(OBJ);
        para.runs.push(Run { len: OBJ.len_utf8(), props: para.mark.clone() });
        para.objects.push(obj);
    }

    fn resolve_picture_media(&mut self, pic: &Picture) -> Option<String> {
        let bin_id = pic.image_attr.bin_data_id;
        if bin_id == 0 {
            if let Some(ext_path) = pic.image_attr.external_path.as_deref() {
                log::warn!("hwp import: external linked picture skipped: {ext_path}");
                self.record_missing_picture(ext_path.to_string(), MissingPictureReason::LinkOnly);
            }
            return None;
        }
        if let Some(existing) = self.media_by_bin_id.get(&bin_id) {
            return Some(existing.clone());
        }
        let Some(content) = find_bin_data_content(&self.rhwp_doc.bin_data_content, bin_id) else {
            log::warn!("hwp import: missing BinData entry id={bin_id}");
            self.record_missing_picture(format!("BinData/{bin_id}"), MissingPictureReason::MissingPart);
            return None;
        };
        let Some(bytes) = content.data.load_limited(MAX_IMAGE_BYTES) else {
            log::warn!("hwp import: BinData id={bin_id} exceeded {MAX_IMAGE_BYTES} byte limit or failed to decompress");
            self.record_missing_picture(format!("BinData/{bin_id}"), MissingPictureReason::Undecodable);
            return None;
        };
        if bytes.is_empty() {
            return None;
        }
        let Some(ext) = normalize_image_ext(&content.extension, &bytes) else {
            log::warn!("hwp import: unsupported image format `{}` for BinData id={bin_id}", content.extension);
            self.record_missing_picture(format!("BinData/{bin_id}.{}", content.extension), MissingPictureReason::UnsupportedFormat);
            return None;
        };
        let key = self.doc.add_media(bytes, ext);
        self.media_by_bin_id.insert(bin_id, key.clone());
        Some(key)
    }

    fn record_missing_picture(&mut self, part: String, reason: MissingPictureReason) {
        self.doc.missing_pictures.push(MissingPicture { part, story: String::new(), reason });
    }

    fn convert_table(&mut self, hwp_table: &HwpTable) -> Option<Table> {
        if self.table_depth >= MAX_TABLE_DEPTH {
            log::warn!("hwp import: skipping nested table beyond MAX_TABLE_DEPTH ({MAX_TABLE_DEPTH})");
            return None;
        }
        let row_count = usize::from(hwp_table.row_count);
        let col_count = usize::from(hwp_table.col_count);
        if row_count == 0 || col_count == 0 {
            return None;
        }
        if row_count > MAX_ROWS || col_count > MAX_COLS {
            log::warn!("hwp import: clamping oversized table ({row_count}x{col_count})");
        }
        let row_count = row_count.min(MAX_ROWS);
        let col_count = col_count.min(MAX_COLS);

        let anchor_map = build_anchor_map(hwp_table, row_count, col_count);
        let grid = compute_table_grid(hwp_table, &anchor_map, row_count, col_count);

        self.table_depth += 1;
        let rows = self.build_table_rows(hwp_table, &anchor_map, row_count, col_count);
        self.table_depth -= 1;

        let (borders, shading) = convert_border_fill(&self.rhwp_doc.doc_info, hwp_table.border_fill_id);
        let total_w: f32 = grid.iter().sum();

        Some(Table {
            props: TableProps { width: (total_w > 0.0).then_some(total_w), borders, shading, fixed: true, ..Default::default() },
            grid,
            rows,
            ..Default::default()
        })
    }

    fn build_table_rows(&mut self, hwp_table: &HwpTable, anchor_map: &[Option<usize>], row_count: usize, col_count: usize) -> Vec<Row> {
        let mut rows = Vec::with_capacity(row_count);
        let mut vmerge_rem = vec![0usize; col_count];
        let mut vmerge_span = vec![1usize; col_count];

        for r in 0..row_count {
            let mut cells = Vec::new();
            let mut row_has_header = false;
            let mut row_min_height = 0.0f32;
            let mut c = 0usize;

            while c < col_count {
                if vmerge_rem[c] > 0 {
                    let span = vmerge_span[c].clamp(1, col_count - c);
                    cells.push(Cell {
                        props: CellProps { span: span as u32, vmerge: VMerge::Continue, ..Default::default() },
                        blocks: vec![para_block(Paragraph::new())],
                        ..Default::default()
                    });
                    for rem in vmerge_rem.iter_mut().skip(c).take(span) {
                        *rem = rem.saturating_sub(1);
                    }
                    c += span;
                    continue;
                }

                let cell_idx = anchor_map.get(r * col_count + c).copied().flatten();
                if let Some(hwp_cell) = cell_idx.and_then(|idx| hwp_table.cells.get(idx)) {
                    let span = usize::from(hwp_cell.col_span).clamp(1, col_count - c);
                    let rspan = usize::from(hwp_cell.row_span).clamp(1, row_count - r);
                    row_has_header |= hwp_cell.is_header;
                    if rspan == 1 && hwp_cell.height > 0 {
                        row_min_height = row_min_height.max(hwpunit_u32_to_pt(hwp_cell.height));
                    }

                    let converted = self.convert_table_cell(hwp_table, hwp_cell, span, rspan);
                    cells.push(converted);

                    if rspan > 1 {
                        for col_idx in c..c + span {
                            vmerge_rem[col_idx] = rspan - 1;
                            vmerge_span[col_idx] = if col_idx == c { span } else { 1 };
                        }
                    }
                    c += span;
                } else {
                    cells.push(Cell::empty());
                    c += 1;
                }
            }

            rows.push(Row {
                props: RowProps {
                    height: (row_min_height > 0.0).then_some(row_min_height),
                    height_rule: if row_min_height > 0.0 { HeightRule::AtLeast } else { HeightRule::Auto },
                    header: hwp_table.repeat_header && row_has_header,
                    ..Default::default()
                },
                cells,
                ..Default::default()
            });
        }

        rows
    }

    fn convert_table_cell(&mut self, hwp_table: &HwpTable, hwp_cell: &HwpCell, span: usize, row_span: usize) -> Cell {
        let mut blocks: Blocks = Vec::new();
        for p in &hwp_cell.paragraphs {
            self.convert_paragraph_into(p, &mut blocks);
        }
        if blocks.is_empty() || matches!(blocks.last().map(|b| &**b), Some(Block::Table(_))) {
            blocks.push(para_block(Paragraph::new()));
        }

        let (borders, shading) = convert_border_fill(&self.rhwp_doc.doc_info, hwp_cell.border_fill_id);
        let pad = if hwp_cell.apply_inner_margin { &hwp_cell.padding } else { &hwp_table.padding };
        let margins = Some([
            hwpunit_u32_to_pt(u32::try_from(pad.top.max(0)).unwrap_or(0)),
            hwpunit_u32_to_pt(u32::try_from(pad.left.max(0)).unwrap_or(0)),
            hwpunit_u32_to_pt(u32::try_from(pad.bottom.max(0)).unwrap_or(0)),
            hwpunit_u32_to_pt(u32::try_from(pad.right.max(0)).unwrap_or(0)),
        ]);

        let valign = Some(match hwp_cell.vertical_align {
            VerticalAlign::Top => VAlign::Top,
            VerticalAlign::Center => VAlign::Center,
            VerticalAlign::Bottom => VAlign::Bottom,
        });

        Cell {
            props: CellProps {
                width: (hwp_cell.width > 0).then(|| hwpunit_u32_to_pt(hwp_cell.width)),
                span: span as u32,
                vmerge: if row_span > 1 { VMerge::Restart } else { VMerge::None },
                shading,
                borders: borders.or_else(|| Some(Borders::default())),
                valign,
                margins,
                ..Default::default()
            },
            blocks,
            ..Default::default()
        }
    }
}

fn attach_section_break(section_blocks: &mut Blocks, section_props: wordcraft_doc::SectionProps) {
    if let Some(last) = section_blocks.last_mut()
        && let Block::Para(p) = Arc::make_mut(last)
    {
        p.section = Some(Box::new(section_props));
        return;
    }
    let mut p = Paragraph::new();
    p.section = Some(Box::new(section_props));
    section_blocks.push(para_block(p));
}

fn char_shape_at(shapes: &[rhwp::model::paragraph::CharShapeRef], utf16_pos: u32, default_id: u32) -> u32 {
    let mut active = default_id;
    for csr in shapes {
        if csr.start_pos <= utf16_pos {
            active = csr.char_shape_id;
        } else {
            break;
        }
    }
    active
}

fn sanitize_char(ch: char) -> Option<char> {
    match ch {
        // Never emit raw U+FFFC so `Paragraph::objects` alignment cannot break.
        '\u{FFFC}' | '\0' => None,
        '\r' => None,
        '\n' => Some(LINE_BREAK),
        '\t' => Some('\t'),
        c if (c as u32) < 0x20 => None,
        c => Some(c),
    }
}

fn normalize_image_ext(declared: &str, bytes: &[u8]) -> Option<&'static str> {
    if let Some(sniffed) = sniff_image_ext(bytes) {
        return Some(sniffed);
    }
    let lower = declared.trim().trim_start_matches('.').to_ascii_lowercase();
    SUPPORTED_IMAGE_EXTS.iter().find(|&&e| e == lower).copied()
}

/// Resolve HWP `bin_data_id` by 1-based record position first, falling back to storage ID.
///
/// Mirrors `rhwp::model::bin_data::content_index`: in HWP5 `Picture::image_attr::bin_data_id` is
/// the 1-based index into `DocInfo::bin_data_list` / `bin_data_content`, which can differ from
/// `BinDataContent::id` (the CFB storage ID such as `BIN000C`).
pub(crate) fn find_bin_data_content(contents: &[BinDataContent], bin_id: u16) -> Option<&BinDataContent> {
    let idx = usize::from(bin_id.checked_sub(1)?);
    if let Some(entry) = contents.get(idx) {
        return Some(entry);
    }
    contents.iter().find(|c| c.id == bin_id)
}

fn picture_display_size_pt(pic: &Picture) -> (f32, f32) {
    // Prefer the object's placed frame (`common.width/height`) when `SizeCriterion::Absolute`,
    // because scaled-down HWP pictures keep the pre-scale size in `shape_attr` while `common`
    // holds the actual displayed dimensions. For relative criteria (`common` stores a percentage),
    // use `shape_attr.current_width/height` instead (mirrors `rhwp::renderer::stored_picture_metrics`).
    let axis = |declared: u32, current: u32, criterion: SizeCriterion| match criterion {
        SizeCriterion::Absolute if declared > 0 => declared,
        _ if current > 0 => current,
        _ => declared,
    };
    let raw_w = axis(pic.common.width, pic.shape_attr.current_width, pic.common.width_criterion);
    let raw_h = axis(pic.common.height, pic.shape_attr.current_height, pic.common.height_criterion);
    let w = if raw_w > 0 { hwpunit_u32_to_pt(raw_w).clamp(1.0, 1584.0) } else { 100.0 };
    let h = if raw_h > 0 { hwpunit_u32_to_pt(raw_h).clamp(1.0, 1584.0) } else { 100.0 };
    (w, h)
}

fn picture_float(pic: &Picture) -> Float {
    let common = &pic.common;
    let rot = (pic.shape_attr.rotation_angle.rem_euclid(360)) as f32;
    if common.treat_as_char {
        return Float { flip_h: pic.reverse, rot, ..Default::default() };
    }

    let wrap = match common.text_wrap {
        TextWrap::Square => Wrap::Square,
        TextWrap::Tight => Wrap::Tight,
        TextWrap::Through => Wrap::Through,
        TextWrap::TopAndBottom => Wrap::TopAndBottom,
        TextWrap::BehindText => Wrap::BehindText,
        TextWrap::InFrontOfText => Wrap::InFrontOfText,
    };
    let wrap_text = match common.text_flow {
        TextFlow::BothSides => WrapText::BothSides,
        TextFlow::LeftOnly => WrapText::Left,
        TextFlow::RightOnly => WrapText::Right,
        TextFlow::LargestOnly => WrapText::Largest,
    };
    let h_rel = match common.horz_rel_to {
        HorzRelTo::Paper => Anchor::Page,
        HorzRelTo::Page => Anchor::Margin,
        HorzRelTo::Column | HorzRelTo::Para => Anchor::Column,
    };
    let v_rel = match common.vert_rel_to {
        VertRelTo::Paper => Anchor::Page,
        VertRelTo::Page => Anchor::Margin,
        VertRelTo::Para => Anchor::Paragraph,
    };

    let x = hwpunit_to_pt(common.horizontal_offset as i32).clamp(-1584.0, 1584.0);
    let y = hwpunit_to_pt(common.vertical_offset as i32).clamp(-1584.0, 1584.0);
    let h_align = match common.horz_align {
        HorzAlign::Left => None,
        HorzAlign::Center if common.horizontal_offset == 0 => Some(FloatAlign::Center),
        HorzAlign::Right if common.horizontal_offset == 0 => Some(FloatAlign::End),
        HorzAlign::Inside if common.horizontal_offset == 0 => Some(FloatAlign::Inside),
        HorzAlign::Outside if common.horizontal_offset == 0 => Some(FloatAlign::Outside),
        _ => None,
    };
    let v_align = match common.vert_align {
        VertAlign::Top => None,
        VertAlign::Center if common.vertical_offset == 0 => Some(FloatAlign::Center),
        VertAlign::Bottom if common.vertical_offset == 0 => Some(FloatAlign::End),
        VertAlign::Inside if common.vertical_offset == 0 => Some(FloatAlign::Inside),
        VertAlign::Outside if common.vertical_offset == 0 => Some(FloatAlign::Outside),
        _ => None,
    };

    let dist_lr = hwpunit_to_pt(i32::from(common.margin.left.max(common.margin.right).max(0)));
    let dist_top = hwpunit_to_pt(i32::from(common.margin.top.max(0)));
    let dist_bottom = hwpunit_to_pt(i32::from(common.margin.bottom.max(0)));

    Float {
        wrap,
        wrap_text,
        h_rel,
        v_rel,
        x,
        y,
        h_align,
        v_align,
        dist: dist_lr,
        dist_top,
        dist_bottom,
        flip_h: pic.reverse,
        rot,
        ..Default::default()
    }
}

fn picture_crop_fractions(pic: &Picture) -> [f32; 4] {
    let Some((l, t, r, b)) = pic.render_crop_rect() else {
        return [0.0; 4];
    };
    let Some((ref_w, ref_h)) = pic.crop_reference_size() else {
        return [0.0; 4];
    };
    if ref_w == 0 || ref_h == 0 || b <= t {
        return [0.0; 4];
    }
    let rw = ref_w as f32;
    let rh = ref_h as f32;
    let left = (l as f32 / rw).clamp(0.0, 0.99);
    let top = (t as f32 / rh).clamp(0.0, 0.99);
    let right = ((rw - r as f32) / rw).clamp(0.0, 0.99);
    let bottom = ((rh - b as f32) / rh).clamp(0.0, 0.99);
    if left + right >= 1.0 || top + bottom >= 1.0 { [0.0; 4] } else { [left, top, right, bottom] }
}

fn sniff_image_ext(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("jpg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("gif")
    } else if bytes.starts_with(b"BM") {
        Some("bmp")
    } else if bytes.starts_with(b"II*\0") || bytes.starts_with(b"MM\0*") {
        Some("tiff")
    } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        Some("webp")
    } else if bytes.starts_with(&[0xD7, 0xCD, 0xC6, 0x9A]) {
        Some("wmf")
    } else if bytes.len() >= 44 && bytes[..4] == [0x01, 0x00, 0x00, 0x00] && &bytes[40..44] == b" EMF" {
        Some("emf")
    } else {
        None
    }
}

fn build_anchor_map(hwp_table: &HwpTable, row_count: usize, col_count: usize) -> Vec<Option<usize>> {
    let mut map = vec![None; row_count * col_count];
    for (idx, cell) in hwp_table.cells.iter().enumerate() {
        let r = usize::from(cell.row);
        let c = usize::from(cell.col);
        if r < row_count && c < col_count {
            let slot = r * col_count + c;
            if map[slot].is_none() {
                map[slot] = Some(idx);
            }
        }
    }
    map
}

fn compute_table_grid(hwp_table: &HwpTable, anchor_map: &[Option<usize>], row_count: usize, col_count: usize) -> Vec<f32> {
    let mut widths = vec![0.0f32; col_count];
    for r in 0..row_count {
        for (c, slot_w) in widths.iter_mut().enumerate() {
            if *slot_w > 0.0 {
                continue;
            }
            if let Some(cell) = anchor_map[r * col_count + c].and_then(|idx| hwp_table.cells.get(idx))
                && cell.col_span <= 1
                && cell.width > 0
            {
                *slot_w = hwpunit_u32_to_pt(cell.width).clamp(6.0, 1584.0);
            }
        }
    }

    if widths.iter().any(|&w| w <= 0.0) {
        fill_spanned_widths(hwp_table, &mut widths, col_count);
    }

    let fallback = if hwp_table.common.width > 0 {
        (hwpunit_u32_to_pt(hwp_table.common.width) / col_count as f32).clamp(6.0, 1584.0)
    } else {
        (450.0 / col_count as f32).clamp(6.0, 1584.0)
    };
    for w in &mut widths {
        if *w <= 0.0 {
            *w = fallback;
        }
    }
    widths
}

fn fill_spanned_widths(hwp_table: &HwpTable, widths: &mut [f32], col_count: usize) {
    for cell in &hwp_table.cells {
        let c = usize::from(cell.col);
        let span = usize::from(cell.col_span).clamp(1, col_count.saturating_sub(c));
        if c < col_count && span > 1 && cell.width > 0 {
            let per_col = (hwpunit_u32_to_pt(cell.width) / span as f32).clamp(6.0, 1584.0);
            for slot in &mut widths[c..c + span] {
                if *slot <= 0.0 {
                    *slot = per_col;
                }
            }
        }
    }
}

fn log_ignored_control(control: &Control) {
    let kind = match control {
        Control::Shape(_) => "Shape",
        Control::Header(_) => "Header",
        Control::Footer(_) => "Footer",
        Control::Footnote(_) => "Footnote",
        Control::Endnote(_) => "Endnote",
        Control::Equation(_) => "Equation",
        Control::Form(_) => "Form",
        Control::Field(_) => "Field",
        Control::Hyperlink(_) => "Hyperlink",
        Control::Bookmark(_) => "Bookmark",
        Control::HiddenComment(_) => "HiddenComment",
        _ => "Other",
    };
    log::debug!("hwp import: ignoring unsupported control `{kind}`");
}
