//! Native Hangul (`.hwp` / `.hwpx`) editor UI backed directly by `rhwp::DocumentCore`.
//!
//! When the user opens a `.hwp` or `.hwpx` file in the desktop GUI, that document's
//! window switches inside the same `egui` shell to this native toolbar and page canvas,
//! preserving exact `rhwp` layout, table cell editing, Korean IME, undo snapshots,
//! native `.hwp`/`.hwpx` saving, and PDF export.

use std::collections::HashMap;
use std::path::Path;

use craft::host::PickRequest;
use egui::{Color32, ColorImage, Rect, Stroke, TextureHandle, TextureOptions, Ui, Vec2, pos2, vec2};
use hanwordcraft_hwp::{HwpCharProps, HwpCursor, HwpCursorRect, HwpFormat, HwpParaProps, HwpSession, is_hwp_path};
use serde_json::{Value, json};

use crate::WordApp;
use crate::file_dialogs::AfterPick;

const DEFAULT_PAGE_SIZE: Vec2 = vec2(794.0, 1123.0);
const MAX_CACHED_TEXTURES: usize = 24;
const PAGE_GAP_Y: f32 = 16.0;
const PAGE_MARGIN_X: f32 = 24.0;

struct CachedPageTexture {
    texture: TextureHandle,
    logical_size: Vec2,
}

/// Per-document state for a native `.hwp` / `.hwpx` editing session inside `WordApp`.
pub(crate) struct HwpEditorState {
    pub(crate) session: HwpSession,
    pub(crate) cursor: HwpCursor,
    pub(crate) anchor: Option<HwpCursor>,
    pub(crate) zoom: f32,
    pub(crate) current_page: u32,
    page_textures: HashMap<(u32, u32), CachedPageTexture>,
    page_sizes: HashMap<u32, Vec2>,
    rendered_rev: u64,
    cached_cursor_rect: Option<(u64, HwpCursor, Option<HwpCursorRect>)>,
    ime_preedit: String,
    ime_context_generation: u64,
    last_caret_move_time: f64,
    canvas_focused: bool,
    needs_initial_focus: bool,
    canvas_id: Option<egui::Id>,
}

impl HwpEditorState {
    pub(crate) fn new(session: HwpSession) -> Self {
        let rev = session.revision();
        Self {
            session,
            cursor: HwpCursor::default(),
            anchor: None,
            zoom: 1.0,
            current_page: 0,
            page_textures: HashMap::new(),
            page_sizes: HashMap::new(),
            rendered_rev: rev,
            cached_cursor_rect: None,
            ime_preedit: String::new(),
            ime_context_generation: 1,
            last_caret_move_time: 0.0,
            canvas_focused: false,
            needs_initial_focus: true,
            canvas_id: None,
        }
    }

    pub(crate) fn is_dirty(&self) -> bool {
        self.session.is_dirty()
    }

    fn selected_range(&self) -> Option<(usize, usize)> {
        let anchor = self.anchor.as_ref()?;
        if !self.cursor.same_paragraph(anchor) || anchor.char_offset == self.cursor.char_offset {
            return None;
        }
        Some((anchor.char_offset.min(self.cursor.char_offset), anchor.char_offset.max(self.cursor.char_offset)))
    }

