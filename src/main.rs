//! Clipboard daemon: watches the system clipboard and prints every new text value.

use std::io;
use std::process::ExitCode;
use std::time::Duration;

use arboard::Clipboard;
use clipboard_master::{CallbackResult, ClipboardHandler, Master};
use clipboardx::config::{self, Config};
use clipboardx::history::{History, PushOutcome, preview};

const PREVIEW_MAX_CHARS: usize = 80;

/// Reacts to clipboard change notifications by reading the new value into the history.
struct ClipboardWatcher {
    clipboard: Clipboard,
    history: History,
    config: Config,
}

impl ClipboardWatcher {
    fn new(config: Config) -> Result<Self, arboard::Error> {
        Ok(Self {
            clipboard: Clipboard::new()?,
            history: History::new(config.max_entries, config.max_entry_bytes),
            config,
        })
    }

    fn report(&self, outcome: PushOutcome, content: &str) {
        let label = match outcome {
            PushOutcome::Added => "new",
            PushOutcome::MovedToFront => "repeat",
            PushOutcome::Ignored => return,
            PushOutcome::TooLarge => {
                eprintln!(
                    "[ skip ] entry of {} KB exceeds history.max_entry_size_kb ({} KB)",
                    content.len().div_ceil(1_024),
                    self.config.max_entry_bytes / 1_024
                );
                return;
            }
        };
        println!(
            "[{label:>6}] ({} stored) {}",
            self.history.len(),
            preview(content, PREVIEW_MAX_CHARS)
        );
    }
}

impl ClipboardHandler for ClipboardWatcher {
    fn on_clipboard_change(&mut self) -> CallbackResult {
        match self.clipboard.get_text() {
            Ok(text) => {
                let outcome = self.history.push(text.clone());
                self.report(outcome, &text);
            }
            // Images and other non-text formats arrive here; they are supported in a later phase.
            Err(arboard::Error::ContentNotAvailable) => {
                eprintln!("[ skip ] clipboard holds non-text content");
            }
            Err(read_error) => {
                eprintln!("[ error] could not read clipboard: {read_error}");
            }
        }
        CallbackResult::Next
    }

    // The library default (500 ms) drops changes when the user copies several things quickly.
    fn sleep_interval(&self) -> Duration {
        Duration::from_millis(self.config.watch_interval_ms)
    }

    fn on_clipboard_error(&mut self, watch_error: io::Error) -> CallbackResult {
        eprintln!("[ error] clipboard watcher failed: {watch_error}");
        CallbackResult::StopWithError(watch_error)
    }
}

fn load_config() -> Result<Config, String> {
    let config_path = config::default_path()
        .ok_or("cannot locate config directory: neither XDG_CONFIG_HOME nor HOME is set")?;

    let loaded =
        config::load_or_create(&config_path).map_err(|load_error| load_error.to_string())?;

    println!("clipboardx: config {}", config_path.display());
    for warning in &loaded.warnings {
        eprintln!("[ warn ] {warning}");
    }
    Ok(loaded.config)
}

fn main() -> ExitCode {
    let config = match load_config() {
        Ok(config) => config,
        Err(config_error) => {
            eprintln!("{config_error}");
            return ExitCode::FAILURE;
        }
    };

    let watcher = match ClipboardWatcher::new(config) {
        Ok(watcher) => watcher,
        Err(open_error) => {
            eprintln!("could not open the system clipboard: {open_error}");
            return ExitCode::FAILURE;
        }
    };

    let mut master = match Master::new(watcher) {
        Ok(master) => master,
        Err(monitor_error) => {
            eprintln!("could not start clipboard monitor: {monitor_error}");
            return ExitCode::FAILURE;
        }
    };

    println!("clipboardx: watching the clipboard (Ctrl+C to stop)");
    match master.run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(run_error) => {
            eprintln!("clipboard monitor stopped: {run_error}");
            ExitCode::FAILURE
        }
    }
}
