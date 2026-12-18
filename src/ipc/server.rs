//! Daemon side of the socket: binds it, accepts clients and answers their requests.

use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

use super::IpcError;
use super::protocol::{
    IO_TIMEOUT, MAX_REQUEST_BYTES, Request, Response, WireEntry, encode_png, read_message,
    write_message,
};
use crate::domain::transform::TextAction;

const SOCKET_DIR_MODE: u32 = 0o700;
const SOCKET_FILE_MODE: u32 = 0o600;

/// What the daemon must be able to do to answer requests.
pub(crate) trait DaemonBackend {
    fn list(&self, limit: usize) -> Result<Vec<WireEntry>, String>;
    fn copy(&self, id: &str) -> Result<(), String>;
    /// Starts pasting the clipboard into the window that gets the focus once the
    /// picker's window closes. Returns as soon as the paste is scheduled, because the
    /// picker's window only closes after the picker receives the response.
    fn paste_into_previous_window(&self) -> Result<(), String>;
    /// The decrypted thumbnail PNG of the image entry `id`.
    fn thumbnail(&self, id: &str) -> Result<Vec<u8>, String>;
    /// Pins the entry `id`, or unpins it; returns whether it is pinned now.
    fn toggle_pin(&self, id: &str) -> Result<bool, String>;
    /// Puts the text of entry `id`, transformed by `action`, on the clipboard. On error
    /// the clipboard is left as it was.
    fn transform(&self, id: &str, action: TextAction) -> Result<(), String>;
}

/// Answers one request using `backend`. Never fails: problems become `Response::Error`.
pub(crate) fn handle_request(request: Request, backend: &dyn DaemonBackend) -> Response {
    let outcome = match request {
        Request::List { limit } => backend
            .list(limit)
            .map(|entries| Response::Entries { entries }),
        Request::Copy { id, paste } => backend
            .copy(&id)
            .and_then(|()| paste_if_requested(paste, backend))
            .map(|()| Response::Copied),
        Request::Thumbnail { id } => backend.thumbnail(&id).map(|png| Response::Thumbnail {
            png: encode_png(&png),
        }),
        Request::TogglePin { id } => backend
            .toggle_pin(&id)
            .map(|pinned| Response::Pinned { pinned }),
        Request::Transform { id, action, paste } => backend
            .transform(&id, action)
            .and_then(|()| paste_if_requested(paste, backend))
            .map(|()| Response::Copied),
    };
    outcome.unwrap_or_else(|message| Response::Error { message })
}

/// The copy already succeeded, so a paste failure says so: the user can still paste by hand.
fn paste_if_requested(paste: bool, backend: &dyn DaemonBackend) -> Result<(), String> {
    if !paste {
        return Ok(());
    }
    backend
        .paste_into_previous_window()
        .map_err(|paste_error| format!("copied to the clipboard, but cannot paste: {paste_error}"))
}

/// Reads one request line from `reader`, answers it on `writer`.
pub(crate) fn serve_connection(
    reader: impl BufRead,
    mut writer: impl Write,
    backend: &dyn DaemonBackend,
) -> io::Result<()> {
    let response = match read_message(reader, MAX_REQUEST_BYTES) {
        Ok(None) => return Ok(()),
        Ok(Some(line)) => match serde_json::from_str::<Request>(line.trim_end()) {
            Ok(request) => handle_request(request, backend),
            Err(parse_error) => Response::Error {
                message: format!("invalid request: {parse_error}"),
            },
        },
        Err(message) => Response::Error { message },
    };
    write_message(&mut writer, &response)
}

pub(crate) struct SocketServer {
    listener: UnixListener,
    socket: PathBuf,
}

