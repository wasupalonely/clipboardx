//! Forgets secrets when their time is up, like a password manager does.
//!
//! Once a second the expired secrets leave the history; if the clipboard still holds
//! one of them, the clipboard is cleared so the secret cannot be pasted any more.

use std::thread;
use std::time::{Duration, SystemTime};

use arboard::Clipboard;

use super::{SharedRecorder, lock_recorder};
use crate::domain::history::content_hash;

/// Precise enough for TTLs counted in whole seconds, and cheap: a tick with nothing
/// expired only takes the history lock briefly.
const TICK: Duration = Duration::from_secs(1);

/// Whether the clipboard must be cleared: only when it still holds one of the expired
/// secrets. Compared by hash so the secret text is never logged or kept around.
pub(crate) fn should_clear_clipboard(clipboard_text: Option<&str>, expired: &[[u8; 32]]) -> bool {
    clipboard_text.is_some_and(|text| expired.contains(&content_hash(text)))
}

/// Runs forever; meant for its own thread.
pub(crate) fn run(recorder: &SharedRecorder, mut clipboard: Clipboard) {
    loop {
        thread::sleep(TICK);
        let expired = lock_recorder(recorder).expire_secrets(SystemTime::now());
        if expired.is_empty() {
            continue;
        }
        for _ in &expired {
            println!("[expire] secret removed");
        }
        clear_if_still_held(&mut clipboard, &expired);
    }
}

fn clear_if_still_held(clipboard: &mut Clipboard, expired: &[[u8; 32]]) {
    let clipboard_text = match clipboard.get_text() {
        Ok(text) => Some(text),
        // Empty, or holding an image: nothing of ours to clear.
        Err(arboard::Error::ContentNotAvailable) => None,
        Err(read_error) => {
            eprintln!("[ warn ] could not check the clipboard for an expired secret: {read_error}");
            return;
        }
    };
    if !should_clear_clipboard(clipboard_text.as_deref(), expired) {
        return;
    }
    // The watcher then finds neither text nor an image, so clearing records nothing.
    match clipboard.clear() {
        Ok(()) => println!("[expire] clipboard cleared"),
        Err(clear_error) => eprintln!("[ error] could not clear the clipboard: {clear_error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_still_holding_an_expired_secret_is_cleared() {
        let expired = [content_hash("other"), content_hash("hunter2")];

        assert!(should_clear_clipboard(Some("hunter2"), &expired));
    }

    #[test]
    fn clipboard_holding_something_else_or_nothing_is_left_alone() {
        let expired = [content_hash("hunter2")];

        assert!(!should_clear_clipboard(Some("hunter2 "), &expired));
        assert!(!should_clear_clipboard(Some("new copy"), &expired));
        assert!(!should_clear_clipboard(None, &expired));
        assert!(!should_clear_clipboard(Some("hunter2"), &[]));
    }
}
