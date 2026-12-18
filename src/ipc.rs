//! Communication between the daemon and its clients over a Unix socket.
//!
//! Protocol: one connection per request. The client writes one JSON object followed
//! by a newline; the daemon answers with one JSON line and closes the connection.
//!
//! Security: the socket lives in a 0700 directory inside `$XDG_RUNTIME_DIR` and is
//! itself 0600, so only the same user can talk to the daemon. Messages are size-bounded
//! so a misbehaving client cannot make the daemon allocate unbounded memory.

pub(crate) mod client;
pub(crate) mod protocol;
pub(crate) mod server;

use std::fmt;
use std::io;
use std::path::PathBuf;

#[derive(Debug)]
pub(crate) enum IpcError {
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
