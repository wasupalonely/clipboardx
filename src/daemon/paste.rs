//! Pastes into the window that had the focus before the picker opened.
//!
//! The picker runs in its own terminal window, which closes as soon as the picker
//! exits, so the picker cannot paste itself. The daemon remembers the picker's window,
//! waits in the background until the window manager moves the focus elsewhere, and
//! types the paste shortcut there through the XTEST extension. If the focus never
//! leaves the picker's window (the picker ran inside a terminal that stays open), it
//! does not paste: the entry is on the clipboard either way.

use std::thread;
use std::time::{Duration, Instant};

use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ConnectionExt, KEY_PRESS_EVENT, KEY_RELEASE_EVENT, Keycode, Keysym, Window,
};
use x11rb::protocol::xtest::{self, ConnectionExt as _};
use x11rb::rust_connection::RustConnection;
use x11rb::{CURRENT_TIME, NONE};

/// Long enough for a window manager to close the picker's window and refocus.
const FOCUS_TIMEOUT: Duration = Duration::from_millis(1_500);
const FOCUS_POLL_INTERVAL: Duration = Duration::from_millis(20);
/// Some applications ignore keys that arrive right as they regain the focus.
const SETTLE_DELAY: Duration = Duration::from_millis(60);
/// WM_CLASS holds two short names; anything longer is not worth reading.
const MAX_WM_CLASS_LENGTH: u32 = 256;

const XK_CONTROL_L: Keysym = 0xffe3;
const XK_SHIFT_L: Keysym = 0xffe1;
const XK_V: Keysym = 0x0076;

/// WM_CLASS names (lowercased) of terminals, which paste with Ctrl+Shift+V because
/// Ctrl+V reaches the program running inside them.
const TERMINAL_CLASSES: &[&str] = &[
    "kitty",
    "alacritty",
    "gnome-terminal",
    "gnome-terminal-server",
    "kgx",
    "ptyxis",
    "konsole",
    "xfce4-terminal",
    "mate-terminal",
    "tilix",
    "terminator",
    "xterm",
    "uxterm",
    "urxvt",
    "st-256color",
    "wezterm",
    "org.wezfurlong.wezterm",
    "ghostty",
    "com.mitchellh.ghostty",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PasteShortcut {
    CtrlV,
    CtrlShiftV,
}

impl PasteShortcut {
    /// Keys in press order; they are released in reverse.
    fn keysyms(self) -> &'static [Keysym] {
        match self {
            PasteShortcut::CtrlV => &[XK_CONTROL_L, XK_V],
            PasteShortcut::CtrlShiftV => &[XK_CONTROL_L, XK_SHIFT_L, XK_V],
        }
    }
}

/// Picks the paste shortcut from a raw WM_CLASS value (`instance\0class\0`).
pub(crate) fn shortcut_for_class(wm_class: &[u8]) -> PasteShortcut {
    let is_terminal = wm_class
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
        .any(|name| {
            let name = String::from_utf8_lossy(name).to_ascii_lowercase();
            TERMINAL_CLASSES.contains(&name.as_str())
        });
    if is_terminal {
        PasteShortcut::CtrlShiftV
    } else {
        PasteShortcut::CtrlV
    }
}

