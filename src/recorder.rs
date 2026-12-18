//! Keeps the in-memory history and its persistent storage in step.
//!
//! The recorder only knows the `HistoryStore` trait, not SQLite: any storage that
//! implements the trait can be plugged in (tests use an in-memory fake).

use crate::history::{ClipboardEntry, History, PushOutcome};

/// What a persistent backend must provide. Entries are always ordered newest first.
pub trait HistoryStore {
    type Error: std::error::Error;

    /// Returns at most `limit` entries, newest first.
    fn load_recent(&self, limit: usize) -> Result<Vec<ClipboardEntry>, Self::Error>;

    /// Inserts the entry, or marks an identical existing one as the most recent.
    fn save(&mut self, entry: &ClipboardEntry) -> Result<(), Self::Error>;

    /// Deletes everything except the `max_entries` most recent entries; returns how many were removed.
    fn trim_to(&mut self, max_entries: usize) -> Result<usize, Self::Error>;
}

pub struct Recorder<S: HistoryStore> {
    history: History,
    store: S,
}

impl<S: HistoryStore> Recorder<S> {
    /// Restores the history from `store`, first removing entries beyond `capacity`
    /// (the user may have lowered `max_entries`). Returns the recorder and how many
    /// stored entries were removed.
    pub fn open(
        mut store: S,
        capacity: usize,
        max_entry_bytes: usize,
    ) -> Result<(Self, usize), S::Error> {
        let removed = store.trim_to(capacity)?;
        let saved_entries = store.load_recent(capacity)?;
        let history = History::restore(saved_entries, capacity, max_entry_bytes);
        Ok((Self { history, store }, removed))
    }

    /// Adds a clipboard value to the history and persists the change.
    ///
    /// On a storage error the in-memory history is still updated, so the value stays
    /// usable for this session even if it could not be written to disk.
    pub fn record(&mut self, content: String) -> Result<PushOutcome, S::Error> {
        let outcome = self.history.push(content);

        if matches!(outcome, PushOutcome::Added | PushOutcome::MovedToFront)
            && let Some(newest) = self.history.newest()
        {
            self.store.save(newest)?;
            if outcome == PushOutcome::Added {
                self.store.trim_to(self.history.capacity())?;
            }
        }
        Ok(outcome)
    }

    pub fn history(&self) -> &History {
        &self.history
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use std::time::SystemTime;

    /// In-memory stand-in for a real database; `entries` is newest first.
    #[derive(Default)]
    struct FakeStore {
        entries: Vec<ClipboardEntry>,
        fail_saves: bool,
    }

    impl FakeStore {
        fn with_contents(newest_first: &[&str]) -> Self {
            Self {
                entries: newest_first.iter().map(|content| entry(content)).collect(),
                fail_saves: false,
            }
        }

        fn contents(&self) -> Vec<&str> {
            self.entries
                .iter()
                .map(|entry| entry.content.as_str())
                .collect()
        }
    }

    impl HistoryStore for FakeStore {
        type Error = io::Error;

        fn load_recent(&self, limit: usize) -> Result<Vec<ClipboardEntry>, io::Error> {
            Ok(self.entries.iter().take(limit).cloned().collect())
        }

        fn save(&mut self, saved: &ClipboardEntry) -> Result<(), io::Error> {
            if self.fail_saves {
                return Err(io::Error::other("disk full"));
            }
            self.entries
                .retain(|existing| existing.content != saved.content);
            self.entries.insert(0, saved.clone());
            Ok(())
        }

        fn trim_to(&mut self, max_entries: usize) -> Result<usize, io::Error> {
            let removed = self.entries.len().saturating_sub(max_entries);
            self.entries.truncate(max_entries);
            Ok(removed)
        }
    }

    fn entry(content: &str) -> ClipboardEntry {
        ClipboardEntry {
            content: content.to_owned(),
            copied_at: SystemTime::UNIX_EPOCH,
        }
    }

    fn history_contents<S: HistoryStore>(recorder: &Recorder<S>) -> Vec<String> {
        recorder
            .history()
            .iter()
            .map(|entry| entry.content.clone())
            .collect()
    }

    #[test]
    fn open_restores_stored_entries_newest_first() {
        let store = FakeStore::with_contents(&["new", "old"]);

        let (recorder, removed) = Recorder::open(store, 10, 1_024).unwrap();

        assert_eq!(history_contents(&recorder), vec!["new", "old"]);
        assert_eq!(removed, 0);
    }

    #[test]
    fn open_trims_store_when_capacity_was_lowered() {
        let store = FakeStore::with_contents(&["c", "b", "a"]);

        let (recorder, removed) = Recorder::open(store, 2, 1_024).unwrap();

        assert_eq!(history_contents(&recorder), vec!["c", "b"]);
        assert_eq!(removed, 1);
        assert_eq!(recorder.store.contents(), vec!["c", "b"]);
    }

    #[test]
    fn record_persists_new_value() {
        let (mut recorder, _) = Recorder::open(FakeStore::default(), 10, 1_024).unwrap();

        assert_eq!(recorder.record("hello".into()).unwrap(), PushOutcome::Added);

        assert_eq!(recorder.store.contents(), vec!["hello"]);
    }

    #[test]
    fn record_persists_repeat_as_most_recent() {
        let store = FakeStore::with_contents(&["b", "a"]);
        let (mut recorder, _) = Recorder::open(store, 10, 1_024).unwrap();

        assert_eq!(
            recorder.record("a".into()).unwrap(),
            PushOutcome::MovedToFront
        );

        assert_eq!(recorder.store.contents(), vec!["a", "b"]);
    }

    #[test]
    fn record_does_not_persist_ignored_or_too_large_values() {
        let (mut recorder, _) = Recorder::open(FakeStore::default(), 10, 4).unwrap();

        assert_eq!(recorder.record("   ".into()).unwrap(), PushOutcome::Ignored);
        assert_eq!(
            recorder.record("too long".into()).unwrap(),
            PushOutcome::TooLarge
        );

        assert!(recorder.store.contents().is_empty());
    }

    #[test]
    fn record_keeps_store_within_capacity() {
        let (mut recorder, _) = Recorder::open(FakeStore::default(), 2, 1_024).unwrap();

        for content in ["a", "b", "c"] {
            recorder.record(content.into()).unwrap();
        }

        assert_eq!(recorder.store.contents(), vec!["c", "b"]);
        assert_eq!(history_contents(&recorder), vec!["c", "b"]);
    }

    #[test]
    fn record_reports_storage_error_but_keeps_value_in_memory() {
        let store = FakeStore {
            fail_saves: true,
            ..FakeStore::default()
        };
        let (mut recorder, _) = Recorder::open(store, 10, 1_024).unwrap();

        assert!(recorder.record("unsaved".into()).is_err());

        assert_eq!(history_contents(&recorder), vec!["unsaved"]);
    }
}