impl SocketServer {
    /// Binds the daemon socket. Fails if another daemon is already listening;
    /// removes a stale socket left behind by a daemon that crashed.
    pub fn bind(socket: &Path) -> Result<Self, IpcError> {
        let io_error = |source| IpcError::Io {
            path: socket.to_path_buf(),
            source,
        };

        if let Some(socket_dir) = socket.parent() {
            fs::create_dir_all(socket_dir).map_err(io_error)?;
            let dir_metadata = fs::symlink_metadata(socket_dir).map_err(io_error)?;
            if dir_metadata.file_type().is_symlink() {
                return Err(IpcError::SymlinkRefused {
                    path: socket_dir.to_path_buf(),
                });
            }
            fs::set_permissions(socket_dir, fs::Permissions::from_mode(SOCKET_DIR_MODE))
                .map_err(io_error)?;
        }

        remove_stale_socket(socket)?;

        let listener = UnixListener::bind(socket).map_err(io_error)?;
        fs::set_permissions(socket, fs::Permissions::from_mode(SOCKET_FILE_MODE))
            .map_err(io_error)?;
        Ok(Self {
            listener,
            socket: socket.to_path_buf(),
        })
    }

    /// Serves connections forever, one at a time. Requests are tiny and fast,
    /// so sequential handling keeps the daemon simple without hurting latency.
    pub fn run(self, backend: &dyn DaemonBackend) {
        for incoming in self.listener.incoming() {
            let stream = match incoming {
                Ok(stream) => stream,
                Err(accept_error) => {
                    eprintln!("[ error] cannot accept client connection: {accept_error}");
                    continue;
                }
            };
            if let Err(serve_error) = serve_client(&stream, backend) {
                eprintln!("[ error] client connection failed: {serve_error}");
            }
        }
    }
}

/// A stuck client must not freeze the daemon, so every connection gets timeouts.
fn serve_client(stream: &UnixStream, backend: &dyn DaemonBackend) -> io::Result<()> {
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    serve_connection(BufReader::new(stream), stream, backend)
}

/// Deletes a socket left by a crashed daemon. Anything else at the path (a live
/// daemon, a regular file, a symlink) is left untouched and reported.
fn remove_stale_socket(socket: &Path) -> Result<(), IpcError> {
    let metadata = match fs::symlink_metadata(socket) {
        Ok(metadata) => metadata,
        Err(missing) if missing.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(stat_error) => {
            return Err(IpcError::Io {
                path: socket.to_path_buf(),
                source: stat_error,
            });
        }
    };

    if !metadata.file_type().is_socket() {
        return Err(IpcError::Io {
            path: socket.to_path_buf(),
            source: io::Error::new(
                io::ErrorKind::AlreadyExists,
                "path exists and is not a socket; refusing to delete it",
            ),
        });
    }
    // Only "connection refused" proves nobody is listening. Other failures (a full
    // backlog, a permission error) can happen with a live daemon, whose socket must stay.
    match UnixStream::connect(socket) {
        Ok(_) => {
            return Err(IpcError::AlreadyRunning {
                socket: socket.to_path_buf(),
            });
        }
        Err(refused) if refused.kind() == io::ErrorKind::ConnectionRefused => {}
        Err(probe_error) => {
            return Err(IpcError::Io {
                path: socket.to_path_buf(),
                source: probe_error,
            });
        }
    }
    fs::remove_file(socket).map_err(|source| IpcError::Io {
        path: socket.to_path_buf(),
        source,
    })
}

