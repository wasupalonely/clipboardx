//! Picker logic without any terminal code: query, fuzzy filtering, selection and keys.
//! Keeping it pure makes every behavior testable without drawing a screen.

use std::time::Instant;

use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::domain::content_kind::ContentKind;
use crate::domain::transform::TextAction;
use crate::ipc::protocol::WireEntry;
use crate::keys::{Key, KeyBinding, Modifiers, PickerCommand, PickerKeys};

/// Longer queries add nothing to a fuzzy search, and each keystroke re-scores every
/// entry, so a huge accidental paste would otherwise freeze the picker.
pub(crate) const MAX_QUERY_CHARS: usize = 256;

/// The binding a terminal key press stands for, in the form `config.toml` uses;
/// `None` for keys no binding can name.
fn binding_of(key: KeyEvent) -> Option<KeyBinding> {
    let mut modifiers = Modifiers {
        ctrl: key.modifiers.contains(KeyModifiers::CONTROL),
        alt: key.modifiers.contains(KeyModifiers::ALT),
        shift: key.modifiers.contains(KeyModifiers::SHIFT),
        super_key: key.modifiers.contains(KeyModifiers::SUPER),
    };
    let named = match key.code {
        KeyCode::Char(' ') => Key::Space,
        KeyCode::Char(character) if character.is_ascii_alphanumeric() => {
            // Some terminals report Ctrl+Shift+K as an uppercase K without Shift.
            modifiers.shift |= character.is_ascii_uppercase();
            Key::Char(character.to_ascii_lowercase())
        }
        KeyCode::Enter => Key::Enter,
        KeyCode::Esc => Key::Escape,
        KeyCode::Tab => Key::Tab,
        // Terminals send Shift+Tab as its own key.
        KeyCode::BackTab => {
            modifiers.shift = true;
            Key::Tab
        }
        KeyCode::Backspace => Key::Backspace,
        KeyCode::Delete => Key::Delete,
        KeyCode::Insert => Key::Insert,
        KeyCode::Home => Key::Home,
        KeyCode::End => Key::End,
        KeyCode::PageUp => Key::PageUp,
        KeyCode::PageDown => Key::PageDown,
        KeyCode::Up => Key::Up,
        KeyCode::Down => Key::Down,
        KeyCode::Left => Key::Left,
        KeyCode::Right => Key::Right,
        KeyCode::F(number) if (1..=12).contains(&number) => Key::Function(number),
        _ => return None,
    };
    Some(KeyBinding::new(modifiers, named))
}

/// What the picker should do after a key press.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PickerAction {
    Continue,
    Quit,
    /// Copy the entry with this id and exit; with `paste`, also paste it where the
    /// focus was before the picker opened.
    Choose {
        id: String,
        paste: bool,
    },
    /// Pin the entry with this id, or unpin it, then list the entries again.
    TogglePin {
        id: String,
    },
    /// Copy the entry with this id transformed by `action` and exit; with `paste`,
    /// also paste it, as `Choose` does.
    Transform {
        id: String,
        action: TextAction,
        paste: bool,
    },
}

/// The actions menu of one entry, open over the list.
struct ActionsMenu {
    entry_id: String,
    actions: Vec<TextAction>,
    selected: usize,
}

pub(crate) struct PickerState {
    entries: Vec<WireEntry>,
    query: String,
    /// Indices into `entries`, best match first.
    matches: Vec<usize>,
    selected: usize,
    matcher: Matcher,
    /// When the entries arrived; secrets' time left is counted from here.
    listed_at: Instant,
    keys: PickerKeys,
    /// A message for the user (such as why a pin failed), shown until the next key.
    notice: Option<String>,
    menu: Option<ActionsMenu>,
}

impl PickerState {
    /// `entries` must be newest first; with an empty query that order is kept.
    #[cfg(test)]
    pub fn new(entries: Vec<WireEntry>) -> Self {
        Self::with_keys(entries, PickerKeys::default())
    }

