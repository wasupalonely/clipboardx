//! In-memory clipboard history: keeps the most recent entries, newest first.

use std::collections::VecDeque;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// An image copied to the clipboard. Only its metadata lives in memory and in the
/// database; the pixels are stored on disk as PNG files named after `id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ImageInfo {
    /// Hex blake3 hash of the raw RGBA pixels.
    pub id: String,
    pub width: u32,
    pub height: u32,
    /// Size of the full-resolution PNG file.
    pub png_bytes: usize,
}

impl ImageInfo {
    /// Human-readable summary such as `image 1920×1080`.
    pub fn summary(&self) -> String {
        format!("image {}×{}", self.width, self.height)
    }
}

/// An image ready to be stored: its metadata plus both encoded PNG files.
#[derive(Debug, Clone)]
pub(crate) struct EncodedImage {
    pub info: ImageInfo,
    pub png: Vec<u8>,
    pub thumbnail_png: Vec<u8>,
}

/// What a history entry holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EntryContent {
    Text(String),
    Image(ImageInfo),
}

impl EntryContent {
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            Self::Image(_) => None,
        }
    }

    pub fn as_image(&self) -> Option<&ImageInfo> {
        match self {
            Self::Text(_) => None,
            Self::Image(image) => Some(image),
        }
    }

    /// Stable fingerprint used to deduplicate and to identify entries.
    pub fn hash(&self) -> [u8; 32] {
        match self {
            Self::Text(text) => content_hash(text),
            Self::Image(image) => image_content_hash(&image.id),
        }
    }

    /// Whether both values are the same clipboard content (same text or same pixels).
    fn is_same_value(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Text(left), Self::Text(right)) => left == right,
            (Self::Image(left), Self::Image(right)) => left.id == right.id,
            _ => false,
        }
    }

    /// Single-line preview of at most `max_chars` characters.
    pub fn preview(&self, max_chars: usize) -> String {
        match self {
            Self::Text(text) => preview(text, max_chars),
            Self::Image(image) => preview(&image.summary(), max_chars),
        }
    }
}

impl From<String> for EntryContent {
    fn from(text: String) -> Self {
        Self::Text(text)
    }
}

impl From<&str> for EntryContent {
    fn from(text: &str) -> Self {
        Self::Text(text.to_owned())
    }
}

/// A single captured clipboard value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClipboardEntry {
    pub content: EntryContent,
    pub copied_at: SystemTime,
    /// Set only for secrets: they live in memory until this moment and are never stored.
    pub expires_at: Option<SystemTime>,
}

impl ClipboardEntry {
    /// A regular entry, kept until it is trimmed.
    pub fn new(content: EntryContent, copied_at: SystemTime) -> Self {
        Self {
            content,
            copied_at,
            expires_at: None,
        }
    }

    pub fn is_secret(&self) -> bool {
        self.expires_at.is_some()
    }
}

/// Largest entries the history accepts. Text and images have separate limits
/// because screenshots are routinely much larger than copied text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SizeLimits {
    pub max_text_bytes: usize,
    /// Measured on the encoded PNG, which is what ends up on disk.
    pub max_image_bytes: usize,
}

/// What happened when a new value was offered to the history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PushOutcome {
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
pub(crate) struct History {
    entries: VecDeque<ClipboardEntry>,
    capacity: usize,
    limits: SizeLimits,
}

impl History {
    /// Creates an empty history that keeps at most `capacity` entries,
    /// each within `limits`.
    ///
    /// # Panics
    /// Panics if `capacity` is zero, because a history that cannot hold anything is a bug.
    pub fn new(capacity: usize, limits: SizeLimits) -> Self {
        assert!(capacity > 0, "history capacity must be greater than zero");
        Self {
            entries: VecDeque::with_capacity(capacity),
            capacity,
            limits,
        }
    }

