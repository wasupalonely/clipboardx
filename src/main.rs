//! Command-line entry point: dispatches to the daemon or the picker.

use std::process::ExitCode;

use clipboardx::daemon;

const USAGE: &str = "\
Usage: clipboardx [COMMAND]

Commands:
  pick      Open the history picker (default)
  daemon    Watch the clipboard and record history
  help      Show this message";

fn main() -> ExitCode {
    let command = std::env::args().nth(1);

    match command.as_deref() {
        None | Some("pick") => {
            eprintln!("the picker is not available yet");
            ExitCode::FAILURE
        }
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
