//! Drawing of the picker screen: search box, history list, preview and help line.

use std::path::PathBuf;
use std::time::SystemTime;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, List, ListItem, ListState, Paragraph, Wrap};
use ratatui_image::StatefulImage;
use ratatui_image::picker::Picker;
use ratatui_image::protocol::StatefulProtocol;

use super::format::{format_age, help_line, menu_help_line, preview_title};
use super::state::PickerState;
use crate::domain::content_kind::{ContentKind, parse_hex_color};
use crate::domain::history::{preview, to_unix_millis};
use crate::ipc::client;
use crate::ipc::protocol::WireEntry;
use crate::storage::image_store::decode_thumbnail;

/// Gets the thumbnail PNG of an image entry, by its wire id.
pub(crate) type ThumbnailFetcher = Box<dyn Fn(&str) -> Result<Vec<u8>, String>>;

/// Decoded thumbnail of the highlighted image, kept between frames so moving the
/// selection fetches and decodes each thumbnail once instead of on every redraw.
pub(crate) struct ThumbnailCache {
    fetch: ThumbnailFetcher,
    /// Draws images with the best protocol the terminal supports (Kitty, Sixel,
    /// iTerm2), or with unicode half-blocks when it supports none.
    /// Detected lazily, the first time an image is about to be shown: the detection
    /// query can stall for seconds on terminals that never answer it.
    graphics: Option<Picker>,
    current: Option<(String, Result<StatefulProtocol, String>)>,
}

impl ThumbnailCache {
    pub fn new(fetch: ThumbnailFetcher) -> Self {
        Self {
            fetch,
            graphics: None,
            current: None,
        }
    }

    /// Thumbnails come from the daemon, which holds the key to decrypt the image
    /// files; the picker never reads the data directory.
    pub fn over_ipc(socket: PathBuf) -> Self {
        Self::new(Box::new(move |entry_id| {
            client::fetch_thumbnail(&socket, entry_id)
                .map_err(|fetch_error| fetch_error.to_string())
        }))
    }

    #[cfg(test)]
    pub fn with_graphics(fetch: ThumbnailFetcher, graphics: Picker) -> Self {
        Self {
            graphics: Some(graphics),
            ..Self::new(fetch)
        }
    }

    pub fn needs_graphics(&self) -> bool {
        self.graphics.is_none()
    }

    pub fn set_graphics(&mut self, graphics: Picker) {
        self.graphics = Some(graphics);
    }

    /// The drawable thumbnail of the image entry `entry_id`, or a short reason it
    /// cannot be shown.
    pub fn thumbnail(&mut self, entry_id: &str) -> Result<&mut StatefulProtocol, &str> {
        let is_cached = matches!(&self.current, Some((cached_id, _)) if cached_id == entry_id);
        if !is_cached {
            let loaded = self.load(entry_id);
            self.current = Some((entry_id.to_owned(), loaded));
        }
        match &mut self.current {
            Some((_, Ok(protocol))) => Ok(protocol),
            Some((_, Err(reason))) => Err(reason.as_str()),
            None => Err("thumbnail unavailable"),
        }
    }

    fn load(&self, entry_id: &str) -> Result<StatefulProtocol, String> {
        let png = (self.fetch)(entry_id)
            .map_err(|fetch_error| format!("thumbnail unavailable: {fetch_error}"))?;
        let decoded = decode_thumbnail(&png)
            .map_err(|decode_error| format!("thumbnail unavailable: {decode_error}"))?;
        let graphics = self
            .graphics
            .as_ref()
            .ok_or("thumbnail unavailable: terminal graphics not detected")?;
        Ok(graphics.new_resize_protocol(decoded))
    }
}

pub(crate) fn render(frame: &mut Frame, state: &PickerState, thumbnails: &mut ThumbnailCache) {
    let [search_area, list_area, preview_area, help_area] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(5),
        Constraint::Percentage(35),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    render_search(frame, state, search_area);
    render_list(frame, state, list_area);
    render_preview(frame, state, thumbnails, preview_area);
    if state.menu().is_some() {
        render_menu(frame, state, list_area);
    }
    let help_or_notice = match (state.notice(), state.menu()) {
        (Some(notice), _) => Line::from(format!(" {notice} ")).red(),
        (None, Some(_)) => Line::from(format!(" {} ", menu_help_line(state.keys()))).dim(),
        (None, None) => Line::from(format!(" type to search · {} ", help_line(state.keys()))).dim(),
    };
    frame.render_widget(help_or_notice, help_area);
}

