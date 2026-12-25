//! Native Hangul document editing and rendering session backed by `rhwp::DocumentCore`.
//!
//! Available on non-WASM targets so the desktop UI can edit `.hwp`/`.hwpx` forms
//! with exact native `rhwp` layout, table cell editing, IME input, undo snapshots,
//! native `.hwp`/`.hwpx` saving, and PDF export.

use std::path::Path;
use std::sync::{Arc, OnceLock};

use resvg::tiny_skia;
use resvg::usvg;
use serde_json::{Value, json};

use crate::HwpImportError;

const MAX_UNDO_SNAPSHOTS: usize = 60;
const UNDO_COALESCE_WINDOW: std::time::Duration = std::time::Duration::from_millis(600);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UndoCoalesceKind {
    Insert,
    DeleteBackward,
    DeleteForward,
}

struct UndoCoalesceState {
    kind: UndoCoalesceKind,
    expected_cursor: HwpCursor,
    last_at: std::time::Instant,
}

/// Native Hangul container format for save/export.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HwpFormat {
    Hwp,
    Hwpx,
}

impl HwpFormat {
    /// File extension without leading dot.
    pub fn ext(self) -> &'static str {
        match self {
            HwpFormat::Hwp => "hwp",
            HwpFormat::Hwpx => "hwpx",
        }
    }

    /// Infer container format from a file path extension.
    pub fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?;
        if ext.eq_ignore_ascii_case("hwpx") {
            Some(HwpFormat::Hwpx)
        } else if ext.eq_ignore_ascii_case("hwp") {
            Some(HwpFormat::Hwp)
        } else {
            None
        }
    }
}

/// One segment of a nested cell/textbox path returned by `rhwp::DocumentCore::hit_test_native`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HwpCellPathStep {
    pub control_index: usize,
    pub cell_index: usize,
    pub cell_para_index: usize,
}

/// Coordinates inside a table cell or textbox control.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HwpCellTarget {
    pub parent_para_idx: usize,
    pub control_idx: usize,
    pub cell_idx: usize,
    pub cell_para_idx: usize,
    pub cell_path: Vec<HwpCellPathStep>,
}

impl HwpCellTarget {
    fn as_tuples(&self) -> Vec<(usize, usize, usize)> {
        self.cell_path.iter().map(|s| (s.control_index, s.cell_index, s.cell_para_index)).collect()
    }

    fn set_inner_para_idx(&mut self, new_para_idx: usize) {
        if self.cell_path.len() <= 1 {
            self.cell_para_idx = new_para_idx;
            if let Some(first) = self.cell_path.first_mut() {
                first.cell_para_index = new_para_idx;
            }
        } else if let Some(last) = self.cell_path.last_mut() {
            last.cell_para_index = new_para_idx;
        }
    }

    fn inner_para_idx(&self) -> usize {
        if self.cell_path.len() <= 1 { self.cell_para_idx } else { self.cell_path.last().map_or(self.cell_para_idx, |s| s.cell_para_index) }
    }
}

/// Logical caret position in `rhwp::DocumentCore`.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct HwpCursor {
    pub section_idx: usize,
    pub para_idx: usize,
    pub char_offset: usize,
    pub cell: Option<HwpCellTarget>,
}

impl HwpCursor {
    /// Whether `other` addresses the same paragraph (body or cell).
    pub fn same_paragraph(&self, other: &Self) -> bool {
        self.section_idx == other.section_idx && self.para_idx == other.para_idx && self.cell == other.cell
    }

    /// Whether `other` lies in the same selectable container (body section or same table cell).
    pub fn same_container(&self, other: &Self) -> bool {
        if self.section_idx != other.section_idx {
            return false;
        }
        match (&self.cell, &other.cell) {
            (None, None) => true,
            (Some(a), Some(b)) => {
                if a.parent_para_idx != b.parent_para_idx || a.control_idx != b.control_idx || a.cell_idx != b.cell_idx {
                    return false;
                }
                if a.cell_path.len() <= 1 && b.cell_path.len() <= 1 {
                    return true;
                }
                if a.cell_path.len() != b.cell_path.len() {
                    return false;
                }
                let last = a.cell_path.len() - 1;
                a.cell_path[..last] == b.cell_path[..last]
                    && a.cell_path[last].control_index == b.cell_path[last].control_index
                    && a.cell_path[last].cell_index == b.cell_path[last].cell_index
            }
            _ => false,
        }
    }

    fn para_in_container(&self) -> usize {
        self.cell.as_ref().map_or(self.para_idx, HwpCellTarget::inner_para_idx)
    }

    /// Compare two cursors that share the same container by `(paragraph, char_offset)`.
    pub fn cmp_in_container(&self, other: &Self) -> Option<std::cmp::Ordering> {
        if !self.same_container(other) {
            return None;
        }
        Some((self.para_in_container(), self.char_offset).cmp(&(other.para_in_container(), other.char_offset)))
    }
}

/// Normalize two cursors into an ordered non-empty selection `(start, end)` within the same container.
pub fn normalize_selection(a: &HwpCursor, b: &HwpCursor) -> Option<(HwpCursor, HwpCursor)> {
    match a.cmp_in_container(b)? {
        std::cmp::Ordering::Less => Some((a.clone(), b.clone())),
        std::cmp::Ordering::Greater => Some((b.clone(), a.clone())),
        std::cmp::Ordering::Equal => None,
    }
}

/// Page-local highlight rectangle for a selection span in 96-DPI CSS pixel coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HwpSelectionRect {
    pub page_index: u32,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// Structural position and dimensions of the table cell containing the caret.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HwpTableCellInfo {
    pub row_idx: u16,
    pub col_idx: u16,
    pub row_count: u16,
    pub col_count: u16,
}

/// Result of a native find query inside an `HwpSession`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HwpFindMatch {
    pub start: HwpCursor,
    pub end: HwpCursor,
    pub total_matches: usize,
    pub match_index: usize,
    pub wrapped: bool,
}

/// Structural address of an editable picture control in body text or inside a table cell/textbox.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HwpPictureTarget {
    pub section_idx: usize,
    pub parent_para_idx: usize,
    pub control_idx: usize,
    pub cell_path: Vec<HwpCellPathStep>,
}

impl HwpPictureTarget {
    fn cell_path_tuples(&self) -> Vec<(usize, usize, usize)> {
        self.cell_path.iter().map(|s| (s.control_index, s.cell_index, s.cell_para_index)).collect()
    }
}

/// Selected or hit-tested picture with its page-local CSS-pixel bounding box and metadata.
#[derive(Clone, Debug, PartialEq)]
pub struct HwpPictureHit {
    pub target: HwpPictureTarget,
    pub page_index: u32,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub width_hu: u32,
    pub height_hu: u32,
    pub horz_offset_hu: i32,
    pub vert_offset_hu: i32,
    pub treat_as_char: bool,
    pub size_protect: bool,
    pub locked: bool,
}

fn collect_render_tree_pictures(node: &rhwp::renderer::render_tree::RenderNode, out: &mut Vec<(HwpPictureTarget, f32, f32, f32, f32)>) {
    if !node.visible || node.editor_only {
        return;
    }
    if let rhwp::renderer::render_tree::RenderNodeType::Image(img) = &node.node_type
        && img.fill_mode.is_none()
        && img.header_footer_ref.is_none()
        && let (Some(section_idx), Some(control_idx)) = (img.section_index, img.control_index)
    {
        let bx = node.bbox.x as f32;
        let by = node.bbox.y as f32;
        let bw = node.bbox.width as f32;
        let bh = node.bbox.height as f32;
        if bw > 0.0 && bh > 0.0 {
            let target = if let Some(cc) = &img.cell_context {
                (!cc.path.is_empty()).then(|| HwpPictureTarget {
                    section_idx,
                    parent_para_idx: cc.parent_para_index,
                    control_idx,
                    cell_path: cc
                        .path
                        .iter()
                        .map(|s| HwpCellPathStep { control_index: s.control_index, cell_index: s.cell_index, cell_para_index: s.cell_para_index })
                        .collect(),
                })
            } else {
                img.para_index.map(|para_idx| HwpPictureTarget { section_idx, parent_para_idx: para_idx, control_idx, cell_path: Vec::new() })
            };
            if let Some(t) = target {
                out.push((t, bx, by, bw, bh));
            }
        }
    }
    for child in &node.children {
        collect_render_tree_pictures(child, out);
    }
}

/// Sniff a supported raster image format extension (`png`, `jpg`, `gif`, `bmp`) from magic bytes.
pub fn sniff_image_extension(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("jpg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("gif")
    } else if bytes.starts_with(b"BM") {
        Some("bmp")
    } else {
        None
    }
}

fn read_be_u16(bytes: &[u8], off: usize) -> Option<u16> {
    let slice: [u8; 2] = bytes.get(off..off.checked_add(2)?)?.try_into().ok()?;
    Some(u16::from_be_bytes(slice))
}

fn read_be_u32(bytes: &[u8], off: usize) -> Option<u32> {
    let slice: [u8; 4] = bytes.get(off..off.checked_add(4)?)?.try_into().ok()?;
    Some(u32::from_be_bytes(slice))
}

fn read_le_u16(bytes: &[u8], off: usize) -> Option<u16> {
    let slice: [u8; 2] = bytes.get(off..off.checked_add(2)?)?.try_into().ok()?;
    Some(u16::from_le_bytes(slice))
}

fn read_le_u32(bytes: &[u8], off: usize) -> Option<u32> {
    let slice: [u8; 4] = bytes.get(off..off.checked_add(4)?)?.try_into().ok()?;
    Some(u32::from_le_bytes(slice))
}

fn read_le_i32(bytes: &[u8], off: usize) -> Option<i32> {
    let slice: [u8; 4] = bytes.get(off..off.checked_add(4)?)?.try_into().ok()?;
    Some(i32::from_le_bytes(slice))
}

fn parse_image_dimensions(bytes: &[u8], ext: &str) -> Option<(u32, u32)> {
    let (w, h) = match ext {
        "png" => {
            if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") || bytes.len() < 24 {
                return None;
            }
            (read_be_u32(bytes, 16)?, read_be_u32(bytes, 20)?)
        }
        "gif" => {
            if !(bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) || bytes.len() < 10 {
                return None;
            }
            (u32::from(read_le_u16(bytes, 6)?), u32::from(read_le_u16(bytes, 8)?))
        }
        "bmp" => {
            if !bytes.starts_with(b"BM") || bytes.len() < 26 {
                return None;
            }
            let dib_size = read_le_u32(bytes, 14)?;
            if dib_size == 12 {
                (u32::from(read_le_u16(bytes, 18)?), u32::from(read_le_u16(bytes, 20)?))
            } else if dib_size >= 40 {
                (read_le_u32(bytes, 18)?, read_le_i32(bytes, 22)?.unsigned_abs())
            } else {
                return None;
            }
        }
        "jpg" => parse_jpeg_dimensions(bytes)?,
        _ => return None,
    };
    (w > 0 && h > 0).then_some((w, h))
}

fn parse_jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    let mut i = 2usize;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i] != 0xFF {
            i += 1;
        }
        while i < bytes.len() && bytes[i] == 0xFF {
            i += 1;
        }
        let marker = *bytes.get(i)?;
        i += 1;
        if marker == 0x00 || marker == 0x01 || (0xD0..=0xD9).contains(&marker) {
            if marker == 0xD9 || marker == 0xDA {
                return None;
            }
            continue;
        }
        if marker == 0xDA {
            return None;
        }
        let seg_len = usize::from(read_be_u16(bytes, i)?);
        if seg_len < 2 {
            return None;
        }
        let is_sof = matches!(marker, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF);
        if is_sof {
            let h = u32::from(read_be_u16(bytes, i + 3)?);
            let w = u32::from(read_be_u16(bytes, i + 5)?);
            return Some((w, h));
        }
        i = i.checked_add(seg_len)?;
    }
    None
}

fn cell_path_to_json(path: &[(usize, usize, usize)]) -> String {
    let entries: Vec<String> =
        path.iter().map(|(c, cell, p)| format!("{{\"controlIndex\":{c},\"cellIndex\":{cell},\"cellParaIndex\":{p}}}")).collect();
    format!("[{}]", entries.join(","))
}

fn resolve_table_and_cell<'a>(
    doc: &'a rhwp::model::document::Document,
    section_idx: usize,
    cell: &HwpCellTarget,
) -> Option<(&'a rhwp::model::table::Table, usize)> {
    let section = doc.sections.get(section_idx)?;
    let mut para = section.paragraphs.get(cell.parent_para_idx)?;
    if cell.cell_path.len() <= 1 {
        let ctrl = para.controls.get(cell.control_idx)?;
        if let rhwp::model::control::Control::Table(table) = ctrl {
            return (cell.cell_idx < table.cells.len()).then_some((table, cell.cell_idx));
        }
        return None;
    }
    let last_idx = cell.cell_path.len() - 1;
    for step in &cell.cell_path[..last_idx] {
        let ctrl = para.controls.get(step.control_index)?;
        match ctrl {
            rhwp::model::control::Control::Table(table) => {
                let c = table.cells.get(step.cell_index)?;
                para = c.paragraphs.get(step.cell_para_index)?;
            }
            _ => return None,
        }
    }
    let last = &cell.cell_path[last_idx];
    if let rhwp::model::control::Control::Table(table) = para.controls.get(last.control_index)? {
        return (last.cell_index < table.cells.len()).then_some((table, last.cell_index));
    }
    None
}

fn find_cell_index_for_pos(table: &rhwp::model::table::Table, target_row: u16, target_col: u16) -> Option<usize> {
    let cols = usize::from(table.col_count);
    if cols > 0 {
        let idx = usize::from(target_row).saturating_mul(cols).saturating_add(usize::from(target_col));
        if let Some(Some(cell_idx)) = table.cell_grid.get(idx)
            && *cell_idx < table.cells.len()
        {
            return Some(*cell_idx);
        }
    }
    table
        .cells
        .iter()
        .position(|c| {
            let r_end = c.row.saturating_add(c.row_span.max(1));
            let c_end = c.col.saturating_add(c.col_span.max(1));
            target_row >= c.row && target_row < r_end && target_col >= c.col && target_col < c_end
        })
        .or_else(|| (!table.cells.is_empty()).then_some(0))
}