/// Polls `active_window` until it reports a window other than `picker_window`.
/// Returns `None` if that does not happen before `timeout`.
pub(crate) fn wait_for_focus_change(
    picker_window: Window,
    mut active_window: impl FnMut() -> Result<Option<Window>, String>,
    timeout: Duration,
    poll_interval: Duration,
) -> Result<Option<Window>, String> {
    let deadline = Instant::now() + timeout;
    loop {
        match active_window()? {
            Some(window) if window != picker_window => return Ok(Some(window)),
            _ => {}
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        thread::sleep(poll_interval);
    }
}

/// The keycode that produces `keysym` without modifiers, from a keyboard mapping that
/// starts at `min_keycode` with `keysyms_per_keycode` entries per key. Falls back to a
/// key that produces it in another column (for example only with Shift).
pub(crate) fn keycode_for(
    keysym: Keysym,
    min_keycode: Keycode,
    keysyms_per_keycode: u8,
    keysyms: &[Keysym],
) -> Option<Keycode> {
    let per_keycode = usize::from(keysyms_per_keycode);
    if per_keycode == 0 {
        return None;
    }
    let rows: Vec<&[Keysym]> = keysyms.chunks(per_keycode).collect();
    let row_index = rows
        .iter()
        .position(|row| row.first() == Some(&keysym))
        .or_else(|| rows.iter().position(|row| row.contains(&keysym)))?;
    let offset = u8::try_from(row_index).ok()?;
    min_keycode.checked_add(offset)
}

/// Remembers the focused window (the picker's) and pastes in a background thread once
/// the focus moves elsewhere. Fails only if X11 or XTEST is unavailable right away.
pub(crate) fn schedule_paste() -> Result<(), String> {
    let session = X11Session::connect()?;
    let picker_window = session.active_window()?.ok_or("no window has the focus")?;

    thread::Builder::new()
        .name("paste".into())
        .spawn(move || {
            if let Err(paste_error) = session.paste_once_focus_leaves(picker_window) {
                eprintln!("[ error] cannot paste: {paste_error}");
            }
        })
        .map(|_| ())
        .map_err(|spawn_error| format!("cannot start the paste thread: {spawn_error}"))
}

/// A private X11 connection used only to watch the focus and type the paste shortcut.
struct X11Session {
    connection: RustConnection,
    root: Window,
    net_active_window: Atom,
}

impl X11Session {
    fn connect() -> Result<Self, String> {
        let (connection, screen_index) =
            x11rb::connect(None).map_err(|connect_error| connect_error.to_string())?;
        let has_xtest = connection
            .extension_information(xtest::X11_EXTENSION_NAME)
            .map_err(|query_error| query_error.to_string())?
            .is_some();
        if !has_xtest {
            return Err("the X server has no XTEST extension".into());
        }
        let root = connection.setup().roots[screen_index].root;
        let net_active_window = connection
            .intern_atom(false, b"_NET_ACTIVE_WINDOW")
            .map_err(|intern_error| intern_error.to_string())?
            .reply()
            .map_err(|intern_error| intern_error.to_string())?
            .atom;
        Ok(Self {
            connection,
            root,
            net_active_window,
        })
    }

    fn paste_once_focus_leaves(&self, picker_window: Window) -> Result<(), String> {
        let target = wait_for_focus_change(
            picker_window,
            || self.active_window(),
            FOCUS_TIMEOUT,
            FOCUS_POLL_INTERVAL,
        )?;
        let Some(target) = target else {
            eprintln!("[ skip ] not pasting: the focus stayed on the picker's window");
            return Ok(());
        };
        thread::sleep(SETTLE_DELAY);
        let shortcut = shortcut_for_class(&self.wm_class(target)?);
        self.type_keys(shortcut.keysyms())
    }

    /// The window the window manager reports as focused, via `_NET_ACTIVE_WINDOW`.
    fn active_window(&self) -> Result<Option<Window>, String> {
        let reply = self
            .connection
            .get_property(
                false,
                self.root,
                self.net_active_window,
                AtomEnum::WINDOW,
                0,
                1,
            )
            .map_err(|request_error| request_error.to_string())?
            .reply()
            .map_err(|reply_error| reply_error.to_string())?;
        Ok(reply
            .value32()
            .and_then(|mut windows| windows.next())
            .filter(|window| *window != NONE))
    }

    /// Raw WM_CLASS of `window`; empty if the window does not set it.
    fn wm_class(&self, window: Window) -> Result<Vec<u8>, String> {
        let reply = self
            .connection
            .get_property(
                false,
                window,
                AtomEnum::WM_CLASS,
                AtomEnum::STRING,
                0,
                MAX_WM_CLASS_LENGTH,
            )
            .map_err(|request_error| request_error.to_string())?
            .reply()
            .map_err(|reply_error| reply_error.to_string())?;
        Ok(reply.value)
    }

    /// Presses `keysyms` in order and releases them in reverse, like a person would.
    fn type_keys(&self, keysyms: &[Keysym]) -> Result<(), String> {
        let keycodes = self.keycodes_for(keysyms)?;
        let presses = keycodes.iter().map(|keycode| (KEY_PRESS_EVENT, *keycode));
        let releases = keycodes
            .iter()
            .rev()
            .map(|keycode| (KEY_RELEASE_EVENT, *keycode));
        for (event_type, keycode) in presses.chain(releases) {
            self.connection
                .xtest_fake_input(event_type, keycode, CURRENT_TIME, self.root, 0, 0, 0)
                .map_err(|request_error| request_error.to_string())?
                .check()
                .map_err(|input_error| format!("XTEST refused a key event: {input_error}"))?;
        }
        Ok(())
    }

    fn keycodes_for(&self, keysyms: &[Keysym]) -> Result<Vec<Keycode>, String> {
        keycodes_on_keyboard(&self.connection, keysyms)
    }
}

/// The keycodes that produce `keysyms` on the current keyboard layout, in order.
pub(crate) fn keycodes_on_keyboard(
    connection: &RustConnection,
    keysyms: &[Keysym],
) -> Result<Vec<Keycode>, String> {
    let setup = connection.setup();
    let (min_keycode, max_keycode) = (setup.min_keycode, setup.max_keycode);
    let mapping = connection
        .get_keyboard_mapping(min_keycode, max_keycode - min_keycode + 1)
        .map_err(|request_error| request_error.to_string())?
        .reply()
        .map_err(|reply_error| reply_error.to_string())?;
    keysyms
        .iter()
        .map(|keysym| {
            keycode_for(
                *keysym,
                min_keycode,
                mapping.keysyms_per_keycode,
                &mapping.keysyms,
            )
            .ok_or_else(|| format!("no key on this keyboard produces keysym {keysym:#x}"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn terminals_paste_with_ctrl_shift_v() {
        assert_eq!(
            shortcut_for_class(b"kitty\0kitty\0"),
            PasteShortcut::CtrlShiftV
        );
        assert_eq!(
            shortcut_for_class(b"gnome-terminal-server\0Gnome-terminal\0"),
            PasteShortcut::CtrlShiftV
        );
        assert_eq!(
            shortcut_for_class(b"xterm\0XTerm\0"),
            PasteShortcut::CtrlShiftV
        );
    }

    #[test]
    fn other_windows_paste_with_ctrl_v() {
        assert_eq!(
            shortcut_for_class(b"Navigator\0firefox\0"),
            PasteShortcut::CtrlV
        );
        assert_eq!(shortcut_for_class(b"code\0Code\0"), PasteShortcut::CtrlV);
    }

    #[test]
    fn windows_without_wm_class_paste_with_ctrl_v() {
        assert_eq!(shortcut_for_class(b""), PasteShortcut::CtrlV);
    }

    #[test]
    fn shortcuts_press_control_first_and_v_last() {
        assert_eq!(PasteShortcut::CtrlV.keysyms(), &[XK_CONTROL_L, XK_V]);
        assert_eq!(
            PasteShortcut::CtrlShiftV.keysyms(),
            &[XK_CONTROL_L, XK_SHIFT_L, XK_V]
        );
    }

    #[test]
    fn focus_change_returns_the_first_window_that_is_not_the_picker() {
        let mut reports = vec![Some(7), None, Some(7), Some(9)].into_iter();

        let target = wait_for_focus_change(
            7,
            || Ok(reports.next().flatten()),
            Duration::from_secs(5),
            Duration::ZERO,
        );

        assert_eq!(target, Ok(Some(9)));
    }

    #[test]
    fn focus_that_stays_on_the_picker_times_out_without_a_target() {
        let polls = Cell::new(0);

        let target = wait_for_focus_change(
            7,
            || {
                polls.set(polls.get() + 1);
                Ok(Some(7))
            },
            Duration::from_millis(30),
            Duration::from_millis(5),
        );

        assert_eq!(target, Ok(None));
        assert!(polls.get() > 1, "it should keep polling until the timeout");
    }

    #[test]
    fn focus_query_errors_stop_the_wait() {
        let target = wait_for_focus_change(
            7,
            || Err("connection lost".into()),
            Duration::from_secs(5),
            Duration::ZERO,
        );

        assert_eq!(target, Err("connection lost".to_owned()));
    }

    #[test]
    fn keycode_prefers_the_key_that_produces_the_keysym_unshifted() {
        // Keycode 8: [V, v]; keycode 9: [v, V]. Only keycode 9 gives `v` without Shift.
        let mapping = [0x56, XK_V, XK_V, 0x56];

        assert_eq!(keycode_for(XK_V, 8, 2, &mapping), Some(9));
    }

    #[test]
    fn keycode_falls_back_to_a_shifted_column() {
        let mapping = [0x41, XK_V];

        assert_eq!(keycode_for(XK_V, 8, 2, &mapping), Some(8));
    }

    #[test]
    fn missing_keysym_or_empty_mapping_has_no_keycode() {
        assert_eq!(keycode_for(XK_V, 8, 2, &[0x41, 0x61]), None);
        assert_eq!(keycode_for(XK_V, 8, 0, &[]), None);
    }
}
