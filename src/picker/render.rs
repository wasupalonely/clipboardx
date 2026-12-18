//! Drawing of the picker screen: search box, history list, preview and help line.

use std::time::SystemTime;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, List, ListItem, ListState, Paragraph, Wrap};

use super::state::PickerState;
use crate::domain::content_kind::{ContentKind, parse_hex_color};
use crate::domain::history::{preview, to_unix_millis};
use crate::ipc::protocol::WireEntry;

const HELP: &str = " type to search · ↑/↓ or Ctrl+P/N move · Enter copy · Ctrl+U clear · Esc quit ";

pub(crate) fn render(frame: &mut Frame, state: &PickerState) {
    let [search_area, list_area, preview_area, help_area] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(5),
        Constraint::Percentage(35),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    render_search(frame, state, search_area);
    render_list(frame, state, list_area);
    render_preview(frame, state, preview_area);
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

fn render_preview(frame: &mut Frame, state: &PickerState, area: Rect) {
    let (title, body) = match state.selected_entry() {
        Some(entry) => (preview_title(entry), entry.preview.as_str()),
        None => (" preview ".to_owned(), "no matches"),
    };
    let paragraph = Paragraph::new(body)
        .wrap(Wrap { trim: false })
        .block(Block::bordered().title(title));
    frame.render_widget(paragraph, area);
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

fn preview_title(entry: &WireEntry) -> String {
    let label = entry.kind.label();
    if entry.size_bytes > entry.preview.len() {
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
        };

        assert_eq!(preview_title(&entry), " text · first 1.0 KB of 4.0 KB ");
    }

    #[test]
    fn preview_title_names_the_detected_kind() {
        let entry = WireEntry {
            id: String::new(),
            preview: "[1, 2]".into(),
            size_bytes: 6,
            copied_at_ms: 0,
            kind: ContentKind::Json,
        };

        assert_eq!(preview_title(&entry), " JSON · 6 B ");
    }

    #[test]
    fn only_color_entries_get_a_swatch() {
        let mut entry = WireEntry {
            id: String::new(),
            preview: "#1e90ff".into(),
            size_bytes: 7,
            copied_at_ms: 0,
            kind: ContentKind::Color,
        };
        let swatch = color_swatch(&entry).unwrap();
        assert_eq!(swatch.style.fg, Some(Color::Rgb(0x1e, 0x90, 0xff)));

        entry.kind = ContentKind::Text;
        assert!(color_swatch(&entry).is_none());
    }
}
