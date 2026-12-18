//! Drawing of the picker screen: search box, history list, preview and help line.

use std::path::PathBuf;
use std::time::SystemTime;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, List, ListItem, ListState, Paragraph, Wrap};
use ratatui_image::StatefulImage;
use ratatui_image::picker::Picker;
use ratatui_image::protocol::StatefulProtocol;

use super::state::PickerState;
use crate::domain::content_kind::{ContentKind, parse_hex_color};
use crate::domain::history::{preview, to_unix_millis};
use crate::ipc::protocol::WireEntry;
use crate::storage::image_store::{decode_thumbnail, read_thumbnail};

const HELP: &str = " type to search · ↑/↓ or Ctrl+P/N move · Enter copy · Ctrl+U clear · Esc quit ";

/// Decoded thumbnail of the highlighted image, kept between frames so moving the
/// selection decodes each thumbnail once instead of on every redraw.
pub(crate) struct ThumbnailCache {
    images_dir: Option<PathBuf>,
    /// Draws images with the best protocol the terminal supports (Kitty, Sixel,
    /// iTerm2), or with unicode half-blocks when it supports none.
    /// Detected lazily, the first time an image is about to be shown: the detection
    /// query can stall for seconds on terminals that never answer it.
    graphics: Option<Picker>,
    current: Option<(String, Result<StatefulProtocol, String>)>,
}

impl ThumbnailCache {
    pub fn new(images_dir: Option<PathBuf>) -> Self {
        Self {
            images_dir,
            graphics: None,
            current: None,
        }
    }

    #[cfg(test)]
    pub fn with_graphics(images_dir: Option<PathBuf>, graphics: Picker) -> Self {
        Self {
            graphics: Some(graphics),
            ..Self::new(images_dir)
        }
    }

    pub fn needs_graphics(&self) -> bool {
        self.graphics.is_none()
    }

    pub fn set_graphics(&mut self, graphics: Picker) {
        self.graphics = Some(graphics);
    }

    /// The drawable thumbnail of `image_id`, or a short reason it cannot be shown.
    pub fn thumbnail(&mut self, image_id: &str) -> Result<&mut StatefulProtocol, &str> {
        let is_cached = matches!(&self.current, Some((cached_id, _)) if cached_id == image_id);
        if !is_cached {
            let loaded = self.load(image_id);
            self.current = Some((image_id.to_owned(), loaded));
        }
        match &mut self.current {
            Some((_, Ok(protocol))) => Ok(protocol),
            Some((_, Err(reason))) => Err(reason.as_str()),
            None => Err("thumbnail unavailable"),
        }
    }

