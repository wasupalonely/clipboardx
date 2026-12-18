//! In-memory clipboard history: keeps the most recent entries, newest first.

use std::collections::VecDeque;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// A single captured clipboard value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardEntry {
    pub content: String,
    pub copied_at: SystemTime,
}

/// What happened when a new value was offered to the history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushOutcome {
    /// The value was new and is now the most recent entry.
    Added,
    /// The value already existed; it was moved to the front instead of duplicated.
    MovedToFront,
    /// The value was empty or whitespace-only and was not stored.
    Ignored,
    /// The value exceeded the maximum entry size and was not stored.
    TooLarge,
}

/// Bounded history ordered from newest (index 0) to oldest.
#[derive(Debug)]
pub struct History {
    entries: VecDeque<ClipboardEntry>,
    capacity: usize,
    max_entry_bytes: usize,
}

impl History {
    /// Creates an empty history that keeps at most `capacity` entries,
    /// each no larger than `max_entry_bytes`.
    ///
    /// # Panics
    /// Panics if `capacity` is zero, because a history that cannot hold anything is a bug.
    pub fn new(capacity: usize, max_entry_bytes: usize) -> Self {
        assert!(capacity > 0, "history capacity must be greater than zero");
        Self {
            entries: VecDeque::with_capacity(capacity),
            capacity,
            max_entry_bytes,
        }
    }

