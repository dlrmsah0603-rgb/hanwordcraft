//! Native Hangul (`.hwp` / `.hwpx`) editor UI backed directly by `rhwp::DocumentCore`.
//!
//! When the user opens a `.hwp` or `.hwpx` file in the desktop GUI, that document's
//! window switches inside the same `egui` shell to this native toolbar and page canvas,
//! preserving exact `rhwp` layout, table cell editing, Korean IME, undo snapshots,
//! native `.hwp`/`.hwpx` saving, and PDF export.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, PoisonError};

use craft::host::PickRequest;
use craft::keymap::CommandRef;
use craft::ui::contract::overlay::Anchor;
use craft::ui::contract::{Bind, Props as _, Show as _, ShowContainer as _, Trigger};
use craft::ui::display::Divider;
use craft::ui::menu::{Menu, MenuItem};
use egui::{Color32, ColorImage, Rect, Stroke, TextureHandle, TextureOptions, Ui, Vec2, pos2, vec2};
use hanwordcraft_hwp::{
    HwpCharProps, HwpCursor, HwpCursorRect, HwpEditHint, HwpFormat, HwpPageLayerTree, HwpParaProps, HwpPictureHit, HwpSelectionRect, HwpSession,
    HwpSkiaRasterizer, HwpTableCellInfo, RenderedHwpBand, RenderedHwpPage, hwp_perf_enabled, is_hwp_path, log_hwp_perf, normalize_selection,
    sniff_image_extension,
};
use serde_json::{Value, json};

use crate::WordApp;
use crate::file_dialogs::AfterPick;

const DEFAULT_PAGE_SIZE: Vec2 = vec2(794.0, 1123.0);
const MAX_CACHED_TEXTURES: usize = 24;
const PAGE_GAP_Y: f32 = 16.0;
const PAGE_MARGIN_X: f32 = 24.0;
const ADJACENT_PAGE_DEBOUNCE_SECS: f64 = 0.25;
const DEFERRED_PAGINATION_FLUSH_SECS: f64 = 0.30;
const PIC_HANDLE_SIZE_PT: f32 = 8.0;
const PIC_HANDLE_HIT_PAD_PT: f32 = 4.0;
const PIC_MIN_SIZE_PX: f32 = 16.0;
const PIC_DRAG_THRESHOLD_PX: f32 = 2.0;
const HU_PER_PX: f32 = 75.0;
const HWP_CANVAS_FOCUS_FILTER: egui::EventFilter = egui::EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: true };

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PictureHandle {
    Move,
    Nw,
    N,
    Ne,
    E,
    Se,
    S,
    Sw,
    W,
}

struct PictureDragState {
    handle: PictureHandle,
    start_pos: egui::Pos2,
    origin_hit: HwpPictureHit,
    preview_rect: Rect,
}

struct CachedPageTexture {
    texture: TextureHandle,
    logical_size: Vec2,
    width_px: u32,
    height_px: u32,
    cached_tree: Option<HwpPageLayerTree>,
    scale_key: u32,
    revision: u64,
}

enum RasterJobKind {
    FullPage,
    PartialBand { y_min: f32, y_max: f32 },
}

struct RasterJob {
    page_index: u32,
    scale: f32,
    scale_key: u32,
    revision: u64,
    kind: RasterJobKind,
    tree: HwpPageLayerTree,
}

enum RasterResultKind {
    FullPage { tree: HwpPageLayerTree, page: RenderedHwpPage },
    PartialBand { band: RenderedHwpBand },
}

struct RasterResult {
    page_index: u32,
    scale_key: u32,
    revision: u64,
    kind: RasterResultKind,
}

#[derive(Default)]
struct RasterQueue {
    pending: Vec<RasterJob>,
    completed: Vec<RasterResult>,
    shutdown: bool,
}

impl RasterQueue {
    fn enqueue(&mut self, job: RasterJob) {
        if matches!(job.kind, RasterJobKind::PartialBand { .. })
            && self.pending.iter().any(|existing| existing.page_index == job.page_index && matches!(existing.kind, RasterJobKind::FullPage))
        {
            return;
        }
        self.pending.retain(|existing| existing.page_index != job.page_index);
        self.pending.push(job);
    }
}

struct PageRasterWorker {
    shared: Arc<(Mutex<RasterQueue>, Condvar)>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl PageRasterWorker {
    fn spawn(ctx: egui::Context, embedded_fonts: Arc<[Vec<u8>]>) -> Option<Self> {
        let shared = Arc::new((Mutex::new(RasterQueue::default()), Condvar::new()));
        let worker_shared = Arc::clone(&shared);
        let handle = std::thread::Builder::new()
            .name("hwp-page-raster".into())
            .spawn(move || {
                let Ok(rasterizer) = HwpSkiaRasterizer::new(&embedded_fonts) else {
                    log::warn!("failed to initialize HwpSkiaRasterizer on worker thread");
                    return;
                };
                let (lock, cvar) = &*worker_shared;
                loop {
                    let job = {
                        let mut queue = lock.lock().unwrap_or_else(PoisonError::into_inner);
                        while queue.pending.is_empty() && !queue.shutdown {
                            queue = cvar.wait(queue).unwrap_or_else(PoisonError::into_inner);
                        }
                        if queue.shutdown {
                            return;
                        }
                        let Some(job) = queue.pending.pop() else {
                            continue;
                        };
                        job
                    };
                    let result_kind = match job.kind {
                        RasterJobKind::FullPage => rasterizer.render_page_timed(job.page_index, &job.tree, job.scale).ok().map(|(page, timings)| {
                            if hwp_perf_enabled() {
                                log_hwp_perf(format_args!(
                                    "skia_full page={} rev={} scale={:.2} px={}x{} skia={:.2}ms",
                                    job.page_index, job.revision, job.scale, page.width_px, page.height_px, timings.raster_ms,
                                ));
                            }
                            RasterResultKind::FullPage { tree: job.tree, page }
                        }),
                        RasterJobKind::PartialBand { y_min, y_max } => {
                            rasterizer.render_band_timed(job.page_index, &job.tree, job.scale, y_min, y_max).ok().map(|(band, timings)| {
                                if hwp_perf_enabled() {
                                    log_hwp_perf(format_args!(
                                        "skia_band page={} rev={} scale={:.2} y={} px={}x{} skia={:.2}ms",
                                        job.page_index,
                                        job.revision,
                                        job.scale,
                                        band.band_y_px,
                                        band.width_px,
                                        band.band_height_px,
                                        timings.raster_ms,
                                    ));
                                }
                                RasterResultKind::PartialBand { band }
                            })
                        }
                    };
                    if let Some(kind) = result_kind {
                        let result = RasterResult { page_index: job.page_index, scale_key: job.scale_key, revision: job.revision, kind };
                        let mut queue = lock.lock().unwrap_or_else(PoisonError::into_inner);
                        if queue.shutdown {
                            return;
                        }
                        let is_partial = matches!(result.kind, RasterResultKind::PartialBand { .. });
                        if is_partial
                            && queue.completed.iter().any(|existing| {
                                existing.page_index == result.page_index && matches!(existing.kind, RasterResultKind::FullPage { .. })
                            })
                        {
                            continue;
                        }
                        queue.completed.retain(|existing| existing.page_index != result.page_index);
                        queue.completed.push(result);
                        drop(queue);
                        ctx.request_repaint();
                    }
                }
            })
            .ok()?;
        Some(Self { shared, handle: Some(handle) })
    }

    fn submit(&self, job: RasterJob) {
        let (lock, cvar) = &*self.shared;
        let mut queue = lock.lock().unwrap_or_else(PoisonError::into_inner);
        queue.enqueue(job);
        cvar.notify_one();
    }

    fn take_completed(&self) -> Vec<RasterResult> {
        let (lock, _) = &*self.shared;
        let mut queue = lock.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut queue.completed)
    }
}

impl Drop for PageRasterWorker {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.shared;
        {
            let mut queue = lock.lock().unwrap_or_else(PoisonError::into_inner);
            queue.shutdown = true;
            queue.pending.clear();
            cvar.notify_all();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Per-document state for a native `.hwp` / `.hwpx` editing session inside `WordApp`.
pub(crate) struct HwpEditorState {
    pub(crate) session: HwpSession,
    pub(crate) cursor: HwpCursor,
    pub(crate) anchor: Option<HwpCursor>,
    pub(crate) zoom: f32,
    pub(crate) current_page: u32,
    page_textures: HashMap<u32, CachedPageTexture>,
    page_sizes: HashMap<u32, Vec2>,
    in_flight: HashMap<u32, (u64, u32)>,
    pending_dirty_bands: HashMap<u32, (f32, f32)>,
    force_full_page_rev: HashMap<u32, u64>,
    deferred_pagination_at: Option<f64>,
    last_scale_key: u32,
    raster_worker: Option<PageRasterWorker>,
    rendered_rev: u64,
    cached_cursor_rect: Option<(u64, HwpCursor, Option<HwpCursorRect>)>,
    cached_selection_rects: Option<(u64, HwpCursor, HwpCursor, Vec<HwpSelectionRect>)>,
    cached_char_props: Option<(u64, HwpCursor, HwpCharProps)>,
    cached_para_props: Option<(u64, HwpCursor, HwpParaProps)>,
    last_edit_time: f64,
    last_page_count: u32,
    page_count_changed_rev: u64,
    ime_preedit: String,
    ime_context_generation: u64,
    last_caret_move_time: f64,
    pending_scroll_to_caret: bool,
    last_find_query: String,
    last_find_case_sensitive: bool,
    canvas_focused: bool,
    needs_initial_focus: bool,
    canvas_id: Option<egui::Id>,
    context_menu_open: bool,
    context_menu_at: Option<egui::Pos2>,
    selected_picture: Option<(u64, HwpPictureHit)>,
    picture_drag: Option<PictureDragState>,
}

impl HwpEditorState {
    pub(crate) fn new(session: HwpSession) -> Self {
        let rev = session.revision();
        let page_count = session.page_count();
        Self {
            session,
            cursor: HwpCursor::default(),
            anchor: None,
            zoom: 1.0,
            current_page: 0,
            page_textures: HashMap::new(),
            page_sizes: HashMap::new(),
            in_flight: HashMap::new(),
            pending_dirty_bands: HashMap::new(),
            force_full_page_rev: HashMap::new(),
            deferred_pagination_at: None,
            last_scale_key: 100,
            raster_worker: None,
            rendered_rev: rev,
            cached_cursor_rect: None,
            cached_selection_rects: None,
            cached_char_props: None,
            cached_para_props: None,
            last_edit_time: -1.0,
            last_page_count: page_count,
            page_count_changed_rev: 0,
            ime_preedit: String::new(),
            ime_context_generation: 1,
            last_caret_move_time: 0.0,
            pending_scroll_to_caret: false,
            last_find_query: String::new(),
            last_find_case_sensitive: false,
            canvas_focused: false,
            needs_initial_focus: true,
            canvas_id: None,
            context_menu_open: false,
            context_menu_at: None,
            selected_picture: None,
            picture_drag: None,
        }
    }

    pub(crate) fn is_dirty(&self) -> bool {
        self.session.is_dirty()
    }

    fn selection_cursors(&self) -> Option<(HwpCursor, HwpCursor)> {
        let anchor = self.anchor.as_ref()?;
        normalize_selection(anchor, &self.cursor)
    }

    #[cfg(test)]
    fn selected_range(&self) -> Option<(usize, usize)> {
        let (s, e) = self.selection_cursors()?;
        s.same_paragraph(&e).then_some((s.char_offset, e.char_offset))
    }

    fn selection_rects_cached(&mut self) -> Vec<HwpSelectionRect> {
        let Some((s, e)) = self.selection_cursors() else {
            self.cached_selection_rects = None;
            return Vec::new();
        };
        let rev = self.session.revision();
        if let Some((cached_rev, cs, ce, rects)) = &self.cached_selection_rects
            && *cached_rev == rev
            && *cs == s
            && *ce == e
        {
            return rects.clone();
        }
        let rects = self.session.selection_rects(&s, &e);
        self.cached_selection_rects = Some((rev, s, e, rects.clone()));
        rects
    }

    fn clear_selection(&mut self) {
        self.anchor = None;
    }

    fn clear_picture_selection(&mut self) {
        self.selected_picture = None;
        self.picture_drag = None;
    }

    fn selected_picture_cached(&mut self) -> Option<HwpPictureHit> {
        let (cached_rev, cached_hit) = self.selected_picture.as_ref()?.clone();
        let rev = self.session.revision();
        if cached_rev == rev {
            return Some(cached_hit);
        }
        match self.session.picture_bounds(&cached_hit.target, Some(cached_hit.page_index)) {
            Some(updated) => {
                self.selected_picture = Some((rev, updated.clone()));
                Some(updated)
            }
            None => {
                self.selected_picture = None;
                self.picture_drag = None;
                None
            }
        }
    }

    fn cursor_rect_cached(&mut self) -> Option<HwpCursorRect> {
        let rev = self.session.revision();
        if let Some((cached_rev, cached_cur, rect)) = &self.cached_cursor_rect
            && *cached_rev == rev
            && *cached_cur == self.cursor
        {
            return *rect;
        }
        let rect = self.session.cursor_rect(&self.cursor);
        self.cached_cursor_rect = Some((rev, self.cursor.clone(), rect));
        if let Some(r) = rect {
            self.current_page = r.page_index;
        }
        rect
    }

    fn char_props_cached(&mut self) -> HwpCharProps {
        let rev = self.session.revision();
        if let Some((cached_rev, cached_cur, props)) = &self.cached_char_props
            && *cached_rev == rev
            && *cached_cur == self.cursor
        {
            return props.clone();
        }
        let props = self.session.char_props_at(&self.cursor);
        self.cached_char_props = Some((rev, self.cursor.clone(), props.clone()));
        props
    }

    fn para_props_cached(&mut self) -> HwpParaProps {
        let rev = self.session.revision();
        if let Some((cached_rev, cached_cur, props)) = &self.cached_para_props
            && *cached_rev == rev
            && *cached_cur == self.cursor
        {
            return props.clone();
        }
        let props = self.session.para_props_at(&self.cursor);
        self.cached_para_props = Some((rev, self.cursor.clone(), props.clone()));
        props
    }

    fn note_caret_moved(&mut self, time: f64) {
        self.last_caret_move_time = time;
    }

    fn record_edit_hint(&mut self, hint: HwpEditHint, now: f64) {
        let rev = self.session.revision();
        self.deferred_pagination_at = hint.deferred_pagination.then_some(now);
        if !hint.flow_changed
            && let Some(band) = hint.dirty_band
        {
            let can_partial = self.page_textures.get(&band.page_index).is_some_and(|entry| {
                entry.scale_key == self.last_scale_key && self.force_full_page_rev.get(&band.page_index).is_none_or(|&req| req <= entry.revision)
            });
            if can_partial {
                self.pending_dirty_bands
                    .entry(band.page_index)
                    .and_modify(|existing| {
                        existing.0 = existing.0.min(band.y_min);
                        existing.1 = existing.1.max(band.y_max);
                    })
                    .or_insert((band.y_min, band.y_max));
                return;
            }
            self.pending_dirty_bands.remove(&band.page_index);
            self.force_full_page_rev.insert(band.page_index, rev);
            return;
        }
        self.pending_dirty_bands.clear();
        let pages: Vec<u32> = self.page_textures.keys().copied().collect();
        for page in pages {
            self.force_full_page_rev.insert(page, rev);
        }
        self.force_full_page_rev.insert(self.current_page, rev);
    }

    fn flush_deferred_if_needed(&mut self, now: f64) -> bool {
        if self.session.flush_deferred_pagination() {
            let hint = self.session.take_last_edit_hint();
            self.record_edit_hint(hint, now);
            self.invalidate_cache_if_needed(now);
            return true;
        }
        self.deferred_pagination_at = None;
        false
    }

    fn invalidate_cache_if_needed(&mut self, now: f64) {
        let rev = self.session.revision();
        if self.rendered_rev != rev {
            let page_count = self.session.page_count();
            self.cached_cursor_rect = None;
            self.cached_selection_rects = None;
            self.cached_char_props = None;
            self.cached_para_props = None;
            if page_count != self.last_page_count {
                self.last_page_count = page_count;
                self.page_count_changed_rev = rev;
                self.pending_dirty_bands.clear();
                let pages: Vec<u32> = self.page_textures.keys().copied().collect();
                for page in pages {
                    self.force_full_page_rev.insert(page, rev);
                }
            }
            self.page_textures.retain(|&page_index, _| page_index < page_count);
            self.page_sizes.retain(|&page_index, _| page_index < page_count);
            self.in_flight.retain(|&page_index, _| page_index < page_count);
            self.pending_dirty_bands.retain(|&page_index, _| page_index < page_count);
            self.force_full_page_rev.retain(|&page_index, _| page_index < page_count);
            self.last_edit_time = now;
            self.rendered_rev = rev;
        }
    }

    fn poll_raster_results(&mut self, ctx: &egui::Context) {
        let Some(worker) = self.raster_worker.as_ref() else {
            return;
        };
        let completed = worker.take_completed();
        if completed.is_empty() {
            return;
        }
        let page_count = self.session.page_count();
        for res in completed {
            if let Some(&(r, s)) = self.in_flight.get(&res.page_index)
                && r == res.revision
                && s == res.scale_key
            {
                self.in_flight.remove(&res.page_index);
            }
            if res.page_index >= page_count {
                continue;
            }
            if self.page_textures.get(&res.page_index).is_some_and(|entry| entry.revision > res.revision) {
                continue;
            }
            match res.kind {
                RasterResultKind::FullPage { tree, page } => {
                    let upload_start = hwp_perf_enabled().then(std::time::Instant::now);
                    let size = [page.width_px as usize, page.height_px as usize];
                    let image = ColorImage::from_rgba_premultiplied(size, &page.rgba_premul);
                    let name = format!("hwp-page-{}-{}-{}", res.page_index, res.scale_key, res.revision);
                    let texture = ctx.load_texture(name, image, TextureOptions::LINEAR);
                    if let Some(t0) = upload_start {
                        log_hwp_perf(format_args!(
                            "upload page={} rev={} px={}x{} gpu_upload={:.2}ms",
                            res.page_index,
                            res.revision,
                            page.width_px,
                            page.height_px,
                            t0.elapsed().as_secs_f64() * 1000.0
                        ));
                    }
                    let logical_size = vec2(page.logical_width, page.logical_height);
                    self.page_sizes.insert(res.page_index, logical_size);
                    self.evict_distant_textures(res.page_index);
                    self.page_textures.insert(
                        res.page_index,
                        CachedPageTexture {
                            texture,
                            logical_size,
                            width_px: page.width_px,
                            height_px: page.height_px,
                            cached_tree: Some(tree),
                            scale_key: res.scale_key,
                            revision: res.revision,
                        },
                    );
                    if res.revision == self.rendered_rev {
                        self.pending_dirty_bands.remove(&res.page_index);
                    }
                    if self.force_full_page_rev.get(&res.page_index).is_some_and(|&req| req <= res.revision) {
                        self.force_full_page_rev.remove(&res.page_index);
                    }
                }
                RasterResultKind::PartialBand { band } => {
                    let force_blocked = self
                        .force_full_page_rev
                        .get(&res.page_index)
                        .is_some_and(|&req| self.page_textures.get(&res.page_index).is_none_or(|entry| entry.revision < req));
                    let mut applied = false;
                    if !force_blocked
                        && let Some(entry) = self.page_textures.get_mut(&res.page_index)
                        && entry.scale_key == res.scale_key
                        && entry.width_px == band.full_width_px
                        && entry.height_px == band.full_height_px
                        && entry.revision < res.revision
                    {
                        let upload_start = hwp_perf_enabled().then(std::time::Instant::now);
                        let image = ColorImage::from_rgba_premultiplied([band.width_px as usize, band.band_height_px as usize], &band.rgba_premul);
                        entry.texture.set_partial([0, band.band_y_px as usize], image, TextureOptions::LINEAR);
                        entry.revision = res.revision;
                        entry.cached_tree = None;
                        applied = true;
                        if let Some(t0) = upload_start {
                            log_hwp_perf(format_args!(
                                "upload_partial page={} rev={} band_y={} px={}x{} gpu_upload={:.2}ms",
                                res.page_index,
                                res.revision,
                                band.band_y_px,
                                band.width_px,
                                band.band_height_px,
                                t0.elapsed().as_secs_f64() * 1000.0
                            ));
                        }
                    }
                    if applied {
                        if res.revision == self.rendered_rev {
                            self.pending_dirty_bands.remove(&res.page_index);
                        }
                    } else {
                        self.pending_dirty_bands.remove(&res.page_index);
                        self.force_full_page_rev.insert(res.page_index, self.rendered_rev);
                        ctx.request_repaint();
                    }
                }
            }
        }
    }

