//! Window-independent rules of the graphical picker: translating egui input into the
//! terminal picker's key events, closing when the focus leaves, and scrolling the list.

use eframe::egui::{Event, Key, Modifiers};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// Turns one frame of egui input into the key events `PickerState` understands, so the
/// window and the terminal picker share every search, selection and choice rule.
pub(crate) fn to_picker_keys(events: &[Event]) -> Vec<KeyEvent> {
    events.iter().flat_map(picker_keys_for).collect()
}

fn picker_keys_for(event: &Event) -> Vec<KeyEvent> {
    match event {
        // Control characters (a pasted newline or tab) have no place in a one-line query.
        Event::Text(text) | Event::Paste(text) => text
            .chars()
            .filter(|character| !character.is_control())
            .map(|character| KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE))
            .collect(),
        Event::Key {
            key,
            pressed: true,
            modifiers,
            ..
        } => special_key(*key, *modifiers).into_iter().collect(),
        _ => Vec::new(),
    }
}

/// Keys that do not arrive as text. Letters, digits and Space also arrive as
/// `Event::Text` unless Ctrl is held, so they are mapped only with Ctrl; that is also
/// the only way a picker binding may use them.
fn special_key(key: Key, modifiers: Modifiers) -> Option<KeyEvent> {
    let code = match key {
        Key::Enter => KeyCode::Enter,
        Key::Escape => KeyCode::Esc,
        Key::Tab => KeyCode::Tab,
        Key::Backspace => KeyCode::Backspace,
        Key::Delete => KeyCode::Delete,
        Key::Insert => KeyCode::Insert,
        Key::Home => KeyCode::Home,
        Key::End => KeyCode::End,
        Key::PageUp => KeyCode::PageUp,
        Key::PageDown => KeyCode::PageDown,
        Key::ArrowUp => KeyCode::Up,
        Key::ArrowDown => KeyCode::Down,
        Key::ArrowLeft => KeyCode::Left,
        Key::ArrowRight => KeyCode::Right,
        Key::Space if modifiers.ctrl => KeyCode::Char(' '),
        other => match function_number(other) {
            Some(number) => KeyCode::F(number),
            None if modifiers.ctrl => KeyCode::Char(alphanumeric_of(other)?),
            None => return None,
        },
    };
    let mut picker_modifiers = KeyModifiers::NONE;
    if modifiers.ctrl {
        picker_modifiers |= KeyModifiers::CONTROL;
    }
    if modifiers.alt {
        picker_modifiers |= KeyModifiers::ALT;
    }
    if modifiers.shift {
        picker_modifiers |= KeyModifiers::SHIFT;
    }
    Some(KeyEvent::new(code, picker_modifiers))
}

fn function_number(key: Key) -> Option<u8> {
    let number: u8 = key.name().strip_prefix('F')?.parse().ok()?;
    (1..=12).contains(&number).then_some(number)
}

/// The lowercase letter or digit a key is named after (`Key::K` is "K", `Key::Num7` is "7").
fn alphanumeric_of(key: Key) -> Option<char> {
    let mut characters = key.name().chars();
    match (characters.next(), characters.next()) {
        (Some(only), None) if only.is_ascii_alphanumeric() => Some(only.to_ascii_lowercase()),
        _ => None,
    }
}

/// Tells when the window lost the focus it once had. A window that never got the
/// focus is left open: closing it would make the picker vanish before it is seen.
#[derive(Debug, Default)]
pub(crate) struct FocusTracker {
    was_focused: bool,
}

impl FocusTracker {
    /// `focused` is egui's view of the window (`None` while unknown).
    pub fn lost_focus(&mut self, focused: Option<bool>) -> bool {
        match focused {
            Some(true) => {
                self.was_focused = true;
                false
            }
            Some(false) => self.was_focused,
            None => false,
        }
    }
}