fn search_order_key(cur: &HwpCursor) -> (usize, usize, u8, usize, usize, usize, usize) {
    match &cur.cell {
        None => (cur.section_idx, cur.para_idx, 0, 0, 0, 0, cur.char_offset),
        Some(c) => (cur.section_idx, c.parent_para_idx, 1, c.control_idx, c.cell_idx, c.inner_para_idx(), cur.char_offset),
    }
}

fn is_table_control_at(doc: &rhwp::model::document::Document, sec: usize, parent_para: usize, ctrl_idx: usize) -> bool {
    doc.sections
        .get(sec)
        .and_then(|s| s.paragraphs.get(parent_para))
        .and_then(|p| p.controls.get(ctrl_idx))
        .is_some_and(|c| matches!(c, rhwp::model::control::Control::Table(_)))
}

/// Page-local caret geometry in 96-DPI CSS pixel coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HwpCursorRect {
    pub page_index: u32,
    pub x: f32,
    pub y: f32,
    pub height: f32,
}

/// Character formatting properties at the caret.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HwpCharProps {
    pub font_family: String,
    pub font_size_hwp: i32,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikethrough: bool,
}

impl Default for HwpCharProps {
    fn default() -> Self {
        Self { font_family: String::new(), font_size_hwp: 1000, bold: false, italic: false, underline: false, strikethrough: false }
    }
}

/// Paragraph formatting properties at the caret.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HwpParaProps {
    pub alignment: String,
}

impl Default for HwpParaProps {
    fn default() -> Self {
        Self { alignment: "justify".to_string() }
    }
}

/// Rasterized premultiplied RGBA8 bitmap of a single HWP page.
#[derive(Clone, Debug)]
pub struct RenderedHwpPage {
    pub page_index: u32,
    pub width_px: u32,
    pub height_px: u32,
    pub logical_width: f32,
    pub logical_height: f32,
    pub rgba_premul: Vec<u8>,
}

/// Cached system font database shared across all SVG rasterizations.
fn shared_fontdb() -> Arc<usvg::fontdb::Database> {
    static DB: OnceLock<Arc<usvg::fontdb::Database>> = OnceLock::new();
    Arc::clone(DB.get_or_init(|| {
        let mut db = usvg::fontdb::Database::new();
        db.load_system_fonts();
        #[cfg(windows)]
        {
            db.set_sans_serif_family("Malgun Gothic");
            db.set_serif_family("Batang");
            db.set_monospace_family("GulimChe");
        }
        Arc::new(db)
    }))
}

fn map_core_error(err: rhwp::error::HwpError) -> HwpImportError {
    let msg = err.to_string();
    let lower = msg.to_ascii_lowercase();
    if lower.contains("encrypted") || msg.contains("암호화") || msg.contains("비밀번호") {
        if lower.contains("wrong") || msg.contains("일치") || msg.contains("틀") {
            return HwpImportError::WrongPassword;
        }
        return HwpImportError::PasswordRequired;
    }
    if lower.contains("drm") {
        return HwpImportError::DrmProtected(msg);
    }
    HwpImportError::Parse(msg)
}

fn detect_container_format(bytes: &[u8], hint: Option<HwpFormat>) -> HwpFormat {
    if let Some(fmt) = hint {
        return fmt;
    }
    if bytes.starts_with(b"PK\x03\x04") { HwpFormat::Hwpx } else { HwpFormat::Hwp }
}

fn parse_cursor_rect_value(v: &Value) -> Option<HwpCursorRect> {
    let obj = v.as_object()?;
    let page_index = obj.get("pageIndex").and_then(Value::as_u64)? as u32;
    let x = obj.get("x").and_then(Value::as_f64)? as f32;
    let y = obj.get("y").and_then(Value::as_f64)? as f32;
    let height = obj.get("height").and_then(Value::as_f64)? as f32;
    Some(HwpCursorRect { page_index, x, y, height: height.max(4.0) })
}

fn parse_cell_target(v: &Value) -> Option<HwpCellTarget> {
    let parent_para_idx = v.get("parentParaIndex").and_then(Value::as_u64)? as usize;
    let control_idx = v.get("controlIndex").and_then(Value::as_u64)? as usize;
    let cell_idx = v.get("cellIndex").and_then(Value::as_u64)? as usize;
    let cell_para_idx = v.get("cellParaIndex").and_then(Value::as_u64)? as usize;
    let cell_path = v
        .get("cellPath")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|step| {
                    Some(HwpCellPathStep {
                        control_index: step.get("controlIndex").and_then(Value::as_u64)? as usize,
                        cell_index: step.get("cellIndex").and_then(Value::as_u64)? as usize,
                        cell_para_index: step.get("cellParaIndex").and_then(Value::as_u64)? as usize,
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Some(HwpCellTarget { parent_para_idx, control_idx, cell_idx, cell_para_idx, cell_path })
}

fn json_usize_field(raw: &str, key: &str) -> Option<usize> {
    let v: Value = serde_json::from_str(raw).ok()?;
    v.get(key).and_then(Value::as_u64).map(|n| n as usize)
}

#[derive(Default)]
struct ParsedEditMeta {
    char_offset: Option<usize>,
    flow_changed: bool,
    affected_page_index: Option<u32>,
    cell_flow_changed: bool,
    document_pagination_pending: bool,
}

fn parse_edit_meta(raw: &str) -> ParsedEditMeta {
    let Ok(v) = serde_json::from_str::<Value>(raw) else {
        return ParsedEditMeta::default();
    };
    ParsedEditMeta {
        char_offset: v.get("charOffset").and_then(Value::as_u64).map(|n| n as usize),
        flow_changed: v.get("flowChanged").and_then(Value::as_bool).unwrap_or(true),
        affected_page_index: v.get("affectedPageIndex").and_then(Value::as_u64).map(|n| n as u32),
        cell_flow_changed: v.get("cellFlowChanged").and_then(Value::as_bool).unwrap_or(true),
        document_pagination_pending: v.get("documentPaginationPending").and_then(Value::as_bool).unwrap_or(false),
    }
}

fn cell_key(cell: &HwpCellTarget, section_idx: usize) -> (usize, usize, usize, usize) {
    (section_idx, cell.parent_para_idx, cell.control_idx, cell.cell_idx)
}

fn compute_dirty_band_from_rect(rect: Option<HwpCursorRect>, expected_page: Option<u32>, extra_pad: f32) -> Option<HwpDirtyBand> {
    let r = rect?;
    if let Some(page) = expected_page
        && r.page_index != page
    {
        return None;
    }
    let line_h = r.height.max(14.0);
    let pad = (line_h * 0.75).max(12.0) + extra_pad;
    let y_min = (r.y - pad).max(0.0);
    let y_max = r.y + r.height + pad;
    Some(HwpDirtyBand { page_index: r.page_index, y_min, y_max })
}

/// Shared handle to a font database containing system fonts and any document-embedded fonts.
pub type HwpFontDb = Arc<usvg::fontdb::Database>;

/// Immutable shared `rhwp` page layer tree suitable for sending to a background Skia worker.
pub type HwpPageLayerTree = Arc<rhwp::paint::PageLayerTree>;

/// Timing snapshot for a direct `SkiaLayerRenderer` rasterization pass.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SkiaRasterTimings {
    pub raster_ms: f64,
}

const SKIA_CACHE_MAX_ENTRIES: usize = 256;
const SKIA_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;

/// Thread-local native Skia rasterizer backed by `rhwp::renderer::skia::SkiaLayerRenderer`.
///
/// Construct once per background render worker thread so picture, glyph, and image caches
/// stay warm across keystrokes.
pub struct HwpSkiaRasterizer {
    renderer: rhwp::renderer::skia::SkiaLayerRenderer,
}

fn skia_raster_options(scale: f32) -> rhwp::renderer::layer_renderer::RasterRenderOptions {
    rhwp::renderer::layer_renderer::RasterRenderOptions {
        scale: f64::from(scale.clamp(0.25, 4.0)),
        max_dimension: 4096,
        transparent: false,
        background_color: Some(0x00FF_FFFF),
        ..Default::default()
    }
}

fn tight_rgba_bytes(pixels: rhwp::renderer::raster_pixels::RasterPixels) -> Result<Vec<u8>, HwpImportError> {
    pixels.validate().map_err(map_core_error)?;
    let row_bytes = (pixels.width as usize).saturating_mul(4);
    if pixels.stride == row_bytes {
        return Ok(pixels.bytes);
    }
    let height = pixels.height as usize;
    let mut out = Vec::with_capacity(row_bytes.saturating_mul(height));
    for row in pixels.bytes.chunks_exact(pixels.stride).take(height) {
        if let Some(slice) = row.get(..row_bytes) {
            out.extend_from_slice(slice);
        }
    }
    Ok(out)
}

impl HwpSkiaRasterizer {
    /// Create a new Skia rasterizer with document-embedded fonts registered once.
    pub fn new(embedded_fonts: &[Vec<u8>]) -> Result<Self, HwpImportError> {
        let renderer = rhwp::renderer::skia::SkiaLayerRenderer::new()
            .with_cache_limits(SKIA_CACHE_MAX_ENTRIES, SKIA_CACHE_MAX_BYTES)
            .with_viewport_culling(true);
        let renderer = if embedded_fonts.is_empty() { renderer } else { renderer.try_with_font_data(embedded_fonts).map_err(map_core_error)? };
        Ok(Self { renderer })
    }

    /// Rasterize an entire page layer tree directly to premultiplied RGBA8 pixels.
    pub fn render_page_timed(
        &self,
        page_index: u32,
        tree: &HwpPageLayerTree,
        scale: f32,
    ) -> Result<(RenderedHwpPage, SkiaRasterTimings), HwpImportError> {
        let t0 = hwp_perf_enabled().then(std::time::Instant::now);
        let opts = skia_raster_options(scale);
        let pixels = self.renderer.render_pixels_with_options(tree, opts).map_err(map_core_error)?;
        let width_px = pixels.width.max(1) as u32;
        let height_px = pixels.height.max(1) as u32;
        let rgba_premul = tight_rgba_bytes(pixels)?;
        let timings = SkiaRasterTimings { raster_ms: t0.map_or(0.0, |start| start.elapsed().as_secs_f64() * 1000.0) };
        Ok((
            RenderedHwpPage {
                page_index,
                width_px,
                height_px,
                logical_width: tree.page_width.max(1.0) as f32,
                logical_height: tree.page_height.max(1.0) as f32,
                rgba_premul,
            },
            timings,
        ))
    }

    /// Rasterize a single horizontal dirty band directly to premultiplied RGBA8 pixels
    /// without allocating a full-page Skia surface.
    pub fn render_band_timed(
        &self,
        page_index: u32,
        tree: &HwpPageLayerTree,
        scale: f32,
        y_min_logical: f32,
        y_max_logical: f32,
    ) -> Result<(RenderedHwpBand, SkiaRasterTimings), HwpImportError> {
        let t0 = hwp_perf_enabled().then(std::time::Instant::now);
        let opts = skia_raster_options(scale);
        let full_width_px = (tree.page_width * opts.scale).ceil().clamp(1.0, 4096.0) as u32;
        let full_height_px = (tree.page_height * opts.scale).ceil().clamp(1.0, 4096.0) as u32;
        let y0 = f64::from(y_min_logical).clamp(0.0, (tree.page_height - 1.0).max(0.0));
        let y1 = f64::from(y_max_logical).clamp(y0 + 1.0, tree.page_height.max(y0 + 1.0));
        let region = rhwp::renderer::raster_pixels::RasterRegion { x: 0.0, y: y0, width: tree.page_width.max(1.0), height: (y1 - y0).max(1.0) };
        let reg = self.renderer.render_patch_pixels(tree, region, opts).map_err(map_core_error)?;
        if reg.origin_y < 0 || reg.pixels.width <= 0 || reg.pixels.height <= 0 {
            return Err(HwpImportError::Parse("Skia band origin or dimensions out of bounds".into()));
        }
        let origin_y = reg.origin_y as u32;
        let width_px = reg.pixels.width as u32;
        let band_height_px = reg.pixels.height as u32;
        if width_px != full_width_px || origin_y.saturating_add(band_height_px) > full_height_px {
            return Err(HwpImportError::Parse(format!(
                "Skia band {width_px}x{band_height_px}@{origin_y} does not fit full page {full_width_px}x{full_height_px}"
            )));
        }
        let rgba_premul = tight_rgba_bytes(reg.pixels)?;
        let timings = SkiaRasterTimings { raster_ms: t0.map_or(0.0, |start| start.elapsed().as_secs_f64() * 1000.0) };
        Ok((
            RenderedHwpBand {
                page_index,
                band_y_px: origin_y,
                width_px,
                band_height_px,
                full_width_px,
                full_height_px,
                logical_width: tree.page_width.max(1.0) as f32,
                logical_height: tree.page_height.max(1.0) as f32,
                rgba_premul,
            },
            timings,
        ))
    }
}

/// Vertical logical dirty band (96-DPI CSS pixels) on a single page.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HwpDirtyBand {
    pub page_index: u32,
    pub y_min: f32,
    pub y_max: f32,
}

/// Hint produced by the most recent mutation to drive incremental rendering and deferred pagination.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HwpEditHint {
    pub dirty_band: Option<HwpDirtyBand>,
    pub flow_changed: bool,
    pub deferred_pagination: bool,
}

/// Rasterized premultiplied RGBA8 bitmap for a horizontal band of an HWP page.
#[derive(Clone, Debug)]
pub struct RenderedHwpBand {
    pub page_index: u32,
    pub band_y_px: u32,
    pub width_px: u32,
    pub band_height_px: u32,
    pub full_width_px: u32,
    pub full_height_px: u32,
    pub logical_width: f32,
    pub logical_height: f32,
    pub rgba_premul: Vec<u8>,
}

