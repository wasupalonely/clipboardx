//! Clipboard daemon: watches the system clipboard and prints every new text value.

use std::io;
use std::process::ExitCode;
use std::time::Duration;

use arboard::Clipboard;
use clipboard_master::{CallbackResult, ClipboardHandler, Master};
use clipboardx::config::{self, Config};
use clipboardx::history::{PushOutcome, preview};
use clipboardx::paths;
use clipboardx::recorder::Recorder;
use clipboardx::sqlite_store::SqliteStore;

const PREVIEW_MAX_CHARS: usize = 80;

/// Reacts to clipboard change notifications by reading the new value into the history.
struct ClipboardWatcher {
    clipboard: Clipboard,
    recorder: Recorder<SqliteStore>,
    config: Config,
}

impl ClipboardWatcher {
    fn new(config: Config, recorder: Recorder<SqliteStore>) -> Result<Self, arboard::Error> {
        Ok(Self {
            clipboard: Clipboard::new()?,
            recorder,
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
            self.recorder.history().len(),
            preview(content, PREVIEW_MAX_CHARS)
        );
    }
}

impl ClipboardHandler for ClipboardWatcher {
    fn on_clipboard_change(&mut self) -> CallbackResult {
        match self.clipboard.get_text() {
            Ok(text) => match self.recorder.record(text.clone()) {
                Ok(outcome) => self.report(outcome, &text),
                // The value is still in memory for this session; only persistence failed.
                Err(store_error) => eprintln!("[ error] could not save entry: {store_error}"),
            },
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
    let config_path = paths::config_file()
        .ok_or("cannot locate config directory: neither XDG_CONFIG_HOME nor HOME is set")?;

    let loaded =
        config::load_or_create(&config_path).map_err(|load_error| load_error.to_string())?;

    println!("clipboardx: config {}", config_path.display());
    for warning in &loaded.warnings {
        eprintln!("[ warn ] {warning}");
    }
    Ok(loaded.config)
}

fn open_recorder(config: &Config) -> Result<Recorder<SqliteStore>, String> {
    let db_path = paths::history_db()
        .ok_or("cannot locate data directory: neither XDG_DATA_HOME nor HOME is set")?;

    let store = SqliteStore::open(&db_path).map_err(|store_error| store_error.to_string())?;
    let (recorder, removed) = Recorder::open(store, config.max_entries, config.max_entry_bytes)
        .map_err(|store_error| store_error.to_string())?;

    println!(
        "clipboardx: history {} ({} entries restored)",
        db_path.display(),
        recorder.history().len()
    );
    if removed > 0 {
        eprintln!("[ warn ] removed {removed} old entries to respect history.max_entries");
    }
    Ok(recorder)
}

fn main() -> ExitCode {
    let config = match load_config() {
        Ok(config) => config,
        Err(config_error) => {
            eprintln!("{config_error}");
            return ExitCode::FAILURE;
        }
    };

    let recorder = match open_recorder(&config) {
        Ok(recorder) => recorder,
        Err(store_error) => {
            eprintln!("{store_error}");
            return ExitCode::FAILURE;
        }
    };

    let watcher = match ClipboardWatcher::new(config, recorder) {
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