    fn clear_selection(&mut self) {
        self.anchor = None;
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

    fn note_caret_moved(&mut self, time: f64) {
        self.last_caret_move_time = time;
    }

    fn invalidate_cache_if_needed(&mut self) {
        let rev = self.session.revision();
        if self.rendered_rev != rev {
            self.page_textures.clear();
            self.cached_cursor_rect = None;
            self.rendered_rev = rev;
        }
    }

    fn ensure_page_texture(&mut self, ctx: &egui::Context, page_index: u32, render_scale: f32, scale_key: u32) -> Option<(&TextureHandle, Vec2)> {
        self.invalidate_cache_if_needed();
        let key = (page_index, scale_key);
        if !self.page_textures.contains_key(&key) {
            let rendered = self.session.render_page_rgba(page_index, render_scale).ok()?;
            let size = [rendered.width_px as usize, rendered.height_px as usize];
            let image = ColorImage::from_rgba_premultiplied(size, &rendered.rgba_premul);
            let name = format!("hwp-page-{page_index}-{scale_key}");
            let texture = ctx.load_texture(name, image, TextureOptions::LINEAR);
            let logical_size = vec2(rendered.logical_width, rendered.logical_height);
            self.page_sizes.insert(page_index, logical_size);
            self.evict_distant_textures(page_index, scale_key);
            self.page_textures.insert(key, CachedPageTexture { texture, logical_size });
        }
        self.page_textures.get(&key).map(|entry| (&entry.texture, entry.logical_size))
    }

    fn evict_distant_textures(&mut self, active_page: u32, active_scale: u32) {
        if self.page_textures.len() < MAX_CACHED_TEXTURES {
            return;
        }
        let target = self.page_textures.keys().max_by_key(|&&(p, s)| (u32::from(s != active_scale) * 10_000) + p.abs_diff(active_page)).copied();
        if let Some(k) = target {
            self.page_textures.remove(&k);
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
    let char_props = state.session.char_props_at(&state.cursor);
    let para_props = state.session.para_props_at(&state.cursor);
    action = draw_format_controls(&char_props, &para_props, ui, action);

    ui.separator();
    action = draw_view_controls(state, ui, action);

    ui.separator();
    if ui.button(tl!("Edit in WordCraft")).clicked() {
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
        ctx.memory_mut(|m| m.request_focus(id));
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
    let res = {
        let Some(state) = app.hwp_sessions.get_mut(&doc_id) else {
            return;
        };
        let props = state.session.char_props_at(&state.cursor);
        let range = state.selected_range();
        let props_val = match op {
            CharFormatOp::FontDelta(d) => json!({"fontSize": (props.font_size_hwp + d).clamp(500, 7200)}),
            CharFormatOp::ToggleBold => json!({"bold": !props.bold}),
            CharFormatOp::ToggleItalic => json!({"italic": !props.italic}),
            CharFormatOp::ToggleUnderline => json!({"underline": !props.underline}),
            CharFormatOp::ToggleStrike => json!({"strikethrough": !props.strikethrough}),
        };
        let res = state.session.apply_char_format(&state.cursor, range, &props_val);
        if res.is_ok() {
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
    let res = {
        let Some(state) = app.hwp_sessions.get_mut(&doc_id) else {
            return;
        };
        let res = state.session.apply_para_format(&state.cursor, &json!({"alignment": align}));
        if res.is_ok() {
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
    let converted = match app.hwp_sessions.get(&doc_id) {
        Some(state) => state.session.to_wordcraft_doc().map(|d| (d, state.is_dirty())),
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
            app.status(tl!("Switched to WordCraft editor"));
        }
        Err(e) => app.status(e.to_string()),
    }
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
    let _ = ui.interact(full_rect, canvas_id, egui::Sense::focusable_noninteractive());
    let can_focus = !app.modal_open() && !app.ui.backstage;
    let mut active_page_rect: Option<Rect> = None;

    {
        let Some(state) = app.hwp_sessions.get_mut(&doc_id) else {
            return;
        };
        state.canvas_id = Some(canvas_id);
        if can_focus && state.needs_initial_focus {
            ui.memory_mut(|m| m.request_focus(canvas_id));
            state.needs_initial_focus = false;
        }
        handle_zoom_wheel(&ctx, full_rect, state);

        let now = ctx.input(|i| i.time);
        let ppp = ctx.pixels_per_point();
        let render_scale = (state.zoom * ppp).clamp(0.5, 3.5);
        let scale_key = (render_scale * 100.0).round() as u32;
        let page_count = state.session.page_count();
        let cursor_rect = state.cursor_rect_cached();
        let selection = state.selected_range();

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

                if ui.is_rect_visible(page_rect.expand(page_rect.height() * 0.5)) {
                    paint_hwp_page(&ctx, ui, state, page_index, page_rect, render_scale, scale_key);
                    handle_page_pointer(&page_response, page_index, page_rect, state, &ctx, canvas_id, now);
                }

                if let Some(cr) = cursor_rect
                    && cr.page_index == page_index
                {
                    active_page_rect = Some(page_rect);
                    paint_selection_highlight(ui, state, selection, page_index, page_rect, cr);
                    let caret_rect = paint_caret_and_preedit(ui, state, page_rect, cr, now, &ctx);
                    let _ = caret_rect;
                }
                ui.add_space(PAGE_GAP_Y);
            }
        });

        let focused = can_focus && ui.memory(|m| m.focused() == Some(canvas_id));
        if focused && !state.canvas_focused {
            state.ime_context_generation = state.ime_context_generation.saturating_add(1);
        }
        state.canvas_focused = focused;

        if focused && let (Some(cr), Some(p_rect)) = (cursor_rect, active_page_rect) {
            let caret_screen = caret_egui_rect(p_rect, cr, state.zoom);
            ctx.output_mut(|o| {
                o.ime = Some(egui::output::IMEOutput::new(canvas_id, state.ime_context_generation, egui::IMEPurpose::Normal, p_rect, caret_screen));
            });
        }
    }

    let process_input = app.hwp_sessions.get(&doc_id).is_some_and(|s| s.canvas_focused && !app.modal_open() && !app.ui.backstage);
    if process_input {
        handle_canvas_events(app, doc_id, &ctx);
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

fn paint_hwp_page(ctx: &egui::Context, ui: &Ui, state: &mut HwpEditorState, page_index: u32, page_rect: Rect, render_scale: f32, scale_key: u32) {
    let shadow_rect = page_rect.translate(vec2(2.0, 3.0));
    ui.painter().rect_filled(shadow_rect, 2.0, Color32::from_black_alpha(32));
    ui.painter().rect_filled(page_rect, 0.0, Color32::WHITE);
    if let Some((texture, _)) = state.ensure_page_texture(ctx, page_index, render_scale, scale_key) {
        ui.painter().image(texture.id(), page_rect, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
    }
    ui.painter().rect_stroke(page_rect, 0.0, Stroke::new(1.0, Color32::from_gray(205)), egui::StrokeKind::Outside);
}

fn handle_page_pointer(
    response: &egui::Response,
    page_index: u32,
    page_rect: Rect,
    state: &mut HwpEditorState,
    ctx: &egui::Context,
    canvas_id: egui::Id,
    now: f64,
) {
    if response.hovered() {
        ctx.set_cursor_icon(egui::CursorIcon::Text);
    }
    let primary_pressed = ctx.input(|i| i.pointer.primary_pressed());
    let pressed = response.clicked() || response.drag_started() || (response.is_pointer_button_down_on() && primary_pressed);
    if pressed {
        ctx.memory_mut(|m| m.request_focus(canvas_id));
        if let Some(pos) = response.interact_pointer_pos().or_else(|| ctx.input(|i| i.pointer.interact_pos())) {
            let lx = (pos.x - page_rect.min.x) / state.zoom;
            let ly = (pos.y - page_rect.min.y) / state.zoom;
            if let Some((hit, _)) = state.session.hit_test(page_index, lx, ly) {
                state.cursor = hit.clone();
                state.anchor = Some(hit);
                state.current_page = page_index;
                state.ime_preedit.clear();
                state.note_caret_moved(now);
            }
        }
    } else if response.dragged()
        && let Some(pos) = response.interact_pointer_pos()
    {
        ctx.memory_mut(|m| m.request_focus(canvas_id));
        let lx = (pos.x - page_rect.min.x) / state.zoom;
        let ly = (pos.y - page_rect.min.y) / state.zoom;
        if let Some((hit, _)) = state.session.hit_test(page_index, lx, ly) {
            state.cursor = hit;
            state.current_page = page_index;
            state.note_caret_moved(now);
        }
    }
}

fn paint_selection_highlight(
    ui: &Ui,
    state: &HwpEditorState,
    selection: Option<(usize, usize)>,
    page_index: u32,
    page_rect: Rect,
    cursor_rect: HwpCursorRect,
) {
    let Some((start, end)) = selection else {
        return;
    };
    let mut start_cursor = state.cursor.clone();
    start_cursor.char_offset = start;
    let mut end_cursor = state.cursor.clone();
    end_cursor.char_offset = end;
    let (Some(sr), Some(er)) = (state.session.cursor_rect(&start_cursor), state.session.cursor_rect(&end_cursor)) else {
        return;
    };
    if sr.page_index != page_index || er.page_index != page_index {
        return;
    }
    let fill = ui.visuals().selection.bg_fill.gamma_multiply(0.45);
    if (sr.y - er.y).abs() < cursor_rect.height.max(12.0) * 0.6 {
        let min_x = page_rect.min.x + sr.x.min(er.x) * state.zoom;
        let max_x = page_rect.min.x + sr.x.max(er.x) * state.zoom;
        let top = page_rect.min.y + sr.y.min(er.y) * state.zoom;
        let h = sr.height.max(er.height) * state.zoom;
        ui.painter().rect_filled(Rect::from_min_size(pos2(min_x, top), vec2((max_x - min_x).max(4.0), h)), 1.0, fill);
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
                        delete_selection_if_any(state);
                        match state.session.insert_text(&mut state.cursor, &text) {
                            Ok(()) => {
                                state.note_caret_moved(now);
                                mutated = true;
                            }
                            Err(e) => status_err = Some(e.to_string()),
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

fn delete_selection_if_any(state: &mut HwpEditorState) {
    if let Some((start, end)) = state.selected_range() {
        let _ = state.session.delete_range_in_current_para(&mut state.cursor, start, end);
        state.clear_selection();
    }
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
                delete_selection_if_any(state);
                state.session.insert_text(&mut state.cursor, &text).map_err(|e| e.to_string())?;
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
        egui::Key::Enter => {
            delete_selection_if_any(state);
            state.session.split_paragraph(&mut state.cursor).map_err(|e| e.to_string())?;
            state.note_caret_moved(now);
            *mutated = true;
        }
        egui::Key::Backspace => {
            if let Some((start, end)) = state.selected_range() {
                state.session.delete_range_in_current_para(&mut state.cursor, start, end).map_err(|e| e.to_string())?;
                state.clear_selection();
            } else {
                state.session.delete_backward(&mut state.cursor).map_err(|e| e.to_string())?;
            }
            state.note_caret_moved(now);
            *mutated = true;
        }
        egui::Key::Delete => {
            if let Some((start, end)) = state.selected_range() {
                state.session.delete_range_in_current_para(&mut state.cursor, start, end).map_err(|e| e.to_string())?;
                state.clear_selection();
            } else {
                state.session.delete_forward(&mut state.cursor).map_err(|e| e.to_string())?;
            }
            state.note_caret_moved(now);
            *mutated = true;
        }
        egui::Key::Tab => {
            delete_selection_if_any(state);
            if state.session.insert_text(&mut state.cursor, "\t").is_err() {
                state.session.insert_text(&mut state.cursor, "    ").map_err(|e| e.to_string())?;
            }
            state.note_caret_moved(now);
            *mutated = true;
        }
        egui::Key::ArrowLeft | egui::Key::ArrowRight | egui::Key::ArrowUp | egui::Key::ArrowDown | egui::Key::Home | egui::Key::End => {
            move_cursor_key(state, key, shift, now);
        }
        _ => {}
    }
    Ok(())
}

fn move_cursor_key(state: &mut HwpEditorState, key: egui::Key, shift: bool, now: f64) {
    if shift {
        if state.anchor.is_none() {
            state.anchor = Some(state.cursor.clone());
        }
    } else {
        state.clear_selection();
    }
    match key {
        egui::Key::ArrowLeft => state.session.move_left(&mut state.cursor),
        egui::Key::ArrowRight => state.session.move_right(&mut state.cursor),
        egui::Key::ArrowUp => state.session.move_vertical(&mut state.cursor, false),
        egui::Key::ArrowDown => state.session.move_vertical(&mut state.cursor, true),
        egui::Key::Home => state.session.move_home(&mut state.cursor),
        egui::Key::End => state.session.move_end(&mut state.cursor),
        _ => {}
    }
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

    /// Attach or detach `HwpEditorState` immediately after `file.open` succeeds.
    pub(crate) fn attach_hwp_session_after_open(&mut self, params: &Value) {
        let doc_id = self.session.document_id();
        let path_opt = params.get("path").and_then(Value::as_str).map(Path::new).or(self.session.path.as_deref());
        let Some(path) = path_opt else {
            self.hwp_sessions.remove(&doc_id);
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
            "file.save" | "file.saveAs" | "file.exportPdf" | "edit.copy" | "edit.paste" | "edit.pasteText" | "format.bold" | "format.italic"
            | "format.underline" | "format.strike" | "para.alignLeft" | "para.alignCenter" | "para.alignRight" | "para.alignJustify" => {
                Some((true, None))
            }
            _ => None,
        }
    }

    /// Intercept commands in native HWP mode before they reach the WordCraft `Session`.
    pub(crate) fn hwp_intercept_command(&mut self, id: &str, params: &Value) -> Option<Result<Value, String>> {
        if !self.is_hwp_mode() {
            return None;
        }
        let doc_id = self.session.document_id();
        match id {
            "file.save" | "file.saveAs" => Some(self.hwp_save_command(doc_id, id == "file.saveAs", params)),
            "file.exportPdf" => Some(self.hwp_export_pdf_command(doc_id, params)),
            "edit.undo" => Some(self.hwp_undo_redo(doc_id, true)),
            "edit.redo" => Some(self.hwp_undo_redo(doc_id, false)),
            "edit.copy" => Some(self.hwp_copy_command(doc_id)),
            "edit.paste" | "edit.pasteText" => Some(self.hwp_paste_command(doc_id, params)),
            "format.bold" => Some(self.hwp_shortcut_char_format(doc_id, CharFormatOp::ToggleBold)),
            "format.italic" => Some(self.hwp_shortcut_char_format(doc_id, CharFormatOp::ToggleItalic)),
            "format.underline" => Some(self.hwp_shortcut_char_format(doc_id, CharFormatOp::ToggleUnderline)),
            "format.strike" => Some(self.hwp_shortcut_char_format(doc_id, CharFormatOp::ToggleStrike)),
            "para.alignLeft" => Some(self.hwp_shortcut_align(doc_id, "left")),
            "para.alignCenter" => Some(self.hwp_shortcut_align(doc_id, "center")),
            "para.alignRight" => Some(self.hwp_shortcut_align(doc_id, "right")),
            "para.alignJustify" => Some(self.hwp_shortcut_align(doc_id, "justify")),
            _ => None,
        }
    }

    fn hwp_undo_redo(&mut self, doc_id: u64, undo: bool) -> Result<Value, String> {
        let Some(state) = self.hwp_sessions.get_mut(&doc_id) else {
            return Ok(json!({"changed": false}));
        };
        let changed = if undo { state.session.undo(&mut state.cursor) } else { state.session.redo(&mut state.cursor) };
        if changed {
            state.clear_selection();
            self.session.dirty = state.session.is_dirty();
        }
        Ok(json!({"changed": changed}))
    }

    fn hwp_copy_command(&self, doc_id: u64) -> Result<Value, String> {
        let Some(state) = self.hwp_sessions.get(&doc_id) else {
            return Ok(json!({"text": ""}));
        };
        let text = state.selected_range().and_then(|(s, e)| state.session.get_text_in_current_para(&state.cursor, s, e)).unwrap_or_default();
        Ok(json!({"text": text}))
    }

    fn hwp_paste_command(&mut self, doc_id: u64, params: &Value) -> Result<Value, String> {
        let text = params.get("text").and_then(Value::as_str).unwrap_or("");
        if text.is_empty() {
            return Ok(json!({"pasted": false}));
        }
        let Some(state) = self.hwp_sessions.get_mut(&doc_id) else {
            return Ok(json!({"pasted": false}));
        };
        delete_selection_if_any(state);
        state.session.insert_text(&mut state.cursor, text).map_err(|e| e.to_string())?;
        self.session.dirty = state.session.is_dirty();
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

    fn hwp_save_command(&mut self, doc_id: u64, force_dialog: bool, params: &Value) -> Result<Value, String> {
        let explicit = params.get("path").and_then(Value::as_str).map(std::path::PathBuf::from);
        let target = if force_dialog && explicit.is_none() { None } else { explicit.or_else(|| self.session.path.clone()) };
        let Some(path) = target else {
            self.hwp_save_as_dialog();
            return Ok(json!({"pending": "saveAs"}));
        };
        self.write_hwp_to_path(doc_id, &path)
    }

    fn write_hwp_to_path(&mut self, doc_id: u64, path: &Path) -> Result<Value, String> {
        let target_fmt = HwpFormat::from_path(path);
        let bytes = {
            let Some(state) = self.hwp_sessions.get(&doc_id) else {
                return Err("No active HWP document".into());
            };
            state.session.export_bytes(target_fmt).map_err(|e| e.to_string())?
        };
        std::fs::write(path, &bytes).map_err(|e| format!("Failed to save {}: {e}", path.display()))?;
        if let Some(state) = self.hwp_sessions.get_mut(&doc_id) {
            if let Some(fmt) = target_fmt {
                state.session.set_format(fmt);
            }
            state.session.set_dirty(false);
        }
        self.session.dirty = false;
        self.session.path = Some(path.to_path_buf());
        self.status(crate::i18n::fmt(tl!("Saved {path}"), &[("path", &path.to_string_lossy())]));
        Ok(json!({"saved": true, "path": path.to_string_lossy()}))
    }

    fn hwp_export_pdf_command(&mut self, doc_id: u64, params: &Value) -> Result<Value, String> {
        let Some(path) = params.get("path").and_then(Value::as_str) else {
            self.hwp_export_pdf_dialog();
            return Ok(json!({"pending": "exportPdf"}));
        };
        self.write_hwp_pdf_to_path(doc_id, Path::new(path))
    }

    fn write_hwp_pdf_to_path(&mut self, doc_id: u64, path: &Path) -> Result<Value, String> {
        let pdf = {
            let Some(state) = self.hwp_sessions.get(&doc_id) else {
                return Err("No active HWP document".into());
            };
            state.session.export_pdf().map_err(|e| e.to_string())?
        };
        std::fs::write(path, &pdf).map_err(|e| format!("Failed to export PDF {}: {e}", path.display()))?;
        self.status(crate::i18n::fmt(tl!("Exported {path}"), &[("path", &path.to_string_lossy())]));
        Ok(json!({"exported": true, "path": path.to_string_lossy()}))
    }

    /// Open native Save As picker for the active `.hwp`/`.hwpx` document.
    pub(crate) fn hwp_save_as_dialog(&mut self) {
        let doc_id = self.session.document_id();
        let ext = self.hwp_sessions.get(&doc_id).map_or("hwpx", |s| s.session.format().ext()).to_string();
        let name = format!("{}.{ext}", self.title_stem());
        let mut req = PickRequest::save("document")
            .file_name(name)
            .suggested_extension(ext)
            .save_as(true)
            .filter(tl!("HWPX Document"), &["hwpx"])
            .filter(tl!("HWP Document"), &["hwp"]);
        if let Some(dir) = self.session.path.as_deref().and_then(Path::parent)
            && !dir.as_os_str().is_empty()
        {
            req = req.directory(dir);
        }
        let _ = self.ask_file(req, AfterPick::HwpSaveAs { document: doc_id });
    }

    /// Open Export PDF picker for the active `.hwp`/`.hwpx` document.
    pub(crate) fn hwp_export_pdf_dialog(&mut self) {
        let doc_id = self.session.document_id();
        let name = format!("{}.pdf", self.title_stem());
        let req = PickRequest::save("export").file_name(name).suggested_extension("pdf").filter(tl!("PDF"), &["pdf"]);
        let _ = self.ask_file(req, AfterPick::HwpExportPdf { document: doc_id });
    }

    /// Complete `AfterPick::HwpSaveAs`.
    pub(crate) fn finish_hwp_save_as(&mut self, document: u64, picked: Option<String>) -> Result<Value, String> {
        let Some(path) = picked else {
            return Ok(json!({"cancelled": true}));
        };
        let res = self.write_hwp_to_path(document, Path::new(&path));
        if let Err(e) = &res {
            self.status(e.clone());
        }
        res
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

#[cfg(test)]
mod tests {
    use super::*;

    fn hwp_fixture_path(name: &str) -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../rhwp_original/saved").join(name)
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
}
