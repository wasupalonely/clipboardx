//! The picker window: search line, history list, preview pane and help line.
//!
//! All search, selection and choice rules live in `PickerState`; this module only
//! draws it and feeds it the window's input through `to_picker_keys`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use eframe::egui::{
    self, Color32, ColorImage, CornerRadius, Margin, RichText, ScrollArea, Sense, TextureHandle,
    TextureOptions, Ui, Vec2, ViewportCommand,
};

use super::logic::{FocusTracker, scroll_to_show_row, to_picker_keys};
use crate::domain::content_kind::{ContentKind, parse_hex_color};
use crate::domain::history::{preview, to_unix_millis};
use crate::ipc::client;
use crate::ipc::protocol::WireEntry;
use crate::picker::format::{format_age, help_line, menu_help_line, preview_title};
use crate::picker::state::{PickerAction, PickerState};
use crate::storage::image_store::decode_thumbnail;

const LIST_WIDTH_SHARE: f32 = 0.55;
/// Characters of a row's text before egui truncates it to the column width anyway.
const ROW_PREVIEW_CHARS: usize = 200;
/// Secrets show seconds left, so the window repaints at least this often.
const REDRAW_INTERVAL: Duration = Duration::from_secs(1);

/// What the window shows: the history, or why it cannot show it.
pub(crate) enum Content {
    History(Box<PickerState>),
    /// The daemon is not running, or the history is empty.
    Message(String),
}

pub(crate) struct PickerWindow {
    socket: PathBuf,
    content: Content,
    /// Decoded thumbnails by entry id. Failures are not kept, so a passing IPC error
    /// is retried on the next repaint.
    thumbnails: HashMap<String, TextureHandle>,
    focus: FocusTracker,
    /// Set when a choice failed, so the window stays open and says why.
    error: Option<String>,
    list_offset: f32,
    list_view_height: f32,
    /// The selection drawn last frame; a change scrolls the list to keep it visible.
    drawn_selection: Option<usize>,
}

impl PickerWindow {
    /// `notice` is shown in place of the help line until a choice fails, such as a
    /// config file that could not be used.
    pub fn new(socket: PathBuf, content: Content, notice: Option<String>) -> Self {
        Self {
            socket,
            content,
            thumbnails: HashMap::new(),
            focus: FocusTracker::default(),
            error: notice,
            list_offset: 0.0,
            list_view_height: 0.0,
            drawn_selection: None,
        }
    }

    fn handle_input(&mut self, ctx: &egui::Context) {
        let events = ctx.input(|input| input.events.clone());
        for key in to_picker_keys(&events) {
            let action = match &mut self.content {
                Content::History(state) => state.handle_key(key),
                // Only Esc means anything without a history.
                Content::Message(_) if key.code == ratatui::crossterm::event::KeyCode::Esc => {
                    PickerAction::Quit
                }
                Content::Message(_) => PickerAction::Continue,
            };
            self.act(ctx, action);
        }
    }

    fn act(&mut self, ctx: &egui::Context, action: PickerAction) {
        match action {
            PickerAction::Continue => {}
            PickerAction::Quit => ctx.send_viewport_cmd(ViewportCommand::Close),
            PickerAction::Choose { id, paste } => self.choose(ctx, &id, paste),
            PickerAction::Transform { id, action, paste } => {
                match client::transform_entry(&self.socket, &id, action, paste) {
                    Ok(()) => ctx.send_viewport_cmd(ViewportCommand::Close),
                    Err(transform_error) => self.error = Some(transform_error.to_string()),
                }
            }
            PickerAction::TogglePin { id } => {
                let Content::History(state) = &mut self.content else {
                    return;
                };
                self.error = crate::picker::toggle_pin_and_relist(&self.socket, state, &id)
                    .err()
                    .map(|pin_error| pin_error.to_string());
            }
        }
    }

    /// Copies (and with `paste`, pastes) the entry, then closes. The request goes out
    /// while this window still has the focus: the daemon pastes once the focus moves on.
    fn choose(&mut self, ctx: &egui::Context, id: &str, paste: bool) {
        match client::copy_entry(&self.socket, id, paste) {
            Ok(()) => ctx.send_viewport_cmd(ViewportCommand::Close),
            Err(copy_error) => self.error = Some(copy_error.to_string()),
        }
    }

    fn thumbnail(&mut self, ctx: &egui::Context, entry_id: &str) -> Result<TextureHandle, String> {
        if let Some(cached) = self.thumbnails.get(entry_id) {
            return Ok(cached.clone());
        }
        let loaded = load_thumbnail(ctx, &self.socket, entry_id)?;
        self.thumbnails.insert(entry_id.to_owned(), loaded.clone());
        Ok(loaded)
    }
}

impl eframe::App for PickerWindow {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if self
            .focus
            .lost_focus(ctx.input(|input| input.viewport().focused))
        {
            ctx.send_viewport_cmd(ViewportCommand::Close);
            return;
        }
        self.handle_input(&ctx);