/// Interactive `rhwp::DocumentCore` editing and rendering session.
pub struct HwpSession {
    core: rhwp::DocumentCore,
    fontdb: Arc<usvg::fontdb::Database>,
    embedded_font_data: Arc<[Vec<u8>]>,
    format: HwpFormat,
    undo_stack: Vec<(u32, HwpCursor)>,
    redo_stack: Vec<(u32, HwpCursor)>,
    undo_coalesce: Option<UndoCoalesceState>,
    last_edit_hint: HwpEditHint,
    deferred_pagination_cell: Option<(usize, usize, usize, usize)>,
    pending_body_pagination: bool,
    last_known_cursor_rect: Option<(HwpCursor, HwpCursorRect)>,
    dirty: bool,
    revision: u64,
}

/// Sub-stage timings for pure-Rust SVG parsing and rasterization.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RasterTimings {
    pub usvg_parse_ms: f64,
    pub resvg_render_ms: f64,
}

fn perf_env_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("HANWORDCRAFT_HWP_PERF").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true")))
}

/// Whether opt-in HWP pipeline timing logs are active (`HANWORDCRAFT_HWP_PERF=1` or `debug` log level).
pub fn hwp_perf_enabled() -> bool {
    perf_env_enabled() || log::log_enabled!(log::Level::Debug)
}

/// Emit a `[hwp-perf]` timing line via `info!` when `HANWORDCRAFT_HWP_PERF=1`, else `debug!`.
pub fn log_hwp_perf(msg: std::fmt::Arguments<'_>) {
    if perf_env_enabled() {
        log::info!("[hwp-perf] {msg}");
    } else if log::log_enabled!(log::Level::Debug) {
        log::debug!("[hwp-perf] {msg}");
    }
}

/// Rasterize an SVG page using the supplied `fontdb` into a premultiplied RGBA8 bitmap,
/// returning separate `usvg` parse and `resvg` render timings.
pub fn rasterize_page_svg_with_fontdb_timed(
    page_index: u32,
    svg: &str,
    scale: f32,
    fontdb: Arc<usvg::fontdb::Database>,
) -> Result<(RenderedHwpPage, RasterTimings), HwpImportError> {
    let t0 = hwp_perf_enabled().then(std::time::Instant::now);
    let options = usvg::Options { fontdb, ..Default::default() };
    let tree = usvg::Tree::from_str(svg, &options).map_err(|e| HwpImportError::Parse(format!("SVG parse error: {e}")))?;
    let t1 = t0.map(|_| std::time::Instant::now());
    let logical_width = tree.size().width().max(1.0);
    let logical_height = tree.size().height().max(1.0);
    let clamped_scale = scale.clamp(0.25, 4.0);
    let width_px = (logical_width * clamped_scale).round().clamp(1.0, 4096.0) as u32;
    let height_px = (logical_height * clamped_scale).round().clamp(1.0, 4096.0) as u32;

    let mut pixmap = tiny_skia::Pixmap::new(width_px, height_px).ok_or_else(|| HwpImportError::Parse("failed to allocate page pixmap".into()))?;
    pixmap.fill(tiny_skia::Color::WHITE);
    let transform = tiny_skia::Transform::from_scale(width_px as f32 / logical_width, height_px as f32 / logical_height);
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    let timings = match (t0, t1) {
        (Some(start), Some(parsed)) => {
            let done = std::time::Instant::now();
            RasterTimings {
                usvg_parse_ms: parsed.saturating_duration_since(start).as_secs_f64() * 1000.0,
                resvg_render_ms: done.saturating_duration_since(parsed).as_secs_f64() * 1000.0,
            }
        }
        _ => RasterTimings::default(),
    };

    Ok((RenderedHwpPage { page_index, width_px, height_px, logical_width, logical_height, rgba_premul: pixmap.take() }, timings))
}

/// Rasterize a horizontal logical band `[y_min_logical, y_max_logical]` of an SVG page
/// using the exact pixel grid of [`rasterize_page_svg_with_fontdb_timed`].
pub fn rasterize_page_band_svg_timed(
    page_index: u32,
    svg: &str,
    scale: f32,
    y_min_logical: f32,
    y_max_logical: f32,
    fontdb: Arc<usvg::fontdb::Database>,
) -> Result<(RenderedHwpBand, RasterTimings), HwpImportError> {
    let t0 = hwp_perf_enabled().then(std::time::Instant::now);
    let options = usvg::Options { fontdb, ..Default::default() };
    let tree = usvg::Tree::from_str(svg, &options).map_err(|e| HwpImportError::Parse(format!("SVG parse error: {e}")))?;
    let t1 = t0.map(|_| std::time::Instant::now());
    let logical_width = tree.size().width().max(1.0);
    let logical_height = tree.size().height().max(1.0);
    let clamped_scale = scale.clamp(0.25, 4.0);
    let full_width_px = (logical_width * clamped_scale).round().clamp(1.0, 4096.0) as u32;
    let full_height_px = (logical_height * clamped_scale).round().clamp(1.0, 4096.0) as u32;
    let sx = full_width_px as f32 / logical_width;
    let sy = full_height_px as f32 / logical_height;

    let y0_px = (y_min_logical.max(0.0) * sy).floor().clamp(0.0, (full_height_px - 1) as f32) as u32;
    let y1_px = (y_max_logical.min(logical_height) * sy).ceil().clamp((y0_px + 1) as f32, full_height_px as f32) as u32;
    let band_height_px = y1_px.saturating_sub(y0_px).max(1);

    let mut pixmap =
        tiny_skia::Pixmap::new(full_width_px, band_height_px).ok_or_else(|| HwpImportError::Parse("failed to allocate band pixmap".into()))?;
    pixmap.fill(tiny_skia::Color::WHITE);
    let transform = tiny_skia::Transform::from_scale(sx, sy).post_translate(0.0, -(y0_px as f32));
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    let timings = match (t0, t1) {
        (Some(start), Some(parsed)) => {
            let done = std::time::Instant::now();
            RasterTimings {
                usvg_parse_ms: parsed.saturating_duration_since(start).as_secs_f64() * 1000.0,
                resvg_render_ms: done.saturating_duration_since(parsed).as_secs_f64() * 1000.0,
            }
        }
        _ => RasterTimings::default(),
    };

    Ok((
        RenderedHwpBand {
            page_index,
            band_y_px: y0_px,
            width_px: full_width_px,
            band_height_px,
            full_width_px,
            full_height_px,
            logical_width,
            logical_height,
            rgba_premul: pixmap.take(),
        },
        timings,
    ))
}

/// Rasterize an SVG page (produced by [`HwpSession::render_page_svg`]) into a premultiplied RGBA8 bitmap,
/// returning separate `usvg` parse and `resvg` render timings.
pub fn rasterize_page_svg_timed(page_index: u32, svg: &str, scale: f32) -> Result<(RenderedHwpPage, RasterTimings), HwpImportError> {
    rasterize_page_svg_with_fontdb_timed(page_index, svg, scale, shared_fontdb())
}

/// Rasterize an SVG page (produced by [`HwpSession::render_page_svg`]) into a premultiplied RGBA8 bitmap.
pub fn rasterize_page_svg(page_index: u32, svg: &str, scale: f32) -> Result<RenderedHwpPage, HwpImportError> {
    rasterize_page_svg_timed(page_index, svg, scale).map(|(page, _)| page)
}

fn delete_count_in_core(core: &mut rhwp::DocumentCore, cursor: &HwpCursor, offset: usize, count: usize) -> Result<(), HwpImportError> {
    let res = if let Some(cell) = &cursor.cell {
        if cell.cell_path.len() > 1 {
            let path = cell.as_tuples();
            core.delete_text_in_cell_by_path(cursor.section_idx, cell.parent_para_idx, &path, offset, count)
        } else {
            core.delete_text_in_cell_native(
                cursor.section_idx,
                cell.parent_para_idx,
                cell.control_idx,
                cell.cell_idx,
                cell.cell_para_idx,
                offset,
                count,
            )
        }
    } else {
        core.delete_text_native(cursor.section_idx, cursor.para_idx, offset, count)
    };
    res.map(|_| ()).map_err(map_core_error)
}

impl HwpSession {
    /// Create a new blank HWP/HWPX document from `rhwp`'s built-in blank template.
    pub fn new_blank(format: HwpFormat) -> Result<Self, HwpImportError> {
        let mut core = rhwp::DocumentCore::new_empty();
        core.create_blank_document_native().map_err(map_core_error)?;
        Ok(Self {
            core,
            fontdb: shared_fontdb(),
            embedded_font_data: Arc::from([]),
            format,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            undo_coalesce: None,
            last_edit_hint: HwpEditHint::default(),
            deferred_pagination_cell: None,
            pending_body_pagination: false,
            last_known_cursor_rect: None,
            dirty: false,
            revision: 1,
        })
    }

    /// Parse an `.hwp` or `.hwpx` document into an interactive `HwpSession`.
    pub fn open(bytes: &[u8], password: Option<&str>, format_hint: Option<HwpFormat>) -> Result<Self, HwpImportError> {
        let core = match password {
            Some(pw) => rhwp::DocumentCore::from_bytes_with_password(bytes, pw.as_bytes()),
            None => rhwp::DocumentCore::from_bytes(bytes),
        }
        .map_err(map_core_error)?;

        let embedded_fonts = core.embedded_font_bytes_native();
        let embedded_font_data: Arc<[Vec<u8>]> = embedded_fonts.values().map(|bytes| bytes.to_vec()).collect::<Vec<_>>().into();
        let fontdb = if embedded_fonts.is_empty() {
            shared_fontdb()
        } else {
            let mut db = (*shared_fontdb()).clone();
            for bytes in embedded_fonts.values() {
                db.load_font_data(bytes.to_vec());
            }
            Arc::new(db)
        };

        Ok(Self {
            core,
            fontdb,
            embedded_font_data,
            format: detect_container_format(bytes, format_hint),
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            undo_coalesce: None,
            last_edit_hint: HwpEditHint::default(),
            deferred_pagination_cell: None,
            pending_body_pagination: false,
            last_known_cursor_rect: None,
            dirty: false,
            revision: 1,
        })
    }

    /// Session-scoped font database with system fonts and any document-embedded fonts registered once.
    pub fn fontdb(&self) -> Arc<usvg::fontdb::Database> {
        Arc::clone(&self.fontdb)
    }

    /// Raw document-embedded font files collected once when opening the document (for Skia worker init).
    pub fn embedded_font_data(&self) -> Arc<[Vec<u8>]> {
        Arc::clone(&self.embedded_font_data)
    }

    /// Build or retrieve the cached immutable screen `PageLayerTree` for `page_index`.
    pub fn build_page_layer_tree(&self, page_index: u32) -> Result<HwpPageLayerTree, HwpImportError> {
        self.core.build_page_layer_tree_shared_with_profile(page_index, rhwp::paint::RenderProfile::Screen).map_err(map_core_error)
    }

    /// Consume and return the hint recorded by the most recent edit or flush.
    pub fn take_last_edit_hint(&mut self) -> HwpEditHint {
        std::mem::take(&mut self.last_edit_hint)
    }

    /// Whether table-cell or body pagination is currently deferred waiting for a flush barrier.
    pub fn has_deferred_pagination(&self) -> bool {
        self.pending_body_pagination || self.deferred_pagination_cell.is_some() || self.core.has_deferred_pagination()
    }

    /// Synchronize any deferred pagination immediately. Returns `true` if a flush ran.
    pub fn flush_deferred_pagination(&mut self) -> bool {
        if !self.has_deferred_pagination() {
            return false;
        }
        if self.deferred_pagination_cell.is_some() || self.core.has_deferred_pagination() {
            let _ = self.core.flush_deferred_pagination();
        }
        if self.pending_body_pagination {
            self.core.repaginate_if_needed();
        }
        self.deferred_pagination_cell = None;
        self.pending_body_pagination = false;
        self.last_known_cursor_rect = None;
        self.revision = self.revision.saturating_add(1);
        self.last_edit_hint = HwpEditHint { dirty_band: None, flow_changed: true, deferred_pagination: false };
        true
    }

    fn flush_deferred_before_op(&mut self) {
        if self.deferred_pagination_cell.is_some() || self.core.has_deferred_pagination() {
            let _ = self.core.flush_deferred_pagination();
        }
        if self.pending_body_pagination {
            self.core.repaginate_if_needed();
        }
        self.deferred_pagination_cell = None;
        self.pending_body_pagination = false;
        self.last_known_cursor_rect = None;
    }

    fn cached_or_query_cursor_rect(&mut self, cursor: &HwpCursor) -> Option<HwpCursorRect> {
        if let Some((cached_cur, rect)) = &self.last_known_cursor_rect
            && cached_cur.same_paragraph(cursor)
        {
            return Some(*rect);
        }
        let rect = self.cursor_rect(cursor)?;
        self.last_known_cursor_rect = Some((cursor.clone(), rect));
        Some(rect)
    }

    /// Resolve external linked images relative to `dir`.
    pub fn load_external_images_from(&mut self, dir: &Path) {
        if self.core.populate_external_images_from_dir(dir) > 0 {
            self.undo_coalesce = None;
            self.revision = self.revision.saturating_add(1);
        }
    }

    /// End any active typing/deleting undo coalescing group so the next edit records a new snapshot.
    pub fn break_undo_group(&mut self) {
        self.undo_coalesce = None;
    }

    pub fn format(&self) -> HwpFormat {
        self.format
    }

    pub fn set_format(&mut self, format: HwpFormat) {
        self.format = format;
    }

