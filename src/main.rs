//! Command-line entry point: dispatches to the daemon or the picker.

use std::process::ExitCode;

use clipboardx::{daemon, gui, picker};

const USAGE: &str = "\
Usage: clipboardx [COMMAND]

Commands:
  pick      Open the history picker in the terminal (default)
  gui       Open the history picker in a small window
  daemon    Watch the clipboard and record history
  help      Show this message";

fn main() -> ExitCode {
    let command = std::env::args().nth(1);

    match command.as_deref() {
        None | Some("pick") => picker::run(),
        Some("gui") => gui::run(),
        Some("daemon") => daemon::run(),
        Some("help" | "-h" | "--help") => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Some(unknown) => {
            eprintln!("unknown command `{unknown}`\n\n{USAGE}");
            ExitCode::from(2)
        }
    }
}
