//! Communication between the daemon and its clients over a Unix socket.
//!
//! Protocol: one connection per request. The client writes one JSON object followed
//! by a newline; the daemon answers with one JSON line and closes the connection.
//!
//! Security: the socket lives in a 0700 directory inside `$XDG_RUNTIME_DIR` and is
//! itself 0600, so only the same user can talk to the daemon. Messages are size-bounded
//! so a misbehaving client cannot make the daemon allocate unbounded memory.

use std::fmt;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::content_kind::{ContentKind, classify};
use crate::history::{ClipboardEntry, EntryContent, content_hash, to_unix_millis};

/// Requests are tiny (`{"type":"copy","id":"<64 hex>"}`); anything bigger is refused early.
pub const MAX_REQUEST_BYTES: u64 = 64 * 1024;

/// Worst case list: 10,000 previews of 1 KB, where JSON escaping of control
/// characters (`\u00XX`) can grow each one up to 6x.
pub const MAX_RESPONSE_BYTES: u64 = 80 * 1024 * 1024;

/// Bytes of content sent per entry in a list; enough to recognize and fuzzy-search it.
pub const PREVIEW_BYTES: usize = 1_024;

const SOCKET_DIR_MODE: u32 = 0o700;
const SOCKET_FILE_MODE: u32 = 0o600;
const IO_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    /// Most recent entries first, at most `limit` of them.
    List { limit: usize },
    /// Put the history entry with this `id` back on the system clipboard.
    Copy { id: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Entries { entries: Vec<WireEntry> },
    Copied,
    Error { message: String },
}

/// A history entry as sent over the socket: an identifier plus a bounded preview.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireEntry {
    /// Hex content hash; send it back in `Request::Copy`.
    pub id: String,
    /// The first `PREVIEW_BYTES` of the content, cut at a character boundary.
    pub preview: String,
    pub size_bytes: usize,
    pub copied_at_ms: i64,
    /// Detected from the full content, not the preview.
    pub kind: ContentKind,
}

/// Hex identifier of a copied text.
pub fn entry_id(content: &str) -> String {
    to_hex(&content_hash(content))
}

/// Hex identifier of any history value; equals `entry_id` for text.
pub fn content_id(content: &EntryContent) -> String {
    to_hex(&content.hash())
}

fn to_hex(hash: &[u8; 32]) -> String {
    hash.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Converts a history entry into its wire form.
pub fn wire_entry(entry: &ClipboardEntry) -> WireEntry {
    let copied_at_ms = to_unix_millis(entry.copied_at);
    match &entry.content {
        EntryContent::Text(text) => WireEntry {
            id: entry_id(text),
            preview: truncate_at_char_boundary(text, PREVIEW_BYTES).to_owned(),
            size_bytes: text.len(),
            copied_at_ms,
            kind: classify(text),
        },
        // Images get a dedicated kind and preview over the socket in a later step;
        // until then they travel as a textual summary.
        EntryContent::Image(image) => WireEntry {
            id: content_id(&entry.content),
            preview: image.summary(),
            size_bytes: image.png_bytes,
            copied_at_ms,
            kind: ContentKind::Text,
        },
    }
}

fn truncate_at_char_boundary(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    // Walk back to the start of the character that straddles the limit.
    let mut cut = max_bytes;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    &text[..cut]
}

/// What the daemon must be able to do to answer requests.
pub trait DaemonBackend {
    fn list(&self, limit: usize) -> Result<Vec<WireEntry>, String>;
    fn copy(&self, id: &str) -> Result<(), String>;
}

#[derive(Debug)]
pub enum IpcError {
    /// No daemon is listening at the socket path.
    DaemonNotRunning {
        socket: PathBuf,
    },
    /// Another daemon already owns the socket.
    AlreadyRunning {
        socket: PathBuf,
    },
    SymlinkRefused {
        path: PathBuf,
    },
    Io {
        path: PathBuf,
        source: io::Error,
    },
    Protocol(String),
    /// The daemon understood the request but could not fulfil it.
    Daemon(String),
}

impl fmt::Display for IpcError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DaemonNotRunning { socket } => write!(
                formatter,
                "the clipboardx daemon is not running (no socket at {}); start it with `clipboardx daemon`",
                socket.display()
            ),
            Self::AlreadyRunning { socket } => write!(
                formatter,
                "another clipboardx daemon is already running ({})",
                socket.display()
            ),
            Self::SymlinkRefused { path } => write!(
                formatter,
                "refusing to use {} because it is a symbolic link",
                path.display()
            ),
            Self::Io { path, source } => write!(formatter, "{}: {source}", path.display()),
            Self::Protocol(message) => write!(formatter, "invalid message: {message}"),
            Self::Daemon(message) => write!(formatter, "daemon error: {message}"),
        }
    }
}