    pub fn page_count(&self) -> u32 {
        self.core.page_count().max(1)
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn set_dirty(&mut self, dirty: bool) {
        self.dirty = dirty;
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    /// Render a 0-based page to SVG (via `rhwp`).
    pub fn render_page_svg(&self, page_index: u32) -> Result<String, HwpImportError> {
        self.core.render_page_svg_native(page_index).map_err(map_core_error)
    }

    /// Render a 0-based page to SVG for native desktop rasterization: omits embedded base64
    /// `@font-face` data (registered once in [`Self::fontdb`]) and optionally culls paint ops
    /// outside `dirty_y_band`.
    pub fn render_page_svg_desktop(&self, page_index: u32, dirty_y_band: Option<(f32, f32)>) -> Result<String, HwpImportError> {
        let band = dirty_y_band.map(|(a, b)| (f64::from(a), f64::from(b)));
        self.core.render_page_svg_desktop_native(page_index, band).map_err(map_core_error)
    }

    /// Render a 0-based page directly via `HwpSkiaRasterizer` into premultiplied RGBA8 pixels.
    pub fn render_page_rgba(&self, page_index: u32, scale: f32) -> Result<RenderedHwpPage, HwpImportError> {
        let tree = self.build_page_layer_tree(page_index)?;
        let rasterizer = HwpSkiaRasterizer::new(&self.embedded_font_data)?;
        rasterizer.render_page_timed(page_index, &tree, scale).map(|(page, _)| page)
    }

    /// Map page-local CSS pixel coordinates `(x, y)` on `page_index` to a logical caret.
    pub fn hit_test(&self, page_index: u32, x: f32, y: f32) -> Option<(HwpCursor, Option<HwpCursorRect>)> {
        let raw = self.core.hit_test_native(page_index, f64::from(x), f64::from(y)).ok()?;
        let v: Value = serde_json::from_str(&raw).ok()?;
        let section_idx = v.get("sectionIndex").and_then(Value::as_u64)? as usize;
        let para_idx = v.get("paragraphIndex").and_then(Value::as_u64).unwrap_or(0) as usize;
        let char_offset = v.get("charOffset").and_then(Value::as_u64).unwrap_or(0) as usize;
        let cell = parse_cell_target(&v);
        let rect = v.get("cursorRect").and_then(parse_cursor_rect_value);
        Some((HwpCursor { section_idx, para_idx, char_offset, cell }, rect))
    }

    /// Return the visual caret rectangle for `cursor`, if laid out on a page.
    pub fn cursor_rect(&self, cursor: &HwpCursor) -> Option<HwpCursorRect> {
        let raw = if let Some(cell) = &cursor.cell {
            self.core
                .get_cursor_rect_in_cell_native(
                    cursor.section_idx,
                    cell.parent_para_idx,
                    cell.control_idx,
                    cell.cell_idx,
                    cell.inner_para_idx(),
                    cursor.char_offset,
                )
                .ok()?
        } else {
            self.core.get_cursor_rect_native(cursor.section_idx, cursor.para_idx, cursor.char_offset).ok()?
        };
        let v: Value = serde_json::from_str(&raw).ok()?;
        parse_cursor_rect_value(&v)
    }

    /// Character count of the paragraph currently targeted by `cursor`.
    pub fn current_para_len(&self, cursor: &HwpCursor) -> usize {
        if let Some(cell) = &cursor.cell {
            if cell.cell_path.len() > 1 {
                let path = cell.as_tuples();
                // Bounded probe for nested cells; query APIs return actual slice up to total.
                self.core
                    .get_text_in_cell_by_path(cursor.section_idx, cell.parent_para_idx, &path, 0, usize::MAX)
                    .map(|s| s.chars().count())
                    .unwrap_or(0)
            } else {
                self.core
                    .get_cell_paragraph_length_native(cursor.section_idx, cell.parent_para_idx, cell.control_idx, cell.cell_idx, cell.cell_para_idx)
                    .unwrap_or(0)
            }
        } else {
            self.core.get_paragraph_length_native(cursor.section_idx, cursor.para_idx).unwrap_or(0)
        }
    }

    fn current_para_group_len(&self, cursor: &HwpCursor) -> usize {
        if let Some(cell) = &cursor.cell {
            self.core.get_cell_paragraph_count_native(cursor.section_idx, cell.parent_para_idx, cell.control_idx, cell.cell_idx).unwrap_or(1)
        } else {
            self.core.get_paragraph_count_native(cursor.section_idx).unwrap_or(1)
        }
    }

    fn set_cursor_para_in_group(&self, cursor: &mut HwpCursor, new_para_idx: usize, new_char_offset: usize) {
        if let Some(cell) = &mut cursor.cell {
            cell.set_inner_para_idx(new_para_idx);
        } else {
            cursor.para_idx = new_para_idx;
        }
        cursor.char_offset = new_char_offset;
    }

    fn current_para_in_group(&self, cursor: &HwpCursor) -> usize {
        cursor.cell.as_ref().map_or(cursor.para_idx, HwpCellTarget::inner_para_idx)
    }

    /// Extract plain text in `[start..end]` from the paragraph under `cursor`.
    pub fn get_text_in_current_para(&self, cursor: &HwpCursor, start: usize, end: usize) -> Option<String> {
        let (start, end) = (start.min(end), start.max(end));
        let count = end.saturating_sub(start);
        if count == 0 {
            return Some(String::new());
        }
        if let Some(cell) = &cursor.cell {
            if cell.cell_path.len() > 1 {
                let path = cell.as_tuples();
                self.core.get_text_in_cell_by_path(cursor.section_idx, cell.parent_para_idx, &path, start, count).ok()
            } else {
                self.core
                    .get_text_in_cell_native(
                        cursor.section_idx,
                        cell.parent_para_idx,
                        cell.control_idx,
                        cell.cell_idx,
                        cell.cell_para_idx,
                        start,
                        count,
                    )
                    .ok()
            }
        } else {
            self.core.get_text_range_native(cursor.section_idx, cursor.para_idx, start, count).ok()
        }
    }

    /// Move caret one character left (crossing paragraph boundary if possible).
    pub fn move_left(&self, cursor: &mut HwpCursor) {
        if cursor.char_offset > 0 {
            cursor.char_offset -= 1;
            return;
        }
        let idx = self.current_para_in_group(cursor);
        if idx > 0 && cursor.cell.as_ref().is_none_or(|c| c.cell_path.len() <= 1) {
            self.set_cursor_para_in_group(cursor, idx - 1, 0);
            let prev_len = self.current_para_len(cursor);
            cursor.char_offset = prev_len;
        }
    }

    /// Move caret one character right (crossing paragraph boundary if possible).
    pub fn move_right(&self, cursor: &mut HwpCursor) {
        let len = self.current_para_len(cursor);
        if cursor.char_offset < len {
            cursor.char_offset += 1;
            return;
        }
        let idx = self.current_para_in_group(cursor);
        let total = self.current_para_group_len(cursor);
        if idx + 1 < total && cursor.cell.as_ref().is_none_or(|c| c.cell_path.len() <= 1) {
            self.set_cursor_para_in_group(cursor, idx + 1, 0);
        }
    }

    pub fn move_home(&self, cursor: &mut HwpCursor) {
        cursor.char_offset = 0;
    }

    pub fn move_end(&self, cursor: &mut HwpCursor) {
        cursor.char_offset = self.current_para_len(cursor);
    }

    /// Move caret vertically using page hit-testing, falling back to adjacent paragraph.
    pub fn move_vertical(&self, cursor: &mut HwpCursor, down: bool) {
        if let Some(rect) = self.cursor_rect(cursor) {
            let probe_y = if down { rect.y + rect.height * 1.4 } else { rect.y - rect.height * 0.6 };
            if probe_y >= 0.0
                && let Some((hit, _)) = self.hit_test(rect.page_index, rect.x, probe_y)
                && &hit != cursor
            {
                *cursor = hit;
                return;
            }
            if down && rect.page_index + 1 < self.page_count() {
                if let Some((hit, _)) = self.hit_test(rect.page_index + 1, rect.x, 40.0) {
                    *cursor = hit;
                    return;
                }
            } else if !down
                && rect.page_index > 0
                && let Some((hit, _)) = self.hit_test(rect.page_index - 1, rect.x, 960.0)
            {
                *cursor = hit;
                return;
            }
        }
        let idx = self.current_para_in_group(cursor);
        let total = self.current_para_group_len(cursor);
        if down && idx + 1 < total && cursor.cell.as_ref().is_none_or(|c| c.cell_path.len() <= 1) {
            self.set_cursor_para_in_group(cursor, idx + 1, cursor.char_offset);
            cursor.char_offset = cursor.char_offset.min(self.current_para_len(cursor));
        } else if !down && idx > 0 && cursor.cell.as_ref().is_none_or(|c| c.cell_path.len() <= 1) {
            self.set_cursor_para_in_group(cursor, idx - 1, cursor.char_offset);
            cursor.char_offset = cursor.char_offset.min(self.current_para_len(cursor));
        }
    }

    fn record_undo_snapshot(&mut self, snap_id: u32, saved_cursor: HwpCursor) {
        self.undo_coalesce = None;
        for (redo_id, _) in self.redo_stack.drain(..) {
            self.core.discard_snapshot_native(redo_id);
        }
        self.undo_stack.push((snap_id, saved_cursor));
        while self.undo_stack.len() > MAX_UNDO_SNAPSHOTS {
            let (old_id, _) = self.undo_stack.remove(0);
            self.core.discard_snapshot_native(old_id);
        }
        self.finish_mutation();
    }

    fn can_coalesce(&self, kind: UndoCoalesceKind, cursor: &HwpCursor, now: std::time::Instant) -> bool {
        if self.undo_stack.is_empty() || !self.redo_stack.is_empty() {
            return false;
        }
        self.undo_coalesce.as_ref().is_some_and(|prev| {
            prev.kind == kind && prev.expected_cursor == *cursor && now.saturating_duration_since(prev.last_at) <= UNDO_COALESCE_WINDOW
        })
    }

    fn with_coalesced_undo<T>(
        &mut self,
        op: &'static str,
        kind: UndoCoalesceKind,
        coalesce_allowed: bool,
        saved_cursor: HwpCursor,
        f: impl FnOnce(&mut rhwp::DocumentCore) -> Result<T, HwpImportError>,
    ) -> Result<T, HwpImportError> {
        let perf_start = hwp_perf_enabled().then(std::time::Instant::now);
        let now = std::time::Instant::now();
        if coalesce_allowed && self.can_coalesce(kind, &saved_cursor, now) {
            let res = match f(&mut self.core) {
                Ok(value) => {
                    self.finish_mutation();
                    Ok(value)
                }
                Err(err) => {
                    self.undo_coalesce = None;
                    Err(err)
                }
            };
            if let Some(t0) = perf_start {
                log_hwp_perf(format_args!("edit={op} total={:.2}ms coalesced=true ok={}", t0.elapsed().as_secs_f64() * 1000.0, res.is_ok()));
            }
            return res;
        }
        self.with_undo_snapshot(op, saved_cursor, f)
    }

    fn with_undo_snapshot<T>(
        &mut self,
        op: &'static str,
        saved_cursor: HwpCursor,
        f: impl FnOnce(&mut rhwp::DocumentCore) -> Result<T, HwpImportError>,
    ) -> Result<T, HwpImportError> {
        let perf_start = hwp_perf_enabled().then(std::time::Instant::now);
        let snap_id = self.core.save_snapshot_native();
        let res = match f(&mut self.core) {
            Ok(value) => {
                self.record_undo_snapshot(snap_id, saved_cursor);
                Ok(value)
            }
            Err(err) => {
                self.core.discard_snapshot_native(snap_id);
                Err(err)
            }
        };
        if let Some(t0) = perf_start {
            log_hwp_perf(format_args!("edit={op} total={:.2}ms coalesced=false ok={}", t0.elapsed().as_secs_f64() * 1000.0, res.is_ok()));
        }
        res
    }

    fn finish_mutation(&mut self) {
        self.dirty = true;
        self.revision = self.revision.saturating_add(1);
    }

    /// Undo the last editing action and restore its caret position.
    pub fn undo(&mut self, cursor: &mut HwpCursor) -> bool {
        let perf_start = hwp_perf_enabled().then(std::time::Instant::now);
        self.undo_coalesce = None;
        if self.undo_stack.is_empty() {
            return false;
        }
        self.flush_deferred_before_op();
        let Some((snap_id, saved_cursor)) = self.undo_stack.pop() else {
            return false;
        };
        let redo_id = self.core.save_snapshot_native();
        let redo_cursor = cursor.clone();
        if self.core.restore_snapshot_native(snap_id).is_err() {
            self.core.discard_snapshot_native(redo_id);
            return false;
        }
        self.core.discard_snapshot_native(snap_id);
        self.redo_stack.push((redo_id, redo_cursor));
        *cursor = saved_cursor;
        self.last_edit_hint = HwpEditHint { dirty_band: None, flow_changed: true, deferred_pagination: false };
        self.finish_mutation();
        if let Some(t0) = perf_start {
            log_hwp_perf(format_args!("edit=undo total={:.2}ms coalesced=false ok=true", t0.elapsed().as_secs_f64() * 1000.0));
        }
        true
    }

    /// Redo the last undone action and restore its caret position.
    pub fn redo(&mut self, cursor: &mut HwpCursor) -> bool {
        let perf_start = hwp_perf_enabled().then(std::time::Instant::now);
        self.undo_coalesce = None;
        if self.redo_stack.is_empty() {
            return false;
        }
        self.flush_deferred_before_op();
        let Some((snap_id, saved_cursor)) = self.redo_stack.pop() else {
            return false;
        };
        let undo_id = self.core.save_snapshot_native();
        let undo_cursor = cursor.clone();
        if self.core.restore_snapshot_native(snap_id).is_err() {
            self.core.discard_snapshot_native(undo_id);
            return false;
        }
        self.core.discard_snapshot_native(snap_id);
        self.undo_stack.push((undo_id, undo_cursor));
        *cursor = saved_cursor;
        self.last_edit_hint = HwpEditHint { dirty_band: None, flow_changed: true, deferred_pagination: false };
        self.finish_mutation();
        if let Some(t0) = perf_start {
            log_hwp_perf(format_args!("edit=redo total={:.2}ms coalesced=false ok=true", t0.elapsed().as_secs_f64() * 1000.0));
        }
        true
    }

    /// Insert `text` at `cursor`, advancing `cursor.char_offset` by the inserted char count.
    pub fn insert_text(&mut self, cursor: &mut HwpCursor, text: &str) -> Result<(), HwpImportError> {
        if text.is_empty() {
            return Ok(());
        }
        let has_newline = text.contains('\n') || text.contains('\r');
        let has_tab = text.contains('\t');
        let has_whitespace = text.chars().any(char::is_whitespace);
        let char_count = text.chars().count();
        let short_typing = !has_newline && char_count <= 4;
        let local_candidate = !has_newline && !has_tab && char_count <= 8;

        let target_cell_key = cursor.cell.as_ref().filter(|c| c.cell_path.len() <= 1).map(|c| cell_key(c, cursor.section_idx));
        if self.deferred_pagination_cell.is_some() && self.deferred_pagination_cell != target_cell_key {
            let _ = self.flush_deferred_pagination();
        }

        let rect_before = if local_candidate { self.cached_or_query_cursor_rect(cursor) } else { None };
        let saved = cursor.clone();
        let (raw, used_body_local, used_cell_deferred) =
            self.with_coalesced_undo("insert_text", UndoCoalesceKind::Insert, short_typing, saved.clone(), |core| {
                if let Some(cell) = &saved.cell {
                    if cell.cell_path.len() > 1 {
                        let path = cell.as_tuples();
                        let raw = core
                            .insert_text_in_cell_by_path(saved.section_idx, cell.parent_para_idx, &path, saved.char_offset, text)
                            .map_err(map_core_error)?;
                        Ok((raw, false, false))
                    } else if local_candidate {
                        let raw = core
                            .insert_text_in_cell_native_deferred_pagination(
                                saved.section_idx,
                                cell.parent_para_idx,
                                cell.control_idx,
                                cell.cell_idx,
                                cell.cell_para_idx,
                                saved.char_offset,
                                text,
                            )
                            .map_err(map_core_error)?;
                        Ok((raw, false, true))
                    } else {
                        let raw = core
                            .insert_text_in_cell_native(
                                saved.section_idx,
                                cell.parent_para_idx,
                                cell.control_idx,
                                cell.cell_idx,
                                cell.cell_para_idx,
                                saved.char_offset,
                                text,
                            )
                            .map_err(map_core_error)?;
                        Ok((raw, false, false))
                    }
                } else if local_candidate {
                    match core.replace_body_text_local_native(saved.section_idx, saved.para_idx, saved.char_offset, 0, text) {
                        Ok(raw) => Ok((raw, true, false)),
                        Err(_) => {
                            let raw = core.insert_text_native(saved.section_idx, saved.para_idx, saved.char_offset, text).map_err(map_core_error)?;
                            Ok((raw, false, false))
                        }
                    }
                } else {
                    let raw = core.insert_text_native(saved.section_idx, saved.para_idx, saved.char_offset, text).map_err(map_core_error)?;
                    Ok((raw, false, false))
                }
            })?;
        let meta = parse_edit_meta(&raw);
        let fallback_offset = cursor.char_offset.saturating_add(char_count);
        cursor.char_offset = meta.char_offset.unwrap_or(fallback_offset);

        if used_body_local {
            self.deferred_pagination_cell = None;
            if !meta.flow_changed {
                self.pending_body_pagination |= meta.document_pagination_pending;
                let dirty_band = compute_dirty_band_from_rect(rect_before, meta.affected_page_index, 4.0);
                if let Some(r) = rect_before
                    && dirty_band.is_some()
                {
                    self.last_known_cursor_rect = Some((cursor.clone(), r));
                } else {
                    self.last_known_cursor_rect = None;
                }
                self.last_edit_hint =
                    HwpEditHint { dirty_band, flow_changed: dirty_band.is_none(), deferred_pagination: self.pending_body_pagination };
            } else {
                self.pending_body_pagination = false;
                self.last_known_cursor_rect = None;
                self.last_edit_hint = HwpEditHint { dirty_band: None, flow_changed: true, deferred_pagination: false };
            }
        } else if used_cell_deferred {
            if meta.cell_flow_changed {
                let _ = self.core.flush_deferred_pagination();
                self.deferred_pagination_cell = None;
                self.pending_body_pagination = false;
                self.last_known_cursor_rect = None;
                self.last_edit_hint = HwpEditHint { dirty_band: None, flow_changed: true, deferred_pagination: false };
            } else {
                self.deferred_pagination_cell = target_cell_key;
                let dirty_band = compute_dirty_band_from_rect(rect_before, None, 8.0);
                if let Some(r) = rect_before
                    && dirty_band.is_some()
                {
                    self.last_known_cursor_rect = Some((cursor.clone(), r));
                } else {
                    self.last_known_cursor_rect = None;
                }
                self.last_edit_hint = HwpEditHint { dirty_band, flow_changed: dirty_band.is_none(), deferred_pagination: true };
            }
        } else {
            self.deferred_pagination_cell = None;
            self.pending_body_pagination = false;
            self.last_known_cursor_rect = None;
            self.last_edit_hint = HwpEditHint { dirty_band: None, flow_changed: true, deferred_pagination: false };
        }

        if short_typing && !has_whitespace {
            self.undo_coalesce =
                Some(UndoCoalesceState { kind: UndoCoalesceKind::Insert, expected_cursor: cursor.clone(), last_at: std::time::Instant::now() });
        } else {
            self.undo_coalesce = None;
        }
        Ok(())
    }

    /// Delete characters `[start..end)` inside the paragraph under `cursor`.
    pub fn delete_range_in_current_para(&mut self, cursor: &mut HwpCursor, start: usize, end: usize) -> Result<(), HwpImportError> {
        let (start, end) = (start.min(end), start.max(end));
        let count = end.saturating_sub(start);
        if count == 0 {
            return Ok(());
        }
        self.flush_deferred_before_op();
        let saved = cursor.clone();
        self.with_undo_snapshot("delete_range", saved.clone(), |core| delete_count_in_core(core, &saved, start, count))?;
        cursor.char_offset = start;
        self.last_edit_hint = HwpEditHint { dirty_band: None, flow_changed: true, deferred_pagination: false };
        Ok(())
    }

    fn delete_one_char_local(
        &mut self,
        op: &'static str,
        kind: UndoCoalesceKind,
        cursor: &mut HwpCursor,
        target: usize,
        next_char_offset: usize,
    ) -> Result<(), HwpImportError> {
        let target_cell_key = cursor.cell.as_ref().filter(|c| c.cell_path.len() <= 1).map(|c| cell_key(c, cursor.section_idx));
        if self.deferred_pagination_cell.is_some() && self.deferred_pagination_cell != target_cell_key {
            let _ = self.flush_deferred_pagination();
        }
        let rect_before = self.cached_or_query_cursor_rect(cursor);
        let saved = cursor.clone();
        let (raw, used_body_local, used_cell_deferred) = self.with_coalesced_undo(op, kind, true, saved.clone(), |core| {
            if let Some(cell) = &saved.cell {
                if cell.cell_path.len() > 1 {
                    let path = cell.as_tuples();
                    let raw = core.delete_text_in_cell_by_path(saved.section_idx, cell.parent_para_idx, &path, target, 1).map_err(map_core_error)?;
                    Ok((raw, false, false))
                } else {
                    let raw = core
                        .delete_text_in_cell_native_deferred_pagination(
                            saved.section_idx,
                            cell.parent_para_idx,
                            cell.control_idx,
                            cell.cell_idx,
                            cell.cell_para_idx,
                            target,
                            1,
                        )
                        .map_err(map_core_error)?;
                    Ok((raw, false, true))
                }
            } else {
                match core.replace_body_text_local_native(saved.section_idx, saved.para_idx, target, 1, "") {
                    Ok(raw) => Ok((raw, true, false)),
                    Err(_) => {
                        let raw = core.delete_text_native(saved.section_idx, saved.para_idx, target, 1).map_err(map_core_error)?;
                        Ok((raw, false, false))
                    }
                }
            }
        })?;
        cursor.char_offset = next_char_offset;
        let meta = parse_edit_meta(&raw);
        if used_body_local {
            self.deferred_pagination_cell = None;
            if !meta.flow_changed {
                self.pending_body_pagination |= meta.document_pagination_pending;
                let dirty_band = compute_dirty_band_from_rect(rect_before, meta.affected_page_index, 4.0);
                if let Some(r) = rect_before
                    && dirty_band.is_some()
                {
                    self.last_known_cursor_rect = Some((cursor.clone(), r));
                } else {
                    self.last_known_cursor_rect = None;
                }
                self.last_edit_hint =
                    HwpEditHint { dirty_band, flow_changed: dirty_band.is_none(), deferred_pagination: self.pending_body_pagination };
            } else {
                self.pending_body_pagination = false;
                self.last_known_cursor_rect = None;
                self.last_edit_hint = HwpEditHint { dirty_band: None, flow_changed: true, deferred_pagination: false };
            }
        } else if used_cell_deferred {
            if meta.cell_flow_changed {
                let _ = self.core.flush_deferred_pagination();
                self.deferred_pagination_cell = None;
                self.pending_body_pagination = false;
                self.last_known_cursor_rect = None;
                self.last_edit_hint = HwpEditHint { dirty_band: None, flow_changed: true, deferred_pagination: false };
            } else {
                self.deferred_pagination_cell = target_cell_key;
                let dirty_band = compute_dirty_band_from_rect(rect_before, None, 8.0);
                if let Some(r) = rect_before
                    && dirty_band.is_some()
                {
                    self.last_known_cursor_rect = Some((cursor.clone(), r));
                } else {
                    self.last_known_cursor_rect = None;
                }
                self.last_edit_hint = HwpEditHint { dirty_band, flow_changed: dirty_band.is_none(), deferred_pagination: true };
            }
        } else {
            self.deferred_pagination_cell = None;
            self.pending_body_pagination = false;
            self.last_known_cursor_rect = None;
            self.last_edit_hint = HwpEditHint { dirty_band: None, flow_changed: true, deferred_pagination: false };
        }
        self.undo_coalesce = Some(UndoCoalesceState { kind, expected_cursor: cursor.clone(), last_at: std::time::Instant::now() });
        Ok(())
    }

    /// Handle Backspace at `cursor`, merging with the previous paragraph at offset 0.
    pub fn delete_backward(&mut self, cursor: &mut HwpCursor) -> Result<(), HwpImportError> {
        if cursor.char_offset > 0 {
            let target = cursor.char_offset - 1;
            return self.delete_one_char_local("delete_backward", UndoCoalesceKind::DeleteBackward, cursor, target, target);
        }
        if let Some(cell) = cursor.cell.clone() {
            if cell.inner_para_idx() == 0 {
                return Ok(());
            }
            self.flush_deferred_before_op();
            let saved = cursor.clone();
            let raw = self.with_undo_snapshot("delete_backward", saved.clone(), |core| {
                let res = if cell.cell_path.len() > 1 {
                    let path = cell.as_tuples();
                    core.merge_paragraph_in_cell_by_path(saved.section_idx, cell.parent_para_idx, &path)
                } else {
                    core.merge_paragraph_in_cell_native(saved.section_idx, cell.parent_para_idx, cell.control_idx, cell.cell_idx, cell.cell_para_idx)
                };
                res.map_err(map_core_error)
            })?;
            let new_idx = json_usize_field(&raw, "cellParaIndex").unwrap_or_else(|| cell.inner_para_idx().saturating_sub(1));
            let new_off = json_usize_field(&raw, "charOffset").unwrap_or(0);
            if let Some(c) = &mut cursor.cell {
                c.set_inner_para_idx(new_idx);
            }
            cursor.char_offset = new_off;
            self.last_edit_hint = HwpEditHint { dirty_band: None, flow_changed: true, deferred_pagination: false };
            return Ok(());
        }
        if cursor.para_idx == 0 {
            return Ok(());
        }
        self.flush_deferred_before_op();
        let saved = cursor.clone();
        let raw = self.with_undo_snapshot("delete_backward", saved.clone(), |core| {
            core.merge_paragraph_native(saved.section_idx, saved.para_idx).map_err(map_core_error)
        })?;
        cursor.para_idx = json_usize_field(&raw, "paraIdx").unwrap_or(cursor.para_idx - 1);
        cursor.char_offset = json_usize_field(&raw, "charOffset").unwrap_or(0);
        self.last_edit_hint = HwpEditHint { dirty_band: None, flow_changed: true, deferred_pagination: false };
        Ok(())
    }

    /// Handle Delete at `cursor`, merging with the next paragraph when at paragraph end.
    pub fn delete_forward(&mut self, cursor: &mut HwpCursor) -> Result<(), HwpImportError> {
        let len = self.current_para_len(cursor);
        if cursor.char_offset < len {
            let target = cursor.char_offset;
            return self.delete_one_char_local("delete_forward", UndoCoalesceKind::DeleteForward, cursor, target, target);
        }
        let cur_idx = self.current_para_in_group(cursor);
        let group_len = self.current_para_group_len(cursor);
        if cur_idx + 1 >= group_len {
            return Ok(());
        }
        self.flush_deferred_before_op();
        let saved = cursor.clone();
        self.with_undo_snapshot("delete_forward", saved.clone(), |core| {
            if let Some(cell) = &saved.cell {
                if cell.cell_path.len() > 1 {
                    let mut path = cell.as_tuples();
                    if let Some(last) = path.last_mut() {
                        last.2 = cur_idx + 1;
                    }
                    let _ = core.merge_paragraph_in_cell_by_path(saved.section_idx, cell.parent_para_idx, &path).map_err(map_core_error)?;
                } else {
                    let _ = core
                        .merge_paragraph_in_cell_native(
                            saved.section_idx,
                            cell.parent_para_idx,
                            cell.control_idx,
                            cell.cell_idx,
                            cell.cell_para_idx + 1,
                        )
                        .map_err(map_core_error)?;
                }
            } else {
                let _ = core.merge_paragraph_native(saved.section_idx, saved.para_idx + 1).map_err(map_core_error)?;
            }
            Ok(())
        })?;
        self.last_edit_hint = HwpEditHint { dirty_band: None, flow_changed: true, deferred_pagination: false };
        Ok(())
    }

    /// Split the paragraph at `cursor` (Enter key).
    pub fn split_paragraph(&mut self, cursor: &mut HwpCursor) -> Result<(), HwpImportError> {
        self.flush_deferred_before_op();
        let saved = cursor.clone();
        if let Some(cell) = cursor.cell.clone() {
            let raw = self.with_undo_snapshot("split_paragraph", saved.clone(), |core| {
                let res = if cell.cell_path.len() > 1 {
                    let path = cell.as_tuples();
                    core.split_paragraph_in_cell_by_path(saved.section_idx, cell.parent_para_idx, &path, saved.char_offset, None)
                } else {
                    core.split_paragraph_in_cell_native(
                        saved.section_idx,
                        cell.parent_para_idx,
                        cell.control_idx,
                        cell.cell_idx,
                        cell.cell_para_idx,
                        saved.char_offset,
                        None,
                    )
                };
                res.map_err(map_core_error)
            })?;
            let new_idx = json_usize_field(&raw, "cellParaIndex").unwrap_or_else(|| cell.inner_para_idx() + 1);
            if let Some(c) = &mut cursor.cell {
                c.set_inner_para_idx(new_idx);
            }
            cursor.char_offset = 0;
            self.last_edit_hint = HwpEditHint { dirty_band: None, flow_changed: true, deferred_pagination: false };
            return Ok(());
        }
        let raw = self.with_undo_snapshot("split_paragraph", saved.clone(), |core| {
            core.split_paragraph_native(saved.section_idx, saved.para_idx, saved.char_offset, None).map_err(map_core_error)
        })?;
        cursor.para_idx = json_usize_field(&raw, "paraIdx").unwrap_or(cursor.para_idx + 1);
        cursor.char_offset = json_usize_field(&raw, "charOffset").unwrap_or(0);
        self.last_edit_hint = HwpEditHint { dirty_band: None, flow_changed: true, deferred_pagination: false };
        Ok(())
    }

    /// Query character properties at `cursor`.
    pub fn char_props_at(&mut self, cursor: &HwpCursor) -> HwpCharProps {
        let raw = if let Some(cell) = &cursor.cell {
            if cell.cell_path.len() > 1 {
                let path = cell.as_tuples();
                self.core.get_cell_char_properties_at_by_path(cursor.section_idx, cell.parent_para_idx, &path, cursor.char_offset)
            } else {
                self.core.get_cell_char_properties_at_native(
                    cursor.section_idx,
                    cell.parent_para_idx,
                    cell.control_idx,
                    cell.cell_idx,
                    cell.cell_para_idx,
                    cursor.char_offset,
                )
            }
        } else {
            self.core.get_char_properties_at_native(cursor.section_idx, cursor.para_idx, cursor.char_offset)
        };
        let Ok(json_str) = raw else {
            return HwpCharProps::default();
        };
        let Ok(v) = serde_json::from_str::<Value>(&json_str) else {
            return HwpCharProps::default();
        };
        HwpCharProps {
            font_family: v.get("fontFamily").and_then(Value::as_str).unwrap_or_default().to_string(),
            font_size_hwp: v.get("fontSize").and_then(Value::as_i64).unwrap_or(1000) as i32,
            bold: v.get("bold").and_then(Value::as_bool).unwrap_or(false),
            italic: v.get("italic").and_then(Value::as_bool).unwrap_or(false),
            underline: v.get("underline").and_then(Value::as_bool).unwrap_or(false),
            strikethrough: v.get("strikethrough").and_then(Value::as_bool).unwrap_or(false),
        }
    }

    /// Query paragraph properties at `cursor`.
    pub fn para_props_at(&self, cursor: &HwpCursor) -> HwpParaProps {
        let raw = if let Some(cell) = &cursor.cell {
            self.core.get_cell_para_properties_at_native(
                cursor.section_idx,
                cell.parent_para_idx,
                cell.control_idx,
                cell.cell_idx,
                cell.inner_para_idx(),
            )
        } else {
            self.core.get_para_properties_at_native(cursor.section_idx, cursor.para_idx)
        };
        let Ok(json_str) = raw else {
            return HwpParaProps::default();
        };
        let Ok(v) = serde_json::from_str::<Value>(&json_str) else {
            return HwpParaProps::default();
        };
        HwpParaProps { alignment: v.get("alignment").and_then(Value::as_str).unwrap_or("justify").to_string() }
    }

    /// Apply JSON character format properties (e.g. `{"bold":true}`) over `range` or current paragraph.
    pub fn apply_char_format(&mut self, cursor: &HwpCursor, range: Option<(usize, usize)>, props: &Value) -> Result<(), HwpImportError> {
        let (start, end) = match range {
            Some((a, b)) if a != b => (a.min(b), a.max(b)),
            _ => {
                let len = self.current_para_len(cursor);
                if len == 0 {
                    return Ok(());
                }
                (0, len)
            }
        };
        self.flush_deferred_before_op();
        let props_json = props.to_string();
        let saved = cursor.clone();
        self.with_undo_snapshot("apply_char_format", saved.clone(), |core| {
            let res = if let Some(cell) = &saved.cell {
                if cell.cell_path.len() > 1 {
                    let path = cell.as_tuples();
                    core.apply_char_format_in_cell_by_path(saved.section_idx, cell.parent_para_idx, &path, start, end, &props_json)
                } else {
                    core.apply_char_format_in_cell_native(
                        saved.section_idx,
                        cell.parent_para_idx,
                        cell.control_idx,
                        cell.cell_idx,
                        cell.cell_para_idx,
                        start,
                        end,
                        &props_json,
                    )
                }
            } else {
                core.apply_char_format_native(saved.section_idx, saved.para_idx, start, end, &props_json)
            };
            res.map(|_| ()).map_err(map_core_error)
        })?;
        self.last_edit_hint = HwpEditHint { dirty_band: None, flow_changed: true, deferred_pagination: false };
        Ok(())
    }

    /// Apply JSON paragraph format properties (e.g. `{"alignment":"center"}`) at `cursor`.
    pub fn apply_para_format(&mut self, cursor: &HwpCursor, props: &Value) -> Result<(), HwpImportError> {
        self.flush_deferred_before_op();
        let props_json = props.to_string();
        let saved = cursor.clone();
        self.with_undo_snapshot("apply_para_format", saved.clone(), |core| {
            let res = if let Some(cell) = &saved.cell {
                core.apply_para_format_in_cell_native(
                    saved.section_idx,
                    cell.parent_para_idx,
                    cell.control_idx,
                    cell.cell_idx,
                    cell.inner_para_idx(),
                    &props_json,
                )
            } else {
                core.apply_para_format_native(saved.section_idx, saved.para_idx, &props_json)
            };
            res.map(|_| ()).map_err(map_core_error)
        })?;
        self.last_edit_hint = HwpEditHint { dirty_band: None, flow_changed: true, deferred_pagination: false };
        Ok(())
    }

    pub fn toggle_bold(&mut self, cursor: &HwpCursor, range: Option<(usize, usize)>) -> Result<(), HwpImportError> {
        let props = self.char_props_at(cursor);
        self.apply_char_format(cursor, range, &json!({"bold": !props.bold}))
    }

    pub fn toggle_italic(&mut self, cursor: &HwpCursor, range: Option<(usize, usize)>) -> Result<(), HwpImportError> {
        let props = self.char_props_at(cursor);
        self.apply_char_format(cursor, range, &json!({"italic": !props.italic}))
    }

    pub fn toggle_underline(&mut self, cursor: &HwpCursor, range: Option<(usize, usize)>) -> Result<(), HwpImportError> {
        let props = self.char_props_at(cursor);
        self.apply_char_format(cursor, range, &json!({"underline": !props.underline}))
    }

    pub fn toggle_strikethrough(&mut self, cursor: &HwpCursor, range: Option<(usize, usize)>) -> Result<(), HwpImportError> {
        let props = self.char_props_at(cursor);
        self.apply_char_format(cursor, range, &json!({"strikethrough": !props.strikethrough}))
    }

    pub fn adjust_font_size(&mut self, cursor: &HwpCursor, range: Option<(usize, usize)>, delta_hwp: i32) -> Result<(), HwpImportError> {
        let props = self.char_props_at(cursor);
        let next = (props.font_size_hwp + delta_hwp).clamp(500, 7200);
        self.apply_char_format(cursor, range, &json!({"fontSize": next}))
    }

    pub fn set_alignment(&mut self, cursor: &HwpCursor, alignment: &str) -> Result<(), HwpImportError> {
        self.apply_para_format(cursor, &json!({"alignment": alignment}))
    }

    /// Serialize the current document back to `.hwp` or `.hwpx` bytes.
    pub fn export_bytes(&self, target_format: Option<HwpFormat>) -> Result<Vec<u8>, HwpImportError> {
        match target_format.unwrap_or(self.format) {
            HwpFormat::Hwpx => self.core.export_hwpx_native().map_err(map_core_error),
            HwpFormat::Hwp => self.core.export_hwp_with_adapter().map_err(map_core_error),
        }
    }

    /// Export all pages as a native PDF via `rhwp`.
    pub fn export_pdf(&self) -> Result<Vec<u8>, HwpImportError> {
        let pages: Vec<u32> = (0..self.core.page_count()).collect();
        self.core.render_pages_pdf_native(&pages).map_err(map_core_error)
    }

    /// Convert the current edited `rhwp` state into a WordCraft `Document`.
    pub fn to_wordcraft_doc(&self) -> Result<wordcraft_doc::Document, HwpImportError> {
        let bytes = self.export_bytes(None)?;
        crate::read(&bytes)
    }

    // ─── Multi-paragraph selection & operations ────────────────────────────────

    fn cursor_at_para_in_group(&self, base: &HwpCursor, para_idx: usize, char_offset: usize) -> HwpCursor {
        let mut out = base.clone();
        self.set_cursor_para_in_group(&mut out, para_idx, char_offset);
        out
    }

    /// Compute `(start, end)` spanning the entire current container (body section or current cell).
    pub fn select_all_range(&self, cursor: &HwpCursor) -> Option<(HwpCursor, HwpCursor)> {
        let group_len = self.current_para_group_len(cursor);
        if group_len == 0 {
            return None;
        }
        let start = self.cursor_at_para_in_group(cursor, 0, 0);
        let mut end = self.cursor_at_para_in_group(cursor, group_len - 1, 0);
        end.char_offset = self.current_para_len(&end);
        normalize_selection(&start, &end)
    }

    /// Compute page-local highlight rectangles for a selection (single- or multi-paragraph, body or cell).
    pub fn selection_rects(&self, a: &HwpCursor, b: &HwpCursor) -> Vec<HwpSelectionRect> {
        let Some((start, end)) = normalize_selection(a, b) else {
            return Vec::new();
        };
        let raw = match (&start.cell, &end.cell) {
            (None, None) => {
                self.core.get_selection_rects_native(start.section_idx, start.para_idx, start.char_offset, end.para_idx, end.char_offset, None, None)
            }
            (Some(sc), Some(ec)) if sc.cell_path.len() <= 1 && ec.cell_path.len() <= 1 => self.core.get_selection_rects_native(
                start.section_idx,
                sc.inner_para_idx(),
                start.char_offset,
                ec.inner_para_idx(),
                end.char_offset,
                Some((sc.parent_para_idx, sc.control_idx, sc.cell_idx)),
                None,
            ),
            (Some(sc), Some(ec)) => {
                let path_json = cell_path_to_json(&sc.as_tuples());
                self.core.get_selection_rects_in_cell_by_path_native(
                    start.section_idx,
                    sc.parent_para_idx,
                    &path_json,
                    sc.inner_para_idx(),
                    start.char_offset,
                    ec.inner_para_idx(),
                    end.char_offset,
                    None,
                )
            }
            _ => return Vec::new(),
        };
        let Ok(json_str) = raw else {
            return Vec::new();
        };
        let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(&json_str) else {
            return Vec::new();
        };
        arr.into_iter()
            .filter_map(|v| {
                let page_index = v.get("pageIndex").and_then(Value::as_u64)? as u32;
                let x = v.get("x").and_then(Value::as_f64)? as f32;
                let y = v.get("y").and_then(Value::as_f64)? as f32;
                let width = v.get("width").and_then(Value::as_f64)? as f32;
                let height = v.get("height").and_then(Value::as_f64)? as f32;
                (width > 0.0 || height > 0.0).then_some(HwpSelectionRect { page_index, x, y, width: width.max(2.0), height: height.max(4.0) })
            })
            .collect()
    }

    /// Extract plain text across a single- or multi-paragraph selection, joining paragraphs with `\n`.
    pub fn get_text_in_selection(&self, a: &HwpCursor, b: &HwpCursor) -> Option<String> {
        let (start, end) = normalize_selection(a, b)?;
        if start.same_paragraph(&end) {
            return self.get_text_in_current_para(&start, start.char_offset, end.char_offset);
        }
        let p_start = start.para_in_container();
        let p_end = end.para_in_container();
        let mut parts = Vec::with_capacity(p_end.saturating_sub(p_start) + 1);
        for p in p_start..=p_end {
            let cur = self.cursor_at_para_in_group(&start, p, 0);
            let len = self.current_para_len(&cur);
            let (from, to) = if p == p_start {
                (start.char_offset.min(len), len)
            } else if p == p_end {
                (0, end.char_offset.min(len))
            } else {
                (0, len)
            };
            parts.push(self.get_text_in_current_para(&cur, from, to).unwrap_or_default());
        }
        Some(parts.join("\n"))
    }

    /// Delete a single- or multi-paragraph selection as one undoable operation.
    pub fn delete_selection(&mut self, cursor: &mut HwpCursor, a: &HwpCursor, b: &HwpCursor) -> Result<(), HwpImportError> {
        let Some((start, end)) = normalize_selection(a, b) else {
            return Ok(());
        };
        if start.same_paragraph(&end) {
            let mut target = start.clone();
            self.delete_range_in_current_para(&mut target, start.char_offset, end.char_offset)?;
            *cursor = target;
            return Ok(());
        }
        self.flush_deferred_before_op();
        let saved = cursor.clone();
        self.with_undo_snapshot("delete_selection", saved, |core| {
            let res = match (&start.cell, &end.cell) {
                (None, None) => core.delete_range_native(start.section_idx, start.para_idx, start.char_offset, end.para_idx, end.char_offset, None),
                (Some(sc), Some(ec)) if sc.cell_path.len() <= 1 && ec.cell_path.len() <= 1 => core.delete_range_native(
                    start.section_idx,
                    sc.inner_para_idx(),
                    start.char_offset,
                    ec.inner_para_idx(),
                    end.char_offset,
                    Some((sc.parent_para_idx, sc.control_idx, sc.cell_idx)),
                ),
                (Some(sc), Some(ec)) => {
                    let path = sc.as_tuples();
                    core.delete_range_in_cell_by_path(
                        start.section_idx,
                        sc.parent_para_idx,
                        &path,
                        sc.inner_para_idx(),
                        start.char_offset,
                        ec.inner_para_idx(),
                        end.char_offset,
                    )
                }
                _ => return Err(HwpImportError::Parse("selection spans different containers".into())),
            };
            res.map(|_| ()).map_err(map_core_error)
        })?;
        *cursor = start;
        self.last_edit_hint = HwpEditHint { dirty_band: None, flow_changed: true, deferred_pagination: false };
        Ok(())
    }

    /// Apply character formatting across a single- or multi-paragraph selection in one undo step.
    pub fn apply_char_format_selection(&mut self, a: &HwpCursor, b: &HwpCursor, props: &Value) -> Result<(), HwpImportError> {
        let Some((start, end)) = normalize_selection(a, b) else {
            return self.apply_char_format(a, None, props);
        };
        if start.same_paragraph(&end) {
            return self.apply_char_format(&start, Some((start.char_offset, end.char_offset)), props);
        }
        let p_start = start.para_in_container();
        let p_end = end.para_in_container();
        let mut ranges = Vec::with_capacity(p_end.saturating_sub(p_start) + 1);
        for p in p_start..=p_end {
            let cur = self.cursor_at_para_in_group(&start, p, 0);
            let len = self.current_para_len(&cur);
            let (from, to) = if p == p_start {
                (start.char_offset.min(len), len)
            } else if p == p_end {
                (0, end.char_offset.min(len))
            } else {
                (0, len)
            };
            if from < to {
                ranges.push((p, from, to));
            }
        }
        if ranges.is_empty() {
            return Ok(());
        }
        self.flush_deferred_before_op();
        let props_json = props.to_string();
        let saved = start.clone();
        self.with_undo_snapshot("apply_char_format_selection", saved.clone(), |core| {
            for (p, from, to) in ranges {
                let res = if let Some(cell) = &saved.cell {
                    if cell.cell_path.len() > 1 {
                        let mut path = cell.as_tuples();
                        if let Some(last) = path.last_mut() {
                            last.2 = p;
                        }
                        core.apply_char_format_in_cell_by_path(saved.section_idx, cell.parent_para_idx, &path, from, to, &props_json)
                    } else {
                        core.apply_char_format_in_cell_native(
                            saved.section_idx,
                            cell.parent_para_idx,
                            cell.control_idx,
                            cell.cell_idx,
                            p,
                            from,
                            to,
                            &props_json,
                        )
                    }
                } else {
                    core.apply_char_format_native(saved.section_idx, p, from, to, &props_json)
                };
                res.map(|_| ()).map_err(map_core_error)?;
            }
            Ok(())
        })?;
        self.last_edit_hint = HwpEditHint { dirty_band: None, flow_changed: true, deferred_pagination: false };
        Ok(())
    }

    // ─── Table row / column operations ─────────────────────────────────────────

    /// Return table cell row/col index and table dimensions if `cursor` is inside a table cell.
    pub fn table_cell_info(&self, cursor: &HwpCursor) -> Option<HwpTableCellInfo> {
        let cell = cursor.cell.as_ref()?;
        let (table, cell_idx) = resolve_table_and_cell(self.core.document(), cursor.section_idx, cell)?;
        let c = table.cells.get(cell_idx)?;
        Some(HwpTableCellInfo { row_idx: c.row, col_idx: c.col, row_count: table.row_count, col_count: table.col_count })
    }

    fn update_cursor_after_table_edit(&self, cursor: &mut HwpCursor, target_row: u16, target_col: u16) {
        let Some(cell) = cursor.cell.as_mut() else {
            return;
        };
        let Some((table, _)) = resolve_table_and_cell(self.core.document(), cursor.section_idx, cell).or_else(|| {
            let mut probe = cell.clone();
            probe.cell_idx = 0;
            if let Some(last) = probe.cell_path.last_mut() {
                last.cell_index = 0;
                last.cell_para_index = 0;
            }
            resolve_table_and_cell(self.core.document(), cursor.section_idx, &probe)
        }) else {
            return;
        };
        let r = target_row.min(table.row_count.saturating_sub(1));
        let c = target_col.min(table.col_count.saturating_sub(1));
        if let Some(new_cell_idx) = find_cell_index_for_pos(table, r, c) {
            if cell.cell_path.len() <= 1 {
                cell.cell_idx = new_cell_idx;
                cell.cell_para_idx = 0;
            }
            if let Some(last) = cell.cell_path.last_mut() {
                last.cell_index = new_cell_idx;
                last.cell_para_index = 0;
            }
            cursor.char_offset = 0;
        }
    }

    /// Insert a row above or below the cell at `cursor` (supports nested tables).
    pub fn insert_table_row(&mut self, cursor: &mut HwpCursor, below: bool) -> Result<(), HwpImportError> {
        let info = self.table_cell_info(cursor).ok_or_else(|| HwpImportError::Parse("Cursor is not inside a table cell".into()))?;
        let Some(cell) = cursor.cell.clone() else {
            return Err(HwpImportError::Parse("Cursor is not inside a table cell".into()));
        };
        self.flush_deferred_before_op();
        let saved = cursor.clone();
        self.with_undo_snapshot("insert_table_row", saved.clone(), |core| {
            let res = if cell.cell_path.len() > 1 {
                let path = cell.as_tuples();
                core.insert_table_row_by_path_native(saved.section_idx, cell.parent_para_idx, &path, info.row_idx, below)
            } else {
                core.insert_table_row_native(saved.section_idx, cell.parent_para_idx, cell.control_idx, info.row_idx, below)
            };
            res.map(|_| ()).map_err(map_core_error)
        })?;
        let next_row = if below { info.row_idx } else { info.row_idx.saturating_add(1) };
        self.update_cursor_after_table_edit(cursor, next_row, info.col_idx);
        self.last_edit_hint = HwpEditHint { dirty_band: None, flow_changed: true, deferred_pagination: false };
        Ok(())
    }

    /// Insert a column left or right of the cell at `cursor` (supports nested tables).
    pub fn insert_table_column(&mut self, cursor: &mut HwpCursor, right: bool) -> Result<(), HwpImportError> {
        let info = self.table_cell_info(cursor).ok_or_else(|| HwpImportError::Parse("Cursor is not inside a table cell".into()))?;
        let Some(cell) = cursor.cell.clone() else {
            return Err(HwpImportError::Parse("Cursor is not inside a table cell".into()));
        };
        self.flush_deferred_before_op();
        let saved = cursor.clone();
        self.with_undo_snapshot("insert_table_column", saved.clone(), |core| {
            let res = if cell.cell_path.len() > 1 {
                let path = cell.as_tuples();
                core.insert_table_column_by_path_native(saved.section_idx, cell.parent_para_idx, &path, info.col_idx, right)
            } else {
                core.insert_table_column_native(saved.section_idx, cell.parent_para_idx, cell.control_idx, info.col_idx, right)
            };
            res.map(|_| ()).map_err(map_core_error)
        })?;
        let next_col = if right { info.col_idx } else { info.col_idx.saturating_add(1) };
        self.update_cursor_after_table_edit(cursor, info.row_idx, next_col);
        self.last_edit_hint = HwpEditHint { dirty_band: None, flow_changed: true, deferred_pagination: false };
        Ok(())
    }

    /// Delete the row containing `cursor` (refuses to delete the last remaining row).
    pub fn delete_table_row(&mut self, cursor: &mut HwpCursor) -> Result<(), HwpImportError> {
        let info = self.table_cell_info(cursor).ok_or_else(|| HwpImportError::Parse("Cursor is not inside a table cell".into()))?;
        if info.row_count <= 1 {
            return Err(HwpImportError::Parse("Cannot delete the last row of a table".into()));
        }
        let Some(cell) = cursor.cell.clone() else {
            return Err(HwpImportError::Parse("Cursor is not inside a table cell".into()));
        };
        self.flush_deferred_before_op();
        let saved = cursor.clone();
        self.with_undo_snapshot("delete_table_row", saved.clone(), |core| {
            let res = if cell.cell_path.len() > 1 {
                let path = cell.as_tuples();
                core.delete_table_row_by_path_native(saved.section_idx, cell.parent_para_idx, &path, info.row_idx)
            } else {
                core.delete_table_row_native(saved.section_idx, cell.parent_para_idx, cell.control_idx, info.row_idx)
            };
            res.map(|_| ()).map_err(map_core_error)
        })?;
        let next_row = info.row_idx.min(info.row_count.saturating_sub(2));
        self.update_cursor_after_table_edit(cursor, next_row, info.col_idx);
        self.last_edit_hint = HwpEditHint { dirty_band: None, flow_changed: true, deferred_pagination: false };
        Ok(())
    }

    /// Delete the column containing `cursor` (refuses to delete the last remaining column).
    pub fn delete_table_column(&mut self, cursor: &mut HwpCursor) -> Result<(), HwpImportError> {
        let info = self.table_cell_info(cursor).ok_or_else(|| HwpImportError::Parse("Cursor is not inside a table cell".into()))?;
        if info.col_count <= 1 {
            return Err(HwpImportError::Parse("Cannot delete the last column of a table".into()));
        }
        let Some(cell) = cursor.cell.clone() else {
            return Err(HwpImportError::Parse("Cursor is not inside a table cell".into()));
        };
        self.flush_deferred_before_op();
        let saved = cursor.clone();
        self.with_undo_snapshot("delete_table_column", saved.clone(), |core| {
            let res = if cell.cell_path.len() > 1 {
                let path = cell.as_tuples();
                core.delete_table_column_by_path_native(saved.section_idx, cell.parent_para_idx, &path, info.col_idx)
            } else {
                core.delete_table_column_native(saved.section_idx, cell.parent_para_idx, cell.control_idx, info.col_idx)
            };
            res.map(|_| ()).map_err(map_core_error)
        })?;
        let next_col = info.col_idx.min(info.col_count.saturating_sub(2));
        self.update_cursor_after_table_edit(cursor, info.row_idx, next_col);
        self.last_edit_hint = HwpEditHint { dirty_band: None, flow_changed: true, deferred_pagination: false };
        Ok(())
    }

    // ─── Picture insertion ─────────────────────────────────────────────────────

    fn available_width_hu(&self, cursor: &HwpCursor) -> u32 {
        let doc = self.core.document();
        if let Some(cell) = &cursor.cell
            && let Some((table, cell_idx)) = resolve_table_and_cell(doc, cursor.section_idx, cell)
            && let Some(c) = table.cells.get(cell_idx)
        {
            let pad = if c.apply_inner_margin { &c.padding } else { &table.padding };
            let h_pad = (pad.left.max(0) as u32).saturating_add(pad.right.max(0) as u32);
            return c.width.saturating_sub(h_pad).max(1440);
        }
        if let Some(section) = doc.sections.get(cursor.section_idx) {
            let pd = &section.section_def.page_def;
            let content = pd.width.saturating_sub(pd.margin_left).saturating_sub(pd.margin_right).saturating_sub(pd.margin_gutter);
            if content > 0 {
                return content;
            }
        }
        42520
    }

    /// Insert a PNG/JPEG/GIF/BMP image at `cursor` (inside cell if cursor is in a table cell).
    /// Scales down proportionally when the 96-DPI natural width exceeds the available width.
    pub fn insert_picture(
        &mut self,
        cursor: &mut HwpCursor,
        image_data: &[u8],
        extension: &str,
        description: &str,
    ) -> Result<(u32, u32), HwpImportError> {
        if image_data.is_empty() {
            return Err(HwpImportError::Parse("Image file is empty".into()));
        }
        let ext_owned = extension.trim_start_matches('.').to_ascii_lowercase();
        let norm_ext = match ext_owned.as_str() {
            "jpeg" | "jpg" => "jpg",
            "png" => "png",
            "gif" => "gif",
            "bmp" => "bmp",
            _ => sniff_image_extension(image_data)
                .ok_or_else(|| HwpImportError::Unsupported("Unsupported image format (supported: PNG, JPEG, GIF, BMP)".into()))?,
        };
        let (nat_w, nat_h) =
            parse_image_dimensions(image_data, norm_ext).ok_or_else(|| HwpImportError::Parse("Failed to read image dimensions".into()))?;
        // 96 DPI -> 7200 HWPUNIT / 96 px = 75 HWPUNIT per pixel.
        let mut width_hu = u64::from(nat_w).saturating_mul(75);
        let mut height_hu = u64::from(nat_h).saturating_mul(75);
        let max_w = u64::from(self.available_width_hu(cursor));
        if width_hu > max_w && width_hu > 0 {
            height_hu = height_hu.saturating_mul(max_w) / width_hu;
            width_hu = max_w;
        }
        let w_hu = width_hu.clamp(100, u64::from(u32::MAX)) as u32;
        let h_hu = height_hu.clamp(100, u64::from(u32::MAX)) as u32;

        self.flush_deferred_before_op();
        let saved = cursor.clone();
        self.with_undo_snapshot("insert_picture", saved.clone(), |core| {
            let res = if let Some(cell) = &saved.cell {
                let path = if cell.cell_path.is_empty() { vec![(cell.control_idx, cell.cell_idx, cell.cell_para_idx)] } else { cell.as_tuples() };
                core.insert_picture_in_cell_native(
                    saved.section_idx,
                    cell.parent_para_idx,
                    saved.char_offset,
                    &path,
                    image_data,
                    w_hu,
                    h_hu,
                    nat_w,
                    nat_h,
                    norm_ext,
                    description,
                    None,
                    None,
                )
            } else {
                core.insert_picture_native(
                    saved.section_idx,
                    saved.para_idx,
                    saved.char_offset,
                    &[],
                    image_data,
                    w_hu,
                    h_hu,
                    nat_w,
                    nat_h,
                    norm_ext,
                    description,
                    None,
                    None,
                )
            };
            res.map(|_| ()).map_err(map_core_error)
        })?;
        self.last_edit_hint = HwpEditHint { dirty_band: None, flow_changed: true, deferred_pagination: false };
        Ok((w_hu, h_hu))
    }

    // ─── Picture selection, geometry & deletion ────────────────────────────────

    fn picture_props_for_target(&self, target: &HwpPictureTarget) -> Option<Value> {
        let raw = if target.cell_path.is_empty() {
            self.core.get_picture_properties_native(target.section_idx, target.parent_para_idx, target.control_idx).ok()?
        } else {
            let path_json = cell_path_to_json(&target.cell_path_tuples());
            self.core.get_cell_picture_properties_by_path_native(target.section_idx, target.parent_para_idx, &path_json, target.control_idx).ok()?
        };
        serde_json::from_str(&raw).ok()
    }

    fn build_picture_hit(&self, page_index: u32, target: HwpPictureTarget, x: f32, y: f32, width: f32, height: f32) -> Option<HwpPictureHit> {
        let props = self.picture_props_for_target(&target)?;
        let width_hu = props.get("width").and_then(Value::as_u64).unwrap_or((f64::from(width) * 75.0).round().max(100.0) as u64) as u32;
        let height_hu = props.get("height").and_then(Value::as_u64).unwrap_or((f64::from(height) * 75.0).round().max(100.0) as u64) as u32;
        let horz_offset_hu = props.get("horzOffset").and_then(Value::as_i64).unwrap_or(0) as i32;
        let vert_offset_hu = props.get("vertOffset").and_then(Value::as_i64).unwrap_or(0) as i32;
        let treat_as_char = props.get("treatAsChar").and_then(Value::as_bool).unwrap_or(true);
        let size_protect = props.get("sizeProtect").and_then(Value::as_bool).unwrap_or(false);
        let locked = props.get("locked").and_then(Value::as_bool).unwrap_or(false);
        Some(HwpPictureHit {
            target,
            page_index,
            x,
            y,
            width,
            height,
            width_hu,
            height_hu,
            horz_offset_hu,
            vert_offset_hu,
            treat_as_char,
            size_protect,
            locked,
        })
    }

    /// Hit-test rendered pictures on `page_index` at CSS-pixel coordinates `(x, y)`.
    /// Iterates in reverse paint order so the topmost picture wins.
    pub fn hit_test_picture(&self, page_index: u32, x: f32, y: f32) -> Option<HwpPictureHit> {
        let tree = self.core.build_page_render_tree(page_index).ok()?;
        let mut pics = Vec::new();
        collect_render_tree_pictures(&tree.root, &mut pics);
        for (target, bx, by, bw, bh) in pics.into_iter().rev() {
            if x >= bx
                && x <= bx + bw
                && y >= by
                && y <= by + bh
                && let Some(hit) = self.build_picture_hit(page_index, target, bx, by, bw, bh)
            {
                return Some(hit);
            }
        }
        None
    }

    /// Refresh the page-local bounding box and properties of an already-targeted picture.
    /// Searches `hint_page` first when provided, then scans remaining pages.
    pub fn picture_bounds(&self, target: &HwpPictureTarget, hint_page: Option<u32>) -> Option<HwpPictureHit> {
        let page_count = self.page_count();
        let probe_page = |page_index: u32| -> Option<HwpPictureHit> {
            let tree = self.core.build_page_render_tree(page_index).ok()?;
            let mut pics = Vec::new();
            collect_render_tree_pictures(&tree.root, &mut pics);
            let (found_target, bx, by, bw, bh) = pics.into_iter().rev().find(|(t, _, _, _, _)| t == target)?;
            self.build_picture_hit(page_index, found_target, bx, by, bw, bh)
        };
        if let Some(p) = hint_page
            && p < page_count
            && let Some(hit) = probe_page(p)
        {
            return Some(hit);
        }
        for page_index in 0..page_count {
            if Some(page_index) == hint_page {
                continue;
            }
            if let Some(hit) = probe_page(page_index) {
                return Some(hit);
            }
        }
        None
    }

    /// Resize and/or reposition a picture control (body or table cell/textbox) as one undoable step.
    pub fn set_picture_geometry(
        &mut self,
        cursor: &mut HwpCursor,
        target: &HwpPictureTarget,
        width_hu: u32,
        height_hu: u32,
        horz_offset_hu: Option<i32>,
        vert_offset_hu: Option<i32>,
    ) -> Result<(), HwpImportError> {
        self.flush_deferred_before_op();
        let mut props = json!({
            "width": width_hu.max(100),
            "height": height_hu.max(100),
        });
        if let Some(obj) = props.as_object_mut() {
            if let Some(h) = horz_offset_hu {
                obj.insert("horzOffset".into(), json!(h));
            }
            if let Some(v) = vert_offset_hu {
                obj.insert("vertOffset".into(), json!(v));
            }
        }
        let props_json = props.to_string();
        let saved = cursor.clone();
        let target_clone = target.clone();
        self.with_undo_snapshot("set_picture_geometry", saved, |core| {
            let res = if target_clone.cell_path.is_empty() {
                core.set_picture_properties_native(target_clone.section_idx, target_clone.parent_para_idx, target_clone.control_idx, &props_json)
            } else {
                let path_json = cell_path_to_json(&target_clone.cell_path_tuples());
                core.set_cell_picture_properties_by_path_native(
                    target_clone.section_idx,
                    target_clone.parent_para_idx,
                    &path_json,
                    target_clone.control_idx,
                    &props_json,
                )
            };
            res.map(|_| ()).map_err(map_core_error)
        })?;
        self.last_edit_hint = HwpEditHint { dirty_band: None, flow_changed: true, deferred_pagination: false };
        Ok(())
    }

    /// Delete a picture control (body or table cell/textbox) as one undoable step.
    pub fn delete_picture(&mut self, cursor: &mut HwpCursor, target: &HwpPictureTarget) -> Result<(), HwpImportError> {
        self.flush_deferred_before_op();
        let saved = cursor.clone();
        let target_clone = target.clone();
        self.with_undo_snapshot("delete_picture", saved, |core| {
            let res = if target_clone.cell_path.is_empty() {
                core.delete_picture_control_native(target_clone.section_idx, target_clone.parent_para_idx, target_clone.control_idx)
            } else {
                let path_json = cell_path_to_json(&target_clone.cell_path_tuples());
                core.delete_cell_picture_control_by_path_native(
                    target_clone.section_idx,
                    target_clone.parent_para_idx,
                    &path_json,
                    target_clone.control_idx,
                )
            };
            res.map(|_| ()).map_err(map_core_error)
        })?;
        cursor.char_offset = cursor.char_offset.min(self.current_para_len(cursor));
        self.last_edit_hint = HwpEditHint { dirty_band: None, flow_changed: true, deferred_pagination: false };
        Ok(())
    }

    // ─── Find & Replace ────────────────────────────────────────────────────────

    /// Search body and top-level table cells for `query`, wrapping around the document.
    pub fn find_text(&self, from: &HwpCursor, query: &str, forward: bool, case_sensitive: bool) -> Result<Option<HwpFindMatch>, HwpImportError> {
        if query.is_empty() {
            return Ok(None);
        }
        let raw = self.core.search_all_text_native(query, case_sensitive, true).map_err(map_core_error)?;
        let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(&raw) else {
            return Ok(None);
        };
        let doc = self.core.document();
        let mut hits: Vec<(HwpCursor, HwpCursor)> = Vec::new();
        for v in arr {
            if v.get("equationControl").is_some() || v.get("cellPath").is_some() {
                continue;
            }
            let Some(sec) = v.get("sec").and_then(Value::as_u64).map(|n| n as usize) else { continue };
            let Some(para) = v.get("para").and_then(Value::as_u64).map(|n| n as usize) else { continue };
            let Some(char_offset) = v.get("charOffset").and_then(Value::as_u64).map(|n| n as usize) else { continue };
            let Some(length) = v.get("length").and_then(Value::as_u64).map(|n| n as usize) else { continue };
            if let Some(cc) = v.get("cellContext") {
                let Some(parent_para) = cc.get("parentPara").and_then(Value::as_u64).map(|n| n as usize) else { continue };
                let Some(ctrl_idx) = cc.get("ctrlIdx").and_then(Value::as_u64).map(|n| n as usize) else { continue };
                let Some(cell_idx) = cc.get("cellIdx").and_then(Value::as_u64).map(|n| n as usize) else { continue };
                let Some(cell_para) = cc.get("cellPara").and_then(Value::as_u64).map(|n| n as usize) else { continue };
                if !is_table_control_at(doc, sec, parent_para, ctrl_idx) {
                    continue;
                }
                let cell = HwpCellTarget {
                    parent_para_idx: parent_para,
                    control_idx: ctrl_idx,
                    cell_idx,
                    cell_para_idx: cell_para,
                    cell_path: vec![HwpCellPathStep { control_index: ctrl_idx, cell_index: cell_idx, cell_para_index: cell_para }],
                };
                let start = HwpCursor { section_idx: sec, para_idx: parent_para, char_offset, cell: Some(cell) };
                let mut end = start.clone();
                end.char_offset = char_offset.saturating_add(length);
                hits.push((start, end));
            } else {
                let start = HwpCursor { section_idx: sec, para_idx: para, char_offset, cell: None };
                let mut end = start.clone();
                end.char_offset = char_offset.saturating_add(length);
                hits.push((start, end));
            }
        }
        if hits.is_empty() {
            return Ok(None);
        }
        let from_key = search_order_key(from);
        let (idx, wrapped) = if forward {
            match hits.iter().position(|(s, _)| search_order_key(s) >= from_key) {
                Some(i) => (i, false),
                None => (0, true),
            }
        } else {
            match hits.iter().rposition(|(s, _)| search_order_key(s) < from_key) {
                Some(i) => (i, false),
                None => (hits.len() - 1, true),
            }
        };
        let total_matches = hits.len();
        let (start, end) = hits.swap_remove(idx);
        Ok(Some(HwpFindMatch { start, end, total_matches, match_index: idx, wrapped }))
    }

    /// Replace a matched range within a single body or flat table-cell paragraph.
    pub fn replace_selection_match(
        &mut self,
        cursor: &mut HwpCursor,
        start: &HwpCursor,
        end: &HwpCursor,
        replacement: &str,
    ) -> Result<HwpCursor, HwpImportError> {
        if !start.same_paragraph(end) {
            return Err(HwpImportError::Parse("Match replacement must lie within a single paragraph".into()));
        }
        let offset = start.char_offset.min(end.char_offset);
        let count = end.char_offset.abs_diff(start.char_offset);
        self.flush_deferred_before_op();
        let saved = cursor.clone();
        let start_clone = start.clone();
        self.with_undo_snapshot("replace_one", saved, |core| {
            if let Some(cell) = &start_clone.cell {
                if cell.cell_path.len() > 1 {
                    let path = cell.as_tuples();
                    if count > 0 {
                        core.delete_text_in_cell_by_path(start_clone.section_idx, cell.parent_para_idx, &path, offset, count)
                            .map_err(map_core_error)?;
                    }
                    if !replacement.is_empty() {
                        core.insert_text_in_cell_by_path(start_clone.section_idx, cell.parent_para_idx, &path, offset, replacement)
                            .map_err(map_core_error)?;
                    }
                } else {
                    if count > 0 {
                        core.delete_text_in_cell_native(
                            start_clone.section_idx,
                            cell.parent_para_idx,
                            cell.control_idx,
                            cell.cell_idx,
                            cell.cell_para_idx,
                            offset,
                            count,
                        )
                        .map_err(map_core_error)?;
                    }
                    if !replacement.is_empty() {
                        core.insert_text_in_cell_native(
                            start_clone.section_idx,
                            cell.parent_para_idx,
                            cell.control_idx,
                            cell.cell_idx,
                            cell.cell_para_idx,
                            offset,
                            replacement,
                        )
                        .map_err(map_core_error)?;
                    }
                }
            } else {
                core.replace_text_native(start_clone.section_idx, start_clone.para_idx, offset, count, replacement).map_err(map_core_error)?;
            }
            Ok(())
        })?;
        let mut after = start.clone();
        after.char_offset = offset.saturating_add(replacement.chars().count());
        *cursor = after.clone();
        self.last_edit_hint = HwpEditHint { dirty_band: None, flow_changed: true, deferred_pagination: false };
        Ok(after)
    }

    /// Replace all occurrences of `query` with `replacement` across the document in one undo step.
    pub fn replace_all_text(
        &mut self,
        cursor: &mut HwpCursor,
        query: &str,
        replacement: &str,
        case_sensitive: bool,
    ) -> Result<usize, HwpImportError> {
        if query.is_empty() {
            return Ok(0);
        }
        self.flush_deferred_before_op();
        let saved = cursor.clone();
        let raw = self
            .with_undo_snapshot("replace_all", saved, |core| core.replace_all_native(query, replacement, case_sensitive).map_err(map_core_error))?;
        let count = json_usize_field(&raw, "count").unwrap_or(0);
        cursor.char_offset = cursor.char_offset.min(self.current_para_len(cursor));
        self.last_edit_hint = HwpEditHint { dirty_band: None, flow_changed: count > 0, deferred_pagination: false };
        Ok(count)
    }
}
