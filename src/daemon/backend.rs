//! Answers the picker's requests from the shared history.

use std::sync::Mutex;

use arboard::Clipboard;

use super::{SharedRecorder, lock_recorder};
use crate::domain::history::EntryContent;
use crate::ipc::protocol::{WireEntry, content_id, wire_entry};
use crate::ipc::server::DaemonBackend;

/// Answers client requests from the shared history.
pub(crate) struct HistoryBackend {
    pub(crate) recorder: SharedRecorder,
    pub(crate) clipboard: Mutex<Clipboard>,
}

impl DaemonBackend for HistoryBackend {
    fn list(&self, limit: usize) -> Result<Vec<WireEntry>, String> {
        let recorder = lock_recorder(&self.recorder);
        Ok(recorder
            .history()
            .iter()
            .take(limit)
            .map(wire_entry)
            .collect())
    }

    fn copy(&self, id: &str) -> Result<(), String> {
        let content = lock_recorder(&self.recorder)
            .history()
            .iter()
            .find(|entry| content_id(&entry.content) == id)
            .map(|entry| entry.content.clone())
            .ok_or("no history entry with that id; it may have been removed")?;
        let EntryContent::Text(text) = content else {
            return Err("copying images back is not supported yet".into());
        };

        // Setting the clipboard triggers the watcher, which moves this entry to the front.
        self.clipboard
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .set_text(text)
            .map_err(|set_error| format!("cannot set clipboard: {set_error}"))
    }
}