    /// Rebuilds a history from previously saved entries (newest first),
    /// keeping only the first `capacity` of them.
    pub fn restore(newest_first: Vec<ClipboardEntry>, capacity: usize, limits: SizeLimits) -> Self {
        let mut history = Self::new(capacity, limits);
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

    /// Whether `content` is bigger than the limit for its kind.
    pub fn exceeds_size_limit(&self, content: &EntryContent) -> bool {
        match content {
            EntryContent::Text(text) => text.len() > self.limits.max_text_bytes,
            EntryContent::Image(image) => image.png_bytes > self.limits.max_image_bytes,
        }
    }

    pub fn push(&mut self, content: EntryContent) -> PushOutcome {
        if content.as_text().is_some_and(|text| text.trim().is_empty()) {
            return PushOutcome::Ignored;
        }
        if self.exceeds_size_limit(&content) {
            return PushOutcome::TooLarge;
        }

        let existing_position = self
            .entries
            .iter()
            .position(|entry| entry.content.is_same_value(&content));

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
        self.entries
            .push_front(ClipboardEntry::new(content, SystemTime::now()));
        PushOutcome::Added
    }

    /// Turns the newest entry into a secret that expires at `expires_at`, or extends it.
    pub fn set_newest_expiry(&mut self, expires_at: SystemTime) {
        if let Some(newest) = self.entries.front_mut() {
            newest.expires_at = Some(expires_at);
        }
    }

    /// Whether `content` is already in the history as a secret.
    pub fn holds_secret(&self, content: &EntryContent) -> bool {
        self.entries
            .iter()
            .any(|entry| entry.is_secret() && entry.content.is_same_value(content))
    }

    /// Removes the secrets whose expiry is at or before `now` and returns them.
    pub fn remove_expired(&mut self, now: SystemTime) -> Vec<ClipboardEntry> {
        let is_expired =
            |entry: &ClipboardEntry| entry.expires_at.is_some_and(|expires_at| expires_at <= now);
        // Called every second under the shared lock: skip rebuilding the deque when
        // nothing expired, which is almost always.
        if !self.entries.iter().any(is_expired) {
            return Vec::new();
        }
        let (expired, kept): (Vec<_>, Vec<_>) = self.entries.drain(..).partition(is_expired);
        self.entries.extend(kept);
        expired
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Iterates entries from newest to oldest.
    pub fn iter(&self) -> impl Iterator<Item = &ClipboardEntry> {
        self.entries.iter()
    }
}

/// Stable fingerprint of a clipboard value, used to deduplicate and to identify entries.
pub(crate) fn content_hash(content: &str) -> [u8; 32] {
    *blake3::hash(content.as_bytes()).as_bytes()
}

/// Fingerprint of an image entry, derived from its pixel hash `image_id`.
///
/// Uses blake3's key-derivation mode, a separate hash domain from `content_hash`,
/// so no copied text can ever produce the same fingerprint as an image.
pub(crate) fn image_content_hash(image_id: &str) -> [u8; 32] {
    blake3::derive_key("clipboardx image entry v1", image_id.as_bytes())
}

/// Milliseconds since the Unix epoch; times before 1970 become 0.
pub(crate) fn to_unix_millis(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .map(|since_epoch| i64::try_from(since_epoch.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Inverse of `to_unix_millis`; negative values become the epoch.
pub(crate) fn from_unix_millis(millis: i64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(u64::try_from(millis).unwrap_or(0))
}

/// Builds a single-line preview of at most `max_chars` characters.
///
/// Counts characters, not bytes: slicing a `String` by bytes would panic
/// in the middle of a multi-byte character such as "ñ" or an emoji.
pub(crate) fn preview(content: &str, max_chars: usize) -> String {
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

    fn limits(max_bytes: usize) -> SizeLimits {
        SizeLimits {
            max_text_bytes: max_bytes,
            max_image_bytes: max_bytes,
        }
    }

    fn saved_entry(content: &str) -> ClipboardEntry {
        ClipboardEntry::new(content.into(), SystemTime::UNIX_EPOCH)
    }

    fn image(id: &str, png_bytes: usize) -> EntryContent {
        EntryContent::Image(ImageInfo {
            id: id.to_owned(),
            width: 1920,
            height: 1080,
            png_bytes,
        })
    }

    #[test]
    fn pushing_the_same_image_again_moves_it_to_front() {
        let mut history = History::new(10, limits(TEST_MAX_BYTES));
        history.push(image("aa", 10));
        history.push("text".into());

        assert_eq!(history.push(image("aa", 10)), PushOutcome::MovedToFront);

        assert_eq!(history.len(), 2);
        assert_eq!(history.newest().unwrap().content, image("aa", 10));
    }

    #[test]
    fn image_larger_than_max_image_bytes_is_too_large() {
        let mut history = History::new(
            10,
            SizeLimits {
                max_text_bytes: 1_000_000,
                max_image_bytes: 100,
            },
        );

        assert_eq!(history.push(image("aa", 101)), PushOutcome::TooLarge);
        assert_eq!(history.push(image("bb", 100)), PushOutcome::Added);
        assert_eq!(history.len(), 1);
    }

    #[test]
    fn text_is_limited_by_max_text_bytes_not_max_image_bytes() {
        let mut history = History::new(
            10,
            SizeLimits {
                max_text_bytes: 4,
                max_image_bytes: 1_000,
            },
        );

        assert_eq!(history.push("12345".into()), PushOutcome::TooLarge);
    }

    #[test]
    fn text_and_image_hashes_never_collide() {
        let image_id = "ab".repeat(32);
        let image_content = image(&image_id, 1);

        assert_ne!(image_content.hash(), content_hash(&image_id));
        assert_ne!(
            image_content.hash(),
            EntryContent::Text(image_id.clone()).hash()
        );
        assert_eq!(image_content.hash(), image(&image_id, 1).hash());
    }

    #[test]
    fn image_preview_shows_its_dimensions() {
        assert_eq!(image("aa", 1).preview(80), "image 1920×1080");
    }

    #[test]
    fn restore_keeps_saved_order_and_timestamps() {
        let history = History::restore(
            vec![saved_entry("new"), saved_entry("old")],
            10,
            limits(TEST_MAX_BYTES),
        );

        assert_eq!(contents(&history), vec!["new", "old"]);
        assert_eq!(history.newest().unwrap().copied_at, SystemTime::UNIX_EPOCH);
    }

    #[test]
    fn restore_drops_entries_beyond_capacity() {
        let history = History::restore(
            vec![saved_entry("c"), saved_entry("b"), saved_entry("a")],
            2,
            limits(TEST_MAX_BYTES),
        );

        assert_eq!(contents(&history), vec!["c", "b"]);
    }

    #[test]
    fn restored_history_still_deduplicates() {
        let mut history = History::restore(
            vec![saved_entry("b"), saved_entry("a")],
            10,
            limits(TEST_MAX_BYTES),
        );

        assert_eq!(history.push("a".into()), PushOutcome::MovedToFront);
        assert_eq!(contents(&history), vec!["a", "b"]);
    }

    #[test]
    fn newest_returns_most_recent_entry_or_none() {
        let mut history = History::new(10, limits(TEST_MAX_BYTES));
        assert!(history.newest().is_none());

        history.push("first".into());
        history.push("second".into());

        assert_eq!(history.newest().unwrap().content, "second".into());
    }

    #[test]
    fn push_rejects_values_larger_than_max_entry_size() {
        let mut history = History::new(10, limits(4));

        assert_eq!(history.push("12345".into()), PushOutcome::TooLarge);

        assert!(history.is_empty());
    }

    #[test]
    fn push_accepts_value_exactly_at_max_entry_size() {
        let mut history = History::new(10, limits(4));

        assert_eq!(history.push("1234".into()), PushOutcome::Added);
    }

    #[test]
    fn max_entry_size_is_measured_in_bytes_not_characters() {
        // "ññ" is 2 characters but 4 bytes in UTF-8.
        let mut history = History::new(10, limits(3));

        assert_eq!(history.push("ññ".into()), PushOutcome::TooLarge);
    }

    fn contents(history: &History) -> Vec<&str> {
        history
            .iter()
            .filter_map(|entry| entry.content.as_text())
            .collect()
    }

    #[test]
    fn push_adds_new_value_as_most_recent() {
        let mut history = History::new(10, limits(TEST_MAX_BYTES));

        assert_eq!(history.push("first".into()), PushOutcome::Added);
        assert_eq!(history.push("second".into()), PushOutcome::Added);

        assert_eq!(contents(&history), vec!["second", "first"]);
        assert_eq!(history.len(), 2);
    }

    #[test]
    fn push_moves_duplicate_to_front_instead_of_storing_twice() {
        let mut history = History::new(10, limits(TEST_MAX_BYTES));
        history.push("a".into());
        history.push("b".into());

        assert_eq!(history.push("a".into()), PushOutcome::MovedToFront);

        assert_eq!(contents(&history), vec!["a", "b"]);
    }

    #[test]
    fn push_ignores_empty_and_whitespace_only_values() {
        let mut history = History::new(10, limits(TEST_MAX_BYTES));

        assert_eq!(history.push(String::new().into()), PushOutcome::Ignored);
        assert_eq!(history.push("  \n\t ".into()), PushOutcome::Ignored);

        assert!(history.is_empty());
    }

    #[test]
    fn push_evicts_oldest_entry_when_capacity_is_reached() {
        let mut history = History::new(2, limits(TEST_MAX_BYTES));
        history.push("old".into());
        history.push("middle".into());

        history.push("new".into());

        assert_eq!(contents(&history), vec!["new", "middle"]);
    }

    #[test]
    #[should_panic(expected = "capacity")]
    fn new_rejects_zero_capacity() {
        History::new(0, limits(TEST_MAX_BYTES));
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
