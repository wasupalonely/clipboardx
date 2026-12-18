//! Terminal picker: draws the history, reads keys, and asks the daemon to copy the choice.

pub(crate) mod format;
mod render;
pub(crate) mod state;

use std::io;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{self, Event, KeyEventKind};
use ratatui_image::picker::Picker;

use self::render::{ThumbnailCache, render};
use self::state::{PickerAction, PickerState};
use crate::config::{self, MAX_ENTRIES_RANGE};
use crate::ipc::client;
use crate::paths;

/// Opens the picker and copies the chosen entry through the daemon.
pub fn run() -> ExitCode {
    let Some(socket) = paths::daemon_socket() else {
        eprintln!("cannot locate runtime directory: XDG_RUNTIME_DIR is not set");
        return ExitCode::FAILURE;
    };

    let entries = match client::list_entries(&socket, *MAX_ENTRIES_RANGE.end() as usize) {
        Ok(entries) => entries,
        Err(list_error) => {
            eprintln!("{list_error}");
            return ExitCode::FAILURE;
        }
    };
    if entries.is_empty() {
        eprintln!("the clipboard history is empty: copy something first");
        return ExitCode::SUCCESS;
    }

    let (config, config_error) = config::load_for_picker();
    if let Some(config_error) = config_error {
        eprintln!("{config_error}");
    }
    let mut state = PickerState::with_keys(entries, config.picker_keys);
    let chosen = match ratatui::run(|terminal| {
        let mut thumbnails = ThumbnailCache::over_ipc(socket.clone());
        event_loop(terminal, &socket, &mut state, &mut thumbnails)
    }) {
        Ok(chosen) => chosen,
        Err(terminal_error) => {
            eprintln!("terminal error: {terminal_error}");
            return ExitCode::FAILURE;
        }
    };

    let Choice { id, paste } = match chosen {
        Outcome::Quit => return ExitCode::SUCCESS,
        Outcome::Transformed => {
            eprintln!("copied to clipboard");
            return ExitCode::SUCCESS;
        }
        Outcome::Chosen(choice) => choice,
    };
    match client::copy_entry(&socket, &id, paste) {
        Ok(()) => {
            eprintln!("copied to clipboard");
            ExitCode::SUCCESS
        }
        Err(copy_error) => {
            eprintln!("{copy_error}");
            ExitCode::FAILURE
        }
    }
}

/// Asks the terminal which image protocol it speaks (Kitty, Sixel, iTerm2).
/// The query writes escape codes and reads the reply from stdin, so it must run after
/// raw mode is on and before the first key is read. Terminals that answer nothing
/// useful, such as GNOME Terminal, get unicode half-blocks instead.
fn detect_graphics() -> Picker {
    if !should_query_terminal(|name| std::env::var_os(name).is_some()) {
        return Picker::halfblocks();
    }
    Picker::from_query_stdio().unwrap_or_else(|_| Picker::halfblocks())
}

/// VTE terminals (GNOME Terminal, Tilix, ...) never answer the graphics query, which
/// would add a ~2 s timeout; terminals that identify themselves as graphics-capable
/// are queried even when VTE variables leak into their environment.
fn should_query_terminal(is_set: impl Fn(&str) -> bool) -> bool {
    let graphics_terminal = ["KITTY_WINDOW_ID", "WEZTERM_EXECUTABLE", "ITERM_SESSION_ID"]
        .iter()
        .any(|name| is_set(name));
    graphics_terminal || !is_set("VTE_VERSION")
}

const REDRAW_INTERVAL: Duration = Duration::from_secs(1);

/// Pins or unpins `id` through the daemon and shows the list in its new order.
pub(crate) fn toggle_pin_and_relist(
    socket: &Path,
    state: &mut PickerState,
    id: &str,
) -> Result<(), crate::ipc::IpcError> {
    client::toggle_pin(socket, id)?;
    let entries = client::list_entries(socket, *MAX_ENTRIES_RANGE.end() as usize)?;
    state.replace_entries(entries);
    Ok(())
}

/// The entry the user picked and whether to paste it after copying.
struct Choice {
    id: String,
    paste: bool,
}

/// How the picker ended.
enum Outcome {
    Quit,
    /// Copied (and maybe pasted) after the terminal is restored.
    Chosen(Choice),
    /// A transformed entry is already on the clipboard.
    Transformed,
}

/// Runs the picker until the user picks an entry, applies an action or quits.
fn event_loop(
    terminal: &mut DefaultTerminal,
    socket: &Path,
    state: &mut PickerState,
    thumbnails: &mut ThumbnailCache,
) -> io::Result<Outcome> {
    loop {
        // Outside `draw`: the query writes escape codes and reads the reply from stdin.
        if thumbnails.needs_graphics() && state.selected_image_entry_id().is_some() {
            thumbnails.set_graphics(detect_graphics());
        }
        terminal.draw(|frame| render(frame, state, thumbnails))?;

        // Wake up every second even without input, so secret countdowns keep ticking.
        if !event::poll(REDRAW_INTERVAL)? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        // Some terminals also report key releases; acting on both would double every key.
        if key.kind != KeyEventKind::Press {
            continue;
        }
        match state.handle_key(key) {
            PickerAction::Continue => {}
            PickerAction::Quit => return Ok(Outcome::Quit),
            PickerAction::Choose { id, paste } => {
                return Ok(Outcome::Chosen(Choice { id, paste }));
            }
            // Sent from inside the picker so a failure is shown here, and the user can
            // pick another action, instead of after the picker is gone.
            PickerAction::Transform { id, action, paste } => {
                match client::transform_entry(socket, &id, action, paste) {
                    Ok(()) => return Ok(Outcome::Transformed),
                    Err(transform_error) => state.set_notice(transform_error.to_string()),
                }
            }
            PickerAction::TogglePin { id } => {
                if let Err(pin_error) = toggle_pin_and_relist(socket, state, &id) {
                    state.set_notice(pin_error.to_string());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_with(names: &'static [&'static str]) -> impl Fn(&str) -> bool {
        move |name| names.contains(&name)
    }

    #[test]
    fn vte_terminals_skip_the_graphics_query() {
        assert!(!should_query_terminal(env_with(&["VTE_VERSION"])));
    }

    #[test]
    fn graphics_terminals_are_queried_even_with_vte_variables() {
        assert!(should_query_terminal(env_with(&[
            "VTE_VERSION",
            "KITTY_WINDOW_ID"
        ])));
    }

    #[test]
    fn unknown_terminals_are_queried() {
        assert!(should_query_terminal(env_with(&[])));
    }
}
