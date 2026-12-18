//! The global hotkey that opens the picker window (`keys.open_picker`).
//!
//! The daemon grabs the key on the X11 root window, so the hotkey works the same on
//! any desktop without configuring it there, and starts `clipboardx gui` when it is
//! pressed. If another program already holds the key, the grab fails and the daemon
//! keeps running without it.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use x11rb::connection::Connection;
use x11rb::errors::ReplyError;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{ConnectionExt, GrabMode, Keycode, Keysym, ModMask, Window};
use x11rb::rust_connection::RustConnection;

use super::paste::keycodes_on_keyboard;
use crate::keys::{Key, KeyBinding, Modifiers};

const SHIFT_MASK: u16 = 1;
const LOCK_MASK: u16 = 1 << 1;
const CONTROL_MASK: u16 = 1 << 2;
/// Alt on every common X11 keyboard map.
const MOD1_MASK: u16 = 1 << 3;
/// Num Lock on every common X11 keyboard map.
const MOD2_MASK: u16 = 1 << 4;
/// Super on every common X11 keyboard map.
const MOD4_MASK: u16 = 1 << 6;

/// What Linux appends to `/proc/self/exe` once the running binary was replaced, as
/// happens on every rebuild while the daemon runs.
const DELETED_SUFFIX: &str = " (deleted)";

/// The X11 keysym of `key`: ASCII for letters, digits and Space, `0xffXX` for the rest.
pub(crate) fn keysym_of(key: Key) -> Keysym {
    match key {
        Key::Char(character) => Keysym::from(character),
        Key::Space => 0x0020,
        Key::Enter => 0xff0d,
        Key::Escape => 0xff1b,
        Key::Tab => 0xff09,
        Key::Backspace => 0xff08,
        Key::Delete => 0xffff,
        Key::Insert => 0xff63,
        Key::Home => 0xff50,
        Key::End => 0xff57,
        Key::PageUp => 0xff55,
        Key::PageDown => 0xff56,
        Key::Left => 0xff51,
        Key::Up => 0xff52,
        Key::Right => 0xff53,
        Key::Down => 0xff54,
        Key::Function(number) => 0xffbe + Keysym::from(number) - 1,
    }
}

pub(crate) fn modifier_mask(modifiers: Modifiers) -> u16 {
    [
        (modifiers.shift, SHIFT_MASK),
        (modifiers.ctrl, CONTROL_MASK),
        (modifiers.alt, MOD1_MASK),
        (modifiers.super_key, MOD4_MASK),
    ]
    .iter()
    .filter(|(held, _)| *held)
    .fold(0, |mask, (_, bit)| mask | bit)
}

/// X11 counts Caps Lock and Num Lock as modifiers, so the hotkey is grabbed once for
/// each combination of them; otherwise it would stop working while either is on.
pub(crate) fn grab_masks(mask: u16) -> [u16; 4] {
    [
        mask,
        mask | LOCK_MASK,
        mask | MOD2_MASK,
        mask | LOCK_MASK | MOD2_MASK,
    ]
}

/// The binary to start the picker with. After a rebuild the running binary's path
/// ends in " (deleted)", while the new binary sits at the original path.
pub(crate) fn launcher_path(current_exe: &Path) -> PathBuf {
    let text = current_exe.to_string_lossy();
    match text.strip_suffix(DELETED_SUFFIX) {
        Some(original) => PathBuf::from(original),
        None => current_exe.to_path_buf(),
    }
}

/// Grabs `binding` and starts a thread that opens the picker on every press. Fails,
/// without grabbing anything, if X11 is unreachable or another program holds the key.
pub(crate) fn start(binding: KeyBinding) -> Result<(), String> {
    let (connection, screen_index) =
        x11rb::connect(None).map_err(|connect_error| connect_error.to_string())?;
    let root = connection.setup().roots[screen_index].root;
    let keycode = keycodes_on_keyboard(&connection, &[keysym_of(binding.key)])?[0];
    let launcher = std::env::current_exe()
        .map(|current_exe| launcher_path(&current_exe))
        .map_err(|exe_error| format!("cannot locate the clipboardx binary: {exe_error}"))?;

    grab(&connection, root, keycode, modifier_mask(binding.modifiers))?;

    thread::Builder::new()
        .name("clipboardx-hotkey".into())
        .spawn(move || listen(&connection, keycode, &launcher))
        .map(|_| ())
        .map_err(|spawn_error| format!("cannot start the hotkey thread: {spawn_error}"))
}

