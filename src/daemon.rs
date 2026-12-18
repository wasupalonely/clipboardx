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
use crate::history::{EntryContent, PushOutcome, SizeLimits};
use crate::image_store::{ImageStore, encode_image};
use crate::ipc::{DaemonBackend, SocketServer, WireEntry, content_id, wire_entry};
use crate::paths;
use crate::recorder::{Recorder, RecorderError};
use crate::sqlite_store::{SqliteStore, StoreError};

/// Image files live next to the database, in their own private directory.
const IMAGES_DIR_NAME: &str = "images";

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
    fn report(&self, outcome: PushOutcome, content: &EntryContent, stored: usize) {
        let label = match outcome {
            PushOutcome::Added => "new",
            PushOutcome::MovedToFront => "repeat",
            PushOutcome::Ignored => return,
            PushOutcome::TooLarge => {
                self.report_too_large(content);
                return;
            }
        };
        println!(
            "[{label:>6}] ({stored} stored) {}",
            content.preview(PREVIEW_MAX_CHARS)
        );
    }

    fn report_too_large(&self, content: &EntryContent) {
        match content {
            EntryContent::Text(text) => eprintln!(
                "[ skip ] entry of {} KB exceeds history.max_entry_size_kb ({} KB)",
                text.len().div_ceil(1_024),
                self.config.max_entry_bytes / 1_024
            ),
            EntryContent::Image(image) => eprintln!(
                "[ skip ] {} of {} KB exceeds history.max_image_size_kb ({} KB)",
                image.summary(),
                image.png_bytes.div_ceil(1_024),
                self.config.max_image_bytes / 1_024
            ),
        }
    }

    fn capture_text(&self, text: String) {
        let content = EntryContent::Text(text.clone());
        let mut recorder = lock_recorder(&self.recorder);
        let recorded = recorder.record(text);
        let stored = recorder.history().len();
        drop(recorder);
        self.finish_capture(recorded, &content, stored);
    }

    /// Reached when the clipboard holds no text; images are the other supported format.
    fn capture_image(&mut self, text_error: arboard::Error) {
        let image_data = match self.clipboard.get_image() {
            Ok(image_data) => image_data,
            Err(arboard::Error::ContentNotAvailable) => {
                match text_error {
                    arboard::Error::ContentNotAvailable => {
                        eprintln!("[ skip ] clipboard holds neither text nor an image");
                    }
                    // Not an image either: the text read failed for a real reason.
                    other => eprintln!("[ error] could not read clipboard: {other}"),
                }
                return;
            }
            Err(read_error) => {
                eprintln!("[ error] could not read image from clipboard: {read_error}");
                return;
            }
        };

        // Encoding is the slow part, so it runs before taking the shared lock.
        let encoded = match encode_image(
            image_data.width,
            image_data.height,
            image_data.bytes.into_owned(),
        ) {
            Ok(encoded) => encoded,
            Err(encode_error) => {
                eprintln!("[ error] could not process copied image: {encode_error}");
                return;
            }
        };

        let mut recorder = lock_recorder(&self.recorder);
        let recorded = recorder.record_image(&encoded);
        let stored = recorder.history().len();
        drop(recorder);
        self.finish_capture(recorded, &EntryContent::Image(encoded.info), stored);
    }

    fn finish_capture(
        &self,
        recorded: Result<PushOutcome, RecorderError<StoreError>>,
        content: &EntryContent,
        stored: usize,
    ) {
        match recorded {
            Ok(outcome) => self.report(outcome, content, stored),
            // The value is still in memory for this session; only persistence failed.
            Err(record_error) => eprintln!("[ error] {record_error}"),
        }
    }
}

impl ClipboardHandler for ClipboardWatcher {
    fn on_clipboard_change(&mut self) -> CallbackResult {
        match self.clipboard.get_text() {
            Ok(text) => self.capture_text(text),
            // On X11, arboard reports an image-only clipboard either as ContentNotAvailable
            // or as a generic "incorrect type received" error, so any text failure falls
            // back to reading an image.
            Err(text_error) => self.capture_image(text_error),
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
            .find(|entry| content_id(&entry.content) == id)
            .map(|entry| entry.content.clone())
            .ok_or("no history entry with that id; it may have been removed")?;
        let EntryContent::Text(text) = content else {
            return Err("copying images back is not supported yet".into());
        };

        // Setting the clipboard triggers the watcher, which moves this entry to the front.
        self.clipboard
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .set_text(text)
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
    let images_dir = db_path.with_file_name(IMAGES_DIR_NAME);
    let images = ImageStore::open(&images_dir).map_err(|store_error| store_error.to_string())?;
    let limits = SizeLimits {
        max_text_bytes: config.max_entry_bytes,
        max_image_bytes: config.max_image_bytes,
    };
    let (recorder, removed) = Recorder::open(store, images, config.max_entries, limits)
        .map_err(|recorder_error| recorder_error.to_string())?;

    println!(
        "clipboardx: history {} ({} entries restored)",
        db_path.display(),
        recorder.history().len()
    );
    if removed > 0 {
        eprintln!("[ warn ] removed {removed} old entries to respect history.max_entries");
    }
    // Crashes or failed deletions can leave image files no entry refers to.
    match recorder.remove_orphan_images() {
        Ok(0) => {}
        Ok(orphans) => eprintln!("[ warn ] removed {orphans} unreferenced image files"),
        Err(cleanup_error) => {
            eprintln!(
                "[ warn ] could not clean {}: {cleanup_error}",
                images_dir.display()
            );
        }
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