    /// Builds the picker over `entries` (newest first) with the user's key bindings.
    pub fn with_keys(entries: Vec<WireEntry>, keys: PickerKeys) -> Self {
        let mut state = Self {
            entries,
            query: String::new(),
            matches: Vec::new(),
            selected: 0,
            matcher: Matcher::new(Config::DEFAULT),
            listed_at: Instant::now(),
            keys,
            notice: None,
            menu: None,
        };
        state.refilter();
        state
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    /// Entries that match the current query, best match first.
    pub fn visible(&self) -> impl Iterator<Item = &WireEntry> {
        self.matches.iter().map(|&index| &self.entries[index])
    }

    pub fn match_count(&self) -> usize {
        self.matches.len()
    }

    pub fn total_count(&self) -> usize {
        self.entries.len()
    }

    /// Position of the highlighted entry within `visible()`.
    pub fn selected_index(&self) -> Option<usize> {
        (!self.matches.is_empty()).then_some(self.selected)
    }

    pub fn selected_entry(&self) -> Option<&WireEntry> {
        let entry_index = *self.matches.get(self.selected)?;
        self.entries.get(entry_index)
    }

    /// Wire id of the highlighted entry when it is an image, to ask the daemon for
    /// its thumbnail.
    pub fn selected_image_entry_id(&self) -> Option<&str> {
        let entry = self.selected_entry()?;
        if entry.kind != ContentKind::Image {
            return None;
        }
        Some(entry.id.as_str())
    }

    /// Whole seconds left before the secret `entry` expires, `elapsed_ms` after the
    /// list was received; `None` for entries that never expire.
    pub fn secret_seconds_left(&self, entry: &WireEntry, elapsed_ms: u64) -> Option<u64> {
        let expires_in_ms = entry.expires_in_ms?;
        // Rounded up so the countdown shows "1 s" until the very end, never "0 s" early.
        Some(expires_in_ms.saturating_sub(elapsed_ms).div_ceil(1_000))
    }

    /// Milliseconds since the entries arrived from the daemon.
    pub fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.listed_at.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    pub fn keys(&self) -> &PickerKeys {
        &self.keys
    }

    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    pub fn set_notice(&mut self, notice: String) {
        self.notice = Some(notice);
    }

    /// The open actions menu: its actions and the highlighted one.
    pub fn menu(&self) -> Option<(&[TextAction], usize)> {
        let menu = self.menu.as_ref()?;
        Some((menu.actions.as_slice(), menu.selected))
    }

    /// Highlights the menu action at `index`, as a mouse click does; past the end it
    /// is ignored.
    pub fn menu_select(&mut self, index: usize) {
        if let Some(menu) = self.menu.as_mut().filter(|menu| index < menu.actions.len()) {
            menu.selected = index;
        }
    }

    /// Applies the highlighted menu action, as the paste or copy-only key would.
    pub fn apply_selected_action(&self, paste: bool) -> PickerAction {
        match &self.menu {
            Some(menu) => PickerAction::Transform {
                id: menu.entry_id.clone(),
                action: menu.actions[menu.selected],
                paste,
            },
            None => PickerAction::Continue,
        }
    }

    /// Configured bindings come first (see `PickerKeys::command_for_pressed`); any other
    /// printable character (without Ctrl) types into the search, and Backspace deletes
    /// from it.
    pub fn handle_key(&mut self, key: KeyEvent) -> PickerAction {
        self.notice = None;
        let command = binding_of(key).and_then(|binding| self.keys.command_for_pressed(&binding));
        if self.menu.is_some() {
            // Inside the menu only its own keys count; typing never reaches the search.
            return command.map_or(PickerAction::Continue, |command| self.run_in_menu(command));
        }
        if let Some(command) = command {
            return self.run(command);
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Backspace => {
                let mut shorter = self.query.clone();
                shorter.pop();
                self.set_query(shorter);
            }
            KeyCode::Char(letter) if !ctrl && self.query.chars().count() < MAX_QUERY_CHARS => {
                let longer = format!("{}{letter}", self.query);
                self.set_query(longer);
            }
            _ => {}
        }
        PickerAction::Continue
    }

    fn run(&mut self, command: PickerCommand) -> PickerAction {
        match command {
            PickerCommand::Paste => self.choose_selected(true),
            PickerCommand::CopyOnly => self.choose_selected(false),
            PickerCommand::Close => PickerAction::Quit,
            PickerCommand::Up => {
                self.move_selection_up();
                PickerAction::Continue
            }
            PickerCommand::Down => {
                self.move_selection_down();
                PickerAction::Continue
            }
            PickerCommand::ClearSearch => {
                self.set_query(String::new());
                PickerAction::Continue
            }
            PickerCommand::Pin => match self.selected_entry() {
                Some(entry) => PickerAction::TogglePin {
                    id: entry.id.clone(),
                },
                None => PickerAction::Continue,
            },
            PickerCommand::Actions => {
                self.open_menu();
                PickerAction::Continue
            }
        }
    }

    fn run_in_menu(&mut self, command: PickerCommand) -> PickerAction {
        let Some(menu) = self.menu.as_mut() else {
            return PickerAction::Continue;
        };
        match command {
            PickerCommand::Paste => return self.apply_selected_action(true),
            PickerCommand::CopyOnly => return self.apply_selected_action(false),
            PickerCommand::Up => menu.selected = menu.selected.saturating_sub(1),
            PickerCommand::Down => {
                menu.selected = (menu.selected + 1).min(menu.actions.len() - 1);
            }
            PickerCommand::Close | PickerCommand::Actions => self.menu = None,
            PickerCommand::ClearSearch | PickerCommand::Pin => {}
        }
        PickerAction::Continue
    }

    fn open_menu(&mut self) {
        let Some(entry) = self.selected_entry() else {
            return;
        };
        let actions = TextAction::offered_for(entry.kind);
        if actions.is_empty() {
            self.notice = Some("no actions for this kind of entry".into());
            return;
        }
        self.menu = Some(ActionsMenu {
            entry_id: entry.id.clone(),
            actions,
            selected: 0,
        });
    }

    /// Chooses the highlighted entry, as the paste or copy-only key would; also for
    /// a double click, which must not depend on how those keys are bound.
    pub fn choose_selected(&self, paste: bool) -> PickerAction {
        match self.selected_entry() {
            Some(entry) => PickerAction::Choose {
                id: entry.id.clone(),
                paste,
            },
            None => PickerAction::Continue,
        }
    }

    /// Highlights the row at `index` within `visible()`, as a mouse click does.
    /// Rows past the end are ignored so a stale click cannot select nothing.
    /// Swaps in a fresh list from the daemon (after a pin changed the order), keeping
    /// the search and, when it is still there, the highlighted entry.
    pub fn replace_entries(&mut self, entries: Vec<WireEntry>) {
        let selected_id = self.selected_entry().map(|entry| entry.id.clone());
        self.entries = entries;
        self.listed_at = Instant::now();
        self.refilter();
        let still_listed =
            selected_id.and_then(|id| self.visible().position(|entry| entry.id == id));
        if let Some(position) = still_listed {
            self.selected = position;
        }
    }

    pub fn select(&mut self, index: usize) {
        if index < self.matches.len() {
            self.selected = index;
        }
    }

    fn move_selection_up(&mut self) {
        self.selected = self.selected.saturating_sub(1);
    }

    fn move_selection_down(&mut self) {
        let last = self.matches.len().saturating_sub(1);
        self.selected = (self.selected + 1).min(last);
    }

    fn set_query(&mut self, query: String) {
        if query != self.query {
            self.query = query;
            self.refilter();
        }
    }

    /// Recomputes `matches` for the current query and puts the selection on the best match.
    fn refilter(&mut self) {
        self.selected = 0;

        if self.query.is_empty() {
            self.matches = (0..self.entries.len()).collect();
            return;
        }

        // Smart case: an all-lowercase query ignores case, any uppercase letter makes it exact.
        let pattern = Pattern::parse(&self.query, CaseMatching::Smart, Normalization::Smart);
        let mut char_buffer = Vec::new();
        let mut scored: Vec<(u32, usize)> = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                let haystack = Utf32Str::new(&entry.preview, &mut char_buffer);
                pattern
                    .score(haystack, &mut self.matcher)
                    .map(|score| (score, index))
            })
            .collect();