/// The actions menu, drawn over the list it was opened from.
fn render_menu(frame: &mut Frame, state: &PickerState, area: Rect) {
    let Some((actions, selected)) = state.menu() else {
        return;
    };
    let items: Vec<ListItem> = actions
        .iter()
        .map(|action| ListItem::new(action.label()))
        .collect();
    let list = List::new(items)
        .block(Block::bordered().title(" actions "))
        .highlight_style(Style::new().add_modifier(Modifier::REVERSED))
        .highlight_symbol("▶ ");
    let mut list_state = ListState::default().with_selected(Some(selected));
    frame.render_widget(Clear, area);
    frame.render_stateful_widget(list, area, &mut list_state);
}

fn render_search(frame: &mut Frame, state: &PickerState, area: Rect) {
    let counter = format!(" {}/{} ", state.match_count(), state.total_count());
    let search = Paragraph::new(Line::from(vec![
        Span::raw("> ").bold(),
        Span::raw(state.query()),
    ]))
    .block(
        Block::bordered()
            .title(" clipboardx ")
            .title_bottom(Line::from(counter).right_aligned()),
    );
    frame.render_widget(search, area);

    // Show the text cursor right after the query, inside the border.
    let query_width = u16::try_from(state.query().chars().count()).unwrap_or(u16::MAX);
    let cursor_x = area.x.saturating_add(3).saturating_add(query_width);
    frame.set_cursor_position((cursor_x.min(area.right().saturating_sub(2)), area.y + 1));
}

fn render_list(frame: &mut Frame, state: &PickerState, area: Rect) {
    let now_ms = to_unix_millis(SystemTime::now());
    // Border (2) + highlight symbol (2) + age column (8) + icon (3) + color swatch (3).
    let text_width = usize::from(area.width).saturating_sub(18).max(10);

    let items: Vec<ListItem> = state
        .visible()
        .map(|entry| {
            let mut spans = vec![
                Span::raw(if entry.pinned { "•" } else { " " }),
                Span::raw(format!("{:>5}  ", format_age(now_ms, entry.copied_at_ms))).dim(),
                Span::raw(format!("{} ", entry.kind.icon())),
            ];
            if let Some(swatch) = color_swatch(entry) {
                spans.push(swatch);
            }
            spans.push(Span::raw(preview(&entry.preview, text_width)));
            ListItem::new(Line::from(spans))
        })
        .collect();

    let list = List::new(items)
        .block(Block::bordered().title(" history "))
        .highlight_style(Style::new().add_modifier(Modifier::REVERSED))
        .highlight_symbol("▶ ");

    let mut list_state = ListState::default().with_selected(state.selected_index());
    frame.render_stateful_widget(list, area, &mut list_state);
}

fn render_preview(
    frame: &mut Frame,
    state: &PickerState,
    thumbnails: &mut ThumbnailCache,
    area: Rect,
) {
    let Some(entry) = state.selected_entry() else {
        let block = Block::bordered().title(" preview ");
        frame.render_widget(Paragraph::new("no matches").block(block), area);
        return;
    };
    let seconds_left = state.secret_seconds_left(entry, state.elapsed_ms());
    let block = Block::bordered().title(preview_title(entry, seconds_left));
    let inner_area = block.inner(area);

    if let Some(entry_id) = state.selected_image_entry_id() {
        frame.render_widget(block, area);
        render_thumbnail(frame, thumbnails, entry_id, inner_area);
        return;
    }
    let paragraph = Paragraph::new(entry.preview.as_str())
        .wrap(Wrap { trim: false })
        .block(block);
    frame.render_widget(paragraph, area);
}

/// Draws the thumbnail scaled to fit `area`, or a one-line reason when it cannot.
fn render_thumbnail(
    frame: &mut Frame,
    thumbnails: &mut ThumbnailCache,
    entry_id: &str,
    area: Rect,
) {
    match thumbnails.thumbnail(entry_id) {
        Ok(protocol) => frame.render_stateful_widget(StatefulImage::default(), area, protocol),
        Err(reason) => {
            let message = Paragraph::new(reason.to_owned())
                .wrap(Wrap { trim: false })
                .dim();
            frame.render_widget(message, area);
        }
    }
}

