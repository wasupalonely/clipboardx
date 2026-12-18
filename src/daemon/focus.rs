//! Which window has the focus, and what program it belongs to.

use x11rb::NONE;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{Atom, AtomEnum, ConnectionExt, Window};
use x11rb::rust_connection::RustConnection;

/// WM_CLASS holds two short names; anything longer is not worth reading.
const MAX_WM_CLASS_LENGTH: u32 = 256;

/// A private X11 connection for asking the window manager about the focus.
pub(crate) struct FocusProbe {
    connection: RustConnection,
    root: Window,
    net_active_window: Atom,
}

impl FocusProbe {
    pub fn connect() -> Result<Self, String> {
        let (connection, screen_index) =
            x11rb::connect(None).map_err(|connect_error| connect_error.to_string())?;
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

    pub fn connection(&self) -> &RustConnection {
        &self.connection
    }

    pub fn root(&self) -> Window {
        self.root
    }

    /// The window the window manager reports as focused, via `_NET_ACTIVE_WINDOW`.
    pub fn active_window(&self) -> Result<Option<Window>, String> {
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

    /// Raw WM_CLASS of `window` (`instance\0class\0`); empty if the window does not set it.
    pub fn wm_class(&self, window: Window) -> Result<Vec<u8>, String> {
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

    /// Raw WM_CLASS of the focused window; empty when no window has the focus.
    pub fn focused_wm_class(&self) -> Result<Vec<u8>, String> {
        match self.active_window()? {
            Some(window) => self.wm_class(window),
            None => Ok(Vec::new()),
        }
    }
}