    fn load(&self, image_id: &str) -> Result<StatefulProtocol, String> {
        let images_dir = self
            .images_dir
            .as_deref()
            .ok_or("thumbnail unavailable: data directory unknown")?;
        let png = read_thumbnail(images_dir, image_id)
            .map_err(|read_error| format!("thumbnail unavailable: {read_error}"))?;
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
    frame.render_widget(Line::from(HELP).dim(), help_area);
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
                Span::raw(format!("{:>6}  ", format_age(now_ms, entry.copied_at_ms))).dim(),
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

    if let Some(image_id) = state.selected_image_id() {
        frame.render_widget(block, area);
        render_thumbnail(frame, thumbnails, image_id, inner_area);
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
    image_id: &str,
    area: Rect,
) {
    match thumbnails.thumbnail(image_id) {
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

fn preview_title(entry: &WireEntry, secret_seconds_left: Option<u64>) -> String {
    let label = entry.kind.label();
    if let Some(seconds) = secret_seconds_left {
        // The size would hint at the secret's length for no benefit; the time left matters.
        return format!(" {label} · expires in {seconds} s ");
    }
    // An image preview is a summary, not a prefix of the content, so nothing is "truncated".
    if entry.kind != ContentKind::Image && entry.size_bytes > entry.preview.len() {
        format!(
            " {label} · first {} of {} ",
            format_size(entry.preview.len()),
            format_size(entry.size_bytes)
        )
    } else {
        format!(" {label} · {} ", format_size(entry.size_bytes))
    }
}

/// Short relative age such as "now", "42s", "5m", "3h" or "12d".
pub(crate) fn format_age(now_ms: i64, then_ms: i64) -> String {
    let seconds = now_ms.saturating_sub(then_ms).max(0) / 1_000;
    match seconds {
        0..=4 => "now".to_owned(),
        5..=59 => format!("{seconds}s"),
        60..=3_599 => format!("{}m", seconds / 60),
        3_600..=86_399 => format!("{}h", seconds / 3_600),
        _ => format!("{}d", seconds / 86_400),
    }
}

/// Human-readable size such as "512 B" or "3.4 KB".
pub(crate) fn format_size(bytes: usize) -> String {
    if bytes < 1_024 {
        format!("{bytes} B")
    } else if bytes < 1_024 * 1_024 {
        format!("{:.1} KB", bytes as f64 / 1_024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1_024.0 * 1_024.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn age_uses_the_largest_whole_unit() {
        let now = 1_000_000_000;

        assert_eq!(format_age(now, now), "now");
        assert_eq!(format_age(now, now - 42_000), "42s");
        assert_eq!(format_age(now, now - 5 * 60_000), "5m");
        assert_eq!(format_age(now, now - 3 * 3_600_000), "3h");
        assert_eq!(format_age(now, now - 12 * 86_400_000), "12d");
    }

    #[test]
    fn age_from_the_future_is_now() {
        assert_eq!(format_age(0, 60_000), "now");
    }

    #[test]
    fn size_picks_a_readable_unit() {
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(3_482), "3.4 KB");
        assert_eq!(format_size(5 * 1_024 * 1_024), "5.0 MB");
    }

    #[test]
    fn preview_title_mentions_truncation() {
        let entry = WireEntry {
            id: String::new(),
            preview: "x".repeat(1_024),
            size_bytes: 4_096,
            copied_at_ms: 0,
            kind: ContentKind::Text,
            image_id: None,
            expires_in_ms: None,
        };

        assert_eq!(
            preview_title(&entry, None),
            " text · first 1.0 KB of 4.0 KB "
        );
    }

    #[test]
    fn preview_title_names_the_detected_kind() {
        let entry = WireEntry {
            id: String::new(),
            preview: "[1, 2]".into(),
            size_bytes: 6,
            copied_at_ms: 0,
            kind: ContentKind::Json,
            image_id: None,
            expires_in_ms: None,
        };

        assert_eq!(preview_title(&entry, None), " JSON · 6 B ");
    }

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
        };
        let swatch = color_swatch(&entry).unwrap();
        assert_eq!(swatch.style.fg, Some(Color::Rgb(0x1e, 0x90, 0xff)));

        entry.kind = ContentKind::Text;
        assert!(color_swatch(&entry).is_none());
    }

    use crate::storage::image_store::{ImageStore, encode_image};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::fs;

    fn image_wire_entry(image_id: &str) -> WireEntry {
        WireEntry {
            id: format!("wire-{image_id}"),
            preview: "image 40×20".into(),
            size_bytes: 123_456,
            copied_at_ms: 0,
            kind: ContentKind::Image,
            image_id: Some(image_id.into()),
            expires_in_ms: None,
        }
    }

    /// Stores a small striped image and returns the scratch dir, images dir and image id.
    fn stored_image() -> (tempfile::TempDir, std::path::PathBuf, String) {
        let scratch = tempfile::tempdir().unwrap();
        let images_dir = scratch.path().join("images");
        let store = ImageStore::open(&images_dir).unwrap();
        let rgba = [[255, 0, 0, 255], [0, 0, 255, 255]]
            .iter()
            .flat_map(|pixel| pixel.repeat(40 * 10))
            .collect();
        let encoded = encode_image(40, 20, rgba).unwrap();
        store.write(&encoded).unwrap();
        (scratch, images_dir, encoded.info.id)
    }

    fn halfblock_cache(images_dir: Option<std::path::PathBuf>) -> ThumbnailCache {
        ThumbnailCache::with_graphics(images_dir, ratatui_image::picker::Picker::halfblocks())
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
        }
    }

    #[test]
    fn secret_is_drawn_masked_with_its_key_icon_and_seconds_left() {
        let state = PickerState::new(vec![secret_wire_entry()]);
        let mut cache = halfblock_cache(None);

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
    fn thumbnail_cache_loads_once_and_reuses_the_decoded_image() {
        let (_scratch, images_dir, image_id) = stored_image();
        let mut cache = halfblock_cache(Some(images_dir.clone()));

        assert!(cache.thumbnail(&image_id).is_ok());
        fs::remove_dir_all(&images_dir).unwrap();

        assert!(cache.thumbnail(&image_id).is_ok());
    }

    #[test]
    fn missing_thumbnail_or_unknown_data_dir_gives_a_message() {
        let scratch = tempfile::tempdir().unwrap();
        let mut cache = halfblock_cache(Some(scratch.path().join("images")));
        let Err(missing) = cache.thumbnail(&"ab".repeat(32)) else {
            panic!("a missing thumbnail must not load");
        };
        assert!(missing.contains("thumbnail unavailable"), "{missing}");

        let mut no_dir = halfblock_cache(None);
        assert!(no_dir.thumbnail(&"ab".repeat(32)).is_err());
    }

    #[test]
    fn image_preview_is_drawn_with_half_blocks_in_the_fallback() {
        let (_scratch, images_dir, image_id) = stored_image();
        let state = PickerState::new(vec![image_wire_entry(&image_id)]);
        let mut cache = halfblock_cache(Some(images_dir));

        let screen = draw_to_text(&state, &mut cache);

        assert!(screen.contains('▀') || screen.contains('▄'), "{screen}");
        assert!(screen.contains("📷"));
    }

    #[test]
    fn missing_thumbnail_is_shown_as_a_message_instead_of_crashing() {
        let scratch = tempfile::tempdir().unwrap();
        let state = PickerState::new(vec![image_wire_entry(&"cd".repeat(32))]);
        let mut cache = halfblock_cache(Some(scratch.path().join("images")));

        let screen = draw_to_text(&state, &mut cache);

        assert!(screen.contains("thumbnail unavailable"), "{screen}");
    }
}