/// A small block painted in the entry's color, so `#1e90ff` shows what it looks like.
fn color_swatch(entry: &WireEntry) -> Option<Span<'static>> {
    if entry.kind != ContentKind::Color {
        return None;
    }
    let (red, green, blue) = parse_hex_color(&entry.preview)?;
    Some(Span::styled(
        "██ ",
        Style::new().fg(Color::Rgb(red, green, blue)),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_color_entries_get_a_swatch() {
        let mut entry = WireEntry {
            id: String::new(),
            preview: "#1e90ff".into(),
            size_bytes: 7,
            copied_at_ms: 0,
            kind: ContentKind::Color,
            image_id: None,
            expires_in_ms: None,
            pinned: false,
        };
        let swatch = color_swatch(&entry).unwrap();
        assert_eq!(swatch.style.fg, Some(Color::Rgb(0x1e, 0x90, 0xff)));

        entry.kind = ContentKind::Text;
        assert!(color_swatch(&entry).is_none());
    }

    use crate::ipc::server::tests::{FakeBackend, socket_path, spawn_server};
    use crate::storage::image_store::encode_image;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::cell::Cell;
    use std::collections::HashMap;
    use std::rc::Rc;

    fn image_wire_entry(image_id: &str) -> WireEntry {
        WireEntry {
            id: format!("wire-{image_id}"),
            preview: "image 40×20".into(),
            size_bytes: 123_456,
            copied_at_ms: 0,
            kind: ContentKind::Image,
            image_id: Some(image_id.into()),
            expires_in_ms: None,
            pinned: false,
        }
    }

    /// Thumbnail PNG of a small striped image.
    fn striped_thumbnail() -> Vec<u8> {
        let rgba = [[255, 0, 0, 255], [0, 0, 255, 255]]
            .iter()
            .flat_map(|pixel| pixel.repeat(40 * 10))
            .collect();
        encode_image(40, 20, rgba).unwrap().thumbnail_png
    }

    /// A fetcher serving `png` for any id, counting how often it is asked.
    fn counting_fetcher(png: Vec<u8>) -> (ThumbnailFetcher, Rc<Cell<usize>>) {
        let calls = Rc::new(Cell::new(0));
        let counted = Rc::clone(&calls);
        let fetcher: ThumbnailFetcher = Box::new(move |_entry_id| {
            counted.set(counted.get() + 1);
            Ok(png.clone())
        });
        (fetcher, calls)
    }

    fn failing_fetcher() -> ThumbnailFetcher {
        Box::new(|_entry_id| Err("no history entry with that id".to_owned()))
    }

    fn halfblock_cache(fetch: ThumbnailFetcher) -> ThumbnailCache {
        ThumbnailCache::with_graphics(fetch, ratatui_image::picker::Picker::halfblocks())
    }

    fn draw_to_text(state: &PickerState, thumbnails: &mut ThumbnailCache) -> String {
        let mut terminal = Terminal::new(TestBackend::new(60, 30)).unwrap();
        terminal
            .draw(|frame| render(frame, state, thumbnails))
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    fn secret_wire_entry() -> WireEntry {
        WireEntry {
            id: "secret-id".into(),
            preview: crate::domain::secrets::SECRET_MASK.into(),
            size_bytes: 7,
            copied_at_ms: 0,
            kind: ContentKind::Secret,
            image_id: None,
            expires_in_ms: Some(30_000),
            pinned: false,
        }
    }

    #[test]
    fn pinned_rows_carry_a_marker() {
        let mut pinned = crate::ipc::protocol::tests::wire("kept forever", 0);
        pinned.pinned = true;
        let plain = crate::ipc::protocol::tests::wire("just text", 0);
        let state = PickerState::new(vec![pinned, plain]);
        let mut cache = halfblock_cache(failing_fetcher());

        let screen = draw_to_text(&state, &mut cache);

        // Each row starts at the list border; the marker sits between it and the text.
        let marked = screen.split("kept forever").next().unwrap();
        let marker_line = &marked[marked.rfind("│").unwrap_or(0)..];
        assert!(marker_line.contains('•'), "{screen}");
        let unmarked = screen.split("just text").next().unwrap();
        let unmarked_line = &unmarked[unmarked.rfind("│").unwrap_or(0)..];
        assert!(!unmarked_line.contains('•'), "{screen}");
    }

    #[test]
    fn the_actions_menu_is_drawn_over_the_list_with_its_keys() {
        let mut state = PickerState::new(vec![crate::ipc::protocol::tests::wire("{\"a\":1}", 0)]);
        state.handle_key(ratatui::crossterm::event::KeyEvent::from(
            ratatui::crossterm::event::KeyCode::Tab,
        ));
        let mut cache = halfblock_cache(failing_fetcher());

        let screen = draw_to_text(&state, &mut cache);

        assert!(screen.contains(" actions "), "{screen}");
        assert!(screen.contains("format JSON"), "{screen}");
        assert!(screen.contains("minify JSON"), "{screen}");
        assert!(screen.contains("▶ format JSON"), "{screen}");
        assert!(
            screen.contains("Enter paste · Alt+Enter copy only · Up/Down move · Esc back"),
            "{screen}"
        );
    }

    #[test]
    fn a_notice_replaces_the_help_line() {
        let mut state = PickerState::new(vec![crate::ipc::protocol::tests::wire("x", 0)]);
        state.set_notice("secrets cannot be pinned".into());
        let mut cache = halfblock_cache(failing_fetcher());

        let screen = draw_to_text(&state, &mut cache);

        assert!(screen.contains("secrets cannot be pinned"), "{screen}");
        assert!(!screen.contains("type to search ·"), "{screen}");
    }

    #[test]
    fn secret_is_drawn_masked_with_its_key_icon_and_seconds_left() {
        let state = PickerState::new(vec![secret_wire_entry()]);
        let mut cache = halfblock_cache(failing_fetcher());

        let screen = draw_to_text(&state, &mut cache);

        assert!(screen.contains("\u{1F511}"), "{screen}");
        assert!(screen.contains("•••••••• secret"), "{screen}");
        assert!(screen.contains("secret · expires in 30 s"), "{screen}");
    }

    #[test]
    fn preview_title_of_a_secret_shows_seconds_left_instead_of_its_size() {
        assert_eq!(
            preview_title(&secret_wire_entry(), Some(18)),
            " secret · expires in 18 s "
        );
    }

    #[test]
    fn preview_title_of_an_image_shows_its_png_size_without_truncation_note() {
        assert_eq!(
            preview_title(&image_wire_entry("x"), None),
            " image · 120.6 KB "
        );
    }

    #[test]
    fn thumbnail_cache_fetches_once_and_reuses_the_decoded_image() {
        let (fetcher, calls) = counting_fetcher(striped_thumbnail());
        let mut cache = halfblock_cache(fetcher);

        assert!(cache.thumbnail("wire-a").is_ok());
        assert!(cache.thumbnail("wire-a").is_ok());

        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn failed_thumbnail_fetch_gives_a_message() {
        let mut cache = halfblock_cache(failing_fetcher());

        let Err(missing) = cache.thumbnail("wire-a") else {
            panic!("a missing thumbnail must not load");
        };

        assert!(missing.contains("thumbnail unavailable"), "{missing}");
        assert!(
            missing.contains("no history entry with that id"),
            "{missing}"
        );
    }

    #[test]
    fn image_preview_is_drawn_with_half_blocks_in_the_fallback() {
        let (fetcher, _calls) = counting_fetcher(striped_thumbnail());
        let state = PickerState::new(vec![image_wire_entry(&"ab".repeat(32))]);
        let mut cache = halfblock_cache(fetcher);

        let screen = draw_to_text(&state, &mut cache);

        assert!(screen.contains('▀') || screen.contains('▄'), "{screen}");
        assert!(screen.contains("📷"));
    }

    #[test]
    fn picker_fetches_the_thumbnail_from_the_daemon_by_entry_id() {
        let scratch = tempfile::tempdir().unwrap();
        let socket = socket_path(&scratch);
        let entry = image_wire_entry(&"ab".repeat(32));
        spawn_server(
            &socket,
            FakeBackend {
                thumbnails: HashMap::from([(entry.id.clone(), striped_thumbnail())]),
                ..FakeBackend::default()
            },
        );
        let state = PickerState::new(vec![entry]);
        let mut cache = ThumbnailCache::over_ipc(socket);
        cache.set_graphics(ratatui_image::picker::Picker::halfblocks());

        let screen = draw_to_text(&state, &mut cache);

        assert!(screen.contains('▀') || screen.contains('▄'), "{screen}");
    }

    #[test]
    fn missing_thumbnail_is_shown_as_a_message_instead_of_crashing() {
        let state = PickerState::new(vec![image_wire_entry(&"cd".repeat(32))]);
        let mut cache = halfblock_cache(failing_fetcher());

        let screen = draw_to_text(&state, &mut cache);

        assert!(screen.contains("thumbnail unavailable"), "{screen}");
    }
}
