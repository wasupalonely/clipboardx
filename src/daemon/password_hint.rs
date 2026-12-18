//! Asks the owner of the X11 CLIPBOARD whether it marked the value as a password.
//!
//! KeePassXC and other password managers offer an extra clipboard target,
//! `x-kde-passwordManagerHint`, whose value is `secret`. arboard only reads text and
//! images, so this module talks to the X server directly through x11rb.
//!
//! Every wait is bounded: the watcher calls this before reading the text, and a
//! clipboard owner that never answers must not stall the capture of the next copy.

use std::thread;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ConnectionExt, CreateWindowAux, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::{CURRENT_TIME, NONE};

const HINT_TARGET: &[u8] = b"x-kde-passwordManagerHint";
const SECRET_HINT_VALUE: &[u8] = b"secret";
/// Each of the (at most two) selection requests may wait this long, so one probe
/// never blocks the watcher for more than about 200 ms.
const REPLY_TIMEOUT: Duration = Duration::from_millis(95);
const POLL_INTERVAL: Duration = Duration::from_millis(2);
/// Upper bound on the property read, in 32-bit units: TARGETS lists and hint
/// values are tiny, so anything bigger is not worth reading.
const MAX_PROPERTY_LENGTH: u32 = 1_024;

/// Whether the clipboard owner said its value is a secret: it must offer the hint
/// target among `targets`, and the hint value, read only then, must be `secret`.
pub(crate) fn hint_says_secret(
    targets: &[Atom],
    hint_atom: Atom,
    read_hint_value: impl FnOnce() -> Option<Vec<u8>>,
) -> bool {
    if !targets.contains(&hint_atom) {
        return false;
    }
    read_hint_value().is_some_and(|value| is_secret_value(&value))
}

/// Owners differ in trailing newlines or NUL terminators; the word itself must match.
fn is_secret_value(value: &[u8]) -> bool {
    let trimmed_end = value
        .iter()
        .rposition(|byte| !byte.is_ascii_whitespace() && *byte != 0)
        .map_or(0, |last| last + 1);
    value[..trimmed_end].eq_ignore_ascii_case(SECRET_HINT_VALUE)
}

#[derive(Debug, Clone, Copy)]
struct Atoms {
    clipboard: Atom,
    targets: Atom,
    hint: Atom,
    /// Property on our window where the owner writes its answer.
    reply_property: Atom,
}

/// A private X11 connection and invisible window used only to query the clipboard owner.
pub(crate) struct PasswordHintProbe {
    connection: RustConnection,
    window: Window,
    atoms: Atoms,
}

impl PasswordHintProbe {
    pub fn connect() -> Result<Self, String> {
        let (connection, screen_index) =
            x11rb::connect(None).map_err(|connect_error| connect_error.to_string())?;
        let root = connection.setup().roots[screen_index].root;
        let window = connection
            .generate_id()
            .map_err(|id_error| id_error.to_string())?;
        connection
            .create_window(
                0,
                window,
                root,
                0,
                0,
                1,
                1,
                0,
                WindowClass::INPUT_ONLY,
                0,
                &CreateWindowAux::new(),
            )
            .map_err(|create_error| create_error.to_string())?;
        let atoms = Atoms {
            clipboard: intern(&connection, b"CLIPBOARD")?,
            targets: intern(&connection, b"TARGETS")?,
            hint: intern(&connection, HINT_TARGET)?,
            reply_property: intern(&connection, b"CLIPBOARDX_HINT_PROBE")?,
        };
        connection
            .flush()
            .map_err(|flush_error| flush_error.to_string())?;
        Ok(Self {
            connection,
            window,
            atoms,
        })
    }

    /// Whether the current clipboard value carries the password manager hint.
    /// An owner that does not support TARGETS simply has no hint.
    pub fn clipboard_is_marked_secret(&self) -> Result<bool, String> {
        let Some(targets_reply) = self.convert(self.atoms.targets)? else {
            return Ok(false);
        };
        let targets = atoms_from_bytes(&targets_reply);
        let mut hint_error = None;
        let is_secret = hint_says_secret(&targets, self.atoms.hint, || {
            self.convert(self.atoms.hint)
                .map_err(|convert_error| hint_error = Some(convert_error))
                .ok()
                .flatten()
        });
        match hint_error {
            Some(convert_error) => Err(convert_error),
            None => Ok(is_secret),
        }
    }