        egui::Frame::new()
            .fill(ctx.global_style().visuals.panel_fill)
            .stroke(ctx.global_style().visuals.window_stroke)
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::same(10))
            .show(ui, |ui| {
                ui.set_min_size(ui.available_size());
                self.draw(ui);
            });
        ctx.request_repaint_after(REDRAW_INTERVAL);
    }
}

impl PickerWindow {
    fn draw(&mut self, ui: &mut Ui) {
        let Content::History(state) = &self.content else {
            let Content::Message(message) = &self.content else {
                unreachable!("content is either a history or a message");
            };
            draw_message(ui, message);
            return;
        };
        draw_search_line(ui, state);
        // Built now: the list below needs `self` mutably. A notice (such as an entry
        // without actions) wins over the keys.
        let footer = match (state.notice(), state.menu()) {
            (Some(notice), _) => Err(notice.to_owned()),
            (None, Some(_)) => Ok(menu_help_line(state.keys())),
            (None, None) => Ok(help_line(state.keys())),
        };
        ui.separator();

        let body_height = ui.available_height() - 2.0 * row_height(ui);
        let list_width = ui.available_width() * LIST_WIDTH_SHARE;
        ui.horizontal_top(|ui| {
            ui.set_height(body_height);
            // Top-down explicitly: the rows would otherwise inherit this horizontal layout.
            ui.allocate_ui_with_layout(
                Vec2::new(list_width, body_height),
                egui::Layout::top_down(egui::Align::Min),
                |ui| self.draw_list(ui),
            );
            ui.separator();
            ui.vertical(|ui| self.draw_preview(ui));
        });

        ui.separator();
        let footer = match &self.error {
            Some(error) => Err(error.clone()),
            None => footer,
        };
        match footer {
            Err(error) => ui.colored_label(ui.visuals().error_fg_color, error),
            // Key names are plain ASCII: egui's bundled fonts have no arrows or emoji.
            Ok(help) => ui.weak(help),
        };
    }

    fn draw_list(&mut self, ui: &mut Ui) {
        let Content::History(state) = &mut self.content else {
            return;
        };
        if state.menu().is_some() {
            self.draw_menu(ui);
            return;
        }
        let selected = state.selected_index();
        let mut scroll = ScrollArea::vertical()
            .id_salt("history")
            .auto_shrink([false, false]);
        if let Some(row) = selected.filter(|_| selected != self.drawn_selection) {
            // `show_rows` puts item spacing between rows, so that is the real row stride.
            let row_stride = row_height(ui) + ui.spacing().item_spacing.y;
            let offset =
                scroll_to_show_row(row, row_stride, self.list_offset, self.list_view_height);
            scroll = scroll.vertical_scroll_offset(offset);
        }
        self.drawn_selection = selected;

        let now_ms = to_unix_millis(SystemTime::now());
        let entries: Vec<WireEntry> = state.visible().cloned().collect();
        let mut clicked = None;
        let output = scroll.show_rows(ui, row_height(ui), entries.len(), |ui, rows| {
            for row in rows {
                let response = draw_row(ui, &entries[row], selected == Some(row), now_ms);
                if response.double_clicked() {
                    clicked = Some((row, true));
                } else if response.clicked() {
                    clicked = Some((row, false));
                }
            }
        });
        self.list_offset = output.state.clamped_offset().y;
        self.list_view_height = output.inner_rect.height();

        if let Some((row, choose)) = clicked {
            state.select(row);
            if choose {
                let ctx = ui.ctx().clone();
                let action = state.choose_selected(true);
                self.act(&ctx, action);
            }
        }
    }

    /// The actions menu, in place of the list it was opened from. A click highlights an
    /// action, a double click applies it and pastes.
    fn draw_menu(&mut self, ui: &mut Ui) {
        let Content::History(state) = &mut self.content else {
            return;
        };
        let Some((actions, selected)) = state.menu() else {
            return;
        };
        let labels: Vec<&'static str> = actions.iter().map(|action| action.label()).collect();
        ui.strong("actions");
        let mut clicked = None;
        for (row, label) in labels.iter().enumerate() {
            let response = ui.selectable_label(row == selected, *label);
            if response.double_clicked() {
                clicked = Some((row, true));
            } else if response.clicked() {
                clicked = Some((row, false));
            }
        }
        if let Some((row, apply)) = clicked {
            state.menu_select(row);
            if apply {
                let ctx = ui.ctx().clone();
                let action = state.apply_selected_action(true);
                self.act(&ctx, action);
            }
        }
    }

    fn draw_preview(&mut self, ui: &mut Ui) {
        let Content::History(state) = &self.content else {
            return;
        };
        let Some(entry) = state.selected_entry().cloned() else {
            ui.weak("no matches");
            return;
        };
        let seconds_left = state.secret_seconds_left(&entry, state.elapsed_ms());
        ui.strong(preview_title(&entry, seconds_left).trim());
        ui.add_space(4.0);

        if entry.kind == ContentKind::Image {
            let ctx = ui.ctx().clone();
            match self.thumbnail(&ctx, &entry.id) {
                Ok(texture) => {
                    ui.add(egui::Image::new(&texture).max_size(ui.available_size()));
                }
                Err(reason) => {
                    ui.weak(reason);
                }
            }
            return;
        }
        ScrollArea::vertical()
            .id_salt("preview")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.label(RichText::new(&entry.preview).monospace());
            });
    }
}