impl std::error::Error for IpcError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Answers one request using `backend`. Never fails: problems become `Response::Error`.
pub fn handle_request(request: Request, backend: &dyn DaemonBackend) -> Response {
    let outcome = match request {
        Request::List { limit } => backend
            .list(limit)
            .map(|entries| Response::Entries { entries }),
        Request::Copy { id } => backend.copy(&id).map(|()| Response::Copied),
    };
    outcome.unwrap_or_else(|message| Response::Error { message })
}

/// Reads one request line from `reader`, answers it on `writer`.
pub fn serve_connection(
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

fn write_message(writer: &mut impl Write, message: &impl Serialize) -> io::Result<()> {
    serde_json::to_writer(&mut *writer, message).map_err(io::Error::other)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

/// Reads one newline-terminated message, refusing anything over `max_bytes`.
/// Returns `Ok(None)` when the peer closed the connection without sending anything.
fn read_message(reader: impl BufRead, max_bytes: u64) -> Result<Option<String>, String> {
    let mut limited = reader.take(max_bytes + 1);
    let mut buffer = Vec::new();
    limited
        .read_until(b'\n', &mut buffer)
        .map_err(|read_error| format!("cannot read message: {read_error}"))?;

    if buffer.is_empty() {
        return Ok(None);
    }
    if buffer.len() as u64 > max_bytes {
        return Err(format!("message too large (limit {max_bytes} bytes)"));
    }
    String::from_utf8(buffer)
        .map(Some)
        .map_err(|_| "message is not valid UTF-8".to_owned())
}

pub struct SocketServer {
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

/// Sends one request to the daemon and waits for its answer.
pub fn send_request(socket: &Path, request: &Request) -> Result<Response, IpcError> {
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
pub fn list_entries(socket: &Path, limit: usize) -> Result<Vec<WireEntry>, IpcError> {
    match send_request(socket, &Request::List { limit })? {
        Response::Entries { entries } => Ok(entries),
        Response::Error { message } => Err(IpcError::Daemon(message)),
        unexpected => Err(IpcError::Protocol(format!(
            "expected entries, got {unexpected:?}"
        ))),
    }
}

/// Asks the daemon to put the entry with `id` back on the clipboard.
pub fn copy_entry(socket: &Path, id: &str) -> Result<(), IpcError> {
    match send_request(socket, &Request::Copy { id: id.to_owned() })? {
        Response::Copied => Ok(()),
        Response::Error { message } => Err(IpcError::Daemon(message)),
        unexpected => Err(IpcError::Protocol(format!(
            "expected copied, got {unexpected:?}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::sync::{Arc, Mutex};

    /// Records copies and serves a fixed list, like a daemon with a known history.
    #[derive(Default)]
    struct FakeBackend {
        entries: Vec<WireEntry>,
        copied: Mutex<Vec<String>>,
        fail_copies: bool,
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
    }

    fn wire(content: &str, copied_at_ms: i64) -> WireEntry {
        WireEntry {
            id: entry_id(content),
            preview: content.to_owned(),
            size_bytes: content.len(),
            copied_at_ms,
            kind: classify(content),
        }
    }

    fn history_entry(content: &str) -> ClipboardEntry {
        ClipboardEntry {
            content: content.into(),
            copied_at: std::time::UNIX_EPOCH + Duration::from_millis(42),
        }
    }

    #[test]
    fn wire_entry_summarizes_image_entries() {
        let image = crate::history::ImageInfo {
            id: "ab".repeat(32),
            width: 1920,
            height: 1080,
            png_bytes: 123_456,
        };
        let content = EntryContent::Image(image.clone());
        let entry = ClipboardEntry {
            content: content.clone(),
            copied_at: std::time::UNIX_EPOCH + Duration::from_millis(42),
        };

        let wired = wire_entry(&entry);

        assert_eq!(
            wired,
            WireEntry {
                id: content_id(&content),
                preview: "image 1920×1080".into(),
                size_bytes: 123_456,
                copied_at_ms: 42,
                kind: ContentKind::Text,
            }
        );
        assert_ne!(wired.id, entry_id(&image.id));
    }

    #[test]
    fn content_id_of_text_matches_entry_id() {
        assert_eq!(content_id(&"hello".into()), entry_id("hello"));
    }

    #[test]
    fn wire_entry_keeps_short_content_whole() {
        let wired = wire_entry(&history_entry("hello"));

        assert_eq!(wired, wire("hello", 42));
    }

    #[test]
    fn wire_entry_truncates_preview_at_character_boundary() {
        // 'ñ' is 2 bytes, so PREVIEW_BYTES / 2 + 1 of them overflow the preview by one byte.
        let content = "ñ".repeat(PREVIEW_BYTES / 2 + 1);

        let wired = wire_entry(&history_entry(&content));

        assert_eq!(wired.preview, "ñ".repeat(PREVIEW_BYTES / 2));
        assert_eq!(wired.size_bytes, content.len());
        assert_eq!(wired.id, entry_id(&content));
    }

    #[test]
    fn kind_is_detected_from_full_content_not_truncated_preview() {
        let long_json = format!(r#"{{"data": "{}"}}"#, "x".repeat(PREVIEW_BYTES * 2));

        let wired = wire_entry(&history_entry(&long_json));

        assert!(wired.preview.len() < long_json.len());
        assert_eq!(wired.kind, ContentKind::Json);
    }

    #[test]
    fn entry_id_is_stable_hex_and_distinguishes_content() {
        assert_eq!(entry_id("a"), entry_id("a"));
        assert_ne!(entry_id("a"), entry_id("b"));
        assert_eq!(entry_id("a").len(), 64);
        assert!(entry_id("a").chars().all(|digit| digit.is_ascii_hexdigit()));
    }

    fn backend_with(contents: &[&str]) -> FakeBackend {
        FakeBackend {
            entries: contents
                .iter()
                .enumerate()
                .map(|(index, content)| wire(content, index as i64))
                .collect(),
            ..FakeBackend::default()
        }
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
    fn wire_format_is_tagged_json() {
        assert_eq!(
            serde_json::to_string(&Request::List { limit: 5 }).unwrap(),
            r#"{"type":"list","limit":5}"#
        );
        assert_eq!(
            serde_json::to_string(&Response::Copied).unwrap(),
            r#"{"type":"copied"}"#
        );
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
            },
            &backend,
        );

        assert_eq!(response, Response::Copied);
        assert_eq!(*backend.copied.lock().unwrap(), vec!["abc123"]);
    }

    #[test]
    fn backend_failure_becomes_error_response() {
        let backend = FakeBackend {
            fail_copies: true,
            ..FakeBackend::default()
        };

        let response = handle_request(Request::Copy { id: "x".into() }, &backend);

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

    #[test]
    fn oversized_message_is_rejected_without_reading_it_all() {
        // An endless stream with no newline: reading it fully would never finish.
        let endless = io::repeat(b'x');

        let message = read_message(BufReader::new(endless), MAX_REQUEST_BYTES).unwrap_err();

        assert!(message.contains("too large"), "got: {message}");
    }

    // --- real sockets ---

    fn socket_path(scratch: &tempfile::TempDir) -> PathBuf {
        scratch.path().join("clipboardx").join("daemon.sock")
    }

    fn spawn_server(socket: &Path, backend: FakeBackend) -> Arc<FakeBackend> {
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
    fn client_and_server_round_trip_over_socket() {
        let scratch = tempfile::tempdir().unwrap();
        let socket = socket_path(&scratch);
        let backend = spawn_server(&socket, backend_with(&["first", "second"]));

        let entries = list_entries(&socket, 10).unwrap();
        copy_entry(&socket, "chosen-id").unwrap();

        assert_eq!(entries, vec![wire("first", 0), wire("second", 1)]);
        assert_eq!(*backend.copied.lock().unwrap(), vec!["chosen-id"]);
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

        let copy_error = copy_entry(&socket, "x").unwrap_err();

        assert!(
            matches!(copy_error, IpcError::Daemon(message) if message == "clipboard unavailable")
        );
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

    #[test]
    fn client_reports_daemon_not_running() {
        let scratch = tempfile::tempdir().unwrap();

        let list_error = list_entries(&socket_path(&scratch), 10).unwrap_err();

        assert!(matches!(list_error, IpcError::DaemonNotRunning { .. }));
    }
}