        // Best score first; equal scores keep recency order (lower index = newer).
        scored.sort_by(|(score_a, index_a), (score_b, index_b)| {
            score_b.cmp(score_a).then(index_a.cmp(index_b))
        });
        self.matches = scored.into_iter().map(|(_, index)| index).collect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::protocol::entry_id;
    use crate::keys::{PickerCommand, PickerKeys};

    fn entry(content: &str) -> WireEntry {
        WireEntry {
            id: entry_id(content),
            preview: content.to_owned(),
            size_bytes: content.len(),
            copied_at_ms: 0,
            kind: crate::domain::content_kind::classify(content),
            image_id: None,
            expires_in_ms: None,
            pinned: false,
        }
    }

    fn image_entry(image_id: &str) -> WireEntry {
        WireEntry {
            id: format!("wire-{image_id}"),
            preview: "image 4×2".into(),
            size_bytes: 100,
            copied_at_ms: 0,
            kind: crate::domain::content_kind::ContentKind::Image,
            image_id: Some(image_id.into()),
            expires_in_ms: None,
            pinned: false,
        }
    }

    fn picker(newest_first: &[&str]) -> PickerState {
        PickerState::new(newest_first.iter().map(|content| entry(content)).collect())
    }

    fn visible(state: &PickerState) -> Vec<&str> {
        state
            .visible()
            .map(|entry| entry.preview.as_str())
            .collect()
    }