    /// Rebuilds a history from previously saved entries (newest first),
    /// keeping only the first `capacity` of them.
    pub fn restore(
        newest_first: Vec<ClipboardEntry>,
        capacity: usize,
        max_entry_bytes: usize,
    ) -> Self {
        let mut history = Self::new(capacity, max_entry_bytes);
        history
            .entries
            .extend(newest_first.into_iter().take(capacity));
        history
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// The most recently copied entry, if any.
    pub fn newest(&self) -> Option<&ClipboardEntry> {
        self.entries.front()
    }

    pub fn push(&mut self, content: String) -> PushOutcome {
        if content.trim().is_empty() {
            return PushOutcome::Ignored;
        }
        if content.len() > self.max_entry_bytes {
            return PushOutcome::TooLarge;
        }

        let existing_position = self
            .entries
            .iter()
            .position(|entry| entry.content == content);

        if let Some(position) = existing_position {
            // `remove` hands back ownership of the entry, so it can be re-inserted without cloning.
            if let Some(mut entry) = self.entries.remove(position) {
                entry.copied_at = SystemTime::now();
                self.entries.push_front(entry);
            }
            return PushOutcome::MovedToFront;
        }

        if self.entries.len() == self.capacity {
            self.entries.pop_back();
        }
        self.entries.push_front(ClipboardEntry {
            content,
            copied_at: SystemTime::now(),
        });
        PushOutcome::Added
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Iterates entries from newest to oldest.
    pub fn iter(&self) -> impl Iterator<Item = &ClipboardEntry> {
        self.entries.iter()
    }
}

/// Stable fingerprint of a clipboard value, used to deduplicate and to identify entries.
pub fn content_hash(content: &str) -> [u8; 32] {
    *blake3::hash(content.as_bytes()).as_bytes()
}

/// Milliseconds since the Unix epoch; times before 1970 become 0.
pub fn to_unix_millis(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .map(|since_epoch| i64::try_from(since_epoch.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Inverse of `to_unix_millis`; negative values become the epoch.
pub fn from_unix_millis(millis: i64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(u64::try_from(millis).unwrap_or(0))
}

/// Builds a single-line preview of at most `max_chars` characters.
///
/// Counts characters, not bytes: slicing a `String` by bytes would panic
/// in the middle of a multi-byte character such as "ñ" or an emoji.
pub fn preview(content: &str, max_chars: usize) -> String {
    let single_line = content.replace('\n', "⏎");

    if single_line.chars().count() <= max_chars {
        return single_line;
    }

    let kept: String = single_line
        .chars()
        .take(max_chars.saturating_sub(1))
        .collect();
    format!("{kept}…")
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_MAX_BYTES: usize = 1_024;

    fn saved_entry(content: &str) -> ClipboardEntry {
        ClipboardEntry {
            content: content.to_owned(),
            copied_at: SystemTime::UNIX_EPOCH,
        }
    }

    #[test]
    fn restore_keeps_saved_order_and_timestamps() {
        let history = History::restore(
            vec![saved_entry("new"), saved_entry("old")],
            10,
            TEST_MAX_BYTES,
        );

        assert_eq!(contents(&history), vec!["new", "old"]);
        assert_eq!(history.newest().unwrap().copied_at, SystemTime::UNIX_EPOCH);
    }

    #[test]
    fn restore_drops_entries_beyond_capacity() {
        let history = History::restore(
            vec![saved_entry("c"), saved_entry("b"), saved_entry("a")],
            2,
            TEST_MAX_BYTES,
        );

        assert_eq!(contents(&history), vec!["c", "b"]);
    }

    #[test]
    fn restored_history_still_deduplicates() {
        let mut history =
            History::restore(vec![saved_entry("b"), saved_entry("a")], 10, TEST_MAX_BYTES);

        assert_eq!(history.push("a".into()), PushOutcome::MovedToFront);
        assert_eq!(contents(&history), vec!["a", "b"]);
    }

    #[test]
    fn newest_returns_most_recent_entry_or_none() {
        let mut history = History::new(10, TEST_MAX_BYTES);
        assert!(history.newest().is_none());

        history.push("first".into());
        history.push("second".into());

        assert_eq!(history.newest().unwrap().content, "second");
    }

    #[test]
    fn push_rejects_values_larger_than_max_entry_size() {
        let mut history = History::new(10, 4);

        assert_eq!(history.push("12345".into()), PushOutcome::TooLarge);

        assert!(history.is_empty());
    }

    #[test]
    fn push_accepts_value_exactly_at_max_entry_size() {
        let mut history = History::new(10, 4);

        assert_eq!(history.push("1234".into()), PushOutcome::Added);
    }

    #[test]
    fn max_entry_size_is_measured_in_bytes_not_characters() {
        // "ññ" is 2 characters but 4 bytes in UTF-8.
        let mut history = History::new(10, 3);

        assert_eq!(history.push("ññ".into()), PushOutcome::TooLarge);
    }

    fn contents(history: &History) -> Vec<&str> {
        history.iter().map(|entry| entry.content.as_str()).collect()
    }

    #[test]
    fn push_adds_new_value_as_most_recent() {
        let mut history = History::new(10, TEST_MAX_BYTES);

        assert_eq!(history.push("first".into()), PushOutcome::Added);
        assert_eq!(history.push("second".into()), PushOutcome::Added);

        assert_eq!(contents(&history), vec!["second", "first"]);
        assert_eq!(history.len(), 2);
    }

    #[test]
    fn push_moves_duplicate_to_front_instead_of_storing_twice() {
        let mut history = History::new(10, TEST_MAX_BYTES);
        history.push("a".into());
        history.push("b".into());

        assert_eq!(history.push("a".into()), PushOutcome::MovedToFront);

        assert_eq!(contents(&history), vec!["a", "b"]);
    }

    #[test]
    fn push_ignores_empty_and_whitespace_only_values() {
        let mut history = History::new(10, TEST_MAX_BYTES);

        assert_eq!(history.push(String::new()), PushOutcome::Ignored);
        assert_eq!(history.push("  \n\t ".into()), PushOutcome::Ignored);

        assert!(history.is_empty());
    }

    #[test]
    fn push_evicts_oldest_entry_when_capacity_is_reached() {
        let mut history = History::new(2, TEST_MAX_BYTES);
        history.push("old".into());
        history.push("middle".into());

        history.push("new".into());

        assert_eq!(contents(&history), vec!["new", "middle"]);
    }

    #[test]
    #[should_panic(expected = "capacity")]
    fn new_rejects_zero_capacity() {
        History::new(0, TEST_MAX_BYTES);
    }

    #[test]
    fn preview_keeps_short_text_unchanged() {
        assert_eq!(preview("hello", 10), "hello");
    }

    #[test]
    fn preview_truncates_long_text_with_ellipsis() {
        assert_eq!(preview("abcdefghij", 5), "abcd…");
    }

    #[test]
    fn preview_counts_characters_not_bytes() {
        assert_eq!(preview("ñañañaña", 4), "ñañ…");
    }

    #[test]
    fn preview_flattens_newlines_into_single_line() {
        assert_eq!(preview("line one\nline two", 50), "line one⏎line two");
    }
}
