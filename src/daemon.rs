//! The long-running daemon: records every clipboard change and serves clients.
//!
//! Three threads share the history:
//! - the main thread runs the X11 clipboard watcher and records new values;
//! - a socket thread answers clients (list entries, copy one back to the clipboard);
//! - an expiry thread forgets secrets when their time is up.
//!
//! On X11 the program that sets the clipboard must stay alive to serve pastes,
//! which is why copying goes through the daemon instead of the short-lived picker.

mod backend;
mod expiry;
mod focus;
mod hotkey;
mod password_hint;
mod paste;
mod watcher;

use std::path::Path;
use std::process::ExitCode;
use std::sync::{Arc, Mutex, MutexGuard};

use arboard::Clipboard;
use clipboard_master::Master;

use self::backend::HistoryBackend;
use self::focus::FocusProbe;
use self::password_hint::PasswordHintProbe;
use self::watcher::ClipboardWatcher;
use crate::config::{self, Config};
use crate::domain::history::SizeLimits;
use crate::domain::recorder::Recorder;
use crate::ipc::server::SocketServer;
use crate::keys::KeyBinding;
use crate::paths;
use crate::storage::image_store::ImageStore;
use crate::storage::key_store::KeyringKeySource;
use crate::storage::sqlite_store::SqliteStore;

/// The recorder wired to the real adapters: SQLite rows and on-disk image files.
type DaemonRecorder = Recorder<SqliteStore, ImageStore>;

type SharedRecorder = Arc<Mutex<DaemonRecorder>>;

/// Locks the shared history. A poisoned lock means another thread panicked mid-update;
/// the history itself is still usable, so recover it instead of crashing the daemon.
fn lock_recorder(recorder: &SharedRecorder) -> MutexGuard<'_, DaemonRecorder> {
    recorder
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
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

/// Opens the encrypted history. Returns the recorder and a handle on the image files
/// for the socket thread, which decrypts images to copy them or show thumbnails.
fn open_recorder(
    config: &Config,
    images_dir: &Path,
) -> Result<(DaemonRecorder, ImageStore), String> {
    let db_path = paths::history_db()
        .ok_or("cannot locate data directory: neither XDG_DATA_HOME nor HOME is set")?;

    // Fails closed: without the keyring there is no key, and the daemon refuses to
    // start rather than read or write the history in plaintext.
    let opened = SqliteStore::open(&db_path, images_dir, &KeyringKeySource)
        .map_err(|store_error| format!("clipboardx: {store_error}"))?;
    let images = opened.images.clone();
    let store = opened.store;
    let images_for_recorder = opened.images;
    let limits = SizeLimits {
        max_text_bytes: config.max_entry_bytes,
        max_image_bytes: config.max_image_bytes,
    };
    let (mut recorder, removed) =
        Recorder::open(store, images_for_recorder, config.max_entries, limits)
            .map_err(|recorder_error| recorder_error.to_string())?;
    recorder.set_secret_ttl(config.secret_ttl);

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
    Ok((recorder, images))
}

/// The hint is an extra signal; without it secrets are still found by their patterns.
fn connect_hint_probe() -> Option<PasswordHintProbe> {
    match PasswordHintProbe::connect() {
        Ok(probe) => Some(probe),
        Err(connect_error) => {
            eprintln!(
                "[ warn ] cannot query the password manager hint ({connect_error}); \
                 relying on secret patterns only"
            );
            None
        }
    }
}

/// Needed only to tell which app a copy came from, for `history.ignore_apps`.
fn connect_focus_probe(config: &Config) -> Option<FocusProbe> {
    if !config.privacy.watches_apps() {
        return None;
    }
    match FocusProbe::connect() {
        Ok(probe) => Some(probe),
        Err(connect_error) => {
            eprintln!(
                "[ warn ] cannot see the focused window ({connect_error}); \
                 history.ignore_apps does not apply"
            );
            None
        }
    }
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
    let images_dir = paths::images_dir()
        .ok_or("cannot locate data directory: neither XDG_DATA_HOME nor HOME is set")?;
    let (recorder, images) = open_recorder(&config, &images_dir)?;
    let recorder: SharedRecorder = Arc::new(Mutex::new(recorder));

    let open_clipboard = |purpose: &str| {
        Clipboard::new()
            .map_err(|open_error| format!("cannot open clipboard ({purpose}): {open_error}"))
    };
    let backend = HistoryBackend {
        recorder: Arc::clone(&recorder),
        images,
        clipboard: Mutex::new(open_clipboard("serving copies")?),
    };
    let expiry_clipboard = open_clipboard("expiring secrets")?;
    start_hotkey(config.open_picker);
    let expiry_recorder = Arc::clone(&recorder);
    let watcher = ClipboardWatcher {
        clipboard: open_clipboard("watching")?,
        recorder,
        focus_probe: connect_focus_probe(&config),
        focus_failure_reported: false,
        config,
        hint_probe: connect_hint_probe(),
        hint_failure_reported: false,
    };

    std::thread::Builder::new()
        .name("clipboardx-socket".into())
        .spawn(move || server.run(&backend))
        .map_err(|spawn_error| format!("cannot start socket thread: {spawn_error}"))?;
    std::thread::Builder::new()
        .name("clipboardx-expiry".into())
        .spawn(move || expiry::run(&expiry_recorder, expiry_clipboard))
        .map_err(|spawn_error| format!("cannot start secret expiry thread: {spawn_error}"))?;

    Master::new(watcher)
        .map_err(|monitor_error| format!("cannot start clipboard monitor: {monitor_error}"))
}

/// A hotkey that cannot be registered is reported and skipped: the history, the
/// pickers and any shortcut set up in the desktop keep working without it.
fn start_hotkey(binding: Option<KeyBinding>) {
    let Some(binding) = binding else {
        return;
    };
    match hotkey::start(binding) {
        Ok(()) => println!("clipboardx: {binding} opens the picker"),
        Err(hotkey_error) => eprintln!(
            "[ warn ] cannot use {binding} (keys.open_picker) to open the picker: {hotkey_error}"
        ),
    }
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