fn grab(
    connection: &RustConnection,
    root: Window,
    keycode: Keycode,
    mask: u16,
) -> Result<(), String> {
    for grab_mask in grab_masks(mask) {
        let grabbed = connection
            .grab_key(
                false,
                root,
                ModMask::from(grab_mask),
                keycode,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )
            .map_err(|request_error| request_error.to_string())?
            .check();
        match grabbed {
            Ok(()) => {}
            // BadAccess: the X server gives each key combination to one client only.
            Err(ReplyError::X11Error(_)) => {
                return Err("another program already uses this key".into());
            }
            Err(grab_error) => return Err(grab_error.to_string()),
        }
    }
    Ok(())
}

fn listen(connection: &RustConnection, keycode: Keycode, launcher: &Path) {
    let picker_open = Arc::new(AtomicBool::new(false));
    loop {
        match connection.wait_for_event() {
            Ok(Event::KeyPress(press)) if press.detail == keycode => {
                open_picker(launcher, &picker_open);
            }
            Ok(_) => {}
            Err(connection_error) => {
                eprintln!("[ error] global hotkey stopped: {connection_error}");
                return;
            }
        }
    }
}

/// Starts `clipboardx gui` unless one this thread started is still open, so holding
/// the key (which repeats it) opens a single window.
fn open_picker(launcher: &Path, picker_open: &Arc<AtomicBool>) {
    if picker_open.swap(true, Ordering::SeqCst) {
        return;
    }
    let spawned = Command::new(launcher)
        .arg("gui")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(spawn_error) => {
            picker_open.store(false, Ordering::SeqCst);
            eprintln!(
                "[ error] cannot open the picker with {}: {spawn_error}",
                launcher.display()
            );
            return;
        }
    };
    let picker_open = Arc::clone(picker_open);
    // Waiting reaps the process, so closed pickers never linger as zombies.
    let waiter = thread::Builder::new()
        .name("clipboardx-picker-wait".into())
        .spawn(move || {
            if let Err(wait_error) = child.wait() {
                eprintln!("[ error] lost track of the picker window: {wait_error}");
            }
            picker_open.store(false, Ordering::SeqCst);
        });
    if let Err(spawn_error) = waiter {
        eprintln!("[ error] cannot watch the picker window: {spawn_error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::parse_binding;

    #[test]
    fn letters_and_digits_use_their_ascii_keysym() {
        assert_eq!(keysym_of(Key::Char('v')), 0x76);
        assert_eq!(keysym_of(Key::Char('7')), 0x37);
        assert_eq!(keysym_of(Key::Space), 0x20);
    }

    #[test]
    fn named_keys_use_their_x11_keysyms() {
        assert_eq!(keysym_of(Key::Enter), 0xff0d);
        assert_eq!(keysym_of(Key::Escape), 0xff1b);
        assert_eq!(keysym_of(Key::Down), 0xff54);
        assert_eq!(keysym_of(Key::Function(1)), 0xffbe);
        assert_eq!(keysym_of(Key::Function(12)), 0xffc9);
    }

    #[test]
    fn modifiers_map_to_x11_masks() {
        let mask = |text: &str| modifier_mask(parse_binding(text).unwrap().modifiers);

        assert_eq!(mask("Super+Shift+V"), MOD4_MASK | SHIFT_MASK);
        assert_eq!(mask("Ctrl+Alt+H"), CONTROL_MASK | MOD1_MASK);
        assert_eq!(mask("F9"), 0);
    }

    #[test]
    fn grabs_cover_caps_lock_and_num_lock() {
        assert_eq!(
            grab_masks(MOD4_MASK),
            [
                MOD4_MASK,
                MOD4_MASK | LOCK_MASK,
                MOD4_MASK | MOD2_MASK,
                MOD4_MASK | LOCK_MASK | MOD2_MASK
            ]
        );
    }

    #[test]
    fn launcher_path_drops_the_deleted_suffix_after_a_rebuild() {
        assert_eq!(
            launcher_path(Path::new("/opt/clipboardx/clipboardx (deleted)")),
            PathBuf::from("/opt/clipboardx/clipboardx")
        );
        assert_eq!(
            launcher_path(Path::new("/opt/clipboardx/clipboardx")),
            PathBuf::from("/opt/clipboardx/clipboardx")
        );
    }
}