fn draw_message(ui: &mut Ui, message: &str) {
    ui.vertical_centered(|ui| {
        ui.add_space(ui.available_height() / 3.0);
        ui.heading("clipboardx");
        ui.add_space(8.0);
        ui.label(message);
        ui.add_space(8.0);
        ui.weak("Esc close");
    });
}

fn draw_search_line(ui: &mut Ui, state: &PickerState) {
    ui.horizontal(|ui| {
        if state.query().is_empty() {
            ui.weak("type to search");
        } else {
            // A thin bar after the text stands in for a cursor: typing always appends.
            let query = RichText::new(format!("{}▏", state.query()))
                .size(body_size(ui) * 1.15)
                .color(ui.visuals().hyperlink_color);
            ui.label(query);
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.weak(format!("{}/{}", state.match_count(), state.total_count()));
        });
    });
}

/// One history row: age, kind icon, color swatch and the first line of text.
fn draw_row(ui: &mut Ui, entry: &WireEntry, selected: bool, now_ms: i64) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(
        Vec2::new(ui.available_width(), row_height(ui)),
        Sense::click(),
    );
    if selected {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(4), ui.visuals().selection.bg_fill);
    } else if response.hovered() {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(4), ui.visuals().faint_bg_color);
    }
    let mut row_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect.shrink2(Vec2::new(6.0, 0.0)))
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    // Always takes its width, so the columns stay aligned with and without pins.
    let marker = if entry.pinned { "•" } else { "" };
    row_ui.add_sized(
        Vec2::new(body_size(ui) * 0.6, row_height(ui)),
        egui::Label::new(RichText::new(marker).color(ui.visuals().hyperlink_color)),
    );
    row_ui.add_sized(
        Vec2::new(body_size(ui) * 2.4, row_height(ui)),
        egui::Label::new(
            RichText::new(format_age(now_ms, entry.copied_at_ms))
                .weak()
                .small(),
        ),
    );
    draw_kind_chip(&mut row_ui, entry.kind);
    if let Some(swatch) = color_swatch(entry) {
        let (swatch_rect, _) = row_ui.allocate_exact_size(Vec2::splat(12.0), Sense::hover());
        row_ui
            .painter()
            .rect_filled(swatch_rect, CornerRadius::same(2), swatch);
    }
    row_ui.add(egui::Label::new(preview(&entry.preview, ROW_PREVIEW_CHARS)).truncate());
    response
}

/// A small colored tag with the entry's kind, in place of the terminal picker's emoji.
fn draw_kind_chip(ui: &mut Ui, kind: ContentKind) {
    let size = body_size(ui);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(size * 3.3, size + 2.0), Sense::hover());
    let color = kind_color(kind);
    ui.painter()
        .rect_filled(rect, CornerRadius::same(3), color.gamma_multiply(0.25));
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        kind.label(),
        egui::FontId::proportional(size * 0.75),
        color,
    );
}

/// The size of body text, which `appearance.font_size` sets.
fn body_size(ui: &Ui) -> f32 {
    ui.style()
        .text_styles
        .get(&egui::TextStyle::Body)
        .map_or(14.0, |font| font.size)
}

/// Rows leave room around the text: 26 px with the default 14 px font.
fn row_height(ui: &Ui) -> f32 {
    body_size(ui) + 12.0
}

fn kind_color(kind: ContentKind) -> Color32 {
    match kind {
        ContentKind::Text => Color32::from_rgb(170, 170, 170),
        ContentKind::Json => Color32::from_rgb(230, 190, 90),
        ContentKind::Url => Color32::from_rgb(110, 170, 250),
        ContentKind::Color => Color32::from_rgb(220, 130, 220),
        ContentKind::Path => Color32::from_rgb(120, 200, 140),
        ContentKind::Code => Color32::from_rgb(120, 210, 210),
        ContentKind::Image => Color32::from_rgb(250, 150, 100),
        ContentKind::Secret => Color32::from_rgb(240, 100, 100),
    }
}

fn color_swatch(entry: &WireEntry) -> Option<Color32> {
    if entry.kind != ContentKind::Color {
        return None;
    }
    let (red, green, blue) = parse_hex_color(&entry.preview)?;
    Some(Color32::from_rgb(red, green, blue))
}

/// Asks the daemon for the thumbnail and uploads it as a texture.
fn load_thumbnail(
    ctx: &egui::Context,
    socket: &std::path::Path,
    entry_id: &str,
) -> Result<TextureHandle, String> {
    let png = client::fetch_thumbnail(socket, entry_id)
        .map_err(|fetch_error| format!("no thumbnail: {fetch_error}"))?;
    let rgba = decode_thumbnail(&png)
        .map_err(|decode_error| format!("cannot decode thumbnail: {decode_error}"))?
        .into_rgba8();
    let size = [rgba.width() as usize, rgba.height() as usize];
    let image = ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
    Ok(ctx.load_texture(entry_id, image, TextureOptions::LINEAR))
}