    fn ensure_page_texture(
        &mut self,
        ctx: &egui::Context,
        page_index: u32,
        render_scale: f32,
        scale_key: u32,
        now: f64,
    ) -> Option<(&TextureHandle, Vec2)> {
        self.invalidate_cache_if_needed(now);
        let rev = self.rendered_rev;

        if self.page_textures.get(&page_index).is_some_and(|entry| entry.revision == rev && entry.scale_key == scale_key) {
            return self.page_textures.get(&page_index).map(|entry| (&entry.texture, entry.logical_size));
        }

        if self.in_flight.get(&page_index).is_some_and(|&(r, s)| r == rev && s == scale_key) {
            return self.page_textures.get(&page_index).map(|entry| (&entry.texture, entry.logical_size));
        }

        let is_active_page = page_index == self.current_page;
        let has_cached_at_scale = self.page_textures.get(&page_index).is_some_and(|entry| entry.scale_key == scale_key);
        let elapsed = (now - self.last_edit_time).max(0.0);
        if !is_active_page
            && has_cached_at_scale
            && self.last_edit_time >= 0.0
            && self.page_count_changed_rev != rev
            && elapsed < ADJACENT_PAGE_DEBOUNCE_SECS
        {
            let remaining = (ADJACENT_PAGE_DEBOUNCE_SECS - elapsed).max(0.016);
            ctx.request_repaint_after(std::time::Duration::from_secs_f64(remaining));
            return self.page_textures.get(&page_index).map(|entry| (&entry.texture, entry.logical_size));
        }

        let force_full = self
            .force_full_page_rev
            .get(&page_index)
            .is_some_and(|&req| self.page_textures.get(&page_index).is_none_or(|entry| entry.revision < req));
        let partial_band = if !force_full && has_cached_at_scale {
            self.pending_dirty_bands.get(&page_index).copied().filter(|&(y_min, y_max)| {
                let logical_h = self.page_sizes.get(&page_index).map_or(DEFAULT_PAGE_SIZE.y, |s| s.y).max(1.0);
                (y_max - y_min) < logical_h * 0.75
            })
        } else {
            None
        };

        let tree_start = hwp_perf_enabled().then(std::time::Instant::now);
        let Ok(tree) = self.session.build_page_layer_tree(page_index) else {
            return self.page_textures.get(&page_index).map(|entry| (&entry.texture, entry.logical_size));
        };
        if let Some(t0) = tree_start {
            log_hwp_perf(format_args!("tree page={} rev={} tree={:.2}ms", page_index, rev, t0.elapsed().as_secs_f64() * 1000.0));
        }

        if let Some((y_min, y_max)) = partial_band {
            if self.raster_worker.is_none() {
                self.raster_worker = PageRasterWorker::spawn(ctx.clone(), self.session.embedded_font_data());
            }
            if let Some(worker) = self.raster_worker.as_ref() {
                self.in_flight.insert(page_index, (rev, scale_key));
                worker.submit(RasterJob {
                    page_index,
                    scale: render_scale,
                    scale_key,
                    revision: rev,
                    kind: RasterJobKind::PartialBand { y_min, y_max },
                    tree,
                });
                return self.page_textures.get(&page_index).map(|entry| (&entry.texture, entry.logical_size));
            }
            if let Ok(rasterizer) = HwpSkiaRasterizer::new(&self.session.embedded_font_data())
                && let Ok((band, timings)) = rasterizer.render_band_timed(page_index, &tree, render_scale, y_min, y_max)
            {
                if hwp_perf_enabled() {
                    log_hwp_perf(format_args!(
                        "skia_band page={page_index} rev={rev} scale={render_scale:.2} y={} px={}x{} skia={:.2}ms sync_fallback=true",
                        band.band_y_px, band.width_px, band.band_height_px, timings.raster_ms,
                    ));
                }
                if let Some(entry) = self.page_textures.get_mut(&page_index)
                    && entry.scale_key == scale_key
                    && entry.width_px == band.full_width_px
                    && entry.height_px == band.full_height_px
                {
                    let image = ColorImage::from_rgba_premultiplied([band.width_px as usize, band.band_height_px as usize], &band.rgba_premul);
                    entry.texture.set_partial([0, band.band_y_px as usize], image, TextureOptions::LINEAR);
                    entry.revision = rev;
                    entry.cached_tree = None;
                    self.pending_dirty_bands.remove(&page_index);
                    return self.page_textures.get(&page_index).map(|entry| (&entry.texture, entry.logical_size));
                }
            }
            self.pending_dirty_bands.remove(&page_index);
            self.force_full_page_rev.insert(page_index, rev);
            return self.page_textures.get(&page_index).map(|entry| (&entry.texture, entry.logical_size));
        }

        let reused = self
            .page_textures
            .get(&page_index)
            .is_some_and(|entry| entry.scale_key == scale_key && entry.cached_tree.as_ref().is_some_and(|t| Arc::ptr_eq(t, &tree)));
        if reused {
            if let Some(entry) = self.page_textures.get_mut(&page_index) {
                entry.revision = rev;
            }
            self.pending_dirty_bands.remove(&page_index);
            if self.force_full_page_rev.get(&page_index).is_some_and(|&req| req <= rev) {
                self.force_full_page_rev.remove(&page_index);
            }
            return self.page_textures.get(&page_index).map(|entry| (&entry.texture, entry.logical_size));
        }

        if self.raster_worker.is_none() {
            self.raster_worker = PageRasterWorker::spawn(ctx.clone(), self.session.embedded_font_data());
        }
        if let Some(worker) = self.raster_worker.as_ref() {
            self.in_flight.insert(page_index, (rev, scale_key));
            worker.submit(RasterJob { page_index, scale: render_scale, scale_key, revision: rev, kind: RasterJobKind::FullPage, tree });
            return self.page_textures.get(&page_index).map(|entry| (&entry.texture, entry.logical_size));
        }

        if let Ok(rasterizer) = HwpSkiaRasterizer::new(&self.session.embedded_font_data())
            && let Ok((rendered, timings)) = rasterizer.render_page_timed(page_index, &tree, render_scale)
        {
            if hwp_perf_enabled() {
                log_hwp_perf(format_args!(
                    "skia_full page={page_index} rev={rev} scale={render_scale:.2} px={}x{} skia={:.2}ms sync_fallback=true",
                    rendered.width_px, rendered.height_px, timings.raster_ms,
                ));
            }
            let upload_start = hwp_perf_enabled().then(std::time::Instant::now);
            let size = [rendered.width_px as usize, rendered.height_px as usize];
            let image = ColorImage::from_rgba_premultiplied(size, &rendered.rgba_premul);
            let name = format!("hwp-page-{page_index}-{scale_key}-{rev}");
            let texture = ctx.load_texture(name, image, TextureOptions::LINEAR);
            if let Some(t0) = upload_start {
                log_hwp_perf(format_args!(
                    "upload page={page_index} rev={rev} px={}x{} gpu_upload={:.2}ms",
                    rendered.width_px,
                    rendered.height_px,
                    t0.elapsed().as_secs_f64() * 1000.0
                ));
            }
            let logical_size = vec2(rendered.logical_width, rendered.logical_height);
            self.page_sizes.insert(page_index, logical_size);
            self.evict_distant_textures(page_index);
            self.page_textures.insert(
                page_index,
                CachedPageTexture {
                    texture,
                    logical_size,
                    width_px: rendered.width_px,
                    height_px: rendered.height_px,
                    cached_tree: Some(tree),
                    scale_key,
                    revision: rev,
                },
            );
            self.pending_dirty_bands.remove(&page_index);
            if self.force_full_page_rev.get(&page_index).is_some_and(|&req| req <= rev) {
                self.force_full_page_rev.remove(&page_index);
            }
        }
        self.page_textures.get(&page_index).map(|entry| (&entry.texture, entry.logical_size))
    }

