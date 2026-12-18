//! The long-running daemon: records every clipboard change and serves clients.
//!
//! Two threads share the history:
//! - the main thread runs the X11 clipboard watcher and records new values;
//! - a socket thread answers clients (list entries, copy one back to the clipboard).
//!
//! On X11 the program that sets the clipboard must stay alive to serve pastes,
//! which is why copying goes through the daemon instead of the short-lived picker.

use std::io;
use std::process::ExitCode;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use arboard::Clipboard;
use clipboard_master::{CallbackResult, ClipboardHandler, Master};

use crate::config::{self, Config};
use crate::history::{PushOutcome, preview};
use crate::ipc::{DaemonBackend, SocketServer, WireEntry, entry_id, wire_entry};
use crate::paths;
use crate::recorder::Recorder;
use crate::sqlite_store::SqliteStore;

const PREVIEW_MAX_CHARS: usize = 80;

type SharedRecorder = Arc<Mutex<Recorder<SqliteStore>>>;

/// Locks the shared history. A poisoned lock means another thread panicked mid-update;
/// the history itself is still usable, so recover it instead of crashing the daemon.
fn lock_recorder(recorder: &SharedRecorder) -> MutexGuard<'_, Recorder<SqliteStore>> {
    recorder
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Reacts to clipboard change notifications by reading the new value into the history.
struct ClipboardWatcher {
    clipboard: Clipboard,
    recorder: SharedRecorder,
    config: Config,
}

impl ClipboardWatcher {
    fn report(&self, outcome: PushOutcome, content: &str, stored: usize) {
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
            "[{label:>6}] ({stored} stored) {}",
            preview(content, PREVIEW_MAX_CHARS)
        );
    }
}

impl ClipboardHandler for ClipboardWatcher {
    fn on_clipboard_change(&mut self) -> CallbackResult {
        match self.clipboard.get_text() {
            Ok(text) => {
                let mut recorder = lock_recorder(&self.recorder);
                let recorded = recorder.record(text.clone());
                let stored = recorder.history().len();
                drop(recorder);

                match recorded {
                    Ok(outcome) => self.report(outcome, &text, stored),
                    // The value is still in memory for this session; only persistence failed.
                    Err(store_error) => eprintln!("[ error] could not save entry: {store_error}"),
                }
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

/// Answers client requests from the shared history.
struct HistoryBackend {
    recorder: SharedRecorder,
    clipboard: Mutex<Clipboard>,
}

impl DaemonBackend for HistoryBackend {
    fn list(&self, limit: usize) -> Result<Vec<WireEntry>, String> {
        let recorder = lock_recorder(&self.recorder);
        Ok(recorder
            .history()
            .iter()
            .take(limit)
            .map(wire_entry)
            .collect())
    }

    fn copy(&self, id: &str) -> Result<(), String> {
        let content = lock_recorder(&self.recorder)
            .history()
            .iter()
            .find(|entry| entry_id(&entry.content) == id)
            .map(|entry| entry.content.clone())
            .ok_or("no history entry with that id; it may have been removed")?;

        // Setting the clipboard triggers the watcher, which moves this entry to the front.
        self.clipboard
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .set_text(content)
            .map_err(|set_error| format!("cannot set clipboard: {set_error}"))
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

fn bind_socket() -> Result<SocketServer, String> {
    let socket = paths::daemon_socket()
        .ok_or("cannot locate runtime directory: XDG_RUNTIME_DIR is not set")?;
    let server = SocketServer::bind(&socket).map_err(|bind_error| bind_error.to_string())?;
    println!("clipboardx: listening on {}", socket.display());
    Ok(server)
}

fn start() -> Result<Master<ClipboardWatcher>, String> {
    let config = load_config()?;
    // Bind first: if another daemon is running, stop before touching the database.
    let server = bind_socket()?;
    let recorder: SharedRecorder = Arc::new(Mutex::new(open_recorder(&config)?));

    let open_clipboard = |purpose: &str| {
        Clipboard::new()
            .map_err(|open_error| format!("cannot open clipboard ({purpose}): {open_error}"))
    };
    let backend = HistoryBackend {
        recorder: Arc::clone(&recorder),
        clipboard: Mutex::new(open_clipboard("serving copies")?),
    };
    let watcher = ClipboardWatcher {
        clipboard: open_clipboard("watching")?,
        recorder,
        config,
    };

    std::thread::Builder::new()
        .name("clipboardx-socket".into())
        .spawn(move || server.run(&backend))
        .map_err(|spawn_error| format!("cannot start socket thread: {spawn_error}"))?;

    Master::new(watcher)
        .map_err(|monitor_error| format!("cannot start clipboard monitor: {monitor_error}"))
}

/// Runs the daemon until the clipboard watcher stops.
pub fn run() -> ExitCode {
    let mut master = match start() {
        Ok(master) => master,
        Err(start_error) => {
            eprintln!("{start_error}");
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