impl Drop for SocketServer {
    fn drop(&mut self) {
        // Best effort: a leftover socket is detected as stale on the next start anyway.
        let _ = fs::remove_file(&self.socket);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::ipc::protocol::entry_id;
    use crate::ipc::protocol::tests::wire;
    use std::collections::HashMap;
    use std::io::Cursor;
    use std::sync::{Arc, Mutex};

    /// Records copies and serves a fixed list, like a daemon with a known history.
    #[derive(Default)]
    pub(crate) struct FakeBackend {
        pub(crate) entries: Vec<WireEntry>,
        pub(crate) copied: Mutex<Vec<String>>,
        pub(crate) fail_copies: bool,
        /// How many times a paste into the previous window was requested.
        pub(crate) pastes: Mutex<usize>,
        pub(crate) fail_pastes: bool,
        /// Thumbnail PNGs by entry id.
        pub(crate) thumbnails: HashMap<String, Vec<u8>>,
        /// Ids currently pinned, toggled by `toggle_pin`.
        pub(crate) pinned: Mutex<Vec<String>>,
        /// Every transformation put on the clipboard.
        pub(crate) transformed: Mutex<Vec<(String, TextAction)>>,
    }

    impl DaemonBackend for FakeBackend {
        fn list(&self, limit: usize) -> Result<Vec<WireEntry>, String> {
            Ok(self.entries.iter().take(limit).cloned().collect())
        }

        fn copy(&self, id: &str) -> Result<(), String> {
            if self.fail_copies {
                return Err("clipboard unavailable".into());
            }
            self.copied.lock().unwrap().push(id.to_owned());
            Ok(())
        }

        fn paste_into_previous_window(&self) -> Result<(), String> {
            if self.fail_pastes {
                return Err("no XTEST extension".into());
            }
            *self.pastes.lock().unwrap() += 1;
            Ok(())
        }

        fn transform(&self, id: &str, action: TextAction) -> Result<(), String> {
            if !self.entries.iter().any(|entry| entry.id == id) {
                return Err("no history entry with that id".into());
            }
            self.transformed
                .lock()
                .unwrap()
                .push((id.to_owned(), action));
            Ok(())
        }

        fn toggle_pin(&self, id: &str) -> Result<bool, String> {
            if !self.entries.iter().any(|entry| entry.id == id) {
                return Err("no history entry with that id".into());
            }
            let mut pinned = self.pinned.lock().unwrap();
            if let Some(position) = pinned.iter().position(|pinned_id| pinned_id == id) {
                pinned.remove(position);
                return Ok(false);
            }
            pinned.push(id.to_owned());
            Ok(true)
        }

        fn thumbnail(&self, id: &str) -> Result<Vec<u8>, String> {
            self.thumbnails
                .get(id)
                .cloned()
                .ok_or_else(|| "that history entry is not an image".into())
        }
    }

    pub(crate) fn backend_with(contents: &[&str]) -> FakeBackend {
        FakeBackend {
            entries: contents
                .iter()
                .enumerate()
                .map(|(index, content)| wire(content, index as i64))
                .collect(),
            ..FakeBackend::default()
        }
    }

    #[test]
    fn transform_sets_the_clipboard_then_pastes_only_when_asked() {
        let backend = backend_with(&["{}"]);
        let id = entry_id("{}");
        let transform = |paste| {
            handle_request(
                Request::Transform {
                    id: id.clone(),
                    action: TextAction::JsonPretty,
                    paste,
                },
                &backend,
            )
        };

        assert_eq!(transform(false), Response::Copied);
        assert_eq!(*backend.pastes.lock().unwrap(), 0);
        assert_eq!(transform(true), Response::Copied);
        assert_eq!(*backend.pastes.lock().unwrap(), 1);
        assert_eq!(backend.transformed.lock().unwrap().len(), 2);
    }

    #[test]
    fn a_failed_transform_does_not_paste() {
        let backend = backend_with(&["{}"]);

        let answer = handle_request(
            Request::Transform {
                id: "missing".into(),
                action: TextAction::Trim,
                paste: true,
            },
            &backend,
        );

        assert_eq!(
            answer,
            Response::Error {
                message: "no history entry with that id".into()
            }
        );
        assert_eq!(*backend.pastes.lock().unwrap(), 0);
    }

    #[test]
    fn toggle_pin_answers_with_the_new_state_or_the_error() {
        let backend = backend_with(&["keep"]);
        let id = entry_id("keep");
        let toggle = |id: &str| handle_request(Request::TogglePin { id: id.into() }, &backend);

        assert_eq!(toggle(&id), Response::Pinned { pinned: true });
        assert_eq!(toggle(&id), Response::Pinned { pinned: false });
        assert_eq!(
            toggle("missing"),
            Response::Error {
                message: "no history entry with that id".into()
            }
        );
    }

    fn serve_line(request_line: &str, backend: &dyn DaemonBackend) -> Response {
        let mut output = Vec::new();
        serve_connection(Cursor::new(request_line.as_bytes()), &mut output, backend).unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(
            output.ends_with('\n'),
            "response must be newline-terminated"
        );
        serde_json::from_str(output.trim_end()).unwrap()
    }

    #[test]
    fn list_request_returns_entries_up_to_limit() {
        let backend = backend_with(&["new", "mid", "old"]);

        let response = handle_request(Request::List { limit: 2 }, &backend);

        assert_eq!(
            response,
            Response::Entries {
                entries: vec![wire("new", 0), wire("mid", 1)]
            }
        );
    }

    #[test]
    fn copy_request_reaches_backend() {
        let backend = FakeBackend::default();

        let response = handle_request(
            Request::Copy {
                id: "abc123".into(),
                paste: false,
            },
            &backend,
        );

        assert_eq!(response, Response::Copied);
        assert_eq!(*backend.copied.lock().unwrap(), vec!["abc123"]);
        assert_eq!(*backend.pastes.lock().unwrap(), 0);
    }

    #[test]
    fn copy_request_with_paste_copies_then_pastes() {
        let backend = FakeBackend::default();

        let response = handle_request(
            Request::Copy {
                id: "abc123".into(),
                paste: true,
            },
            &backend,
        );

        assert_eq!(response, Response::Copied);
        assert_eq!(*backend.copied.lock().unwrap(), vec!["abc123"]);
        assert_eq!(*backend.pastes.lock().unwrap(), 1);
    }

    #[test]
    fn failed_paste_reports_that_the_entry_was_still_copied() {
        let backend = FakeBackend {
            fail_pastes: true,
            ..FakeBackend::default()
        };

        let response = handle_request(
            Request::Copy {
                id: "abc123".into(),
                paste: true,
            },
            &backend,
        );

        assert_eq!(
            response,
            Response::Error {
                message: "copied to the clipboard, but cannot paste: no XTEST extension".into()
            }
        );
        assert_eq!(*backend.copied.lock().unwrap(), vec!["abc123"]);
    }

    #[test]
    fn failed_copy_never_pastes() {
        let backend = FakeBackend {
            fail_copies: true,
            ..FakeBackend::default()
        };

        let response = handle_request(
            Request::Copy {
                id: "abc123".into(),
                paste: true,
            },
            &backend,
        );

        assert!(matches!(response, Response::Error { .. }));
        assert_eq!(*backend.pastes.lock().unwrap(), 0);
    }

    #[test]
    fn thumbnail_request_returns_the_png_base64_encoded_or_an_error() {
        let backend = FakeBackend {
            thumbnails: HashMap::from([("img".to_owned(), vec![1, 2, 3])]),
            ..FakeBackend::default()
        };

        let found = handle_request(Request::Thumbnail { id: "img".into() }, &backend);
        let missing = handle_request(Request::Thumbnail { id: "text".into() }, &backend);

        assert_eq!(
            found,
            Response::Thumbnail {
                png: encode_png(&[1, 2, 3])
            }
        );
        assert!(matches!(missing, Response::Error { .. }));
    }

    #[test]
    fn backend_failure_becomes_error_response() {
        let backend = FakeBackend {
            fail_copies: true,
            ..FakeBackend::default()
        };

        let response = handle_request(
            Request::Copy {
                id: "x".into(),
                paste: false,
            },
            &backend,
        );

        assert_eq!(
            response,
            Response::Error {
                message: "clipboard unavailable".into()
            }
        );
    }

    #[test]
    fn serve_connection_answers_one_json_line() {
        let backend = backend_with(&["a"]);

        let response = serve_line("{\"type\":\"list\",\"limit\":10}\n", &backend);

        assert_eq!(
            response,
            Response::Entries {
                entries: vec![wire("a", 0)]
            }
        );
    }

    #[test]
    fn malformed_request_gets_error_response() {
        let response = serve_line("{not json}\n", &FakeBackend::default());

        assert!(matches!(response, Response::Error { .. }));
    }

    #[test]
    fn unknown_request_type_gets_error_response() {
        let response = serve_line("{\"type\":\"delete_all\"}\n", &FakeBackend::default());

        assert!(matches!(response, Response::Error { .. }));
    }

    #[test]
    fn request_larger_than_request_limit_is_rejected() {
        let huge_request = format!("{}\n", "x".repeat(MAX_REQUEST_BYTES as usize + 1));

        let response = serve_line(&huge_request, &FakeBackend::default());

        assert!(
            matches!(&response, Response::Error { message } if message.contains("too large")),
            "got {response:?}"
        );
    }

    #[test]
    fn empty_connection_is_ignored_without_response() {
        let mut output = Vec::new();

        serve_connection(Cursor::new(&b""[..]), &mut output, &FakeBackend::default()).unwrap();

        assert!(output.is_empty());
    }

    // --- real sockets ---

    pub(crate) fn socket_path(scratch: &tempfile::TempDir) -> PathBuf {
        scratch.path().join("clipboardx").join("daemon.sock")
    }

    pub(crate) fn spawn_server(socket: &Path, backend: FakeBackend) -> Arc<FakeBackend> {
        let server = SocketServer::bind(socket).unwrap();
        let backend = Arc::new(backend);
        let served = Arc::clone(&backend);
        std::thread::spawn(move || server.run(served.as_ref()));
        backend
    }

    fn mode_of(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn socket_and_directory_are_private() {
        let scratch = tempfile::tempdir().unwrap();
        let socket = socket_path(&scratch);

        let _server = SocketServer::bind(&socket).unwrap();

        assert_eq!(mode_of(&socket), 0o600);
        assert_eq!(mode_of(socket.parent().unwrap()), 0o700);
    }

    #[test]
    fn second_daemon_refuses_to_start() {
        let scratch = tempfile::tempdir().unwrap();
        let socket = socket_path(&scratch);
        spawn_server(&socket, FakeBackend::default());

        let bind_error = SocketServer::bind(&socket).err().unwrap();

        assert!(matches!(bind_error, IpcError::AlreadyRunning { .. }));
    }

    #[test]
    fn stale_socket_from_crashed_daemon_is_replaced() {
        let scratch = tempfile::tempdir().unwrap();
        let socket = socket_path(&scratch);
        fs::create_dir_all(socket.parent().unwrap()).unwrap();
        // A bound-then-dropped std listener leaves the socket file behind, like a crash.
        drop(UnixListener::bind(&socket).unwrap());

        let server = SocketServer::bind(&socket);

        assert!(
            server.is_ok(),
            "stale socket was not replaced: {:?}",
            server.err()
        );
    }

    #[test]
    fn regular_file_at_socket_path_is_not_deleted() {
        let scratch = tempfile::tempdir().unwrap();
        let socket = socket_path(&scratch);
        fs::create_dir_all(socket.parent().unwrap()).unwrap();
        fs::write(&socket, "user data").unwrap();

        assert!(SocketServer::bind(&socket).is_err());

        assert_eq!(fs::read_to_string(&socket).unwrap(), "user data");
    }

    #[test]
    fn symlinked_socket_directory_is_refused() {
        let scratch = tempfile::tempdir().unwrap();
        let socket = socket_path(&scratch);
        let real_dir = scratch.path().join("elsewhere");
        fs::create_dir_all(&real_dir).unwrap();
        std::os::unix::fs::symlink(&real_dir, socket.parent().unwrap()).unwrap();

        let bind_error = SocketServer::bind(&socket).err().unwrap();

        assert!(matches!(bind_error, IpcError::SymlinkRefused { .. }));
    }
}