    fn evict_distant_textures(&mut self, active_page: u32) {
        while self.page_textures.len() >= MAX_CACHED_TEXTURES {
            let target = self.page_textures.keys().copied().filter(|&p| p != active_page).max_by_key(|&p| p.abs_diff(active_page));
            if let Some(k) = target {
                self.page_textures.remove(&k);
            } else {
                break;
            }
        }
    }
}

/// Top toolbar drawn in place of the Word ribbon while a `.hwp`/`.hwpx` document is in native mode.
pub(crate) fn show_toolbar(app: &mut WordApp, ui: &mut Ui) {
    let doc_id = app.session.document_id();
    let frame = egui::Frame::NONE
        .fill(ui.visuals().panel_fill)
        .inner_margin(egui::Margin::symmetric(10, 6))
        .stroke(Stroke::new(1.0, ui.visuals().widgets.noninteractive.bg_stroke.color));
    ui.push_id(("hwp_toolbar", doc_id, ui.is_visible()), |ui| {
        frame.show(ui, |ui| {
            ui.horizontal(|ui| {
                let action = draw_toolbar_controls(app, doc_id, ui);
                if ui.is_visible() {
                    apply_toolbar_action(app, doc_id, action, ui.ctx());
                }
            });
        });
    });
}

enum ToolbarAction {
    None,
    Open,
    Save,
    SaveAs,
    ExportPdf,
    Undo,
    Redo,
    InsertPicture,
    DeletePicture,
    Find,
    Replace,
    TableOp(&'static str),
    FontDelta(i32),
    ToggleBold,
    ToggleItalic,
    ToggleUnderline,
    ToggleStrike,
    Align(&'static str),
    SetZoom(f32),
    SwitchToWordCraft,
}

fn draw_toolbar_controls(app: &mut WordApp, doc_id: u64, ui: &mut Ui) -> ToolbarAction {
    let mut action = ToolbarAction::None;
    let Some(state) = app.hwp_sessions.get_mut(&doc_id) else {
        return action;
    };

    ui.strong(tl!("HWP Native"));
    ui.separator();

    if ui.button(tl!("Open")).clicked() {
        action = ToolbarAction::Open;
    }
    if ui.button(tl!("Save")).clicked() {
        action = ToolbarAction::Save;
    }
    if ui.button(tl!("Save As")).clicked() {
        action = ToolbarAction::SaveAs;
    }
    if ui.button(tl!("Export PDF")).clicked() {
        action = ToolbarAction::ExportPdf;
    }

    ui.separator();
    if ui.add_enabled(state.session.can_undo(), egui::Button::new(tl!("Undo"))).clicked() {
        action = ToolbarAction::Undo;
    }
    if ui.add_enabled(state.session.can_redo(), egui::Button::new(tl!("Redo"))).clicked() {
        action = ToolbarAction::Redo;
    }

    ui.separator();
    if ui.button(tl!("Picture")).on_hover_text(tl!("Insert Picture…")).clicked() {
        action = ToolbarAction::InsertPicture;
    }
    if let Some(pic) = state.selected_picture_cached()
        && ui.add_enabled(!pic.locked, egui::Button::new(tl!("Delete Picture"))).clicked()
    {
        action = ToolbarAction::DeletePicture;
    }
    if ui.button(tl!("Find")).on_hover_text(tl!("Find (Ctrl+F)")).clicked() {
        action = ToolbarAction::Find;
    }
    if ui.button(tl!("Replace")).on_hover_text(tl!("Replace (Ctrl+H)")).clicked() {
        action = ToolbarAction::Replace;
    }
    if let Some(info) = state.session.table_cell_info(&state.cursor) {
        ui.menu_button(tl!("Table"), |ui| {
            if ui.button(tl!("Insert Row Above")).clicked() {
                action = ToolbarAction::TableOp("table.insertAbove");
                ui.close();
            }
            if ui.button(tl!("Insert Row Below")).clicked() {
                action = ToolbarAction::TableOp("table.insertBelow");
                ui.close();
            }
            if ui.button(tl!("Insert Column Left")).clicked() {
                action = ToolbarAction::TableOp("table.insertLeft");
                ui.close();
            }
            if ui.button(tl!("Insert Column Right")).clicked() {
                action = ToolbarAction::TableOp("table.insertRight");
                ui.close();
            }
            ui.separator();
            if ui.add_enabled(info.row_count > 1, egui::Button::new(tl!("Delete Row"))).clicked() {
                action = ToolbarAction::TableOp("table.deleteRow");
                ui.close();
            }
            if ui.add_enabled(info.col_count > 1, egui::Button::new(tl!("Delete Column"))).clicked() {
                action = ToolbarAction::TableOp("table.deleteCol");
                ui.close();
            }
        });
    }

    ui.separator();
    let char_props = state.char_props_cached();
    let para_props = state.para_props_cached();
    action = draw_format_controls(&char_props, &para_props, ui, action);

    ui.separator();
    action = draw_view_controls(state, ui, action);

    ui.separator();
    if ui.button(tl!("Standard Editor")).clicked() {
        action = ToolbarAction::SwitchToWordCraft;
    }
    action
}

fn draw_format_controls(char_props: &HwpCharProps, para_props: &HwpParaProps, ui: &mut Ui, mut action: ToolbarAction) -> ToolbarAction {
    if !char_props.font_family.is_empty() {
        ui.label(&char_props.font_family);
    }
    ui.push_id("hwp_font_size", |ui| {
        if ui.small_button("-").clicked() {
            action = ToolbarAction::FontDelta(-100);
        }
        let pt = char_props.font_size_hwp as f32 / 100.0;
        ui.label(format!("{pt:.1} pt"));
        if ui.small_button("+").clicked() {
            action = ToolbarAction::FontDelta(100);
        }
    });

    if ui.selectable_label(char_props.bold, "B").on_hover_text(tl!("Bold")).clicked() {
        action = ToolbarAction::ToggleBold;
    }
    if ui.selectable_label(char_props.italic, "I").on_hover_text(tl!("Italic")).clicked() {
        action = ToolbarAction::ToggleItalic;
    }
    if ui.selectable_label(char_props.underline, "U").on_hover_text(tl!("Underline")).clicked() {
        action = ToolbarAction::ToggleUnderline;
    }
    if ui.selectable_label(char_props.strikethrough, "S").on_hover_text(tl!("Strikethrough")).clicked() {
        action = ToolbarAction::ToggleStrike;
    }

    ui.separator();
    for (key, label) in [("left", tl!("Left")), ("center", tl!("Center")), ("right", tl!("Right")), ("justify", tl!("Justify"))] {
        if ui.selectable_label(para_props.alignment == key, label).clicked() {
            action = ToolbarAction::Align(key);
        }
    }
    action
}

fn draw_view_controls(state: &HwpEditorState, ui: &mut Ui, mut action: ToolbarAction) -> ToolbarAction {
    ui.push_id("hwp_zoom", |ui| {
        if ui.small_button("-").clicked() {
            action = ToolbarAction::SetZoom((state.zoom - 0.1).clamp(0.4, 3.0));
        }
        let pct = (state.zoom * 100.0).round() as u32;
        if ui.button(format!("{pct}%")).clicked() {
            action = ToolbarAction::SetZoom(1.0);
        }
        if ui.small_button("+").clicked() {
            action = ToolbarAction::SetZoom((state.zoom + 0.1).clamp(0.4, 3.0));
        }
    });

    let cur = (state.current_page + 1).to_string();
    let total = state.session.page_count().to_string();
    ui.label(crate::i18n::fmt(tl!("Page {page} of {pages}"), &[("page", &cur), ("pages", &total)]));
    action
}

fn apply_toolbar_action(app: &mut WordApp, doc_id: u64, action: ToolbarAction, ctx: &egui::Context) {
    match action {
        ToolbarAction::None => {}
        ToolbarAction::Open => app.open_dialog(),
        ToolbarAction::Save => {
            let _ = app.run("file.save", json!({}));
        }
        ToolbarAction::SaveAs => app.hwp_save_as_dialog(),
        ToolbarAction::ExportPdf => app.hwp_export_pdf_dialog(),
        ToolbarAction::Undo => {
            let _ = app.run("edit.undo", json!({}));
            refocus_hwp_canvas(app, doc_id, ctx);
        }
        ToolbarAction::Redo => {
            let _ = app.run("edit.redo", json!({}));
            refocus_hwp_canvas(app, doc_id, ctx);
        }
        ToolbarAction::InsertPicture => {
            let _ = app.run("insert.picture", json!({}));
        }
        ToolbarAction::DeletePicture => {
            delete_selected_picture_action(app, doc_id, ctx);
            refocus_hwp_canvas(app, doc_id, ctx);
        }
        ToolbarAction::Find => {
            let _ = app.run("edit.findReplace", json!({"tab": "find"}));
        }
        ToolbarAction::Replace => {
            let _ = app.run("edit.findReplace", json!({"tab": "replace"}));
        }
        ToolbarAction::TableOp(cmd) => {
            let _ = app.run(cmd, json!({}));
            refocus_hwp_canvas(app, doc_id, ctx);
        }
        ToolbarAction::SetZoom(z) => {
            if let Some(state) = app.hwp_sessions.get_mut(&doc_id) {
                state.zoom = z;
                ctx.request_repaint();
            }
            refocus_hwp_canvas(app, doc_id, ctx);
        }
        ToolbarAction::SwitchToWordCraft => switch_to_wordcraft_editor(app, doc_id),
        ToolbarAction::FontDelta(delta) => {
            apply_hwp_char_format_action(app, doc_id, CharFormatOp::FontDelta(delta), ctx);
            refocus_hwp_canvas(app, doc_id, ctx);
        }
        ToolbarAction::ToggleBold => {
            apply_hwp_char_format_action(app, doc_id, CharFormatOp::ToggleBold, ctx);
            refocus_hwp_canvas(app, doc_id, ctx);
        }
        ToolbarAction::ToggleItalic => {
            apply_hwp_char_format_action(app, doc_id, CharFormatOp::ToggleItalic, ctx);
            refocus_hwp_canvas(app, doc_id, ctx);
        }
        ToolbarAction::ToggleUnderline => {
            apply_hwp_char_format_action(app, doc_id, CharFormatOp::ToggleUnderline, ctx);
            refocus_hwp_canvas(app, doc_id, ctx);
        }
        ToolbarAction::ToggleStrike => {
            apply_hwp_char_format_action(app, doc_id, CharFormatOp::ToggleStrike, ctx);
            refocus_hwp_canvas(app, doc_id, ctx);
        }
        ToolbarAction::Align(align) => {
            apply_hwp_para_align(app, doc_id, align, ctx);
            refocus_hwp_canvas(app, doc_id, ctx);
        }
    }
}

fn refocus_hwp_canvas(app: &WordApp, doc_id: u64, ctx: &egui::Context) {
    if let Some(id) = app.hwp_sessions.get(&doc_id).and_then(|s| s.canvas_id) {
        ctx.memory_mut(|m| m.request_focus_with_filter(id, HWP_CANVAS_FOCUS_FILTER));
    }
}

enum CharFormatOp {
    FontDelta(i32),
    ToggleBold,
    ToggleItalic,
    ToggleUnderline,
    ToggleStrike,
}

fn apply_hwp_char_format_action(app: &mut WordApp, doc_id: u64, op: CharFormatOp, ctx: &egui::Context) {
    let now = ctx.input(|i| i.time);
    let res = {
        let Some(state) = app.hwp_sessions.get_mut(&doc_id) else {
            return;
        };
        state.flush_deferred_if_needed(now);
        let props = state.char_props_cached();
        let props_val = match op {
            CharFormatOp::FontDelta(d) => json!({"fontSize": (props.font_size_hwp + d).clamp(500, 7200)}),
            CharFormatOp::ToggleBold => json!({"bold": !props.bold}),
            CharFormatOp::ToggleItalic => json!({"italic": !props.italic}),
            CharFormatOp::ToggleUnderline => json!({"underline": !props.underline}),
            CharFormatOp::ToggleStrike => json!({"strikethrough": !props.strikethrough}),
        };
        let res = match state.selection_cursors() {
            Some((start, end)) => state.session.apply_char_format_selection(&start, &end, &props_val),
            None => state.session.apply_char_format(&state.cursor, None, &props_val),
        };
        if res.is_ok() {
            let hint = state.session.take_last_edit_hint();
            state.record_edit_hint(hint, now);
            app.session.dirty = state.session.is_dirty();
        }
        res
    };
    if let Err(e) = res {
        app.status(e.to_string());
    } else {
        ctx.request_repaint();
    }
}

fn apply_hwp_para_align(app: &mut WordApp, doc_id: u64, align: &str, ctx: &egui::Context) {
    let now = ctx.input(|i| i.time);
    let res = {
        let Some(state) = app.hwp_sessions.get_mut(&doc_id) else {
            return;
        };
        state.flush_deferred_if_needed(now);
        let res = state.session.apply_para_format(&state.cursor, &json!({"alignment": align}));
        if res.is_ok() {
            let hint = state.session.take_last_edit_hint();
            state.record_edit_hint(hint, now);
            app.session.dirty = state.session.is_dirty();
        }
        res
    };
    if let Err(e) = res {
        app.status(e.to_string());
    } else {
        ctx.request_repaint();
    }
}

fn switch_to_wordcraft_editor(app: &mut WordApp, doc_id: u64) {
    let converted = match app.hwp_sessions.get_mut(&doc_id) {
        Some(state) => {
            let _ = state.session.flush_deferred_pagination();
            state.session.to_wordcraft_doc().map(|d| (d, state.is_dirty()))
        }
        None => return,
    };
    match converted {
        Ok((doc, was_dirty)) => {
            app.hwp_sessions.remove(&doc_id);
            let path = app.session.path.clone();
            app.session.set_document(doc);
            app.session.path = path;
            app.session.dirty = was_dirty;
            app.sync_document();
            app.status(tl!("Switched to standard editor"));
        }
        Err(e) => app.status(e.to_string()),
    }
}

impl WordApp {
    /// Convert the current WordCraft document in memory to HWPX and enter native HWP editing mode.
    pub(crate) fn switch_to_hwp_editor(&mut self) -> Result<Value, String> {
        if self.is_hwp_mode() {
            return Ok(json!({"hwp": true}));
        }
        let doc_id = self.session.document_id();
        let bytes = hanwordcraft_hwp::write_hwpx(&self.session.doc).map_err(|e| {
            let msg = format!("HWP conversion failed: {e}");
            self.status(msg.clone());
            msg
        })?;
        let session = HwpSession::open(&bytes, None, Some(HwpFormat::Hwpx)).map_err(|e| {
            let msg = format!("HWP open failed: {e}");
            self.status(msg.clone());
            msg
        })?;
        let was_non_hwp_path = self.session.path.as_deref().is_some_and(|p| !hanwordcraft_hwp::is_hwp_path(p));
        if was_non_hwp_path {
            self.session.path = None;
        }
        self.hwp_sessions.insert(doc_id, HwpEditorState::new(session));
        self.ui.backstage = false;
        if let Some(ctx) = self.ctx.clone() {
            self.refocus_active_hwp_canvas(&ctx);
        }
        self.status(tl!("Switched to HWP editor"));
        Ok(json!({"hwp": true}))
    }
}

/// Clear any active HWP picture selection/drag when window Escape/Cancel fires.
pub(crate) fn clear_picture_selection_on_cancel(app: &mut WordApp, ctx: &egui::Context) -> bool {
    let doc_id = app.session.document_id();
    let Some(state) = app.hwp_sessions.get_mut(&doc_id) else {
        return false;
    };
    if state.selected_picture.is_some() || state.picture_drag.is_some() {
        state.clear_picture_selection();
        ctx.request_repaint();
        return true;
    }
    false
}

/// Interactive native HWP/HWPX page canvas inside `WordApp`.
pub(crate) fn show_canvas(app: &mut WordApp, ui: &mut Ui) {
    let full_rect = ui.available_rect_before_wrap();
    if !ui.is_visible() {
        let _ = ui.allocate_space(full_rect.size());
        return;
    }
    let doc_id = app.session.document_id();
    let ctx = ui.ctx().clone();
    ui.painter().rect_filled(full_rect, 0.0, ui.visuals().extreme_bg_color);

    let canvas_id = ui.make_persistent_id(("hwp_native_canvas", doc_id));
    // Register `canvas_id` as a focusable widget every frame so egui retains focus on it across frames.
    let canvas_response = ui.interact(full_rect, canvas_id, egui::Sense::focusable_noninteractive());
    let can_focus = !app.modal_open() && !app.ui.backstage;
    let mut active_page_rect: Option<Rect> = None;
    let mut secondary_click_pos: Option<egui::Pos2> = None;
    let mut post_status_err: Option<String> = None;
    let mut post_dirty_sync: Option<bool> = None;

    let focused_before_input = {
        let Some(state) = app.hwp_sessions.get_mut(&doc_id) else {
            return;
        };
        state.canvas_id = Some(canvas_id);
        if can_focus && state.needs_initial_focus {
            ui.memory_mut(|m| m.request_focus_with_filter(canvas_id, HWP_CANVAS_FOCUS_FILTER));
            state.needs_initial_focus = false;
        }
        let focused = can_focus && ui.memory(|m| m.focused() == Some(canvas_id));
        if focused {
            ui.memory_mut(|m| m.set_focus_lock_filter(canvas_id, HWP_CANVAS_FOCUS_FILTER));
        }
        if focused && !state.canvas_focused {
            state.ime_context_generation = state.ime_context_generation.saturating_add(1);
        }
        state.canvas_focused = focused;
        focused && !state.context_menu_open
    };

    if focused_before_input {
        handle_canvas_events(app, doc_id, &ctx);
    }

    {
        let Some(state) = app.hwp_sessions.get_mut(&doc_id) else {
            return;
        };
        let now = ctx.input(|i| i.time);
        if let Some(deferred_at) = state.deferred_pagination_at {
            let elapsed = (now - deferred_at).max(0.0);
            if elapsed >= DEFERRED_PAGINATION_FLUSH_SECS {
                state.flush_deferred_if_needed(now);
            } else {
                let remaining = (DEFERRED_PAGINATION_FLUSH_SECS - elapsed).max(0.016);
                ctx.request_repaint_after(std::time::Duration::from_secs_f64(remaining));
            }
        }
        state.invalidate_cache_if_needed(now);
        state.poll_raster_results(&ctx);
        handle_zoom_wheel(&ctx, full_rect, state);

        let ppp = ctx.pixels_per_point();
        let render_scale = (state.zoom * ppp).clamp(0.5, 3.5);
        let scale_key = (render_scale * 100.0).round() as u32;
        if state.last_scale_key != scale_key {
            state.pending_dirty_bands.clear();
            state.last_scale_key = scale_key;
        }
        let page_count = state.session.page_count();
        let cursor_rect = state.cursor_rect_cached();
        let selection_rects = state.selection_rects_cached();
        let mut selected_pic = state.selected_picture_cached();
        let mut dragged_cross_page = false;
        let pointer_latest = ctx.input(|i| i.pointer.latest_pos());
        let mut page_rects_for_drag: Vec<(u32, Rect)> = Vec::new();

        egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
            let view_width = ui.available_width();
            ui.add_space(PAGE_GAP_Y);
            for page_index in 0..page_count {
                let logical_size = state.page_sizes.get(&page_index).copied().unwrap_or(DEFAULT_PAGE_SIZE);
                let page_size_pt = logical_size * state.zoom;
                let side_pad = ((view_width - page_size_pt.x) * 0.5).max(PAGE_MARGIN_X);
                let (row_rect, _) = ui.allocate_exact_size(vec2(side_pad * 2.0 + page_size_pt.x, page_size_pt.y), egui::Sense::hover());
                let page_rect = Rect::from_min_size(pos2(row_rect.min.x + side_pad, row_rect.min.y), page_size_pt);
                let page_response = ui.interact(page_rect, canvas_id.with(("page", page_index)), egui::Sense::click_and_drag());
                page_rects_for_drag.push((page_index, page_rect));

                if ui.is_rect_visible(page_rect.expand(page_rect.height() * 0.25)) {
                    paint_hwp_page(ui, state, page_index, page_rect, render_scale, scale_key, now);
                    if handle_page_pointer(&page_response, page_index, page_rect, state, &ctx, canvas_id, now, selected_pic.as_ref()) {
                        dragged_cross_page = true;
                    }
                    selected_pic = state.selected_picture.as_ref().map(|(_, h)| h.clone());
                    if page_response.secondary_clicked() {
                        ctx.memory_mut(|m| m.request_focus_with_filter(canvas_id, HWP_CANVAS_FOCUS_FILTER));
                        let pos = page_response.interact_pointer_pos().or_else(|| ctx.input(|i| i.pointer.interact_pos()));
                        if let Some(p) = pos {
                            state.flush_deferred_if_needed(now);
                            let lx = (p.x - page_rect.min.x) / state.zoom;
                            let ly = (p.y - page_rect.min.y) / state.zoom;
                            if let Some(pic_hit) = state.session.hit_test_picture(page_index, lx, ly) {
                                state.session.break_undo_group();
                                state.clear_selection();
                                state.ime_preedit.clear();
                                let rev = state.session.revision();
                                state.selected_picture = Some((rev, pic_hit.clone()));
                                state.picture_drag = None;
                                state.current_page = page_index;
                                selected_pic = Some(pic_hit);
                            } else if state.selection_cursors().is_none() {
                                state.clear_picture_selection();
                                selected_pic = None;
                                if let Some((hit, _)) = state.session.hit_test(page_index, lx, ly) {
                                    state.session.break_undo_group();
                                    state.cursor = hit;
                                    state.clear_selection();
                                    state.current_page = page_index;
                                    state.ime_preedit.clear();
                                    state.note_caret_moved(now);
                                }
                            }
                        }
                        secondary_click_pos = pos;
                    }
                }

                paint_selection_highlight(ui, state, &selection_rects, page_index, page_rect);
                if let Some(ref pic) = selected_pic {
                    paint_picture_selection(ui, state, pic, page_index, page_rect);
                }

                if selected_pic.is_none()
                    && let Some(cr) = cursor_rect
                    && cr.page_index == page_index
                {
                    active_page_rect = Some(page_rect);
                    let caret_rect = paint_caret_and_preedit(ui, state, page_rect, cr, now, &ctx);
                    if state.pending_scroll_to_caret {
                        ui.scroll_to_rect(caret_rect.expand(40.0), Some(egui::Align::Center));
                        state.pending_scroll_to_caret = false;
                    }
                }
                ui.add_space(PAGE_GAP_Y);
            }
        });

        if state.picture_drag.is_some() && !ctx.input(|i| i.pointer.primary_down()) {
            match commit_picture_drag(state, now) {
                Ok(true) => {
                    post_dirty_sync = Some(state.session.is_dirty());
                    selected_pic = state.selected_picture.as_ref().map(|(_, h)| h.clone());
                    ctx.request_repaint();
                }
                Ok(false) => {}
                Err(err) => {
                    post_status_err = Some(err);
                }
            }
        }

        if dragged_cross_page
            && state.picture_drag.is_none()
            && let Some(pos) = pointer_latest
            && let Some((hit_page, hit_rect)) = page_rects_for_drag.iter().copied().find(|(_, r)| r.contains(pos))
        {
            let lx = (pos.x - hit_rect.min.x) / state.zoom;
            let ly = (pos.y - hit_rect.min.y) / state.zoom;
            if let Some((hit, _)) = state.session.hit_test(hit_page, lx, ly)
                && state.anchor.as_ref().is_none_or(|a| a.same_container(&hit))
            {
                state.cursor = hit;
                state.current_page = hit_page;
                state.note_caret_moved(now);
            }
        }

        let focused = can_focus && ui.memory(|m| m.focused() == Some(canvas_id));
        if focused && !state.canvas_focused {
            state.ime_context_generation = state.ime_context_generation.saturating_add(1);
        }
        state.canvas_focused = focused;

        if focused
            && selected_pic.is_none()
            && let (Some(cr), Some(p_rect)) = (cursor_rect, active_page_rect)
        {
            let caret_screen = caret_egui_rect(p_rect, cr, state.zoom);
            ctx.output_mut(|o| {
                o.ime = Some(egui::output::IMEOutput::new(canvas_id, state.ime_context_generation, egui::IMEPurpose::Normal, p_rect, caret_screen));
            });
        }
    }

    if let Some(dirty) = post_dirty_sync {
        app.session.dirty = dirty;
    }
    if let Some(err) = post_status_err {
        app.status(err);
    }

