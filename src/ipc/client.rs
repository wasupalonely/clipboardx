//! Client side of the socket, used by the picker.

use std::io::{self, BufReader};
use std::os::unix::net::UnixStream;
use std::path::Path;

use super::IpcError;
use super::protocol::{
    IO_TIMEOUT, MAX_RESPONSE_BYTES, Request, Response, WireEntry, decode_png, read_message,
    write_message,
};
use crate::domain::transform::TextAction;

/// Sends one request to the daemon and waits for its answer.
pub(crate) fn send_request(socket: &Path, request: &Request) -> Result<Response, IpcError> {
    let io_error = |source| IpcError::Io {
        path: socket.to_path_buf(),
        source,
    };

    let mut stream =
        UnixStream::connect(socket).map_err(|connect_error| match connect_error.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
                IpcError::DaemonNotRunning {
                    socket: socket.to_path_buf(),
                }
            }
            _ => io_error(connect_error),
        })?;
    stream
        .set_read_timeout(Some(IO_TIMEOUT))
        .map_err(io_error)?;
    stream
        .set_write_timeout(Some(IO_TIMEOUT))
        .map_err(io_error)?;

    write_message(&mut stream, request).map_err(io_error)?;

    let answer = read_message(BufReader::new(&stream), MAX_RESPONSE_BYTES)
        .map_err(IpcError::Protocol)?
        .ok_or_else(|| {
            IpcError::Protocol("daemon closed the connection without answering".into())
        })?;
    serde_json::from_str(answer.trim_end())
        .map_err(|parse_error| IpcError::Protocol(parse_error.to_string()))
}

/// Asks the daemon for up to `limit` entries, newest first.
pub(crate) fn list_entries(socket: &Path, limit: usize) -> Result<Vec<WireEntry>, IpcError> {
    match send_request(socket, &Request::List { limit })? {
        Response::Entries { entries } => Ok(entries),
        Response::Error { message } => Err(IpcError::Daemon(message)),
        unexpected => Err(IpcError::Protocol(format!(
            "expected entries, got {unexpected:?}"
        ))),
    }
}

/// Asks the daemon to put the entry with `id` back on the clipboard and, with `paste`,
/// to paste it into the window that had the focus before the picker.
pub(crate) fn copy_entry(socket: &Path, id: &str, paste: bool) -> Result<(), IpcError> {
    let request = Request::Copy {
        id: id.to_owned(),
        paste,
    };
    match send_request(socket, &request)? {
        Response::Copied => Ok(()),
        Response::Error { message } => Err(IpcError::Daemon(message)),
        unexpected => Err(IpcError::Protocol(format!(
            "expected copied, got {unexpected:?}"
        ))),
    }
}

/// Asks the daemon to put the entry `id`, transformed by `action`, on the clipboard and,
/// with `paste`, to paste it as `copy_entry` does.
pub(crate) fn transform_entry(
    socket: &Path,
    id: &str,
    action: TextAction,
    paste: bool,
) -> Result<(), IpcError> {
    let request = Request::Transform {
        id: id.to_owned(),
        action,
        paste,
    };
    match send_request(socket, &request)? {
        Response::Copied => Ok(()),
        Response::Error { message } => Err(IpcError::Daemon(message)),
        unexpected => Err(IpcError::Protocol(format!(
            "expected copied, got {unexpected:?}"
        ))),
    }
}

/// Asks the daemon to pin the entry `id`, or unpin it; returns whether it is pinned now.
pub(crate) fn toggle_pin(socket: &Path, id: &str) -> Result<bool, IpcError> {
    match send_request(socket, &Request::TogglePin { id: id.to_owned() })? {
        Response::Pinned { pinned } => Ok(pinned),
        Response::Error { message } => Err(IpcError::Daemon(message)),
        unexpected => Err(IpcError::Protocol(format!(
            "expected pinned, got {unexpected:?}"
        ))),
    }
}

