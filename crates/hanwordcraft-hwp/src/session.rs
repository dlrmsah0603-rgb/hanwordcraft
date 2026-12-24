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

/// Interactive `rhwp::DocumentCore` editing and rendering session.
pub struct HwpSession {
    core: rhwp::DocumentCore,
    format: HwpFormat,
    undo_stack: Vec<(u32, HwpCursor)>,
    redo_stack: Vec<(u32, HwpCursor)>,
    undo_coalesce: Option<UndoCoalesceState>,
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

/// Rasterize an SVG page (produced by [`HwpSession::render_page_svg`]) into a premultiplied RGBA8 bitmap,
/// returning separate `usvg` parse and `resvg` render timings.
pub fn rasterize_page_svg_timed(page_index: u32, svg: &str, scale: f32) -> Result<(RenderedHwpPage, RasterTimings), HwpImportError> {
    let t0 = hwp_perf_enabled().then(std::time::Instant::now);
    let options = usvg::Options { fontdb: shared_fontdb(), ..Default::default() };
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
    /// Parse an `.hwp` or `.hwpx` document into an interactive `HwpSession`.
    pub fn open(bytes: &[u8], password: Option<&str>, format_hint: Option<HwpFormat>) -> Result<Self, HwpImportError> {
        let core = match password {
            Some(pw) => rhwp::DocumentCore::from_bytes_with_password(bytes, pw.as_bytes()),
            None => rhwp::DocumentCore::from_bytes(bytes),
        }
        .map_err(map_core_error)?;

        Ok(Self {
            core,
            format: detect_container_format(bytes, format_hint),
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            undo_coalesce: None,
            dirty: false,
            revision: 1,
        })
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

    /// Render a 0-based page to SVG (via `rhwp`) and rasterize it in pure Rust (via `resvg`).
    pub fn render_page_rgba(&self, page_index: u32, scale: f32) -> Result<RenderedHwpPage, HwpImportError> {
        let svg = self.render_page_svg(page_index)?;
        rasterize_page_svg(page_index, &svg, scale)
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
        let has_whitespace = text.chars().any(char::is_whitespace);
        let short_typing = !has_newline && text.chars().count() <= 4;
        let saved = cursor.clone();
        let raw = self.with_coalesced_undo("insert_text", UndoCoalesceKind::Insert, short_typing, saved.clone(), |core| {
            let res = if let Some(cell) = &saved.cell {
                if cell.cell_path.len() > 1 {
                    let path = cell.as_tuples();
                    core.insert_text_in_cell_by_path(saved.section_idx, cell.parent_para_idx, &path, saved.char_offset, text)
                } else {
                    core.insert_text_in_cell_native(
                        saved.section_idx,
                        cell.parent_para_idx,
                        cell.control_idx,
                        cell.cell_idx,
                        cell.cell_para_idx,
                        saved.char_offset,
                        text,
                    )
                }
            } else {
                core.insert_text_native(saved.section_idx, saved.para_idx, saved.char_offset, text)
            };
            res.map_err(map_core_error)
        })?;
        let fallback_offset = cursor.char_offset.saturating_add(text.chars().count());
        cursor.char_offset = json_usize_field(&raw, "charOffset").unwrap_or(fallback_offset);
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
        let saved = cursor.clone();
        self.with_undo_snapshot("delete_range", saved.clone(), |core| delete_count_in_core(core, &saved, start, count))?;
        cursor.char_offset = start;
        Ok(())
    }

    /// Handle Backspace at `cursor`, merging with the previous paragraph at offset 0.
    pub fn delete_backward(&mut self, cursor: &mut HwpCursor) -> Result<(), HwpImportError> {
        if cursor.char_offset > 0 {
            let saved = cursor.clone();
            let target = cursor.char_offset - 1;
            self.with_coalesced_undo("delete_backward", UndoCoalesceKind::DeleteBackward, true, saved.clone(), |core| {
                delete_count_in_core(core, &saved, target, 1)
            })?;
            cursor.char_offset = target;
            self.undo_coalesce = Some(UndoCoalesceState {
                kind: UndoCoalesceKind::DeleteBackward,
                expected_cursor: cursor.clone(),
                last_at: std::time::Instant::now(),
            });
            return Ok(());
        }
        if let Some(cell) = cursor.cell.clone() {
            if cell.inner_para_idx() == 0 {
                return Ok(());
            }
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
            return Ok(());
        }
        if cursor.para_idx == 0 {
            return Ok(());
        }
        let saved = cursor.clone();
        let raw = self.with_undo_snapshot("delete_backward", saved.clone(), |core| {
            core.merge_paragraph_native(saved.section_idx, saved.para_idx).map_err(map_core_error)
        })?;
        cursor.para_idx = json_usize_field(&raw, "paraIdx").unwrap_or(cursor.para_idx - 1);
        cursor.char_offset = json_usize_field(&raw, "charOffset").unwrap_or(0);
        Ok(())
    }

    /// Handle Delete at `cursor`, merging with the next paragraph when at paragraph end.
    pub fn delete_forward(&mut self, cursor: &mut HwpCursor) -> Result<(), HwpImportError> {
        let len = self.current_para_len(cursor);
        if cursor.char_offset < len {
            let saved = cursor.clone();
            self.with_coalesced_undo("delete_forward", UndoCoalesceKind::DeleteForward, true, saved.clone(), |core| {
                delete_count_in_core(core, &saved, saved.char_offset, 1)
            })?;
            self.undo_coalesce = Some(UndoCoalesceState {
                kind: UndoCoalesceKind::DeleteForward,
                expected_cursor: cursor.clone(),
                last_at: std::time::Instant::now(),
            });
            return Ok(());
        }
        let cur_idx = self.current_para_in_group(cursor);
        let group_len = self.current_para_group_len(cursor);
        if cur_idx + 1 >= group_len {
            return Ok(());
        }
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
        })
    }

    /// Split the paragraph at `cursor` (Enter key).
    pub fn split_paragraph(&mut self, cursor: &mut HwpCursor) -> Result<(), HwpImportError> {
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
            return Ok(());
        }
        let raw = self.with_undo_snapshot("split_paragraph", saved.clone(), |core| {
            core.split_paragraph_native(saved.section_idx, saved.para_idx, saved.char_offset, None).map_err(map_core_error)
        })?;
        cursor.para_idx = json_usize_field(&raw, "paraIdx").unwrap_or(cursor.para_idx + 1);
        cursor.char_offset = json_usize_field(&raw, "charOffset").unwrap_or(0);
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
        })
    }

    /// Apply JSON paragraph format properties (e.g. `{"alignment":"center"}`) at `cursor`.
    pub fn apply_para_format(&mut self, cursor: &HwpCursor, props: &Value) -> Result<(), HwpImportError> {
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
        })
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
}