    fn press(state: &mut PickerState, code: KeyCode) -> PickerAction {
        state.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn press_ctrl(state: &mut PickerState, letter: char) -> PickerAction {
        state.handle_key(KeyEvent::new(KeyCode::Char(letter), KeyModifiers::CONTROL))
    }

    fn pasted(id: String) -> PickerAction {
        PickerAction::Choose { id, paste: true }
    }

    fn type_text(state: &mut PickerState, text: &str) {
        for letter in text.chars() {
            press(state, KeyCode::Char(letter));
        }
    }

    #[test]
    fn empty_query_shows_everything_newest_first_with_top_selected() {
        let state = picker(&["newest", "middle", "oldest"]);

        assert_eq!(visible(&state), vec!["newest", "middle", "oldest"]);
        assert_eq!(state.selected_index(), Some(0));
    }

    #[test]
    fn fuzzy_query_finds_abbreviated_match() {
        let mut state = picker(&["git status", "json format", "hello world"]);

        type_text(&mut state, "jsnfmt");

        assert_eq!(visible(&state), vec!["json format"]);
        assert_eq!(state.query(), "jsnfmt");
    }

    #[test]
    fn contiguous_match_ranks_above_scattered_one() {
        let mut state = picker(&["c-o-n-f-i-g spread out", "config"]);

        type_text(&mut state, "config");

        assert_eq!(visible(&state), vec!["config", "c-o-n-f-i-g spread out"]);
    }

    #[test]
    fn equally_good_matches_keep_newest_first() {
        let mut state = picker(&["newer config note", "older config note"]);

        type_text(&mut state, "config");

        assert_eq!(
            visible(&state),
            vec!["newer config note", "older config note"]
        );
    }

    #[test]
    fn lowercase_query_ignores_case_but_uppercase_is_exact() {
        let mut state = picker(&["README", "readme"]);

        type_text(&mut state, "readme");
        assert_eq!(state.match_count(), 2);

        press_ctrl(&mut state, 'u');
        type_text(&mut state, "READ");
        assert_eq!(visible(&state), vec!["README"]);
    }

    #[test]
    fn backspace_widens_results_again() {
        let mut state = picker(&["abc", "xyz"]);
        type_text(&mut state, "abq");
        assert_eq!(state.match_count(), 0);

        press(&mut state, KeyCode::Backspace);

        assert_eq!(visible(&state), vec!["abc"]);
    }

    #[test]
    fn ctrl_u_clears_query() {
        let mut state = picker(&["abc", "xyz"]);
        type_text(&mut state, "abc");

        press_ctrl(&mut state, 'u');

        assert_eq!(state.query(), "");
        assert_eq!(state.match_count(), 2);
    }

    #[test]
    fn arrows_and_ctrl_keys_move_selection_within_bounds() {
        let mut state = picker(&["a", "b", "c"]);

        press(&mut state, KeyCode::Up);
        assert_eq!(state.selected_index(), Some(0));

        press(&mut state, KeyCode::Down);
        press_ctrl(&mut state, 'n');
        assert_eq!(state.selected_index(), Some(2));

        press(&mut state, KeyCode::Down);
        assert_eq!(state.selected_index(), Some(2));

        press_ctrl(&mut state, 'p');
        assert_eq!(state.selected_entry().unwrap().preview, "b");
    }

    #[test]
    fn changing_query_moves_selection_back_to_best_match() {
        let mut state = picker(&["apple", "apricot", "banana"]);
        press(&mut state, KeyCode::Down);
        press(&mut state, KeyCode::Down);

        type_text(&mut state, "ap");

        assert_eq!(state.selected_index(), Some(0));
    }

    #[test]
    fn enter_chooses_selected_entry_id() {
        let mut state = picker(&["first", "second"]);
        press(&mut state, KeyCode::Down);

        let action = press(&mut state, KeyCode::Enter);

        assert_eq!(action, pasted(entry_id("second")));
    }

    #[test]
    fn select_highlights_a_visible_row_and_ignores_rows_past_the_end() {
        let mut state = picker(&["first", "second", "third"]);

        state.select(2);
        assert_eq!(state.selected_entry().unwrap().preview, "third");

        state.select(7);
        assert_eq!(state.selected_entry().unwrap().preview, "third");
    }

    fn offered(content: &str) -> Vec<TextAction> {
        TextAction::offered_for(crate::domain::content_kind::classify(content))
    }

    #[test]
    fn tab_opens_the_actions_of_the_selected_entry() {
        let mut state = picker(&["https://example.com"]);

        assert_eq!(press(&mut state, KeyCode::Tab), PickerAction::Continue);
        assert_eq!(
            state.menu(),
            Some((offered("https://example.com").as_slice(), 0))
        );
    }

    #[test]
    fn the_menu_applies_the_highlighted_action_and_pastes_or_only_copies() {
        let mut state = picker(&["{\"a\":1}"]);
        let id = entry_id("{\"a\":1}");
        press(&mut state, KeyCode::Tab);
        press(&mut state, KeyCode::Down);

        assert_eq!(
            press(&mut state, KeyCode::Enter),
            PickerAction::Transform {
                id: id.clone(),
                action: TextAction::JsonMinify,
                paste: true
            }
        );
        let copy_only = state.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
        assert_eq!(
            copy_only,
            PickerAction::Transform {
                id,
                action: TextAction::JsonMinify,
                paste: false
            }
        );
    }

    #[test]
    fn up_and_down_stay_inside_the_menu() {
        let mut state = picker(&["plain"]);
        press(&mut state, KeyCode::Tab);
        press(&mut state, KeyCode::Up);
        assert_eq!(state.menu().unwrap().1, 0);
        for _ in 0..20 {
            press(&mut state, KeyCode::Down);
        }

        assert_eq!(state.menu().unwrap().1, offered("plain").len() - 1);
        state.menu_select(1);
        assert_eq!(state.menu().unwrap().1, 1);
        state.menu_select(99);
        assert_eq!(state.menu().unwrap().1, 1);
    }

    #[test]
    fn esc_or_tab_in_the_menu_goes_back_to_the_list() {
        let mut state = picker(&["plain"]);
        press(&mut state, KeyCode::Tab);

        assert_eq!(press(&mut state, KeyCode::Esc), PickerAction::Continue);
        assert_eq!(state.menu(), None);
        press(&mut state, KeyCode::Tab);
        assert_eq!(press(&mut state, KeyCode::Tab), PickerAction::Continue);
        assert_eq!(state.menu(), None);
        assert_eq!(press(&mut state, KeyCode::Esc), PickerAction::Quit);
    }

    #[test]
    fn typing_in_the_menu_leaves_the_search_alone() {
        let mut state = picker(&["plain"]);
        type_text(&mut state, "pl");
        press(&mut state, KeyCode::Tab);

        type_text(&mut state, "xyz");
        press(&mut state, KeyCode::Backspace);
        press_ctrl(&mut state, 'u');

        assert_eq!(state.query(), "pl");
    }

    #[test]
    fn entries_without_actions_explain_why_the_menu_does_not_open() {
        let mut secret = entry("hunter2");
        secret.kind = crate::domain::content_kind::ContentKind::Secret;
        let mut state = PickerState::new(vec![secret]);

        assert_eq!(press(&mut state, KeyCode::Tab), PickerAction::Continue);
        assert_eq!(state.menu(), None);
        assert_eq!(state.notice(), Some("no actions for this kind of entry"));

        type_text(&mut state, "zzz");
        press(&mut state, KeyCode::Tab);
        assert_eq!(state.menu(), None);
    }

    #[test]
    fn a_notice_lasts_until_the_next_key() {
        let mut state = picker(&["first"]);
        state.set_notice("secrets cannot be pinned".into());

        assert_eq!(state.notice(), Some("secrets cannot be pinned"));
        press(&mut state, KeyCode::Down);
        assert_eq!(state.notice(), None);
    }

    #[test]
    fn ctrl_t_asks_to_toggle_the_pin_of_the_selection() {
        let mut state = picker(&["first", "second"]);
        press(&mut state, KeyCode::Down);

        assert_eq!(
            press_ctrl(&mut state, 't'),
            PickerAction::TogglePin {
                id: entry_id("second")
            }
        );
    }

    #[test]
    fn ctrl_t_with_nothing_selected_does_nothing() {
        let mut state = picker(&["first"]);
        type_text(&mut state, "zzz");

        assert_eq!(press_ctrl(&mut state, 't'), PickerAction::Continue);
    }

    #[test]
    fn replacing_the_entries_keeps_the_search_and_the_selected_entry() {
        let mut state = picker(&["apple", "banana", "apricot"]);
        type_text(&mut state, "ap");
        press(&mut state, KeyCode::Down);
        let selected = state.selected_entry().unwrap().id.clone();

        let mut reordered = ["apricot", "zebra", "apple", "banana"].map(entry).to_vec();
        reordered[0].pinned = true;
        state.replace_entries(reordered);

        assert_eq!(state.query(), "ap");
        assert_eq!(state.selected_entry().unwrap().id, selected);
        assert_eq!(state.match_count(), 2);
        assert!(state.visible().any(|shown| shown.pinned));
    }

    #[test]
    fn replacing_the_entries_without_the_selected_one_selects_the_first() {
        let mut state = picker(&["gone", "stays"]);

        state.replace_entries(["stays"].map(entry).to_vec());

        assert_eq!(state.selected_entry().unwrap().preview, "stays");
    }

    #[test]
    fn default_keys_still_work_with_extra_modifiers_held() {
        // Before keys were configurable, modifiers other than Alt on Enter (and any on
        // the arrows and Esc) were ignored: Shift is often still held after typing.
        let mut state = picker(&["first", "second"]);
        let with = |code, modifiers| KeyEvent::new(code, modifiers);

        assert_eq!(
            state.handle_key(with(KeyCode::Down, KeyModifiers::SHIFT)),
            PickerAction::Continue
        );
        assert_eq!(state.selected_entry().unwrap().preview, "second");
        state.handle_key(with(KeyCode::Up, KeyModifiers::CONTROL));
        assert_eq!(state.selected_entry().unwrap().preview, "first");
        state.handle_key(with(
            KeyCode::Char('n'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        ));
        assert_eq!(state.selected_entry().unwrap().preview, "second");

        assert_eq!(
            state.handle_key(with(KeyCode::Enter, KeyModifiers::SHIFT)),
            pasted(entry_id("second"))
        );
        assert_eq!(
            state.handle_key(with(KeyCode::Enter, KeyModifiers::CONTROL)),
            pasted(entry_id("second"))
        );
        assert_eq!(
            state.handle_key(with(
                KeyCode::Enter,
                KeyModifiers::CONTROL | KeyModifiers::ALT
            )),
            PickerAction::Choose {
                id: entry_id("second"),
                paste: false
            }
        );
        assert_eq!(
            state.handle_key(with(KeyCode::Esc, KeyModifiers::SHIFT)),
            PickerAction::Quit
        );
    }

    #[test]
    fn an_exact_binding_beats_the_one_without_extra_modifiers() {
        let keys = custom_keys(&[(PickerCommand::CopyOnly, &["Ctrl+Enter"])]);
        let mut state = PickerState::with_keys(["first"].map(entry).to_vec(), keys);

        assert_eq!(
            state.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL)),
            PickerAction::Choose {
                id: entry_id("first"),
                paste: false
            }
        );
    }