/// Asks the daemon for the thumbnail PNG of the image entry `id`.
pub(crate) fn fetch_thumbnail(socket: &Path, id: &str) -> Result<Vec<u8>, IpcError> {
    match send_request(socket, &Request::Thumbnail { id: id.to_owned() })? {
        Response::Thumbnail { png } => decode_png(&png).map_err(IpcError::Protocol),
        Response::Error { message } => Err(IpcError::Daemon(message)),
        unexpected => Err(IpcError::Protocol(format!(
            "expected thumbnail, got {unexpected:?}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::transform::TextAction;
    use crate::ipc::protocol::tests::wire;
    use crate::ipc::server::tests::{FakeBackend, backend_with, socket_path, spawn_server};

    #[test]
    fn client_and_server_round_trip_over_socket() {
        let scratch = tempfile::tempdir().unwrap();
        let socket = socket_path(&scratch);
        let backend = spawn_server(&socket, backend_with(&["first", "second"]));

        let entries = list_entries(&socket, 10).unwrap();
        copy_entry(&socket, "chosen-id", true).unwrap();

        assert_eq!(entries, vec![wire("first", 0), wire("second", 1)]);
        assert_eq!(*backend.copied.lock().unwrap(), vec!["chosen-id"]);
        assert_eq!(*backend.pastes.lock().unwrap(), 1);
    }

    #[test]
    fn transform_round_trips_over_the_socket() {
        let scratch = tempfile::tempdir().unwrap();
        let socket = socket_path(&scratch);
        let backend = spawn_server(&socket, backend_with(&["text"]));
        let id = crate::ipc::protocol::entry_id("text");

        transform_entry(&socket, &id, TextAction::Uppercase, true).unwrap();

        assert_eq!(
            *backend.transformed.lock().unwrap(),
            vec![(id, TextAction::Uppercase)]
        );
        assert_eq!(*backend.pastes.lock().unwrap(), 1);
        let missing = transform_entry(&socket, "nope", TextAction::Trim, false).unwrap_err();
        assert_eq!(
            missing.to_string(),
            "daemon error: no history entry with that id"
        );
    }

    #[test]
    fn toggle_pin_round_trips_over_the_socket() {
        let scratch = tempfile::tempdir().unwrap();
        let socket = socket_path(&scratch);
        let backend = spawn_server(&socket, backend_with(&["keep"]));
        let id = crate::ipc::protocol::entry_id("keep");

        assert!(toggle_pin(&socket, &id).unwrap());
        assert!(!toggle_pin(&socket, &id).unwrap());
        assert!(backend.pinned.lock().unwrap().is_empty());
    }

    #[test]
    fn thumbnail_round_trips_over_the_socket() {
        let scratch = tempfile::tempdir().unwrap();
        let socket = socket_path(&scratch);
        let png = vec![0x89, b'P', b'N', b'G', 13, 10, 0, 255];
        spawn_server(
            &socket,
            FakeBackend {
                thumbnails: std::collections::HashMap::from([("img".to_owned(), png.clone())]),
                ..FakeBackend::default()
            },
        );

        assert_eq!(fetch_thumbnail(&socket, "img").unwrap(), png);
        assert!(matches!(
            fetch_thumbnail(&socket, "text"),
            Err(IpcError::Daemon(_))
        ));
    }

    #[test]
    fn daemon_error_reaches_client_as_error() {
        let scratch = tempfile::tempdir().unwrap();
        let socket = socket_path(&scratch);
        spawn_server(
            &socket,
            FakeBackend {
                fail_copies: true,
                ..FakeBackend::default()
            },
        );

        let copy_error = copy_entry(&socket, "x", false).unwrap_err();

        assert!(
            matches!(copy_error, IpcError::Daemon(message) if message == "clipboard unavailable")
        );
    }

    #[test]
    fn client_reports_daemon_not_running() {
        let scratch = tempfile::tempdir().unwrap();

        let list_error = list_entries(&socket_path(&scratch), 10).unwrap_err();

        assert!(matches!(list_error, IpcError::DaemonNotRunning { .. }));
    }
}
