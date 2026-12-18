//! Graphical picker: a small window that lists the history like the terminal picker,
//! for opening from a keyboard shortcut without a terminal.

mod app;
mod logic;

use std::process::ExitCode;

use eframe::egui::{self, ViewportBuilder};

use self::app::{Content, PickerWindow};
use crate::config::MAX_ENTRIES_RANGE;
use crate::ipc::client;
use crate::paths;
use crate::picker::state::PickerState;

const WINDOW_SIZE: [f32; 2] = [640.0, 420.0];

/// Opens the picker window. Problems reaching the daemon are shown in the window
/// itself: started from a shortcut, there is no terminal to print them to.
pub fn run() -> ExitCode {
    let Some(socket) = paths::daemon_socket() else {
        eprintln!("cannot locate runtime directory: XDG_RUNTIME_DIR is not set");
        return ExitCode::FAILURE;
    };
    let content = match client::list_entries(&socket, *MAX_ENTRIES_RANGE.end() as usize) {
        Ok(entries) if entries.is_empty() => {
            Content::Message("The clipboard history is empty: copy something first.".into())
        }
        Ok(entries) => Content::History(PickerState::new(entries)),
        Err(list_error) => Content::Message(list_error.to_string()),
    };

    let options = eframe::NativeOptions {
        viewport: ViewportBuilder::default()
            .with_title("clipboardx")
            .with_app_id("clipboardx")
            .with_inner_size(WINDOW_SIZE)
            .with_resizable(false)
            .with_decorations(false)
            .with_transparent(true)
            .with_always_on_top()
            .with_taskbar(false),
        centered: true,
        ..Default::default()
    };
    let launched = eframe::run_native(
        "clipboardx",
        options,
        Box::new(|creation| {
            creation.egui_ctx.set_visuals(egui::Visuals::dark());
            Ok(Box::new(PickerWindow::new(socket, content)))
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