/// The list's scroll offset that keeps row `row` fully visible, moving as little as
/// possible from `offset` in a view `view_height` tall.
pub(crate) fn scroll_to_show_row(
    row: usize,
    row_height: f32,
    offset: f32,
    view_height: f32,
) -> f32 {
    let row_top = row as f32 * row_height;
    let row_bottom = row_top + row_height;
    if view_height <= 0.0 {
        // Not measured yet (first frame): nothing is known to fit, so show it at the top.
        return row_top;
    }
    if row_top < offset {
        row_top
    } else if row_bottom > offset + view_height {
        row_bottom - view_height
    } else {
        offset
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(key: Key, modifiers: Modifiers) -> Event {
        Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    fn plain(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn typed_and_pasted_text_becomes_one_char_event_per_character() {
        let events = [Event::Text("añ".into()), Event::Paste("b c".into())];

        assert_eq!(
            to_picker_keys(&events),
            vec![
                plain(KeyCode::Char('a')),
                plain(KeyCode::Char('ñ')),
                plain(KeyCode::Char('b')),
                plain(KeyCode::Char(' ')),
                plain(KeyCode::Char('c')),
            ]
        );
    }

    #[test]
    fn pasted_newlines_and_tabs_are_dropped() {
        let events = [Event::Paste("a\nb\t".into())];

        assert_eq!(
            to_picker_keys(&events),
            vec![plain(KeyCode::Char('a')), plain(KeyCode::Char('b'))]
        );
    }

    #[test]
    fn navigation_keys_map_to_their_terminal_equivalents() {
        let events = [
            key(Key::ArrowUp, Modifiers::NONE),
            key(Key::ArrowDown, Modifiers::NONE),
            key(Key::Backspace, Modifiers::NONE),
            key(Key::Escape, Modifiers::NONE),
            key(Key::Enter, Modifiers::NONE),
        ];

        assert_eq!(
            to_picker_keys(&events),
            vec![
                plain(KeyCode::Up),
                plain(KeyCode::Down),
                plain(KeyCode::Backspace),
                plain(KeyCode::Esc),
                plain(KeyCode::Enter),
            ]
        );
    }

    #[test]
    fn alt_enter_keeps_its_alt_modifier() {
        let events = [key(Key::Enter, Modifiers::ALT)];

        assert_eq!(
            to_picker_keys(&events),
            vec![KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT)]
        );
    }

    #[test]
    fn ctrl_shortcuts_of_the_terminal_picker_are_kept() {
        let events = [
            key(Key::P, Modifiers::CTRL),
            key(Key::N, Modifiers::CTRL),
            key(Key::U, Modifiers::CTRL),
        ];

        assert_eq!(
            to_picker_keys(&events),
            vec![
                KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
                KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL),
                KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
            ]
        );
    }

    #[test]
    fn before_the_list_is_measured_the_selected_row_goes_to_the_top() {
        // The first frame has no view height yet; scrolling "to fit" would hide row 0.
        assert_eq!(scroll_to_show_row(0, 29.0, 0.0, 0.0), 0.0);
        assert_eq!(scroll_to_show_row(3, 29.0, 0.0, 0.0), 87.0);
    }

    #[test]
    fn every_bindable_key_reaches_the_picker_with_its_modifiers() {
        let events = [
            key(Key::Tab, Modifiers::NONE),
            key(Key::Tab, Modifiers::SHIFT),
            key(Key::F5, Modifiers::NONE),
            key(Key::PageDown, Modifiers::NONE),
            key(Key::Delete, Modifiers::NONE),
            key(Key::J, Modifiers::CTRL),
            key(Key::K, Modifiers::CTRL | Modifiers::SHIFT),
            key(Key::Num7, Modifiers::CTRL),
            key(Key::Space, Modifiers::CTRL),
        ];

        assert_eq!(
            to_picker_keys(&events),
            vec![
                plain(KeyCode::Tab),
                KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT),
                plain(KeyCode::F(5)),
                plain(KeyCode::PageDown),
                plain(KeyCode::Delete),
                KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
                KeyEvent::new(
                    KeyCode::Char('k'),
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT
                ),
                KeyEvent::new(KeyCode::Char('7'), KeyModifiers::CONTROL),
                KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            ]
        );
    }

    #[test]
    fn space_without_ctrl_is_left_to_the_text_event() {
        let events = [
            key(Key::Space, Modifiers::NONE),
            key(Key::J, Modifiers::ALT),
        ];

        assert_eq!(to_picker_keys(&events), vec![]);
    }

    #[test]
    fn letters_without_ctrl_releases_and_other_events_are_ignored() {
        // A plain letter also arrives as `Event::Text`; mapping its key too would type it twice.
        let release = Event::Key {
            key: Key::ArrowDown,
            physical_key: None,
            pressed: false,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        let events = [key(Key::P, Modifiers::NONE), release, Event::Copy];

        assert_eq!(to_picker_keys(&events), vec![]);
    }

    #[test]
    fn focus_is_lost_only_after_it_was_gained() {
        let mut tracker = FocusTracker::default();

        assert!(!tracker.lost_focus(None));
        assert!(!tracker.lost_focus(Some(false)));
        assert!(!tracker.lost_focus(Some(true)));
        assert!(tracker.lost_focus(Some(false)));
    }

    #[test]
    fn rows_spaced_by_egui_item_spacing_stay_visible_far_down_the_list() {
        // 26 px rows plus egui's 3 px spacing: row 11 spans 319..348 in a 300 px view.
        let stride = 26.0 + 3.0;

        let offset = scroll_to_show_row(11, stride, 0.0, 300.0);

        assert_eq!(offset, 48.0);
        assert!(11.0 * stride >= offset && 12.0 * stride <= offset + 300.0);
    }

    #[test]
    fn rows_already_visible_do_not_scroll() {
        assert_eq!(scroll_to_show_row(3, 20.0, 40.0, 100.0), 40.0);
    }

    #[test]
    fn rows_above_the_view_scroll_up_to_their_top() {
        assert_eq!(scroll_to_show_row(1, 20.0, 60.0, 100.0), 20.0);
    }

    #[test]
    fn rows_below_the_view_scroll_down_to_their_bottom() {
        assert_eq!(scroll_to_show_row(9, 20.0, 0.0, 100.0), 100.0);
    }
}