    show_hwp_context_menu(app, doc_id, ui, &canvas_response, secondary_click_pos);
}

fn context_menu_row(ui: &mut Ui, label: &str, cmd_id: &'static str, enabled: bool, picked: &mut Option<&'static str>) {
    let resolved = craft::ui::runtime::commands::resolve(ui.ctx(), CommandRef::new(cmd_id));
    let mut row = MenuItem::new(tl!(label).to_string()).enabled(enabled);
    if let Some(chord) = &resolved.chord {
        row = row.shortcut(chord.display(craft::ui::runtime::windows::os_of(ui.ctx())));
    }
    if row.show(ui).ran {
        *picked = Some(cmd_id);
    }
}

fn show_hwp_context_menu(app: &mut WordApp, doc_id: u64, ui: &mut Ui, opener: &egui::Response, open_at: Option<egui::Pos2>) {
    let blocked = app.modal_open() || app.ui.backstage;
    let (mut open, at, can_undo, can_redo, has_selection, table_info, selected_pic_locked): (
        bool,
        egui::Pos2,
        bool,
        bool,
        bool,
        Option<HwpTableCellInfo>,
        Option<bool>,
    ) = {
        let Some(state) = app.hwp_sessions.get_mut(&doc_id) else {
            return;
        };
        if let Some(pos) = open_at {
            state.context_menu_open = true;
            state.context_menu_at = Some(pos);
        }
        if !state.context_menu_open || blocked {
            state.context_menu_open = false;
            state.context_menu_at = None;
            return;
        }
        let at = state.context_menu_at.unwrap_or_else(|| opener.rect.left_top());
        let info = state.session.table_cell_info(&state.cursor);
        let pic_locked = state.selected_picture_cached().map(|h| h.locked);
        (state.context_menu_open, at, state.session.can_undo(), state.session.can_redo(), state.selection_cursors().is_some(), info, pic_locked)
    };

    let mut picked: Option<&'static str> = None;
    let mut delete_pic_picked = false;
    let menu = Menu::new(tl!("Context Menu").to_string()).opened_by(opener, Trigger::Manual).anchor(Anchor::Point(at)).open(Bind::bound(&mut open));
    let _ = menu.show(ui, |ui, _cx| {
        if let Some(locked) = selected_pic_locked {
            if MenuItem::new(tl!("Delete Picture").to_string()).enabled(!locked).shortcut("Del").show(ui).ran {
                delete_pic_picked = true;
            }
            let _ = Divider::horizontal().show(ui);
        }
        context_menu_row(ui, "Undo", "edit.undo", can_undo, &mut picked);
        context_menu_row(ui, "Redo", "edit.redo", can_redo, &mut picked);
        let _ = Divider::horizontal().show(ui);
        context_menu_row(ui, "Cut", "edit.cut", has_selection, &mut picked);
        context_menu_row(ui, "Copy", "edit.copy", has_selection, &mut picked);
        context_menu_row(ui, "Paste", "edit.paste", true, &mut picked);
        let _ = Divider::horizontal().show(ui);
        context_menu_row(ui, "Insert Picture…", "insert.picture", true, &mut picked);
        if let Some(info) = table_info {
            let _ = Divider::horizontal().show(ui);
            context_menu_row(ui, "Insert Row Above", "table.insertAbove", true, &mut picked);
            context_menu_row(ui, "Insert Row Below", "table.insertBelow", true, &mut picked);
            context_menu_row(ui, "Insert Column Left", "table.insertLeft", true, &mut picked);
            context_menu_row(ui, "Insert Column Right", "table.insertRight", true, &mut picked);
            context_menu_row(ui, "Delete Row", "table.deleteRow", info.row_count > 1, &mut picked);
            context_menu_row(ui, "Delete Column", "table.deleteCol", info.col_count > 1, &mut picked);
        }
        let _ = Divider::horizontal().show(ui);
        context_menu_row(ui, "Bold", "format.bold", true, &mut picked);
        context_menu_row(ui, "Italic", "format.italic", true, &mut picked);
        context_menu_row(ui, "Underline", "format.underline", true, &mut picked);
        context_menu_row(ui, "Strikethrough", "format.strike", true, &mut picked);
        let _ = Divider::horizontal().show(ui);
        context_menu_row(ui, "Left", "para.alignLeft", true, &mut picked);
        context_menu_row(ui, "Center", "para.alignCenter", true, &mut picked);
        context_menu_row(ui, "Right", "para.alignRight", true, &mut picked);
        context_menu_row(ui, "Justify", "para.alignJustify", true, &mut picked);
    });

    if let Some(state) = app.hwp_sessions.get_mut(&doc_id) {
        state.context_menu_open = open;
        if !open {
            state.context_menu_at = None;
        }
    }

    if delete_pic_picked {
        if let Some(state) = app.hwp_sessions.get_mut(&doc_id) {
            state.context_menu_open = false;
            state.context_menu_at = None;
        }
        delete_selected_picture_action(app, doc_id, ui.ctx());
        refocus_hwp_canvas(app, doc_id, ui.ctx());
        ui.ctx().request_repaint();
        return;
    }

    if let Some(cmd) = picked {
        if let Some(state) = app.hwp_sessions.get_mut(&doc_id) {
            state.context_menu_open = false;
            state.context_menu_at = None;
        }
        let _ = app.run(cmd, json!({}));
        if cmd != "insert.picture" {
            refocus_hwp_canvas(app, doc_id, ui.ctx());
        }
        ui.ctx().request_repaint();
    }
}

fn handle_zoom_wheel(ctx: &egui::Context, full_rect: Rect, state: &mut HwpEditorState) {
    let delta =
        ctx.input(|i| if i.modifiers.ctrl && i.pointer.hover_pos().is_some_and(|p| full_rect.contains(p)) { i.smooth_scroll_delta.y } else { 0.0 });
    if delta.abs() > 0.1 {
        let factor = if delta > 0.0 { 1.1 } else { 1.0 / 1.1 };
        state.zoom = (state.zoom * factor).clamp(0.4, 3.0);
        ctx.request_repaint();
    }
}

fn paint_hwp_page(ui: &Ui, state: &mut HwpEditorState, page_index: u32, page_rect: Rect, render_scale: f32, scale_key: u32, now: f64) {
    let shadow_rect = page_rect.translate(vec2(2.0, 3.0));
    ui.painter().rect_filled(shadow_rect, 2.0, Color32::from_black_alpha(32));
    ui.painter().rect_filled(page_rect, 0.0, Color32::WHITE);
    if let Some((texture, _)) = state.ensure_page_texture(ui.ctx(), page_index, render_scale, scale_key, now) {
        ui.painter().image(texture.id(), page_rect, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
    }
    ui.painter().rect_stroke(page_rect, 0.0, Stroke::new(1.0, Color32::from_gray(205)), egui::StrokeKind::Outside);
}

fn picture_screen_rect(page_rect: Rect, zoom: f32, x: f32, y: f32, w: f32, h: f32) -> Rect {
    Rect::from_min_size(pos2(page_rect.min.x + x * zoom, page_rect.min.y + y * zoom), vec2(w * zoom, h * zoom))
}

fn picture_handle_points(rect: Rect) -> [(PictureHandle, egui::Pos2); 8] {
    let cx = rect.center().x;
    let cy = rect.center().y;
    [
        (PictureHandle::Nw, rect.left_top()),
        (PictureHandle::N, pos2(cx, rect.min.y)),
        (PictureHandle::Ne, rect.right_top()),
        (PictureHandle::E, pos2(rect.max.x, cy)),
        (PictureHandle::Se, rect.right_bottom()),
        (PictureHandle::S, pos2(cx, rect.max.y)),
        (PictureHandle::Sw, rect.left_bottom()),
        (PictureHandle::W, pos2(rect.min.x, cy)),
    ]
}

fn hit_test_picture_handle(rect: Rect, pos: egui::Pos2) -> Option<PictureHandle> {
    let half = PIC_HANDLE_SIZE_PT * 0.5 + PIC_HANDLE_HIT_PAD_PT;
    for (handle, pt) in picture_handle_points(rect) {
        if (pos.x - pt.x).abs() <= half && (pos.y - pt.y).abs() <= half {
            return Some(handle);
        }
    }
    None
}

fn handle_cursor_icon(handle: PictureHandle) -> egui::CursorIcon {
    match handle {
        PictureHandle::Move => egui::CursorIcon::Grab,
        PictureHandle::Nw | PictureHandle::Se => egui::CursorIcon::ResizeNwSe,
        PictureHandle::Ne | PictureHandle::Sw => egui::CursorIcon::ResizeNeSw,
        PictureHandle::N | PictureHandle::S => egui::CursorIcon::ResizeVertical,
        PictureHandle::E | PictureHandle::W => egui::CursorIcon::ResizeHorizontal,
    }
}

fn compute_drag_preview(origin: &HwpPictureHit, handle: PictureHandle, delta_px: Vec2, keep_aspect: bool) -> Rect {
    let (ox, oy, ow, oh) = (origin.x, origin.y, origin.width.max(1.0), origin.height.max(1.0));
    if handle == PictureHandle::Move {
        return Rect::from_min_size(pos2(ox + delta_px.x, oy + delta_px.y), vec2(ow, oh));
    }
    let mut left = ox;
    let mut right = ox + ow;
    let mut top = oy;
    let mut bottom = oy + oh;
    let moves_left = matches!(handle, PictureHandle::Nw | PictureHandle::W | PictureHandle::Sw);
    let moves_right = matches!(handle, PictureHandle::Ne | PictureHandle::E | PictureHandle::Se);
    let moves_top = matches!(handle, PictureHandle::Nw | PictureHandle::N | PictureHandle::Ne);
    let moves_bottom = matches!(handle, PictureHandle::Sw | PictureHandle::S | PictureHandle::Se);

    if moves_left {
        left = (ox + delta_px.x).min(right - PIC_MIN_SIZE_PX);
    }
    if moves_right {
        right = (ox + ow + delta_px.x).max(left + PIC_MIN_SIZE_PX);
    }
    if moves_top {
        top = (oy + delta_px.y).min(bottom - PIC_MIN_SIZE_PX);
    }
    if moves_bottom {
        bottom = (oy + oh + delta_px.y).max(top + PIC_MIN_SIZE_PX);
    }

    let is_corner = (moves_left || moves_right) && (moves_top || moves_bottom);
    if is_corner && keep_aspect {
        let sx = (right - left) / ow;
        let sy = (bottom - top) / oh;
        let min_scale = (PIC_MIN_SIZE_PX / ow).max(PIC_MIN_SIZE_PX / oh);
        let scale = if (sx - 1.0).abs() >= (sy - 1.0).abs() { sx } else { sy }.max(min_scale);
        let nw = ow * scale;
        let nh = oh * scale;
        if moves_left {
            left = right - nw;
        } else {
            right = left + nw;
        }
        if moves_top {
            top = bottom - nh;
        } else {
            bottom = top + nh;
        }
    }
    Rect::from_min_max(pos2(left, top), pos2(right, bottom))
}

fn commit_picture_drag(state: &mut HwpEditorState, now: f64) -> Result<bool, String> {
    let Some(drag) = state.picture_drag.take() else {
        return Ok(false);
    };
    let origin = drag.origin_hit;
    let preview = drag.preview_rect;
    let moved_dx = preview.min.x - origin.x;
    let moved_dy = preview.min.y - origin.y;
    let dw = preview.width() - origin.width;
    let dh = preview.height() - origin.height;
    let moved = moved_dx.abs() >= PIC_DRAG_THRESHOLD_PX || moved_dy.abs() >= PIC_DRAG_THRESHOLD_PX;
    let resized = dw.abs() >= PIC_DRAG_THRESHOLD_PX || dh.abs() >= PIC_DRAG_THRESHOLD_PX;
    if !moved && !resized {
        return Ok(false);
    }
    let width_hu = (preview.width() * HU_PER_PX).round().max(100.0) as u32;
    let height_hu = (preview.height() * HU_PER_PX).round().max(100.0) as u32;
    let (horz_offset, vert_offset) = if !origin.treat_as_char && moved {
        let dx_hu = (moved_dx * HU_PER_PX).round() as i32;
        let dy_hu = (moved_dy * HU_PER_PX).round() as i32;
        (Some(origin.horz_offset_hu.saturating_add(dx_hu)), Some(origin.vert_offset_hu.saturating_add(dy_hu)))
    } else {
        (None, None)
    };
    state
        .session
        .set_picture_geometry(&mut state.cursor, &origin.target, width_hu, height_hu, horz_offset, vert_offset)
        .map_err(|e| e.to_string())?;
    let hint = state.session.take_last_edit_hint();
    state.record_edit_hint(hint, now);
    let rev = state.session.revision();
    match state.session.picture_bounds(&origin.target, Some(origin.page_index)) {
        Some(updated) => state.selected_picture = Some((rev, updated)),
        None => state.selected_picture = None,
    }
    Ok(true)
}

fn delete_selected_picture(state: &mut HwpEditorState, now: f64) -> Result<bool, String> {
    let Some(pic) = state.selected_picture_cached() else {
        return Ok(false);
    };
    if pic.locked {
        return Err(tl!("Picture is locked and cannot be deleted.").to_string());
    }
    state.session.delete_picture(&mut state.cursor, &pic.target).map_err(|e| e.to_string())?;
    let hint = state.session.take_last_edit_hint();
    state.record_edit_hint(hint, now);
    state.clear_picture_selection();
    state.note_caret_moved(now);
    Ok(true)
}

fn delete_selected_picture_action(app: &mut WordApp, doc_id: u64, ctx: &egui::Context) {
    let now = ctx.input(|i| i.time);
    let res = {
        let Some(state) = app.hwp_sessions.get_mut(&doc_id) else {
            return;
        };
        let res = delete_selected_picture(state, now);
        if matches!(res, Ok(true)) {
            app.session.dirty = state.session.is_dirty();
        }
        res
    };
    match res {
        Ok(true) => ctx.request_repaint(),
        Ok(false) => {}
        Err(err) => app.status(err),
    }
}

fn paint_picture_selection(ui: &Ui, state: &HwpEditorState, pic: &HwpPictureHit, page_index: u32, page_rect: Rect) {
    if pic.page_index != page_index {
        return;
    }
    let (x, y, w, h, dragging) = match &state.picture_drag {
        Some(drag) if drag.origin_hit.target == pic.target => {
            let r = drag.preview_rect;
            (r.min.x, r.min.y, r.width(), r.height(), true)
        }
        _ => (pic.x, pic.y, pic.width, pic.height, false),
    };
    let rect = picture_screen_rect(page_rect, state.zoom, x, y, w, h);
    let accent = ui.visuals().selection.stroke.color;
    if dragging {
        ui.painter().rect_filled(rect, 0.0, accent.gamma_multiply(0.10));
    }
    ui.painter().rect_stroke(rect, 0.0, Stroke::new(1.5, accent), egui::StrokeKind::Outside);
    if !pic.locked && !pic.size_protect {
        let half = vec2(PIC_HANDLE_SIZE_PT * 0.5, PIC_HANDLE_SIZE_PT * 0.5);
        for (_, pt) in picture_handle_points(rect) {
            let handle_rect = Rect::from_min_max(pt - half, pt + half);
            ui.painter().rect_filled(handle_rect, 1.0, Color32::WHITE);
            ui.painter().rect_stroke(handle_rect, 1.0, Stroke::new(1.2, accent), egui::StrokeKind::Middle);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_page_pointer(
    response: &egui::Response,
    page_index: u32,
    page_rect: Rect,
    state: &mut HwpEditorState,
    ctx: &egui::Context,
    canvas_id: egui::Id,
    now: f64,
    selected_pic: Option<&HwpPictureHit>,
) -> bool {
    if let Some(drag) = state.picture_drag.as_mut()
        && drag.origin_hit.page_index == page_index
        && (response.dragged() || ctx.input(|i| i.pointer.primary_down()))
    {
        ctx.set_cursor_icon(if drag.handle == PictureHandle::Move { egui::CursorIcon::Grabbing } else { handle_cursor_icon(drag.handle) });
        if let Some(pos) = response.interact_pointer_pos().or_else(|| ctx.input(|i| i.pointer.latest_pos())) {
            let delta_px = (pos - drag.start_pos) / state.zoom;
            let keep_aspect = !ctx.input(|i| i.modifiers.shift);
            drag.preview_rect = compute_drag_preview(&drag.origin_hit, drag.handle, delta_px, keep_aspect);
            ctx.request_repaint();
        }
        return false;
    }

    if response.hovered() {
        let mut cursor_icon = egui::CursorIcon::Text;
        if let (Some(pic), Some(hover_pos)) = (selected_pic, ctx.input(|i| i.pointer.hover_pos()))
            && pic.page_index == page_index
        {
            let sel_rect = picture_screen_rect(page_rect, state.zoom, pic.x, pic.y, pic.width, pic.height);
            if !pic.locked
                && !pic.size_protect
                && let Some(handle) = hit_test_picture_handle(sel_rect, hover_pos)
            {
                cursor_icon = handle_cursor_icon(handle);
            } else if sel_rect.contains(hover_pos) {
                cursor_icon = if !pic.locked && !pic.treat_as_char { egui::CursorIcon::Grab } else { egui::CursorIcon::Default };
            }
        }
        ctx.set_cursor_icon(cursor_icon);
    }

    let primary_pressed = ctx.input(|i| i.pointer.primary_pressed());
    let pressed = response.clicked() || response.drag_started() || (response.is_pointer_button_down_on() && primary_pressed);
    if pressed {
        ctx.memory_mut(|m| m.request_focus_with_filter(canvas_id, HWP_CANVAS_FOCUS_FILTER));
        if let Some(pos) = response.interact_pointer_pos().or_else(|| ctx.input(|i| i.pointer.interact_pos())) {
            state.flush_deferred_if_needed(now);
            if let Some(pic) = selected_pic
                && pic.page_index == page_index
                && !pic.locked
                && !pic.size_protect
            {
                let sel_rect = picture_screen_rect(page_rect, state.zoom, pic.x, pic.y, pic.width, pic.height);
                if let Some(handle) = hit_test_picture_handle(sel_rect, pos) {
                    state.picture_drag = Some(PictureDragState {
                        handle,
                        start_pos: pos,
                        origin_hit: pic.clone(),
                        preview_rect: Rect::from_min_size(pos2(pic.x, pic.y), vec2(pic.width, pic.height)),
                    });
                    ctx.request_repaint();
                    return false;
                }
            }
            let lx = (pos.x - page_rect.min.x) / state.zoom;
            let ly = (pos.y - page_rect.min.y) / state.zoom;
            if let Some(pic_hit) = state.session.hit_test_picture(page_index, lx, ly) {
                state.session.break_undo_group();
                state.clear_selection();
                state.ime_preedit.clear();
                let rev = state.session.revision();
                let can_move = !pic_hit.locked && !pic_hit.treat_as_char;
                state.selected_picture = Some((rev, pic_hit.clone()));
                state.picture_drag = can_move.then(|| PictureDragState {
                    handle: PictureHandle::Move,
                    start_pos: pos,
                    origin_hit: pic_hit.clone(),
                    preview_rect: Rect::from_min_size(pos2(pic_hit.x, pic_hit.y), vec2(pic_hit.width, pic_hit.height)),
                });
                state.current_page = page_index;
                ctx.request_repaint();
                return false;
            }
            state.clear_picture_selection();
            if let Some((hit, _)) = state.session.hit_test(page_index, lx, ly) {
                state.session.break_undo_group();
                state.cursor = hit.clone();
                state.anchor = Some(hit);
                state.current_page = page_index;
                state.ime_preedit.clear();
                state.note_caret_moved(now);
            }
        }
        return false;
    }
    if response.dragged() && state.picture_drag.is_none() {
        ctx.memory_mut(|m| m.request_focus_with_filter(canvas_id, HWP_CANVAS_FOCUS_FILTER));
        if let Some(pos) = response.interact_pointer_pos() {
            if page_rect.contains(pos) {
                let lx = (pos.x - page_rect.min.x) / state.zoom;
                let ly = (pos.y - page_rect.min.y) / state.zoom;
                if let Some((hit, _)) = state.session.hit_test(page_index, lx, ly)
                    && state.anchor.as_ref().is_none_or(|a| a.same_container(&hit))
                {
                    state.cursor = hit;
                    state.current_page = page_index;
                    state.note_caret_moved(now);
                }
                return false;
            }
            return true;
        }
    }
    false
}

fn paint_selection_highlight(ui: &Ui, state: &HwpEditorState, rects: &[HwpSelectionRect], page_index: u32, page_rect: Rect) {
    if rects.is_empty() {
        return;
    }
    let fill = ui.visuals().selection.bg_fill.gamma_multiply(0.45);
    for r in rects {
        if r.page_index != page_index {
            continue;
        }
        let rect = Rect::from_min_size(
            pos2(page_rect.min.x + r.x * state.zoom, page_rect.min.y + r.y * state.zoom),
            vec2(r.width * state.zoom, r.height * state.zoom),
        );
        ui.painter().rect_filled(rect, 1.0, fill);
    }
}

fn caret_egui_rect(page_rect: Rect, cr: HwpCursorRect, zoom: f32) -> Rect {
    let x = page_rect.min.x + cr.x * zoom;
    let y = page_rect.min.y + cr.y * zoom;
    let h = (cr.height * zoom).max(12.0);
    Rect::from_min_size(pos2(x, y), vec2(2.0, h))
}

fn paint_caret_and_preedit(ui: &Ui, state: &HwpEditorState, page_rect: Rect, cr: HwpCursorRect, now: f64, ctx: &egui::Context) -> Rect {
    let caret_rect = caret_egui_rect(page_rect, cr, state.zoom);
    let elapsed = (now - state.last_caret_move_time).max(0.0);
    let blink_on = (elapsed % 1.06) < 0.58 || !state.ime_preedit.is_empty();
    if state.canvas_focused {
        if blink_on {
            ui.painter().line_segment([caret_rect.left_top(), caret_rect.left_bottom()], Stroke::new(1.6, Color32::from_rgb(20, 20, 20)));
        }
        ctx.request_repaint_after(std::time::Duration::from_millis(530));
    }

    if !state.ime_preedit.is_empty() {
        let font_id = egui::FontId::proportional((cr.height * state.zoom * 0.85).clamp(11.0, 48.0));
        let galley = ui.painter().layout_no_wrap(state.ime_preedit.clone(), font_id, Color32::BLACK);
        let text_rect = Rect::from_min_size(caret_rect.left_top(), galley.size() + vec2(4.0, 2.0));
        ui.painter().rect_filled(text_rect, 1.0, Color32::from_rgb(245, 248, 255));
        ui.painter().galley(text_rect.min + vec2(2.0, 0.0), galley, Color32::BLACK);
        ui.painter().line_segment(
            [pos2(text_rect.min.x, text_rect.max.y), pos2(text_rect.max.x, text_rect.max.y)],
            Stroke::new(1.2, Color32::from_rgb(35, 100, 220)),
        );
    }
    caret_rect
}

fn handle_canvas_events(app: &mut WordApp, doc_id: u64, ctx: &egui::Context) {
    let (events, now) = ctx.input(|i| (i.events.clone(), i.time));
    let mut status_err: Option<String> = None;
    let mut mutated = false;

    if let Some(state) = app.hwp_sessions.get_mut(&doc_id) {
        for ev in events {
            match ev {
                egui::Event::Ime(ime_ev) => {
                    if let Err(e) = apply_ime_event(state, ime_ev, now, &mut mutated) {
                        status_err = Some(e);
                    }
                }
                egui::Event::Text(text) => {
                    if !text.is_empty() && !text.chars().all(char::is_control) {
                        state.clear_picture_selection();
                        match delete_selection_if_any(state, now) {
                            Ok(deleted) => {
                                if deleted {
                                    mutated = true;
                                }
                                match state.session.insert_text(&mut state.cursor, &text) {
                                    Ok(()) => {
                                        let hint = state.session.take_last_edit_hint();
                                        state.record_edit_hint(hint, now);
                                        state.note_caret_moved(now);
                                        mutated = true;
                                    }
                                    Err(e) => status_err = Some(e.to_string()),
                                }
                            }
                            Err(e) => status_err = Some(e),
                        }
                    }
                }
                egui::Event::Key { key, pressed: true, modifiers, .. } if !modifiers.command && !modifiers.ctrl && !modifiers.alt => {
                    if let Err(e) = apply_key_event(state, key, modifiers.shift, now, &mut mutated) {
                        status_err = Some(e);
                    }
                }
                _ => {}
            }
        }
        if mutated {
            app.session.dirty = state.session.is_dirty();
            ctx.request_repaint();
        }
    }

    if let Some(err) = status_err {
        app.status(err);
    }
}

fn delete_selection_if_any(state: &mut HwpEditorState, now: f64) -> Result<bool, String> {
    let Some((start, end)) = state.selection_cursors() else {
        return Ok(false);
    };
    state.session.delete_selection(&mut state.cursor, &start, &end).map_err(|e| e.to_string())?;
    let hint = state.session.take_last_edit_hint();
    state.record_edit_hint(hint, now);
    state.clear_selection();
    Ok(true)
}

fn apply_ime_event(state: &mut HwpEditorState, ime_ev: egui::ImeEvent, now: f64, mutated: &mut bool) -> Result<(), String> {
    match ime_ev {
        egui::ImeEvent::Preedit { text, .. } => {
            state.ime_preedit = text;
            state.note_caret_moved(now);
            Ok(())
        }
        egui::ImeEvent::Commit(text) => {
            state.ime_preedit.clear();
            if !text.is_empty() {
                state.clear_picture_selection();
                if delete_selection_if_any(state, now)? {
                    *mutated = true;
                }
                state.session.insert_text(&mut state.cursor, &text).map_err(|e| e.to_string())?;
                let hint = state.session.take_last_edit_hint();
                state.record_edit_hint(hint, now);
                state.note_caret_moved(now);
                *mutated = true;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn apply_key_event(state: &mut HwpEditorState, key: egui::Key, shift: bool, now: f64, mutated: &mut bool) -> Result<(), String> {
    match key {
        egui::Key::Escape => {
            if state.selected_picture.is_some() || state.picture_drag.is_some() {
                state.clear_picture_selection();
            }
        }
        egui::Key::Enter => {
            state.clear_picture_selection();
            if delete_selection_if_any(state, now)? {
                *mutated = true;
            }
            state.session.split_paragraph(&mut state.cursor).map_err(|e| e.to_string())?;
            let hint = state.session.take_last_edit_hint();
            state.record_edit_hint(hint, now);
            state.note_caret_moved(now);
            *mutated = true;
        }
        egui::Key::Backspace => {
            if state.selected_picture.is_some() {
                if delete_selected_picture(state, now)? {
                    *mutated = true;
                }
                return Ok(());
            }
            if !delete_selection_if_any(state, now)? {
                state.session.delete_backward(&mut state.cursor).map_err(|e| e.to_string())?;
                let hint = state.session.take_last_edit_hint();
                state.record_edit_hint(hint, now);
            }
            state.note_caret_moved(now);
            *mutated = true;
        }
        egui::Key::Delete => {
            if state.selected_picture.is_some() {
                if delete_selected_picture(state, now)? {
                    *mutated = true;
                }
                return Ok(());
            }
            if !delete_selection_if_any(state, now)? {
                state.session.delete_forward(&mut state.cursor).map_err(|e| e.to_string())?;
                let hint = state.session.take_last_edit_hint();
                state.record_edit_hint(hint, now);
            }
            state.note_caret_moved(now);
            *mutated = true;
        }
        egui::Key::Tab => {
            state.clear_picture_selection();
            if delete_selection_if_any(state, now)? {
                *mutated = true;
            }
            if state.session.insert_text(&mut state.cursor, "\t").is_err() {
                state.session.insert_text(&mut state.cursor, "    ").map_err(|e| e.to_string())?;
            }
            let hint = state.session.take_last_edit_hint();
            state.record_edit_hint(hint, now);
            state.note_caret_moved(now);
            *mutated = true;
        }
        egui::Key::ArrowLeft | egui::Key::ArrowRight | egui::Key::ArrowUp | egui::Key::ArrowDown | egui::Key::Home | egui::Key::End => {
            state.clear_picture_selection();
            move_cursor_key(state, key, shift, now);
        }
        _ => {}
    }
    Ok(())
}

fn move_cursor_key(state: &mut HwpEditorState, key: egui::Key, shift: bool, now: f64) {
    state.session.break_undo_group();
    state.flush_deferred_if_needed(now);
    if shift {
        if state.anchor.is_none() {
            state.anchor = Some(state.cursor.clone());
        }
    } else {
        state.clear_selection();
    }
    let prev_cursor = state.cursor.clone();
    match key {
        egui::Key::ArrowLeft => state.session.move_left(&mut state.cursor),
        egui::Key::ArrowRight => state.session.move_right(&mut state.cursor),
        egui::Key::ArrowUp => state.session.move_vertical(&mut state.cursor, false),
        egui::Key::ArrowDown => state.session.move_vertical(&mut state.cursor, true),
        egui::Key::Home => state.session.move_home(&mut state.cursor),
        egui::Key::End => state.session.move_end(&mut state.cursor),
        _ => {}
    }
    if shift
        && let Some(anchor) = &state.anchor
        && !anchor.same_container(&state.cursor)
    {
        state.cursor = prev_cursor;
    }
    state.pending_scroll_to_caret = true;
    state.note_caret_moved(now);
}

impl WordApp {
    /// Whether the active document is currently edited in native `rhwp` mode.
    pub(crate) fn is_hwp_mode(&self) -> bool {
        self.has_document() && self.hwp_sessions.contains_key(&self.session.document_id())
    }

    /// Whether the active native HWP document has unsaved edits.
    pub(crate) fn is_hwp_dirty(&self) -> bool {
        self.hwp_sessions.get(&self.session.document_id()).is_some_and(HwpEditorState::is_dirty)
    }

    /// Page count of the active native HWP document, if in HWP mode.
    pub(crate) fn hwp_page_total(&self) -> Option<usize> {
        self.is_hwp_mode().then(|| self.hwp_sessions.get(&self.session.document_id()).map(|s| s.session.page_count() as usize)).flatten()
    }

    /// `(current_page_1based, total_pages)` for the status bar while in HWP mode.
    pub(crate) fn hwp_page_status(&self) -> Option<(usize, usize)> {
        if !self.is_hwp_mode() {
            return None;
        }
        let s = self.hwp_sessions.get(&self.session.document_id())?;
        let total = s.session.page_count() as usize;
        let cur = (s.current_page as usize + 1).min(total.max(1));
        Some((cur, total))
    }

    /// Create a new blank native HWP document and close the Backstage file page.
    pub(crate) fn new_hwp_document(&mut self) {
        let res = self.run("file.new", json!({"template": "blank"}));
        let Ok(val) = res else {
            return;
        };
        if val.get("pending").is_some() {
            return;
        }
        let doc_id = self.session.document_id();
        match HwpSession::new_blank(HwpFormat::Hwp) {
            Ok(hwp_session) => {
                self.hwp_sessions.insert(doc_id, HwpEditorState::new(hwp_session));
                self.session.dirty = false;
                self.session.path = None;
                self.ui.backstage = false;
            }
            Err(e) => self.status(e.to_string()),
        }
    }

    /// Attach or detach `HwpEditorState` immediately after `file.open` succeeds.
    pub(crate) fn attach_hwp_session_after_open(&mut self, params: &Value) {
        let doc_id = self.session.document_id();
        let Some(path) = params.get("path").and_then(Value::as_str).map(Path::new) else {
            return;
        };
        if !is_hwp_path(path) {
            self.hwp_sessions.remove(&doc_id);
            return;
        }
        let bytes = match params.get("data").and_then(Value::as_str) {
            Some(b64) => match wordcraft_engine::cmd::insert::base64_decode(b64) {
                Some(b) => b,
                None => return,
            },
            None => match std::fs::read(path) {
                Ok(b) => b,
                Err(_) => return,
            },
        };
        let password = params.get("password").and_then(Value::as_str);
        let hint = HwpFormat::from_path(path);
        match HwpSession::open(&bytes, password, hint) {
            Ok(mut hwp_session) => {
                if let Some(parent) = path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    hwp_session.load_external_images_from(parent);
                }
                self.hwp_sessions.insert(doc_id, HwpEditorState::new(hwp_session));
                self.session.dirty = false;
            }
            Err(e) => {
                log::warn!("falling back to converted WordCraft view for {}: {e}", path.display());
                self.hwp_sessions.remove(&doc_id);
            }
        }
    }

    /// Command gate overrides for shortcuts & Quick Access Toolbar while in native HWP mode.
    pub(crate) fn hwp_command_gate(&self, id: &str) -> Option<(bool, Option<&'static str>)> {
        let doc_id = self.session.document_id();
        let state = self.has_document().then(|| self.hwp_sessions.get(&doc_id)).flatten()?;
        match id {
            "edit.undo" => Some((state.session.can_undo(), None)),
            "edit.redo" => Some((state.session.can_redo(), None)),
            "edit.cut" | "edit.copy" => Some((state.selection_cursors().is_some(), None)),
            "table.insertAbove" | "table.insertBelow" | "table.insertLeft" | "table.insertRight" => {
                Some((state.session.table_cell_info(&state.cursor).is_some(), None))
            }
            "table.deleteRow" => {
                let info = state.session.table_cell_info(&state.cursor);
                Some((info.is_some_and(|i| i.row_count > 1), info.is_some_and(|i| i.row_count <= 1).then_some("Cannot delete the last row")))
            }
            "table.deleteCol" => {
                let info = state.session.table_cell_info(&state.cursor);
                Some((info.is_some_and(|i| i.col_count > 1), info.is_some_and(|i| i.col_count <= 1).then_some("Cannot delete the last column")))
            }
            "file.save" | "file.saveAs" | "file.exportPdf" | "edit.paste" | "edit.pasteText" | "select.all" | "insert.picture" | "edit.find"
            | "edit.findReplace" | "edit.findNext" | "edit.findPrevious" | "edit.replace" | "edit.replaceAll" | "edit.advancedFind" | "edit.goto"
            | "format.bold" | "format.italic" | "format.underline" | "format.strike" | "para.alignLeft" | "para.alignCenter" | "para.alignRight"
            | "para.alignJustify" => Some((true, None)),
            _ => None,
        }
    }

    /// Initial query string for the Find & Replace dialog when in native HWP mode.
    pub(crate) fn hwp_find_initial_query(&self) -> String {
        let doc_id = self.session.document_id();
        let Some(state) = self.hwp_sessions.get(&doc_id) else {
            return String::new();
        };
        if let Some((s, e)) = state.selection_cursors()
            && s.same_paragraph(&e)
            && let Some(sel) = state.session.get_text_in_selection(&s, &e)
            && !sel.is_empty()
        {
            return sel;
        }
        state.last_find_query.clone()
    }

    /// Intercept commands in native HWP mode before they reach the WordCraft `Session`.
    pub(crate) fn hwp_intercept_command(&mut self, id: &str, params: &Value) -> Option<Result<Value, String>> {
        if !self.is_hwp_mode() {
            return None;
        }
        let doc_id = self.session.document_id();
        let res = match id {
            "file.save" | "file.saveAs" => self.hwp_save_command(doc_id, id == "file.saveAs", params),
            "file.exportPdf" => self.hwp_export_pdf_command(doc_id, params),
            "edit.undo" => self.hwp_undo_redo(doc_id, true),
            "edit.redo" => self.hwp_undo_redo(doc_id, false),
            "edit.cut" => self.hwp_cut_command(doc_id),
            "edit.copy" => self.hwp_copy_command(doc_id),
            "edit.paste" | "edit.pasteText" => self.hwp_paste_command(doc_id, params),
            "select.all" => self.hwp_select_all_command(doc_id),
            "insert.picture" => self.hwp_insert_picture_command(doc_id, params),
            "table.insertAbove" => self.hwp_table_command(doc_id, HwpTableOp::InsertRow(false)),
            "table.insertBelow" => self.hwp_table_command(doc_id, HwpTableOp::InsertRow(true)),
            "table.insertLeft" => self.hwp_table_command(doc_id, HwpTableOp::InsertCol(false)),
            "table.insertRight" => self.hwp_table_command(doc_id, HwpTableOp::InsertCol(true)),
            "table.deleteRow" => self.hwp_table_command(doc_id, HwpTableOp::DeleteRow),
            "table.deleteCol" => self.hwp_table_command(doc_id, HwpTableOp::DeleteCol),
            "edit.find" => self.hwp_find_command(doc_id, params),
            "edit.findReplace" => self.hwp_open_find_dialog(params),
            "edit.findNext" => self.hwp_find_step_command(doc_id, params, true),
            "edit.findPrevious" => self.hwp_find_step_command(doc_id, params, false),
            "edit.replace" => self.hwp_replace_command(doc_id, params),
            "edit.replaceAll" => self.hwp_replace_all_command(doc_id, params),
            "edit.advancedFind" => self.hwp_advanced_find_command(params),
            "edit.goto" => self.hwp_goto_command(doc_id, params),
            "format.bold" => self.hwp_shortcut_char_format(doc_id, CharFormatOp::ToggleBold),
            "format.italic" => self.hwp_shortcut_char_format(doc_id, CharFormatOp::ToggleItalic),
            "format.underline" => self.hwp_shortcut_char_format(doc_id, CharFormatOp::ToggleUnderline),
            "format.strike" => self.hwp_shortcut_char_format(doc_id, CharFormatOp::ToggleStrike),
            "para.alignLeft" => self.hwp_shortcut_align(doc_id, "left"),
            "para.alignCenter" => self.hwp_shortcut_align(doc_id, "center"),
            "para.alignRight" => self.hwp_shortcut_align(doc_id, "right"),
            "para.alignJustify" => self.hwp_shortcut_align(doc_id, "justify"),
            _ => return None,
        };
        match &res {
            Ok(v) => self.note_file_on_disk(id, params, v),
            Err(e) => self.status(e.clone()),
        }
        Some(res)
    }

    /// Attach or detach `HwpEditorState` when `file.open` opens a document fresh (never on
    /// `alreadyOpen: true` or bare picker requests).
    pub(crate) fn maybe_attach_hwp_after_command(&mut self, id: &str, params: &Value, result: Option<&Value>) {
        let Some(v) = result else {
            return;
        };
        if id == "file.open" {
            if v.get("alreadyOpen").and_then(Value::as_bool) == Some(true) || params.get("path").and_then(Value::as_str).is_none() {
                return;
            }
            self.attach_hwp_session_after_open(params);
            return;
        }
        if matches!(id, "file.save" | "file.saveAs")
            && params.get("copy").and_then(Value::as_bool) != Some(true)
            && v.get("saved").and_then(Value::as_bool) == Some(true)
            && !self.is_hwp_mode()
            && let Some(path) = v.get("path").and_then(Value::as_str).or_else(|| params.get("path").and_then(Value::as_str))
            && hanwordcraft_hwp::is_hwp_path(std::path::Path::new(path))
        {
            self.attach_hwp_session_after_open(&json!({"path": path}));
        }
    }

    fn hwp_undo_redo(&mut self, doc_id: u64, undo: bool) -> Result<Value, String> {
        let now = self.ctx.as_ref().map_or(0.0, |c| c.input(|i| i.time));
        let Some(state) = self.hwp_sessions.get_mut(&doc_id) else {
            return Ok(json!({"changed": false}));
        };
        state.flush_deferred_if_needed(now);
        let changed = if undo { state.session.undo(&mut state.cursor) } else { state.session.redo(&mut state.cursor) };
        if changed {
            let hint = state.session.take_last_edit_hint();
            state.record_edit_hint(hint, now);
            state.clear_selection();
            self.session.dirty = state.session.is_dirty();
        }
        Ok(json!({"changed": changed}))
    }

    fn hwp_copy_command(&mut self, doc_id: u64) -> Result<Value, String> {
        let text = self
            .hwp_sessions
            .get(&doc_id)
            .and_then(|state| state.selection_cursors().and_then(|(s, e)| state.session.get_text_in_selection(&s, &e)))
            .unwrap_or_default();
        let val = json!({"text": text});
        if !text.is_empty()
            && let Some(ctx) = self.ctx.clone()
        {
            crate::system_clipboard::put_result(self, &ctx, &val);
        }
        Ok(val)
    }

    fn hwp_cut_command(&mut self, doc_id: u64) -> Result<Value, String> {
        let now = self.ctx.as_ref().map_or(0.0, |c| c.input(|i| i.time));
        let Some(state) = self.hwp_sessions.get_mut(&doc_id) else {
            return Ok(json!({"text": ""}));
        };
        let Some((s, e)) = state.selection_cursors() else {
            return Ok(json!({"text": ""}));
        };
        let text = state.session.get_text_in_selection(&s, &e).unwrap_or_default();
        state.session.break_undo_group();
        let _ = delete_selection_if_any(state, now)?;
        self.session.dirty = state.session.is_dirty();
        let val = json!({"text": text});
        if let Some(ctx) = self.ctx.clone() {
            if !text.is_empty() {
                crate::system_clipboard::put_result(self, &ctx, &val);
            }
            ctx.request_repaint();
        }
        Ok(val)
    }

    fn hwp_select_all_command(&mut self, doc_id: u64) -> Result<Value, String> {
        let Some(state) = self.hwp_sessions.get_mut(&doc_id) else {
            return Ok(json!({"selected": false}));
        };
        state.clear_picture_selection();
        let Some((start, end)) = state.session.select_all_range(&state.cursor) else {
            state.clear_selection();
            return Ok(json!({"selected": false}));
        };
        state.anchor = Some(start);
        state.cursor = end;
        if let Some(ctx) = &self.ctx {
            ctx.request_repaint();
        }
        Ok(json!({"selected": true}))
    }

    fn hwp_table_command(&mut self, doc_id: u64, op: HwpTableOp) -> Result<Value, String> {
        let now = self.ctx.as_ref().map_or(0.0, |c| c.input(|i| i.time));
        let Some(state) = self.hwp_sessions.get_mut(&doc_id) else {
            return Err("No active HWP document".into());
        };
        state.flush_deferred_if_needed(now);
        let res = match op {
            HwpTableOp::InsertRow(below) => state.session.insert_table_row(&mut state.cursor, below),
            HwpTableOp::InsertCol(right) => state.session.insert_table_column(&mut state.cursor, right),
            HwpTableOp::DeleteRow => state.session.delete_table_row(&mut state.cursor),
            HwpTableOp::DeleteCol => state.session.delete_table_column(&mut state.cursor),
        };
        res.map_err(|e| e.to_string())?;
        let hint = state.session.take_last_edit_hint();
        state.record_edit_hint(hint, now);
        state.clear_selection();
        state.clear_picture_selection();
        state.note_caret_moved(now);
        self.session.dirty = state.session.is_dirty();
        if let Some(ctx) = &self.ctx {
            ctx.request_repaint();
        }
        Ok(json!({"ok": true}))
    }

    fn hwp_insert_picture_command(&mut self, doc_id: u64, params: &Value) -> Result<Value, String> {
        let path_param = params.get("path").and_then(Value::as_str);
        let data_param = params.get("data").and_then(Value::as_str);
        if path_param.is_none() && data_param.is_none() {
            self.pick_picture();
            return Ok(json!({"pending": "picture"}));
        }
        let (bytes, ext, desc) = if let Some(path_str) = path_param {
            let path = Path::new(path_str);
            let bytes = std::fs::read(path).map_err(|e| format!("Failed to read image: {e}"))?;
            let ext = path
                .extension()
                .and_then(std::ffi::OsStr::to_str)
                .map(str::to_ascii_lowercase)
                .or_else(|| sniff_image_extension(&bytes).map(str::to_string))
                .unwrap_or_default();
            let desc = path.file_stem().and_then(std::ffi::OsStr::to_str).unwrap_or("").to_string();
            (bytes, ext, desc)
        } else {
            let b64 = data_param.unwrap_or("");
            let bytes = wordcraft_engine::cmd::insert::base64_decode(b64).ok_or_else(|| "Invalid base64 image data".to_string())?;
            let ext = sniff_image_extension(&bytes).unwrap_or("").to_string();
            (bytes, ext, String::new())
        };
        let now = self.ctx.as_ref().map_or(0.0, |c| c.input(|i| i.time));
        let Some(state) = self.hwp_sessions.get_mut(&doc_id) else {
            return Err("No active HWP document".into());
        };
        let _ = delete_selection_if_any(state, now)?;
        let (w_hu, h_hu) = state.session.insert_picture(&mut state.cursor, &bytes, &ext, &desc).map_err(|e| e.to_string())?;
        let hint = state.session.take_last_edit_hint();
        state.record_edit_hint(hint, now);
        state.note_caret_moved(now);
        self.session.dirty = state.session.is_dirty();
        if let Some(ctx) = self.ctx.clone() {
            refocus_hwp_canvas(self, doc_id, &ctx);
            ctx.request_repaint();
        }
        Ok(json!({"inserted": true, "widthHu": w_hu, "heightHu": h_hu}))
    }

    fn hwp_open_find_dialog(&mut self, params: &Value) -> Result<Value, String> {
        let tab = match params.get("tab").and_then(Value::as_str).unwrap_or("replace") {
            t @ ("find" | "replace" | "goto") => t,
            other => return Err(format!("`tab` is find, replace or goto, not `{other}`")),
        };
        let _ = crate::dialogs::open(self, tab, &json!({}));
        Ok(json!({"open": tab}))
    }

    fn hwp_find_command(&mut self, doc_id: u64, params: &Value) -> Result<Value, String> {
        if params.get("text").and_then(Value::as_str).is_none_or(str::is_empty) {
            return self.hwp_open_find_dialog(&json!({"tab": "find"}));
        }
        self.hwp_find_step_command(doc_id, params, true)
    }

    fn hwp_find_step_command(&mut self, doc_id: u64, params: &Value, forward: bool) -> Result<Value, String> {
        check_hwp_find_options(params)?;
        let now = self.ctx.as_ref().map_or(0.0, |c| c.input(|i| i.time));
        let Some(state) = self.hwp_sessions.get_mut(&doc_id) else {
            return Err("No active HWP document".into());
        };
        let query =
            params.get("text").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string).unwrap_or_else(|| state.last_find_query.clone());
        if query.is_empty() {
            return Err(tl!("Type text to find.").to_string());
        }
        let case_sensitive = params.get("matchCase").and_then(Value::as_bool).unwrap_or(state.last_find_case_sensitive);
        state.last_find_query = query.clone();
        state.last_find_case_sensitive = case_sensitive;

        let from = match (forward, state.selection_cursors()) {
            (true, Some((_, sel_end))) => sel_end,
            (false, Some((sel_start, _))) => sel_start,
            _ => state.cursor.clone(),
        };
        state.flush_deferred_if_needed(now);
        let Some(hit) = state.session.find_text(&from, &query, forward, case_sensitive).map_err(|e| e.to_string())? else {
            return Err(tl!("No matches found.").to_string());
        };
        state.anchor = Some(hit.start);
        state.cursor = hit.end;
        state.clear_picture_selection();
        state.pending_scroll_to_caret = true;
        state.note_caret_moved(now);
        if let Some(ctx) = &self.ctx {
            ctx.request_repaint();
        }
        Ok(json!({"index": hit.match_index, "count": hit.total_matches, "wrapped": hit.wrapped}))
    }

    fn hwp_replace_command(&mut self, doc_id: u64, params: &Value) -> Result<Value, String> {
        check_hwp_find_options(params)?;
        let now = self.ctx.as_ref().map_or(0.0, |c| c.input(|i| i.time));
        let query = params.get("text").and_then(Value::as_str).unwrap_or("");
        if query.is_empty() {
            return Err(tl!("Type text to find.").to_string());
        }
        let replacement = params.get("with").and_then(Value::as_str).unwrap_or("");
        let case_sensitive = params.get("matchCase").and_then(Value::as_bool).unwrap_or(false);
        let Some(state) = self.hwp_sessions.get_mut(&doc_id) else {
            return Err("No active HWP document".into());
        };
        state.last_find_query = query.to_string();
        state.last_find_case_sensitive = case_sensitive;

        let mut replaced = 0usize;
        let next_from = if let Some((s, e)) = state.selection_cursors()
            && s.same_paragraph(&e)
            && let Some(sel_text) = state.session.get_text_in_selection(&s, &e)
            && text_matches_query(&sel_text, query, case_sensitive)
        {
            let after = state.session.replace_selection_match(&mut state.cursor, &s, &e, replacement).map_err(|err| err.to_string())?;
            let hint = state.session.take_last_edit_hint();
            state.record_edit_hint(hint, now);
            state.clear_selection();
            replaced = 1;
            self.session.dirty = state.session.is_dirty();
            after
        } else {
            state.cursor.clone()
        };

        let next_match = state.session.find_text(&next_from, query, true, case_sensitive).map_err(|err| err.to_string())?;
        let (remaining, selected) = if let Some(hit) = next_match {
            let sel = json!({"start": hit.start.char_offset, "end": hit.end.char_offset});
            state.anchor = Some(hit.start);
            state.cursor = hit.end;
            state.clear_picture_selection();
            state.pending_scroll_to_caret = true;
            state.note_caret_moved(now);
            (hit.total_matches, sel)
        } else {
            (0, Value::Null)
        };
        if let Some(ctx) = &self.ctx {
            ctx.request_repaint();
        }
        Ok(json!({"replaced": replaced, "remaining": remaining, "selected": selected}))
    }

    fn hwp_replace_all_command(&mut self, doc_id: u64, params: &Value) -> Result<Value, String> {
        check_hwp_find_options(params)?;
        let now = self.ctx.as_ref().map_or(0.0, |c| c.input(|i| i.time));
        let query = params.get("text").and_then(Value::as_str).unwrap_or("");
        if query.is_empty() {
            return Err(tl!("Type text to find.").to_string());
        }
        let replacement = params.get("with").and_then(Value::as_str).unwrap_or("");
        let case_sensitive = params.get("matchCase").and_then(Value::as_bool).unwrap_or(false);
        let Some(state) = self.hwp_sessions.get_mut(&doc_id) else {
            return Err("No active HWP document".into());
        };
        state.last_find_query = query.to_string();
        state.last_find_case_sensitive = case_sensitive;
        let count = state.session.replace_all_text(&mut state.cursor, query, replacement, case_sensitive).map_err(|err| err.to_string())?;
        let hint = state.session.take_last_edit_hint();
        state.record_edit_hint(hint, now);
        state.clear_selection();
        state.clear_picture_selection();
        if count > 0 {
            self.session.dirty = state.session.is_dirty();
        }
        if let Some(ctx) = &self.ctx {
            ctx.request_repaint();
        }
        Ok(json!({"replaced": count}))
    }

    fn hwp_advanced_find_command(&mut self, params: &Value) -> Result<Value, String> {
        if params.get("highlight").and_then(Value::as_bool) == Some(true) {
            return Err(tl!("Highlight All is not supported in HWP native mode.").to_string());
        }
        Ok(json!({"count": 0}))
    }

    fn hwp_goto_command(&mut self, doc_id: u64, params: &Value) -> Result<Value, String> {
        let page_abs = params.get("page").and_then(Value::as_i64);
        let page_by = params.get("pageBy").and_then(Value::as_i64);
        if page_abs.is_none() && page_by.is_none() {
            return self.hwp_open_find_dialog(&json!({"tab": "goto"}));
        }
        let now = self.ctx.as_ref().map_or(0.0, |c| c.input(|i| i.time));
        let Some(state) = self.hwp_sessions.get_mut(&doc_id) else {
            return Err("No active HWP document".into());
        };
        let total = i64::from(state.session.page_count().max(1));
        let target = if let Some(p) = page_abs {
            (p - 1).clamp(0, total - 1) as u32
        } else {
            (i64::from(state.current_page) + page_by.unwrap_or(0)).clamp(0, total - 1) as u32
        };
        state.flush_deferred_if_needed(now);
        state.current_page = target;
        state.clear_selection();
        state.clear_picture_selection();
        if let Some((hit, _)) = state.session.hit_test(target, 40.0, 40.0) {
            state.cursor = hit;
        }
        state.pending_scroll_to_caret = true;
        state.note_caret_moved(now);
        if let Some(ctx) = &self.ctx {
            ctx.request_repaint();
        }
        Ok(json!({"page": target + 1}))
    }

    fn hwp_paste_command(&mut self, doc_id: u64, params: &Value) -> Result<Value, String> {
        let now = self.ctx.as_ref().map_or(0.0, |c| c.input(|i| i.time));
        let text = params.get("text").and_then(Value::as_str).unwrap_or("");
        if text.is_empty() {
            return Ok(json!({"pasted": false}));
        }
        let Some(state) = self.hwp_sessions.get_mut(&doc_id) else {
            return Ok(json!({"pasted": false}));
        };
        state.session.break_undo_group();
        let deleted = delete_selection_if_any(state, now)?;
        let res = state.session.insert_text(&mut state.cursor, text).map_err(|e| e.to_string());
        if res.is_ok() {
            let hint = state.session.take_last_edit_hint();
            state.record_edit_hint(hint, now);
        }
        if deleted || res.is_ok() {
            self.session.dirty = state.session.is_dirty();
        }
        res?;
        Ok(json!({"pasted": true}))
    }

    fn hwp_shortcut_char_format(&mut self, doc_id: u64, op: CharFormatOp) -> Result<Value, String> {
        let Some(ctx) = self.ctx.clone() else {
            return Ok(json!({"ok": false}));
        };
        apply_hwp_char_format_action(self, doc_id, op, &ctx);
        Ok(json!({"ok": true}))
    }

    fn hwp_shortcut_align(&mut self, doc_id: u64, align: &str) -> Result<Value, String> {
        let Some(ctx) = self.ctx.clone() else {
            return Ok(json!({"ok": false}));
        };
        apply_hwp_para_align(self, doc_id, align, &ctx);
        Ok(json!({"ok": true}))
    }

    /// Restore keyboard focus to the active native HWP canvas.
    pub(crate) fn refocus_active_hwp_canvas(&self, ctx: &egui::Context) {
        refocus_hwp_canvas(self, self.session.document_id(), ctx);
    }

    fn hwp_save_command(&mut self, doc_id: u64, force_dialog: bool, params: &Value) -> Result<Value, String> {
        let as_copy = params.get("copy").and_then(Value::as_bool) == Some(true);
        let explicit = params.get("path").and_then(Value::as_str).map(std::path::PathBuf::from);
        if as_copy && explicit.is_none() {
            return Err("`copy` needs a `path`: the copy has to go somewhere".into());
        }
        let target = if force_dialog && explicit.is_none() { None } else { explicit.or_else(|| self.session.path.clone()) };
        let Some(path) = target else {
            self.hwp_save_as_dialog();
            return Ok(json!({"pending": "saveAs"}));
        };
        if let Some(target_fmt) = HwpFormat::from_path(&path) {
            return self.write_hwp_to_path(doc_id, &path, target_fmt, as_copy);
        }
        let ext = path.extension().and_then(std::ffi::OsStr::to_str).unwrap_or("").to_ascii_lowercase();
        if ext == "pdf" {
            return self.write_hwp_pdf_to_path(doc_id, &path);
        }
        if as_copy {
            return self.write_hwp_converted_copy(doc_id, &path, params);
        }
        let ext_label = if ext.is_empty() { "unknown" } else { ext.as_str() };
        Err(crate::i18n::fmt(tl!("Native HWP mode saves only .hwp and .hwpx files (use Export for .{ext})."), &[("ext", ext_label)]))
    }

    fn write_hwp_to_path(&mut self, doc_id: u64, path: &Path, target_fmt: HwpFormat, as_copy: bool) -> Result<Value, String> {
        let now = self.ctx.as_ref().map_or(0.0, |c| c.input(|i| i.time));
        let bytes = {
            let Some(state) = self.hwp_sessions.get_mut(&doc_id) else {
                return Err("No active HWP document".into());
            };
            state.flush_deferred_if_needed(now);
            state.session.export_bytes(Some(target_fmt)).map_err(|e| e.to_string())?
        };
        safe_write_path(path, &bytes).map_err(|e| format!("Failed to save {e}"))?;
        if as_copy {
            self.status(crate::i18n::fmt(tl!("Exported {path}"), &[("path", &path.to_string_lossy())]));
            return Ok(json!({"exported": true, "copy": true, "path": path.to_string_lossy()}));
        }
        if let Some(state) = self.hwp_sessions.get_mut(&doc_id) {
            state.session.set_format(target_fmt);
            state.session.set_dirty(false);
            state.session.break_undo_group();
        }
        if doc_id == self.session.document_id() {
            self.session.dirty = false;
            self.session.path = Some(path.to_path_buf());
        } else {
            let path_buf = path.to_path_buf();
            let _ = self.session.with_document(doc_id, |s| {
                s.dirty = false;
                s.path = Some(path_buf);
            });
        }
        self.status(crate::i18n::fmt(tl!("Saved {path}"), &[("path", &path.to_string_lossy())]));
        Ok(json!({"saved": true, "path": path.to_string_lossy()}))
    }

    fn write_hwp_converted_copy(&mut self, doc_id: u64, path: &Path, params: &Value) -> Result<Value, String> {
        let now = self.ctx.as_ref().map_or(0.0, |c| c.input(|i| i.time));
        let doc = {
            let Some(state) = self.hwp_sessions.get_mut(&doc_id) else {
                return Err("No active HWP document".into());
            };
            state.flush_deferred_if_needed(now);
            state.session.to_wordcraft_doc().map_err(|e| e.to_string())?
        };
        let mut opts = wordcraft_engine::cmd::file::export_options(&self.session, params);
        if path.extension().and_then(std::ffi::OsStr::to_str).is_some_and(|e| e.eq_ignore_ascii_case("xml"))
            && params.get("format").and_then(Value::as_str) == Some(wordcraft_engine::cmd::file::FORMAT_WORD_2003)
        {
            opts.word2003 = true;
        }
        wordcraft_engine::io::save_path_with(path, &doc, None, &opts)?;
        self.status(crate::i18n::fmt(tl!("Exported {path}"), &[("path", &path.to_string_lossy())]));
        Ok(json!({"exported": true, "copy": true, "path": path.to_string_lossy()}))
    }

    fn hwp_export_pdf_command(&mut self, doc_id: u64, params: &Value) -> Result<Value, String> {
        let Some(path) = params.get("path").and_then(Value::as_str) else {
            self.hwp_export_pdf_dialog();
            return Ok(json!({"pending": "exportPdf"}));
        };
        self.write_hwp_pdf_to_path(doc_id, Path::new(path))
    }

    fn write_hwp_pdf_to_path(&mut self, doc_id: u64, path: &Path) -> Result<Value, String> {
        let now = self.ctx.as_ref().map_or(0.0, |c| c.input(|i| i.time));
        let pdf = {
            let Some(state) = self.hwp_sessions.get_mut(&doc_id) else {
                return Err("No active HWP document".into());
            };
            state.flush_deferred_if_needed(now);
            state.session.export_pdf().map_err(|e| e.to_string())?
        };
        safe_write_path(path, &pdf).map_err(|e| format!("Failed to export PDF {e}"))?;
        self.status(crate::i18n::fmt(tl!("Exported {path}"), &[("path", &path.to_string_lossy())]));
        Ok(json!({"exported": true, "path": path.to_string_lossy()}))
    }

    /// Build the Save As picker request for the active `.hwp`/`.hwpx` document, placing the
    /// document's own container format first.
    pub(crate) fn hwp_save_as_request(&self) -> PickRequest {
        let doc_id = self.session.document_id();
        let format = self.hwp_sessions.get(&doc_id).map_or(HwpFormat::Hwpx, |s| s.session.format());
        let ext = format.ext();
        let name = format!("{}.{ext}", self.title_stem());
        let mut req = PickRequest::save("document").file_name(name).suggested_extension(ext).save_as(true);
        req = match format {
            HwpFormat::Hwp => req.filter(tl!("HWP Document"), &["hwp"]).filter(tl!("HWPX Document"), &["hwpx"]),
            HwpFormat::Hwpx => req.filter(tl!("HWPX Document"), &["hwpx"]).filter(tl!("HWP Document"), &["hwp"]),
        };
        if let Some(dir) = self.session.path.as_deref().and_then(Path::parent)
            && !dir.as_os_str().is_empty()
        {
            req = req.directory(dir);
        }
        req
    }

    /// Open native Save As picker for the active `.hwp`/`.hwpx` document.
    pub(crate) fn hwp_save_as_dialog(&mut self) {
        let _ = self.save_as(crate::file_dialogs::AfterSave::Nothing);
    }

    /// Open Export PDF picker for the active `.hwp`/`.hwpx` document.
    pub(crate) fn hwp_export_pdf_dialog(&mut self) {
        let doc_id = self.session.document_id();
        let name = format!("{}.pdf", self.title_stem());
        let req = PickRequest::save("export").file_name(name).suggested_extension("pdf").filter(tl!("PDF"), &["pdf"]);
        let _ = self.ask_file(req, AfterPick::HwpExportPdf { document: doc_id });
    }

    /// Complete `AfterPick::HwpExportPdf`.
    pub(crate) fn finish_hwp_export_pdf(&mut self, document: u64, picked: Option<String>) -> Result<Value, String> {
        let Some(path) = picked else {
            return Ok(json!({"cancelled": true}));
        };
        let res = self.write_hwp_pdf_to_path(document, Path::new(&path));
        if let Err(e) = &res {
            self.status(e.clone());
        }
        res
    }
}

enum HwpTableOp {
    InsertRow(bool),
    InsertCol(bool),
    DeleteRow,
    DeleteCol,
}

fn check_hwp_find_options(params: &Value) -> Result<(), String> {
    for key in ["wholeWord", "regex", "wildcards", "matchPrefix", "matchSuffix", "ignorePunct", "ignoreSpace"] {
        if params.get(key).and_then(Value::as_bool) == Some(true) {
            return Err(tl!("This find option is not supported in HWP native mode (only Match Case is supported).").to_string());
        }
    }
    Ok(())
}

fn text_matches_query(text: &str, query: &str, case_sensitive: bool) -> bool {
    if case_sensitive { text == query } else { text.to_lowercase() == query.to_lowercase() }
}

fn safe_write_path(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let Some(path_str) = path.to_str() else {
        return Err(format!("Path contains invalid UTF-8: {}", path.display()));
    };
    wordcraft_engine::io::write_file(path_str, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!("hanwordcraft-hwp-{label}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
            std::fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn hwp_fixture_path(name: &str) -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../rhwp_original/saved").join(name)
    }

    fn open_hwp_app(name: &str) -> (WordApp, u64) {
        let path = hwp_fixture_path(name);
        let mut app = WordApp::new(wordcraft_engine::Session::new(wordcraft_doc::Document::new()), crate::Services::default());
        app.run("file.open", json!({"path": path.to_string_lossy()})).unwrap();
        assert!(app.is_hwp_mode(), "opening .hwp enters native HWP mode");
        let doc_id = app.session.document_id();
        (app, doc_id)
    }

    #[test]
    fn hwp_canvas_keeps_focus_and_accepts_text_and_ime_input() {
        let path = hwp_fixture_path("blank2010.hwp");
        let mut app = WordApp::new(wordcraft_engine::Session::new(wordcraft_doc::Document::new()), crate::Services::default());
        app.run("file.open", json!({"path": path.to_string_lossy()})).unwrap();
        assert!(app.is_hwp_mode(), "opening .hwp enters native HWP mode");

        let mut h = crate::test_harness::builder().with_size(egui::vec2(1280.0, 800.0)).build_ui_state(
            |ui, app: &mut WordApp| {
                let ctx = ui.ctx().clone();
                app.logic(&ctx);
                app.ui(ui);
            },
            app,
        );
        crate::test_harness::frames(&mut h, 3);

        let doc_id = h.state().session.document_id();
        assert!(h.state().hwp_sessions.get(&doc_id).is_some_and(|s| s.canvas_focused), "HWP canvas must retain keyboard focus across frames");

        // Type ASCII text and Korean IME composition + commit + Backspace.
        h.input_mut().events.push(egui::Event::Text("Hello ".into()));
        crate::test_harness::frames(&mut h, 1);
        h.input_mut().events.push(egui::Event::Ime(egui::ImeEvent::Preedit { text: "한".into(), active_range_chars: None }));
        crate::test_harness::frames(&mut h, 1);
        h.input_mut().events.push(egui::Event::Ime(egui::ImeEvent::Commit("한글".into())));
        crate::test_harness::frames(&mut h, 1);
        h.input_mut().events.push(egui::Event::Key {
            key: egui::Key::Backspace,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        crate::test_harness::frames(&mut h, 1);

        let state = h.state().hwp_sessions.get(&doc_id).unwrap();
        let text = state.session.get_text_in_current_para(&HwpCursor::default(), 0, 100).unwrap_or_default();
        assert_eq!(text, "Hello 한", "HWP canvas should edit text via Text, IME Commit, and Backspace");
        assert!(state.is_dirty(), "edited HWP session must be marked dirty");
    }

    #[test]
    fn hwp_save_replaces_existing_file_atomically_and_leaves_no_temp_files() {
        let (mut app, doc_id) = open_hwp_app("blank2010.hwp");
        {
            let state = app.hwp_sessions.get_mut(&doc_id).unwrap();
            state.session.insert_text(&mut state.cursor, "atomic-save").unwrap();
        }
        app.session.dirty = true;

        let dir = TempDir::new("atomic-save");
        let target = dir.0.join("target.hwp");
        let alias = dir.0.join("alias.hwp");
        let sentinel = b"original sentinel bytes";
        std::fs::write(&target, sentinel).unwrap();
        std::fs::hard_link(&target, &alias).unwrap();

        app.run("file.save", json!({"path": target.to_string_lossy()})).unwrap();
        assert!(!app.is_hwp_dirty(), "successful save clears dirty flag");
        assert_eq!(std::fs::read(&alias).unwrap(), sentinel, "hard-linked alias must preserve previous file contents");
        assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 2, "save must not leave temporary files behind");

        let saved_bytes = std::fs::read(&target).unwrap();
        let reopened = HwpSession::open(&saved_bytes, None, Some(HwpFormat::Hwp)).unwrap();
        let text = reopened.get_text_in_current_para(&HwpCursor::default(), 0, 64).unwrap_or_default();
        assert!(text.contains("atomic-save"), "reopened file should contain edited text, got {text:?}");
    }

    #[test]
    fn hwp_save_and_export_pdf_overwrite_cleanly_without_temp_files() {
        let (mut app, doc_id) = open_hwp_app("blank2010.hwp");
        {
            let state = app.hwp_sessions.get_mut(&doc_id).unwrap();
            state.session.insert_text(&mut state.cursor, "safe-save-roundtrip").unwrap();
        }
        app.session.dirty = true;

        let dir = TempDir::new("safe-save-roundtrip");
        let target = dir.0.join("target.hwp");
        std::fs::write(&target, b"original sentinel bytes").unwrap();

        app.run("file.save", json!({"path": target.to_string_lossy()})).unwrap();
        assert!(!app.is_hwp_dirty(), "successful save clears dirty flag");
        assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 1, "save must not leave temporary files behind");

        let saved_bytes = std::fs::read(&target).unwrap();
        let reopened = HwpSession::open(&saved_bytes, None, Some(HwpFormat::Hwp)).unwrap();
        let text = reopened.get_text_in_current_para(&HwpCursor::default(), 0, 64).unwrap_or_default();
        assert!(text.contains("safe-save-roundtrip"), "reopened file should contain edited text, got {text:?}");

        let pdf_path = dir.0.join("out.pdf");
        app.run("file.exportPdf", json!({"path": pdf_path.to_string_lossy()})).unwrap();
        let pdf_bytes = std::fs::read(&pdf_path).unwrap();
        assert!(pdf_bytes.starts_with(b"%PDF-"), "exported PDF must have PDF header");
        assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 2, "PDF export must not leave temporary files behind");
    }

    #[test]
    fn hwp_save_failure_preserves_existing_file_and_dirty_state() {
        let (mut app, doc_id) = open_hwp_app("blank2010.hwp");
        {
            let state = app.hwp_sessions.get_mut(&doc_id).unwrap();
            state.session.insert_text(&mut state.cursor, "unsaved").unwrap();
        }
        app.session.dirty = true;
        let orig_path = app.session.path.clone();

        let dir = TempDir::new("save-fail");
        let missing = dir.0.join("does-not-exist").join("out.hwp");
        let res = app.run("file.saveAs", json!({"path": missing.to_string_lossy()}));
        assert!(res.is_err(), "saving into non-existent directory must fail");
        assert!(app.is_hwp_dirty(), "failed save must keep dirty flag set");
        assert_eq!(app.session.path, orig_path, "failed save must not change document path");
    }

    #[test]
    fn delete_selection_if_any_failure_preserves_selection_and_cursor() {
        let (mut app, doc_id) = open_hwp_app("blank2010.hwp");
        {
            let state = app.hwp_sessions.get_mut(&doc_id).unwrap();
            state.cursor = HwpCursor { section_idx: 999, para_idx: 0, char_offset: 3, cell: None };
            state.anchor = Some(HwpCursor { section_idx: 999, para_idx: 0, char_offset: 0, cell: None });

            assert!(delete_selection_if_any(state, 0.0).is_err());
            assert_eq!(state.selected_range(), Some((0, 3)), "selection must remain intact on delete error");
            assert_eq!(state.cursor.char_offset, 3, "cursor must remain intact on delete error");

            let mut mutated = false;
            assert!(apply_ime_event(state, egui::ImeEvent::Commit("X".into()), 0.0, &mut mutated).is_err());
            assert!(!mutated);
            assert_eq!(state.selected_range(), Some((0, 3)));

            assert!(apply_key_event(state, egui::Key::Enter, false, 0.0, &mut mutated).is_err());
            assert!(!mutated);
            assert_eq!(state.selected_range(), Some((0, 3)));
        }

        assert!(app.hwp_paste_command(doc_id, &json!({"text": "X"})).is_err());
        assert_eq!(app.hwp_sessions.get(&doc_id).unwrap().selected_range(), Some((0, 3)));

        // Valid selection replacement still succeeds and clears selection.
        {
            let state = app.hwp_sessions.get_mut(&doc_id).unwrap();
            state.cursor = HwpCursor::default();
            state.anchor = None;
            state.session.insert_text(&mut state.cursor, "abcdef").unwrap();
            state.anchor = Some(HwpCursor { section_idx: 0, para_idx: 0, char_offset: 1, cell: None });
            state.cursor = HwpCursor { section_idx: 0, para_idx: 0, char_offset: 4, cell: None };
        }
        assert!(app.hwp_paste_command(doc_id, &json!({"text": "Z"})).is_ok());
        let state = app.hwp_sessions.get(&doc_id).unwrap();
        assert_eq!(state.selected_range(), None);
        assert_eq!(state.session.get_text_in_current_para(&HwpCursor::default(), 0, 32).unwrap_or_default(), "aZef");
    }

    #[test]
    fn hwp_page_cache_reuses_unchanged_svg_and_rasterizes_async() {
        let bytes = std::fs::read(hwp_fixture_path("blank2010.hwp")).unwrap();
        let session = HwpSession::open(&bytes, None, Some(HwpFormat::Hwp)).unwrap();
        let mut state = HwpEditorState::new(session);
        let ctx = egui::Context::default();
        let rev1 = state.session.revision();

        // First request queues background rasterization without blocking.
        let _ = state.ensure_page_texture(&ctx, 0, 1.0, 100, 1.0);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !state.page_textures.contains_key(&0) && std::time::Instant::now() < deadline {
            state.poll_raster_results(&ctx);
            if !state.page_textures.contains_key(&0) {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        let initial = state.page_textures.get(&0).expect("async raster worker should populate page 0 texture");
        assert_eq!(initial.revision, rev1);
        assert!(state.in_flight.is_empty());

        // Repeat request at the same revision/scale hits cached texture without queuing a worker job.
        assert!(state.ensure_page_texture(&ctx, 0, 1.0, 100, 2.0).is_some());
        assert_eq!(state.page_textures.get(&0).unwrap().revision, rev1);
        assert!(state.in_flight.is_empty(), "unchanged revision must reuse texture without queuing raster job");

        // Editing text advances revision: stale texture is kept immediately while new revision rasterizes asynchronously.
        let mut cur = HwpCursor::default();
        state.session.insert_text(&mut cur, "changed").unwrap();
        let rev_edited = state.session.revision();
        assert!(state.ensure_page_texture(&ctx, 0, 1.0, 100, 3.0).is_some(), "stale texture remains visible while re-rendering");
        assert_eq!(state.in_flight.get(&0).copied(), Some((rev_edited, 100)));

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while state.page_textures.get(&0).is_some_and(|e| e.revision != rev_edited) && std::time::Instant::now() < deadline {
            state.poll_raster_results(&ctx);
            if state.page_textures.get(&0).is_some_and(|e| e.revision != rev_edited) {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        assert_eq!(state.page_textures.get(&0).unwrap().revision, rev_edited);
        assert!(state.in_flight.is_empty());
    }

    #[test]
    fn page_raster_worker_drop_cancels_pending_and_joins_thread() {
        let bytes = std::fs::read(hwp_fixture_path("blank2010.hwp")).unwrap();
        let session = HwpSession::open(&bytes, None, Some(HwpFormat::Hwp)).unwrap();
        let tree = session.build_page_layer_tree(0).unwrap();

        let mut q = RasterQueue::default();
        q.enqueue(RasterJob { page_index: 0, scale: 1.0, scale_key: 100, revision: 1, kind: RasterJobKind::FullPage, tree: Arc::clone(&tree) });
        q.enqueue(RasterJob {
            page_index: 0,
            scale: 1.0,
            scale_key: 100,
            revision: 2,
            kind: RasterJobKind::PartialBand { y_min: 0.0, y_max: 60.0 },
            tree: Arc::clone(&tree),
        });
        assert_eq!(q.pending.len(), 1, "pending FullPage job must not be downgraded to PartialBand");
        assert_eq!(q.pending[0].revision, 1);

        let worker = PageRasterWorker::spawn(egui::Context::default(), session.embedded_font_data()).unwrap();
        let shared = Arc::clone(&worker.shared);
        worker.submit(RasterJob { page_index: 0, scale: 1.0, scale_key: 100, revision: 1, kind: RasterJobKind::FullPage, tree });
        drop(worker);

        assert_eq!(Arc::strong_count(&shared), 1, "worker thread must exit and be joined before Drop returns");
        let queue = shared.0.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(queue.shutdown);
        assert!(queue.pending.is_empty());
    }

    #[test]
    fn adjacent_page_refresh_is_debounced_while_typing_on_active_page() {
        let bytes = std::fs::read(hwp_fixture_path("111exam_social.hwp")).unwrap();
        let session = HwpSession::open(&bytes, None, Some(HwpFormat::Hwp)).unwrap();
        assert!(session.page_count() >= 2, "fixture must have at least 2 pages");
        let mut state = HwpEditorState::new(session);
        let ctx = egui::Context::default();
        let rev0 = state.session.revision();

        let _ = state.ensure_page_texture(&ctx, 0, 1.0, 100, 1.0);
        let _ = state.ensure_page_texture(&ctx, 1, 1.0, 100, 1.0);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while (!state.page_textures.contains_key(&0) || !state.page_textures.contains_key(&1)) && std::time::Instant::now() < deadline {
            state.poll_raster_results(&ctx);
            if !state.page_textures.contains_key(&0) || !state.page_textures.contains_key(&1) {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        assert!(state.page_textures.contains_key(&0) && state.page_textures.contains_key(&1));

        state.current_page = 0;
        let mut cur = HwpCursor::default();
        state.session.insert_text(&mut cur, "a").unwrap();
        let edited_rev = state.session.revision();
        state.invalidate_cache_if_needed(10.0);

        // Within debounce window: adjacent page returns cached texture without generating SVG or queuing work.
        assert!(state.ensure_page_texture(&ctx, 1, 1.0, 100, 10.05).is_some());
        assert_eq!(state.page_textures.get(&1).unwrap().revision, rev0);
        assert!(!state.in_flight.contains_key(&1));

        // After debounce window: adjacent page is refreshed (either reused via SVG hash or queued).
        assert!(state.ensure_page_texture(&ctx, 1, 1.0, 100, 10.30).is_some());
        let refreshed = state.page_textures.get(&1).is_some_and(|e| e.revision == edited_rev) || state.in_flight.contains_key(&1);
        assert!(refreshed, "adjacent page should refresh once debounce window elapses");
    }

    #[test]
    fn toolbar_props_cache_reuses_and_invalidates_on_edit() {
        let bytes = std::fs::read(hwp_fixture_path("blank2010.hwp")).unwrap();
        let session = HwpSession::open(&bytes, None, Some(HwpFormat::Hwp)).unwrap();
        let mut state = HwpEditorState::new(session);
        state.session.insert_text(&mut state.cursor, "style").unwrap();

        let before = state.char_props_cached();
        let _ = state.para_props_cached();
        assert!(state.cached_char_props.is_some());
        assert!(state.cached_para_props.is_some());

        state.session.apply_char_format(&state.cursor, Some((0, 5)), &json!({"bold": !before.bold})).unwrap();
        state.invalidate_cache_if_needed(1.0);
        assert!(state.cached_char_props.is_none());
        assert!(state.cached_para_props.is_none());

        let after = state.char_props_cached();
        assert_eq!(after.bold, !before.bold);
    }

    #[test]
    fn hwp_cut_and_copy_commands_respect_selection_and_update_document() {
        let (mut app, doc_id) = open_hwp_app("blank2010.hwp");
        {
            let state = app.hwp_sessions.get_mut(&doc_id).unwrap();
            state.session.insert_text(&mut state.cursor, "hello world").unwrap();
        }
        assert_eq!(app.hwp_command_gate("edit.cut"), Some((false, None)));
        assert_eq!(app.hwp_command_gate("edit.copy"), Some((false, None)));

        {
            let state = app.hwp_sessions.get_mut(&doc_id).unwrap();
            state.anchor = Some(HwpCursor { section_idx: 0, para_idx: 0, char_offset: 0, cell: None });
            state.cursor = HwpCursor { section_idx: 0, para_idx: 0, char_offset: 5, cell: None };
        }
        assert_eq!(app.hwp_command_gate("edit.cut"), Some((true, None)));
        assert_eq!(app.hwp_command_gate("edit.copy"), Some((true, None)));

        let copied = app.run("edit.copy", json!({})).unwrap();
        assert_eq!(copied.get("text").and_then(Value::as_str), Some("hello"));
        assert_eq!(
            app.hwp_sessions.get(&doc_id).unwrap().session.get_text_in_current_para(&HwpCursor::default(), 0, 32).unwrap_or_default(),
            "hello world"
        );

        let cut = app.run("edit.cut", json!({})).unwrap();
        assert_eq!(cut.get("text").and_then(Value::as_str), Some("hello"));
        let state = app.hwp_sessions.get(&doc_id).unwrap();
        assert_eq!(state.selected_range(), None);
        assert_eq!(state.session.get_text_in_current_para(&HwpCursor::default(), 0, 32).unwrap_or_default(), " world");
        assert!(app.is_hwp_dirty());
    }

    #[test]
    fn hwp_context_menu_opens_and_renders_without_panicking() {
        let (mut app, doc_id) = open_hwp_app("blank2010.hwp");
        {
            let state = app.hwp_sessions.get_mut(&doc_id).unwrap();
            state.session.insert_text(&mut state.cursor, "hello").unwrap();
            assert!(!state.context_menu_open);
        }

        let mut h = crate::test_harness::builder().with_size(egui::vec2(1280.0, 800.0)).build_ui_state(
            |ui, app: &mut WordApp| {
                let ctx = ui.ctx().clone();
                app.logic(&ctx);
                app.ui(ui);
            },
            app,
        );
        crate::test_harness::frames(&mut h, 2);
        {
            let state = h.state_mut().hwp_sessions.get_mut(&doc_id).unwrap();
            state.context_menu_open = true;
            state.context_menu_at = Some(pos2(200.0, 200.0));
        }
        crate::test_harness::frames(&mut h, 2);
        assert!(h.state().hwp_sessions.get(&doc_id).is_some_and(|s| s.context_menu_open));
    }

    #[test]
    fn hwp_find_replace_rejects_unsupported_options_and_replaces_matches() {
        let (mut app, doc_id) = open_hwp_app("blank2010.hwp");
        {
            let state = app.hwp_sessions.get_mut(&doc_id).unwrap();
            state.session.insert_text(&mut state.cursor, "Alpha beta alpha").unwrap();
            state.cursor = HwpCursor::default();
        }
        assert!(app.run("edit.findNext", json!({"text": "alpha", "regex": true})).is_err(), "regex option must be rejected");
        assert!(app.run("edit.advancedFind", json!({"text": "alpha", "highlight": true})).is_err(), "highlight all must be rejected");

        let found = app.run("edit.findNext", json!({"text": "alpha", "matchCase": false})).unwrap();
        assert_eq!(found["count"], 2);
        assert_eq!(found["index"], 0);

        let replaced = app.run("edit.replace", json!({"text": "alpha", "with": "Gamma", "matchCase": false})).unwrap();
        assert_eq!(replaced["replaced"], 1);
        let all = app.run("edit.replaceAll", json!({"text": "alpha", "with": "Delta", "matchCase": false})).unwrap();
        assert_eq!(all["replaced"], 1);
        let text = app.hwp_sessions.get(&doc_id).unwrap().session.get_text_in_current_para(&HwpCursor::default(), 0, 64).unwrap_or_default();
        assert_eq!(text, "Gamma beta Delta");
    }

    #[test]
    fn hwp_select_all_and_picture_insert_commands_work() {
        let (mut app, doc_id) = open_hwp_app("blank2010.hwp");
        {
            let state = app.hwp_sessions.get_mut(&doc_id).unwrap();
            state.session.insert_text(&mut state.cursor, "Line 1").unwrap();
            state.session.split_paragraph(&mut state.cursor).unwrap();
            state.session.insert_text(&mut state.cursor, "Line 2").unwrap();
        }
        assert_eq!(app.run("select.all", json!({})).unwrap()["selected"], true);
        let copied = app.run("edit.copy", json!({})).unwrap();
        assert_eq!(copied["text"], "Line 1\nLine 2");

        let mut png = Vec::from([0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13, b'I', b'H', b'D', b'R']);
        png.extend_from_slice(&64u32.to_be_bytes());
        png.extend_from_slice(&32u32.to_be_bytes());
        png.extend_from_slice(&[8, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82]);
        let dir = TempDir::new("pic-insert");
        let pic_path = dir.0.join("sample.png");
        std::fs::write(&pic_path, &png).unwrap();

        let res = app.run("insert.picture", json!({"path": pic_path.to_string_lossy()})).unwrap();
        assert_eq!(res["inserted"], true);
        assert!(app.is_hwp_dirty());
    }

    #[test]
    fn hwp_table_commands_gate_and_mutate_table() {
        let (mut app, doc_id) = open_hwp_app("111exam_social.hwp");
        // Outside a table cell, table row/col commands are disabled.
        assert_eq!(app.hwp_command_gate("table.insertBelow"), Some((false, None)));

        let cell_cursor = {
            let state = app.hwp_sessions.get(&doc_id).unwrap();
            let mut found = None;
            'outer: for page in 0..state.session.page_count().min(3) {
                for y in (80..1040).step_by(32) {
                    for x in (60..740).step_by(40) {
                        if let Some((cur, _)) = state.session.hit_test(page, x as f32, y as f32)
                            && cur.cell.is_some()
                        {
                            found = Some(cur);
                            break 'outer;
                        }
                    }
                }
            }
            found.expect("111exam_social should contain a table cell")
        };

        let initial = {
            let state = app.hwp_sessions.get_mut(&doc_id).unwrap();
            state.cursor = cell_cursor;
            state.session.table_cell_info(&state.cursor).expect("cursor is in table")
        };
        assert_eq!(app.hwp_command_gate("table.insertBelow"), Some((true, None)));

        app.run("table.insertBelow", json!({})).unwrap();
        let after_ins = {
            let state = app.hwp_sessions.get(&doc_id).unwrap();
            state.session.table_cell_info(&state.cursor).unwrap()
        };
        assert_eq!(after_ins.row_count, initial.row_count + 1);
        assert!(app.is_hwp_dirty());

        app.run("table.deleteRow", json!({})).unwrap();
        let after_del = {
            let state = app.hwp_sessions.get(&doc_id).unwrap();
            state.session.table_cell_info(&state.cursor).unwrap()
        };
        assert_eq!(after_del.row_count, initial.row_count);
    }

    #[test]
    fn hwp_picture_click_selects_and_delete_key_removes_picture() {
        let (mut app, doc_id) = open_hwp_app("blank2010.hwp");
        let mut png = Vec::from([0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13, b'I', b'H', b'D', b'R']);
        png.extend_from_slice(&160u32.to_be_bytes());
        png.extend_from_slice(&80u32.to_be_bytes());
        png.extend_from_slice(&[8, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82]);
        let dir = TempDir::new("pic-select");
        let pic_path = dir.0.join("sample.png");
        std::fs::write(&pic_path, &png).unwrap();
        app.run("insert.picture", json!({"path": pic_path.to_string_lossy()})).unwrap();

        let pic_hit = {
            let state = app.hwp_sessions.get(&doc_id).unwrap();
            let mut found = None;
            'outer: for y in (40..1080).step_by(20) {
                for x in (40..760).step_by(20) {
                    if let Some(hit) = state.session.hit_test_picture(0, x as f32, y as f32) {
                        found = Some(hit);
                        break 'outer;
                    }
                }
            }
            found.expect("inserted picture must be hit-testable")
        };

        // Verify corner drag preview preserves aspect ratio by default and enforces minimum size.
        let preview = compute_drag_preview(&pic_hit, PictureHandle::Se, vec2(-80.0, -10.0), true);
        let orig_ratio = pic_hit.width / pic_hit.height;
        assert!((preview.width() / preview.height() - orig_ratio).abs() < 0.05, "corner drag keeps aspect ratio");
        let tiny = compute_drag_preview(&pic_hit, PictureHandle::Se, vec2(-500.0, -500.0), true);
        assert!(tiny.width() >= PIC_MIN_SIZE_PX && tiny.height() >= PIC_MIN_SIZE_PX, "min size clamped");

        {
            let state = app.hwp_sessions.get_mut(&doc_id).unwrap();
            let rev = state.session.revision();
            state.selected_picture = Some((rev, pic_hit.clone()));
            state.clear_selection();
        }

        let mut h = crate::test_harness::builder().with_size(egui::vec2(1280.0, 800.0)).build_ui_state(
            |ui, app: &mut WordApp| {
                let ctx = ui.ctx().clone();
                app.logic(&ctx);
                app.ui(ui);
            },
            app,
        );
        crate::test_harness::frames(&mut h, 2);
        assert!(
            h.state().hwp_sessions.get(&doc_id).is_some_and(|s| s.canvas_focused && s.selected_picture.is_some()),
            "picture selection persists across frames with canvas focus"
        );

        // Escape clears picture selection without deleting.
        h.input_mut().events.push(egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        crate::test_harness::frames(&mut h, 1);
        {
            let state = h.state_mut().hwp_sessions.get_mut(&doc_id).unwrap();
            assert!(state.selected_picture.is_none(), "Escape must clear picture selection");
            assert!(state.session.picture_bounds(&pic_hit.target, Some(0)).is_some(), "Escape must not delete picture");
            let rev = state.session.revision();
            state.selected_picture = Some((rev, pic_hit.clone()));
        }

        // Delete key removes the selected picture.
        h.input_mut().events.push(egui::Event::Key {
            key: egui::Key::Delete,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        crate::test_harness::frames(&mut h, 1);

        let state = h.state().hwp_sessions.get(&doc_id).unwrap();
        assert!(state.selected_picture.is_none(), "Delete must clear picture selection");
        assert!(state.session.picture_bounds(&pic_hit.target, Some(0)).is_none(), "Delete key must remove selected picture");
        assert!(state.is_dirty(), "deleting picture must mark HWP session dirty");
    }

    #[test]
    fn reopening_open_hwp_or_open_dialog_preserves_unsaved_edits() {
        let path = hwp_fixture_path("blank2010.hwp");
        let (mut app, doc_id) = open_hwp_app("blank2010.hwp");
        {
            let state = app.hwp_sessions.get_mut(&doc_id).unwrap();
            state.session.insert_text(&mut state.cursor, "keep-me").unwrap();
        }
        app.session.dirty = true;

        // Re-opening the same path returns alreadyOpen: true and must not reload or wipe edits.
        let reopen = app.run("file.open", json!({"path": path.to_string_lossy()})).unwrap();
        assert_eq!(reopen.get("alreadyOpen").and_then(Value::as_bool), Some(true));
        let state = app.hwp_sessions.get(&doc_id).unwrap();
        assert!(state.is_dirty(), "alreadyOpen must preserve dirty state");
        assert_eq!(state.session.get_text_in_current_para(&HwpCursor::default(), 0, 32).unwrap_or_default(), "keep-me");

        // Invoking file.open with empty params (picker request) must also preserve the live HWP session.
        let _ = app.run("file.open", json!({}));
        let state = app.hwp_sessions.get(&doc_id).unwrap();
        assert!(state.is_dirty(), "bare file.open must preserve dirty state");
        assert_eq!(state.session.get_text_in_current_para(&HwpCursor::default(), 0, 32).unwrap_or_default(), "keep-me");
    }

    fn open_hwp_app_with_held_files(name: &str) -> (WordApp, u64, Arc<craft::host::ScriptedFiles>) {
        let files = Arc::new(craft::host::ScriptedFiles::held());
        let host = craft::host::Host::builder(craft::host::AppInfo { id: "wordcraft-test", name: "HanWordCraft", version: "0" })
            .files(files.clone())
            .build();
        let path = hwp_fixture_path(name);
        let mut app =
            WordApp::new(wordcraft_engine::Session::new(wordcraft_doc::Document::new()), crate::Services::default()).with_host(Arc::new(host));
        app.run("file.open", json!({"path": path.to_string_lossy()})).unwrap();
        assert!(app.is_hwp_mode(), "opening .hwp enters native HWP mode");
        let doc_id = app.session.document_id();
        (app, doc_id, files)
    }

    #[test]
    fn untitled_hwp_save_as_uses_hwp_filters_completes_close_and_rejects_non_hwp_save() {
        let files = Arc::new(craft::host::ScriptedFiles::held());
        let host = craft::host::Host::builder(craft::host::AppInfo { id: "wordcraft-test", name: "HanWordCraft", version: "0" })
            .files(files.clone())
            .build();
        let mut app =
            WordApp::new(wordcraft_engine::Session::new(wordcraft_doc::Document::new()), crate::Services::default()).with_host(Arc::new(host));
        app.new_hwp_document();
        assert!(app.is_hwp_mode());
        let doc_id = app.session.document_id();
        {
            let state = app.hwp_sessions.get_mut(&doc_id).unwrap();
            state.session.insert_text(&mut state.cursor, "untitled-save").unwrap();
        }
        app.session.dirty = true;

        let dir = TempDir::new("untitled-hwp-save");
        let bad_docx = dir.0.join("wrong.docx");
        assert!(app.run("file.save", json!({"path": bad_docx.to_string_lossy()})).is_err(), "non-copy save to .docx must fail");
        assert!(!bad_docx.exists(), "rejected .docx save must not create a file");
        assert!(app.is_hwp_dirty());

        // Closing an untitled dirty HWP prompts Save Changes -> Save -> SaveAs(Closing) with HWP filters.
        let target_hwp = dir.0.join("saved-on-close.hwp");
        assert!(!app.close_requested());
        let save_res = app.run("ui.saveChanges", json!({"answer": "save"})).unwrap();
        assert_eq!(save_res.get("pending").and_then(Value::as_str), Some("saveAs"));
        let req = files.requests().last().cloned().expect("Save As request must be sent to host");
        assert_eq!(req.suggested_extension.as_deref(), Some("hwp"));
        assert!(req.file_name.as_deref().is_some_and(|n| n.ends_with(".hwp")));
        assert_eq!(req.filters.first().map(|f| f.extensions.as_slice()), Some(&["hwp".to_string()][..]));
        assert_eq!(req.filters.get(1).map(|f| f.extensions.as_slice()), Some(&["hwpx".to_string()][..]));

        files.answer(craft::host::Picked::Paths(vec![target_hwp.clone()]));
        let finished = app.poll_file_dialog().expect("pending dialog answer").unwrap();
        assert_eq!(finished.get("quit").and_then(Value::as_bool), Some(true));
        assert!(!app.is_hwp_dirty());
        assert!(app.quit_requested);

        let reopened = HwpSession::open(&std::fs::read(&target_hwp).unwrap(), None, Some(HwpFormat::Hwp)).unwrap();
        assert!(reopened.get_text_in_current_para(&HwpCursor::default(), 0, 64).unwrap_or_default().contains("untitled-save"));
    }

    #[test]
    fn hwp_export_copy_writes_pdf_docx_and_hwp_without_mutating_open_path_or_dirty() {
        let (mut app, doc_id) = open_hwp_app("blank2010.hwp");
        let orig_path = app.session.path.clone();
        {
            let state = app.hwp_sessions.get_mut(&doc_id).unwrap();
            state.session.insert_text(&mut state.cursor, "export-copy-text").unwrap();
        }
        app.session.dirty = true;

        let dir = TempDir::new("hwp-export-copy");
        let pdf_path = dir.0.join("copy.pdf");
        let docx_path = dir.0.join("copy.docx");
        let hwp_path = dir.0.join("copy.hwp");

        app.run("file.saveAs", json!({"path": pdf_path.to_string_lossy(), "copy": true})).unwrap();
        app.run("file.saveAs", json!({"path": docx_path.to_string_lossy(), "copy": true})).unwrap();
        app.run("file.saveAs", json!({"path": hwp_path.to_string_lossy(), "copy": true})).unwrap();

        assert!(std::fs::read(&pdf_path).unwrap().starts_with(b"%PDF-"), "PDF copy must start with %PDF-");
        let docx_bytes = std::fs::read(&docx_path).unwrap();
        let docx_doc = wordcraft_engine::io::open_bytes("copy.docx", &docx_bytes).expect("DOCX copy must be a valid Word package");
        assert!(docx_doc.plain_text(wordcraft_doc::StoryRef::Body).contains("export-copy-text"), "DOCX copy must include edited text");
        let hwp_reopened = HwpSession::open(&std::fs::read(&hwp_path).unwrap(), None, Some(HwpFormat::Hwp)).unwrap();
        assert!(hwp_reopened.get_text_in_current_para(&HwpCursor::default(), 0, 64).unwrap_or_default().contains("export-copy-text"));

        assert_eq!(app.session.path, orig_path, "export copy must not hijack open document path");
        assert!(app.is_hwp_dirty(), "export copy must leave HWP document dirty");
    }

    #[test]
    fn switching_to_standard_editor_marks_hwp_path_as_legacy_for_save_as() {
        let (mut app, doc_id, files) = open_hwp_app_with_held_files("blank2010.hwp");
        assert!(!app.legacy_word_path(), "native HWP mode saves .hwp directly");

        switch_to_wordcraft_editor(&mut app, doc_id);
        assert!(!app.is_hwp_mode());
        assert!(app.legacy_word_path(), "converted .hwp document in Standard Editor must be treated as legacy read-only path");

        let res = app.execute_user("file.save", json!({})).unwrap();
        assert_eq!(res.get("pending").and_then(Value::as_str), Some("saveAs"));
        let req = files.requests().last().cloned().expect("Save As request must be sent to host");
        assert_eq!(req.filters.first().and_then(|f| f.extensions.first()).map(String::as_str), Some("docx"));
    }

    #[test]
    fn saving_word_doc_as_hwpx_switches_to_native_hwp_mode() {
        let dir = std::env::temp_dir().join(format!("hanwordcraft-word-to-hwpx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let hwpx_path = dir.join("converted.hwpx");

        let session = wordcraft_engine::Session::new(wordcraft_doc::Document::from_text("Converted from Word"));
        let mut app = WordApp::new(session, crate::Services::default());
        assert!(!app.is_hwp_mode());

        let res = app.execute_user("file.saveAs", json!({"path": hwpx_path})).unwrap();
        assert_eq!(res.get("saved").and_then(Value::as_bool), Some(true));
        assert!(app.is_hwp_mode(), "saving a Word doc as .hwpx must enter native HWP editing mode");
        assert!(hwpx_path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn switch_to_hwp_command_converts_in_memory_without_saving() {
        let session = wordcraft_engine::Session::new(wordcraft_doc::Document::from_text("Instant HWP switch"));
        let mut app = WordApp::new(session, crate::Services::default());
        assert!(!app.is_hwp_mode());
        assert!(app.command_enabled("ui.switchToHwp"));

        let res = app.run("ui.switchToHwp", json!({})).unwrap();
        assert_eq!(res.get("hwp").and_then(Value::as_bool), Some(true));
        assert!(app.is_hwp_mode());
        assert!(app.session.path.is_none());
        let doc_id = app.session.document_id();
        let text = app.hwp_sessions[&doc_id].session.get_text_in_current_para(&HwpCursor::default(), 0, 64).unwrap_or_default();
        assert!(text.contains("Instant HWP switch"), "unexpected HWP text: {text:?}");
    }
}
