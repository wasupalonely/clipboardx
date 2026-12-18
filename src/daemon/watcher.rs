//! Clipboard watcher: reads every new clipboard value into the shared history.

use std::io;
use std::time::Duration;

use arboard::Clipboard;
use clipboard_master::{CallbackResult, ClipboardHandler};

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
}

impl ClipboardWatcher {
    fn report(&self, outcome: PushOutcome, content: &EntryContent, stored: usize) {
        let label = match outcome {
            PushOutcome::Added => "new",
            PushOutcome::MovedToFront => "repeat",
            PushOutcome::Ignored => return,
            PushOutcome::TooLarge => {
                self.report_too_large(content);
                return;
            }
        };
        println!(
            "[{label:>6}] ({stored} stored) {}",
            content.preview(PREVIEW_MAX_CHARS)
        );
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

    fn capture_text(&self, text: String) {
        let content = EntryContent::Text(text.clone());
        let mut recorder = lock_recorder(&self.recorder);
        let recorded = recorder.record(text);
        let stored = recorder.history().len();
        drop(recorder);
        self.finish_capture(recorded, &content, stored);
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
        self.finish_capture(recorded, &EntryContent::Image(encoded.info), stored);
    }

    fn finish_capture(
        &self,
        recorded: Result<PushOutcome, RecorderError<StoreError, io::Error>>,
        content: &EntryContent,
        stored: usize,
    ) {
        match recorded {
            Ok(outcome) => self.report(outcome, content, stored),
            // The value is still in memory for this session; only persistence failed.
            Err(record_error) => eprintln!("[ error] {record_error}"),
        }
    }
}

impl ClipboardHandler for ClipboardWatcher {
    fn on_clipboard_change(&mut self) -> CallbackResult {
        match self.clipboard.get_text() {
            Ok(text) => self.capture_text(text),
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