    #[test]
    fn uppercase_letters_still_type_with_shift_held() {
        let mut state = picker(&["Abc"]);

        state.handle_key(KeyEvent::new(KeyCode::Char('A'), KeyModifiers::SHIFT));

        assert_eq!(state.query(), "A");
    }

    #[test]
    fn choosing_the_selection_directly_ignores_the_key_map() {
        // A double click chooses whatever keys.paste is bound to.
        let keys = custom_keys(&[(PickerCommand::Paste, &["Tab"])]);
        let mut state = PickerState::with_keys(["first", "second"].map(entry).to_vec(), keys);
        state.select(1);

        assert_eq!(state.choose_selected(true), pasted(entry_id("second")));
        assert_eq!(
            state.choose_selected(false),
            PickerAction::Choose {
                id: entry_id("second"),
                paste: false
            }
        );
    }

    fn custom_keys(settings: &[(PickerCommand, &[&str])]) -> PickerKeys {
        let texts: Vec<(PickerCommand, Vec<String>)> = settings
            .iter()
            .map(|(command, bindings)| {
                (
                    *command,
                    bindings.iter().map(|text| (*text).to_owned()).collect(),
                )
            })
            .collect();
        PickerKeys::from_texts(&texts).unwrap()
    }

    #[test]
    fn configured_keys_replace_the_defaults() {
        let entries = ["first", "second"].map(entry).to_vec();
        let keys = custom_keys(&[
            (PickerCommand::Paste, &["Tab"]),
            (PickerCommand::Down, &["Ctrl+J"]),
            (PickerCommand::Close, &["Ctrl+Q"]),
        ]);
        let mut state = PickerState::with_keys(entries, keys);

        state.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL));
        assert_eq!(press(&mut state, KeyCode::Enter), PickerAction::Continue);
        assert_eq!(press(&mut state, KeyCode::Esc), PickerAction::Continue);
        assert_eq!(press(&mut state, KeyCode::Tab), pasted(entry_id("second")));
        assert_eq!(press_ctrl(&mut state, 'q'), PickerAction::Quit);
    }

    #[test]
    fn shift_tab_from_a_terminal_matches_a_shift_tab_binding() {
        let keys = custom_keys(&[(PickerCommand::Up, &["Shift+Tab"])]);
        let mut state = PickerState::with_keys(["first", "second"].map(entry).to_vec(), keys);
        press(&mut state, KeyCode::Down);

        // Terminals report Shift+Tab as BackTab.
        state.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));

        assert_eq!(state.selected_entry().unwrap().preview, "first");
    }

    #[test]
    fn letters_still_type_into_the_search_when_keys_are_customized() {
        let keys = custom_keys(&[(PickerCommand::Paste, &["Ctrl+Enter"])]);
        let mut state = PickerState::with_keys(["abc", "xyz"].map(entry).to_vec(), keys);

        type_text(&mut state, "xy");

        assert_eq!(state.query(), "xy");
        assert_eq!(state.match_count(), 1);
    }

    #[test]
    fn alt_enter_chooses_selected_entry_to_copy_without_pasting() {
        let mut state = picker(&["first", "second"]);
        press(&mut state, KeyCode::Down);

        let action = state.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));

        assert_eq!(
            action,
            PickerAction::Choose {
                id: entry_id("second"),
                paste: false
            }
        );
    }

    #[test]
    fn alt_enter_with_no_matches_does_nothing() {
        let mut state = picker(&["abc"]);
        type_text(&mut state, "zzz");

        let action = state.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));

        assert_eq!(action, PickerAction::Continue);
    }

    #[test]
    fn enter_with_no_matches_does_nothing() {
        let mut state = picker(&["abc"]);
        type_text(&mut state, "zzz");

        assert_eq!(state.selected_entry(), None);
        assert_eq!(press(&mut state, KeyCode::Enter), PickerAction::Continue);
    }

    #[test]
    fn escape_and_ctrl_c_quit() {
        let mut state = picker(&["abc"]);

        assert_eq!(press(&mut state, KeyCode::Esc), PickerAction::Quit);
        assert_eq!(press_ctrl(&mut state, 'c'), PickerAction::Quit);
    }

    #[test]
    fn ctrl_letters_are_not_typed_into_query() {
        let mut state = picker(&["abc"]);

        press_ctrl(&mut state, 'n');

        assert_eq!(state.query(), "");
    }

    #[test]
    fn query_is_capped_so_huge_pastes_cannot_freeze_the_picker() {
        let mut state = picker(&["abc"]);

        type_text(&mut state, &"a".repeat(MAX_QUERY_CHARS + 50));

        assert_eq!(state.query().chars().count(), MAX_QUERY_CHARS);
    }

    #[test]
    fn documented_search_operators_work() {
        let entries = ["foo bar", "foo baz", "bar foo"];
        let filtered = |query: &str| {
            let mut state = picker(&entries);
            type_text(&mut state, query);
            let mut found: Vec<String> = state.visible().map(|e| e.preview.clone()).collect();
            found.sort();
            found
        };

        assert_eq!(filtered("foo !baz"), vec!["bar foo", "foo bar"]);
        assert_eq!(filtered("^bar"), vec!["bar foo"]);
        assert_eq!(filtered("baz$"), vec!["foo baz"]);
        // "fob" matches "foo bar" fuzzily, but no entry contains the exact text "fob".
        assert!(!filtered("fob").is_empty());
        assert!(filtered("'fob").is_empty());
    }

    #[test]
    fn empty_history_has_no_selection() {
        let state = picker(&[]);

        assert_eq!(state.selected_index(), None);
        assert_eq!(state.total_count(), 0);
    }

    #[test]
    fn selected_image_entry_id_is_only_set_for_image_entries() {
        let mut state = PickerState::new(vec![image_entry("pixels"), entry("text")]);

        assert_eq!(state.selected_image_entry_id(), Some("wire-pixels"));

        press(&mut state, KeyCode::Down);
        assert_eq!(state.selected_image_entry_id(), None);
    }

    #[test]
    fn image_entries_are_found_by_their_preview_and_chosen_by_wire_id() {
        let mut state = PickerState::new(vec![entry("notes"), image_entry("pixels")]);

        type_text(&mut state, "image");

        assert_eq!(state.match_count(), 1);
        assert_eq!(
            press(&mut state, KeyCode::Enter),
            pasted("wire-pixels".into())
        );
    }

    fn secret_entry(secret: &str) -> WireEntry {
        let copied_at = std::time::SystemTime::UNIX_EPOCH;
        let history_entry = crate::domain::history::ClipboardEntry {
            content: secret.into(),
            copied_at,
            expires_at: Some(copied_at + std::time::Duration::from_secs(30)),
            pinned: false,
        };
        crate::ipc::protocol::wire_entry(&history_entry, copied_at)
    }

    #[test]
    fn secrets_are_searchable_only_by_their_mask_and_chosen_by_id() {
        let mut state = PickerState::new(vec![secret_entry("hunter2"), entry("notes")]);

        type_text(&mut state, "hunter");
        assert_eq!(state.match_count(), 0);

        press_ctrl(&mut state, 'u');
        type_text(&mut state, "secret");
        assert_eq!(state.match_count(), 1);
        assert_eq!(
            press(&mut state, KeyCode::Enter),
            pasted(entry_id("hunter2"))
        );
    }

    #[test]
    fn secret_time_left_counts_down_from_when_the_list_arrived() {
        let state = PickerState::new(vec![secret_entry("hunter2"), entry("notes")]);
        let secret = state.visible().next().unwrap();
        let notes = state.visible().nth(1).unwrap();

        assert_eq!(state.secret_seconds_left(secret, 0), Some(30));
        assert_eq!(state.secret_seconds_left(secret, 12_300), Some(18));
        assert_eq!(state.secret_seconds_left(secret, 31_000), Some(0));
        assert_eq!(state.secret_seconds_left(notes, 0), None);
    }
}
