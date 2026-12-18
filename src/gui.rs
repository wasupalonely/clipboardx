//! Graphical picker: a small window that lists the history like the terminal picker,
//! for opening from a keyboard shortcut without a terminal.

mod app;
mod logic;
mod placement;

use std::process::ExitCode;

use eframe::egui::{self, ViewportBuilder};

use self::app::{Content, PickerWindow};
use crate::config::{self, MAX_ENTRIES_RANGE};
use crate::ipc::client;
use crate::paths;
use crate::picker::state::PickerState;

const WINDOW_SIZE: [f32; 2] = [640.0, 420.0];

fn window_viewport(position: Option<(i32, i32)>) -> ViewportBuilder {
    let viewport = ViewportBuilder::default()
        .with_title("clipboardx")
        .with_app_id("clipboardx")
        .with_inner_size(WINDOW_SIZE)
        .with_resizable(false)
        .with_decorations(false)
        .with_transparent(true)
        .with_always_on_top()
        .with_taskbar(false);
    match position {
        Some((x, y)) => viewport.with_position([x as f32, y as f32]),
        None => viewport,
    }
}

/// Centered on the monitor under the mouse pointer, when the X server can say which.
fn window_position() -> Option<(i32, i32)> {
    let (pointer, monitors) = placement::pointer_and_monitors()?;
    let window = (WINDOW_SIZE[0] as u32, WINDOW_SIZE[1] as u32);
    placement::centered_on_pointer_monitor(pointer, &monitors, window)
}

/// Opens the picker window. Problems reaching the daemon are shown in the window
/// itself: started from a shortcut, there is no terminal to print them to.
pub fn run() -> ExitCode {
    let Some(socket) = paths::daemon_socket() else {
        eprintln!("cannot locate runtime directory: XDG_RUNTIME_DIR is not set");
        return ExitCode::FAILURE;
    };
    let (config, config_error) = config::load_for_picker();
    let content = match client::list_entries(&socket, *MAX_ENTRIES_RANGE.end() as usize) {
        Ok(entries) if entries.is_empty() => {
            Content::Message("The clipboard history is empty: copy something first.".into())
        }
        Ok(entries) => Content::History(PickerState::with_keys(entries, config.picker_keys)),
        Err(list_error) => Content::Message(list_error.to_string()),
    };

    let position = window_position();
    let options = eframe::NativeOptions {
        viewport: window_viewport(position),
        // Only when the pointer's monitor is unknown: the toolkit then picks one.
        centered: position.is_none(),
        ..Default::default()
    };
    let launched = eframe::run_native(
        "clipboardx",
        options,
        Box::new(|creation| {
            creation.egui_ctx.set_visuals(egui::Visuals::dark());
            Ok(Box::new(PickerWindow::new(socket, content, config_error)))
        }),
    );
    match launched {
        Ok(()) => ExitCode::SUCCESS,
        Err(window_error) => {
            eprintln!("cannot open the picker window: {window_error}");
            ExitCode::FAILURE
        }
    }
}