    /// Asks the clipboard owner to convert its value to `target`. Returns `None` when
    /// the owner refuses (or there is no owner), an error when it does not answer in time.
    fn convert(&self, target: Atom) -> Result<Option<Vec<u8>>, String> {
        self.discard_stale_events()?;
        self.connection
            .convert_selection(
                self.window,
                self.atoms.clipboard,
                target,
                self.atoms.reply_property,
                CURRENT_TIME,
            )
            .map_err(|request_error| request_error.to_string())?;
        self.connection
            .flush()
            .map_err(|flush_error| flush_error.to_string())?;

        let deadline = Instant::now() + REPLY_TIMEOUT;
        loop {
            let event = self
                .connection
                .poll_for_event()
                .map_err(|poll_error| poll_error.to_string())?;
            match event {
                Some(Event::SelectionNotify(notify))
                    if notify.requestor == self.window && notify.target == target =>
                {
                    if notify.property == NONE {
                        return Ok(None);
                    }
                    return self.take_reply_property().map(Some);
                }
                Some(_) => {}
                None if Instant::now() >= deadline => {
                    return Err("the clipboard owner did not answer in time".to_owned());
                }
                None => thread::sleep(POLL_INTERVAL),
            }
        }
    }

    /// Late answers to an earlier, timed-out request must not be read as this one's.
    fn discard_stale_events(&self) -> Result<(), String> {
        while self
            .connection
            .poll_for_event()
            .map_err(|poll_error| poll_error.to_string())?
            .is_some()
        {}
        Ok(())
    }

    fn take_reply_property(&self) -> Result<Vec<u8>, String> {
        let reply = self
            .connection
            .get_property(
                true,
                self.window,
                self.atoms.reply_property,
                AtomEnum::ANY,
                0,
                MAX_PROPERTY_LENGTH,
            )
            .map_err(|request_error| request_error.to_string())?
            .reply()
            .map_err(|reply_error| reply_error.to_string())?;
        Ok(reply.value)
    }
}

impl Drop for PasswordHintProbe {
    fn drop(&mut self) {
        // Best effort: the server destroys the window anyway when the connection closes.
        let _ = self.connection.destroy_window(self.window);
        let _ = self.connection.flush();
    }
}

fn intern(connection: &RustConnection, name: &[u8]) -> Result<Atom, String> {
    connection
        .intern_atom(false, name)
        .map_err(|request_error| request_error.to_string())?
        .reply()
        .map(|reply| reply.atom)
        .map_err(|reply_error| reply_error.to_string())
}

/// A TARGETS answer is a list of 32-bit atoms. The server sends them in the byte order
/// the client announced when connecting, which x11rb sets to this machine's order.
fn atoms_from_bytes(bytes: &[u8]) -> Vec<Atom> {
    let (whole_atoms, _incomplete_tail) = bytes.as_chunks::<4>();
    whole_atoms
        .iter()
        .map(|&atom_bytes| Atom::from_ne_bytes(atom_bytes))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const HINT: Atom = 500;
    const UTF8_STRING: Atom = 300;
    const TARGETS: Atom = 301;

    #[test]
    fn hint_offered_with_value_secret_means_secret() {
        let targets = [TARGETS, UTF8_STRING, HINT];

        assert!(hint_says_secret(&targets, HINT, || Some(
            b"secret".to_vec()
        )));
        assert!(hint_says_secret(&targets, HINT, || Some(
            b"secret\n\0".to_vec()
        )));
    }

    #[test]
    fn hint_with_another_value_or_unreadable_is_not_secret() {
        let targets = [UTF8_STRING, HINT];

        assert!(!hint_says_secret(&targets, HINT, || Some(
            b"public".to_vec()
        )));
        assert!(!hint_says_secret(&targets, HINT, || Some(Vec::new())));
        assert!(!hint_says_secret(&targets, HINT, || None));
    }

    #[test]
    fn without_the_hint_target_the_value_is_never_read() {
        let targets = [TARGETS, UTF8_STRING];

        let is_secret = hint_says_secret(&targets, HINT, || {
            panic!("the hint value must not be requested when it is not offered")
        });

        assert!(!is_secret);
    }

    #[test]
    fn targets_reply_bytes_become_atoms() {
        let bytes: Vec<u8> = [TARGETS, HINT]
            .iter()
            .flat_map(|atom| atom.to_ne_bytes())
            .collect();

        assert_eq!(atoms_from_bytes(&bytes), vec![TARGETS, HINT]);
    }
}
