//! Clipboard watcher: reads every new clipboard value into the shared history.

use std::io;
use std::time::{Duration, SystemTime};

use arboard::Clipboard;
use clipboard_master::{CallbackResult, ClipboardHandler};

use super::focus::FocusProbe;
use super::password_hint::PasswordHintProbe;
use super::{SharedRecorder, lock_recorder};
use crate::config::Config;
use crate::domain::history::{EntryContent, PushOutcome};
use crate::domain::recorder::RecorderError;
use crate::storage::image_store::encode_image;
use crate::storage::sqlite_store::StoreError;

const PREVIEW_MAX_CHARS: usize = 80;

/// Reacts to clipboard change notifications by reading the new value into the history.
pub(crate) struct ClipboardWatcher {
    pub(crate) clipboard: Clipboard,
    pub(crate) recorder: SharedRecorder,
    pub(crate) config: Config,
    /// `None` when the X server could not be queried; detection then relies on patterns.
    pub(crate) hint_probe: Option<PasswordHintProbe>,
    /// The hint query can fail on every copy (an owner that never answers); one
    /// warning is enough.
    pub(crate) hint_failure_reported: bool,
    /// Only connected when `history.ignore_apps` names an app.
    pub(crate) focus_probe: Option<FocusProbe>,
    pub(crate) focus_failure_reported: bool,
}

/// The log line for a recorded value, or `None` when nothing should be printed.
/// A secret is never shown: only that one was stored and when it expires.
fn capture_line(
    outcome: PushOutcome,
    content: &EntryContent,
    stored: usize,
    secret_expires_in: Option<Duration>,
) -> Option<String> {
    let label = match outcome {
        PushOutcome::Added => "new",
        PushOutcome::MovedToFront => "repeat",
        PushOutcome::Ignored | PushOutcome::TooLarge => return None,
    };
    Some(match secret_expires_in {
        Some(time_left) => format!(
            "[secret] ({stored} stored) expires in {} s",
            time_left.as_secs()
        ),
        None => format!(
            "[{label:>6}] ({stored} stored) {}",
            content.preview(PREVIEW_MAX_CHARS)
        ),
    })
}

impl ClipboardWatcher {
    fn report(
        &self,
        outcome: PushOutcome,
        content: &EntryContent,
        stored: usize,
        secret_expires_in: Option<Duration>,
    ) {
        if outcome == PushOutcome::TooLarge {
            self.report_too_large(content);
        } else if let Some(line) = capture_line(outcome, content, stored, secret_expires_in) {
            println!("{line}");
        }
    }

    /// Asks the clipboard owner for the password manager hint. Any failure counts as
    /// "no hint": pattern detection still applies to the text.
    fn clipboard_is_marked_secret(&mut self) -> bool {
        let Some(probe) = &self.hint_probe else {
            return false;
        };
        match probe.clipboard_is_marked_secret() {
            Ok(is_secret) => is_secret,
            Err(query_error) => {
                if !self.hint_failure_reported {
                    self.hint_failure_reported = true;
                    eprintln!(
                        "[ warn ] could not read the password manager hint ({query_error}); \
                         relying on secret patterns only"
                    );
                }
                false
            }
        }
    }

    /// Why the copy just made must be ignored because of the app that has the focus.
    /// A focus lookup that fails lets the copy through, with one warning.
    fn app_skip_reason(&mut self) -> Option<String> {
        let probe = self.focus_probe.as_ref()?;
        match probe.focused_wm_class() {
            Ok(wm_class) => self.config.privacy.app_skip_reason(&wm_class),
            Err(focus_error) => {
                if !self.focus_failure_reported {
                    self.focus_failure_reported = true;
                    eprintln!(
                        "[ warn ] cannot see the focused window ({focus_error}); \
                         history.ignore_apps does not apply"
                    );
                }
                None
            }
        }
    }

    fn report_too_large(&self, content: &EntryContent) {
        match content {
            EntryContent::Text(text) => eprintln!(
                "[ skip ] entry of {} KB exceeds history.max_entry_size_kb ({} KB)",
                text.len().div_ceil(1_024),
                self.config.max_entry_bytes / 1_024
            ),
            EntryContent::Image(image) => eprintln!(
                "[ skip ] {} of {} KB exceeds history.max_image_size_kb ({} KB)",
                image.summary(),
                image.png_bytes.div_ceil(1_024),
                self.config.max_image_bytes / 1_024
            ),
        }
    }

    fn capture_text(&self, text: String, hinted_secret: bool) {
        if let Some(reason) = self.config.privacy.text_skip_reason(&text) {
            eprintln!("[ skip ] {reason}");
            return;
        }
        let content = EntryContent::Text(text.clone());
        let now = SystemTime::now();
        let mut recorder = lock_recorder(&self.recorder);
        let recorded = recorder.record_text(text, hinted_secret, now);
        let stored = recorder.history().len();
        let secret_expires_in = recorder
            .history()
            .newest()
            .filter(|newest| newest.content == content)
            .and_then(|newest| newest.expires_at)
            .map(|expires_at| expires_at.duration_since(now).unwrap_or_default());
        drop(recorder);
        self.finish_capture(recorded, &content, stored, secret_expires_in);
    }

    /// Reached when the clipboard holds no text; images are the other supported format.
    fn capture_image(&mut self, text_error: arboard::Error) {
        let image_data = match self.clipboard.get_image() {
            Ok(image_data) => image_data,
            Err(arboard::Error::ContentNotAvailable) => {
                match text_error {
                    arboard::Error::ContentNotAvailable => {
                        eprintln!("[ skip ] clipboard holds neither text nor an image");
                    }
                    // Not an image either: the text read failed for a real reason.
                    other => eprintln!("[ error] could not read clipboard: {other}"),
                }
                return;
            }
            Err(read_error) => {
                eprintln!("[ error] could not read image from clipboard: {read_error}");
                return;
            }
        };

        if let Some(reason) = self.config.privacy.image_skip_reason() {
            eprintln!("[ skip ] {reason}");
            return;
        }

        // Encoding is the slow part, so it runs before taking the shared lock.
        let encoded = match encode_image(
            image_data.width,
            image_data.height,
            image_data.bytes.into_owned(),
        ) {
            Ok(encoded) => encoded,
            Err(encode_error) => {
                eprintln!("[ error] could not process copied image: {encode_error}");
                return;
            }
        };

        let mut recorder = lock_recorder(&self.recorder);
        let recorded = recorder.record_image(&encoded);
        let stored = recorder.history().len();
        drop(recorder);
        self.finish_capture(recorded, &EntryContent::Image(encoded.info), stored, None);
    }

    fn finish_capture(
        &self,
        recorded: Result<PushOutcome, RecorderError<StoreError, io::Error>>,
        content: &EntryContent,
        stored: usize,
        secret_expires_in: Option<Duration>,
    ) {
        match recorded {
            Ok(outcome) => self.report(outcome, content, stored, secret_expires_in),
            // The value is still in memory for this session; only persistence failed.
            Err(record_error) => eprintln!("[ error] {record_error}"),
        }
    }
}

impl ClipboardHandler for ClipboardWatcher {
    fn on_clipboard_change(&mut self) -> CallbackResult {
        // Checked first: nothing copied in an ignored app is read at all.
        if let Some(reason) = self.app_skip_reason() {
            eprintln!("[ skip ] {reason}");
            return CallbackResult::Next;
        }
        // Asked before reading the text, while the same owner most likely still holds it.
        let hinted_secret = self.clipboard_is_marked_secret();
        match self.clipboard.get_text() {
            Ok(text) => self.capture_text(text, hinted_secret),
            // On X11, arboard reports an image-only clipboard either as ContentNotAvailable
            // or as a generic "incorrect type received" error, so any text failure falls
            // back to reading an image.
            Err(text_error) => self.capture_image(text_error),
        }
        CallbackResult::Next
    }

    // The library default (500 ms) drops changes when the user copies several things quickly.
    fn sleep_interval(&self) -> Duration {
        Duration::from_millis(self.config.watch_interval_ms)
    }

    fn on_clipboard_error(&mut self, watch_error: io::Error) -> CallbackResult {
        eprintln!("[ error] clipboard watcher failed: {watch_error}");
        CallbackResult::StopWithError(watch_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_capture_is_logged_masked_with_its_time_left() {
        let content = EntryContent::Text("hunter2-correct-horse".into());

        let line = capture_line(
            PushOutcome::Added,
            &content,
            3,
            Some(Duration::from_secs(30)),
        )
        .unwrap();

        assert_eq!(line, "[secret] (3 stored) expires in 30 s");
        assert!(!line.contains("hunter2"));
    }

    #[test]
    fn regular_capture_is_logged_with_its_preview_as_before() {
        let content = EntryContent::Text("hello".into());

        assert_eq!(
            capture_line(PushOutcome::Added, &content, 1, None).as_deref(),
            Some("[   new] (1 stored) hello")
        );
        assert_eq!(
            capture_line(PushOutcome::MovedToFront, &content, 1, None).as_deref(),
            Some("[repeat] (1 stored) hello")
        );
        assert_eq!(capture_line(PushOutcome::Ignored, &content, 1, None), None);
    }
}
