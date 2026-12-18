//! Keeps the in-memory history, its persistent storage and the image files in step.
//!
//! The recorder only knows the `HistoryStore` and `ImageFiles` traits, not SQLite or
//! the filesystem: any adapter implementing them can be plugged in (tests use
//! in-memory fakes).

use std::collections::HashSet;
use std::fmt;
use std::time::{Duration, SystemTime};

use crate::domain::history::{
    ClipboardEntry, EncodedImage, EntryContent, History, PushOutcome, SizeLimits,
};
use crate::domain::secrets::looks_like_secret;

/// How long a secret stays in the history when no other value is configured.
pub(crate) const DEFAULT_SECRET_TTL: Duration = Duration::from_secs(30);

/// What `HistoryStore::trim_to` removed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Trimmed {
    /// How many entries were deleted.
    pub removed: usize,
    /// Ids of the deleted image entries, whose files must be deleted too.
    pub image_ids: Vec<String>,
}

/// What a persistent backend must provide. Entries are always ordered newest first.
pub(crate) trait HistoryStore {
    type Error: std::error::Error;

    /// Returns every pinned entry and at most `limit` unpinned ones, newest first.
    fn load_recent(&self, limit: usize) -> Result<Vec<ClipboardEntry>, Self::Error>;

    /// Inserts the entry, or marks an identical existing one as the most recent.
    fn save(&mut self, entry: &ClipboardEntry) -> Result<(), Self::Error>;

    /// Deletes every unpinned entry except the `max_entries` most recent unpinned ones.
    fn trim_to(&mut self, max_entries: usize) -> Result<Trimmed, Self::Error>;

    /// Marks the entry with this content hash as pinned or not; a missing entry is
    /// not an error.
    fn set_pinned(&mut self, content_hash: &[u8; 32], pinned: bool) -> Result<(), Self::Error>;

    /// Deletes the entry with this content hash; a missing entry is not an error.
    fn delete(&mut self, content_hash: &[u8; 32]) -> Result<(), Self::Error>;
}

/// Where the pixels of image entries live, apart from the history rows.
pub(crate) trait ImageFiles {
    type Error: std::error::Error;

    /// Stores the files of `image`. Writing an image that is already stored does nothing.
    fn write(&self, image: &EncodedImage) -> Result<(), Self::Error>;

    /// Deletes the files of `image_id`; files that are already gone are not an error.
    fn remove(&self, image_id: &str) -> Result<(), Self::Error>;

    /// Deletes every file whose image id is not in `referenced`, including leftovers
    /// of interrupted writes. Returns how many files were removed.
    fn remove_orphans(&self, referenced: &HashSet<&str>) -> Result<usize, Self::Error>;
}

/// `S` is the history store's error, `I` the image files' error.
#[derive(Debug)]
pub(crate) enum RecorderError<S, I> {
    /// The history database failed.
    Store(S),
    /// Writing a new image's files failed; the image was not recorded.
    ImageWrite(I),
    /// Deleting the files of trimmed images failed. The entries are gone; the
    /// leftover files are removed by the orphan cleanup at the next start.
    ImageCleanup(I),
}

impl<S: fmt::Display, I: fmt::Display> fmt::Display for RecorderError<S, I> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(source) => write!(formatter, "could not save history: {source}"),
            Self::ImageWrite(source) => write!(formatter, "could not store image: {source}"),
            Self::ImageCleanup(source) => {
                write!(formatter, "could not delete removed image files: {source}")
            }
        }
    }
}

impl<S, I> std::error::Error for RecorderError<S, I>
where
    S: std::error::Error + 'static,
    I: std::error::Error + 'static,
{
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(source) => Some(source),
            Self::ImageWrite(source) | Self::ImageCleanup(source) => Some(source),
        }
    }
}

/// The error type of a recorder over store `S` and image files `I`.
type RecorderErrorOf<S, I> = RecorderError<<S as HistoryStore>::Error, <I as ImageFiles>::Error>;

pub(crate) struct Recorder<S: HistoryStore, I: ImageFiles> {
    history: History,
    store: S,
    images: I,
    secret_ttl: Duration,
}

impl<S: HistoryStore, I: ImageFiles> Recorder<S, I> {
    /// Restores the history from `store`, first removing entries beyond `capacity`
    /// (the user may have lowered `max_entries`) together with their image files.
    /// Returns the recorder and how many stored entries were removed.
    pub fn open(
        mut store: S,
        images: I,
        capacity: usize,
        limits: SizeLimits,
    ) -> Result<(Self, usize), RecorderErrorOf<S, I>> {
        let trimmed = store.trim_to(capacity).map_err(RecorderError::Store)?;
        let saved_entries = store.load_recent(capacity).map_err(RecorderError::Store)?;
        let history = History::restore(saved_entries, capacity, limits);
        let recorder = Self {
            history,
            store,
            images,
            secret_ttl: DEFAULT_SECRET_TTL,
        };
        // The rows are already gone; leftover files are removed by the orphan cleanup on a
        // later start, so a failed delete must not keep the daemon from starting now.
        if let Err(cleanup_error) = recorder.delete_image_files(&trimmed.image_ids) {
            eprintln!(
                "[ warn ] {cleanup_error}; leftover image files will be removed on next start"
            );
        }
        Ok((recorder, trimmed.removed))
    }

    /// Test shorthand for a text copied now without a password manager hint.
    #[cfg(test)]
    pub fn record(&mut self, text: String) -> Result<PushOutcome, RecorderErrorOf<S, I>> {
        self.record_text(text, false, SystemTime::now())
    }

    /// How long secrets recorded from now on stay in the history.
    pub fn set_secret_ttl(&mut self, secret_ttl: Duration) {
        self.secret_ttl = secret_ttl;
    }

    /// Adds a copied text at `now`. It is a secret when the copying program said so
    /// (`hinted_secret`), when it looks like a credential, or when the history already
    /// holds it as a secret (a secret pasted back from the picker must stay one).
    ///
    /// A secret lives only in memory until `now + secret_ttl` and is never written to
    /// the store; a copy stored before it was recognized as secret is deleted.
    ///
    /// On a storage error the in-memory history is still updated, so the value stays
    /// usable for this session even if it could not be written to disk.
    pub fn record_text(
        &mut self,
        text: String,
        hinted_secret: bool,
        now: SystemTime,
    ) -> Result<PushOutcome, RecorderErrorOf<S, I>> {
        let content = EntryContent::Text(text);
        let is_secret = hinted_secret
            || content.as_text().is_some_and(looks_like_secret)
            || self.history.holds_secret(&content);
        if is_secret {
            self.record_secret(content, now)
        } else {
            self.record_content(content)
        }
    }

    fn record_secret(
        &mut self,
        content: EntryContent,
        now: SystemTime,
    ) -> Result<PushOutcome, RecorderErrorOf<S, I>> {
        let hash = content.hash();
        let outcome = self.history.push(content);
        if matches!(outcome, PushOutcome::Added | PushOutcome::MovedToFront) {
            self.history.set_newest_expiry(now + self.secret_ttl);
            // Always delete, not only on MovedToFront: the value may have been stored
            // earlier and already fallen out of the in-memory history.
            self.store.delete(&hash).map_err(RecorderError::Store)?;
        }
        Ok(outcome)
    }

    /// Removes the secrets whose time is up at `now` and returns their content hashes,
    /// so the caller can clear the clipboard if it still holds one of them.
    pub fn expire_secrets(&mut self, now: SystemTime) -> Vec<[u8; 32]> {
        self.history
            .remove_expired(now)
            .iter()
            .map(|expired| expired.content.hash())
            .collect()
    }

    /// Adds a copied image: writes its files first, so a stored entry never points
    /// to a missing file, then records it like any other entry.
    pub fn record_image(
        &mut self,
        image: &EncodedImage,
    ) -> Result<PushOutcome, RecorderErrorOf<S, I>> {
        let content = EntryContent::Image(image.info.clone());
        if self.history.exceeds_size_limit(&content) {
            return Ok(PushOutcome::TooLarge);
        }
        self.images
            .write(image)
            .map_err(RecorderError::ImageWrite)?;
        self.record_content(content)
    }

    fn record_content(
        &mut self,
        content: EntryContent,
    ) -> Result<PushOutcome, RecorderErrorOf<S, I>> {
        let outcome = self.history.push(content);

        if matches!(outcome, PushOutcome::Added | PushOutcome::MovedToFront)
            && let Some(newest) = self.history.newest()
        {
            self.store.save(newest).map_err(RecorderError::Store)?;
            if outcome == PushOutcome::Added {
                let trimmed = self
                    .store
                    .trim_to(self.history.capacity())
                    .map_err(RecorderError::Store)?;
                self.delete_image_files(&trimmed.image_ids)?;
            }
        }
        Ok(outcome)
    }

    /// Pins or unpins the entry holding `content`, in memory and in the store. Returns
    /// the new state, or `None` when there is no such entry or it is a secret.
    /// Unpinning can leave more unpinned entries than `capacity`; the oldest go.
    pub fn set_pinned(
        &mut self,
        content: &EntryContent,
        pinned: bool,
    ) -> Result<Option<bool>, RecorderErrorOf<S, I>> {
        let Some(state) = self.history.set_pinned(content, pinned) else {
            return Ok(None);
        };
        self.store
            .set_pinned(&content.hash(), pinned)
            .map_err(RecorderError::Store)?;
        if !pinned {
            self.history.evict_beyond_capacity();
            let trimmed = self
                .store
                .trim_to(self.history.capacity())
                .map_err(RecorderError::Store)?;
            self.delete_image_files(&trimmed.image_ids)?;
        }
        Ok(Some(state))
    }

    /// Deletes image files that no history entry references (left by crashes or
    /// failed cleanups). Returns how many files were removed.
    pub fn remove_orphan_images(&self) -> Result<usize, I::Error> {
        let referenced: HashSet<&str> = self
            .history
            .iter()
            .filter_map(|entry| entry.content.as_image())
            .map(|image| image.id.as_str())
            .collect();
        self.images.remove_orphans(&referenced)
    }

    fn delete_image_files(&self, image_ids: &[String]) -> Result<(), RecorderErrorOf<S, I>> {
        for image_id in image_ids {
            self.images
                .remove(image_id)
                .map_err(RecorderError::ImageCleanup)?;
        }
        Ok(())
    }

    pub fn history(&self) -> &History {
        &self.history
    }

    #[cfg(test)]
    pub fn images(&self) -> &I {
        &self.images
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::history::ImageInfo;
    use std::cell::RefCell;
    use std::collections::BTreeSet;
    use std::io;
    use std::time::SystemTime;

    const LIMITS: SizeLimits = SizeLimits {
        max_text_bytes: 1_024,
        max_image_bytes: 1_000_000,
    };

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

        fn contents(&self) -> Vec<String> {
            self.entries.iter().map(describe).collect()
        }

        fn pinned_contents(&self) -> Vec<String> {
            self.entries
                .iter()
                .filter(|stored| stored.pinned)
                .map(describe)
                .collect()
        }
    }

    impl HistoryStore for FakeStore {
        type Error = io::Error;

        fn load_recent(&self, limit: usize) -> Result<Vec<ClipboardEntry>, io::Error> {
            let mut unpinned = 0;
            Ok(self
                .entries
                .iter()
                .filter(|stored| {
                    if stored.pinned {
                        return true;
                    }
                    unpinned += 1;
                    unpinned <= limit
                })
                .cloned()
                .collect())
        }

        fn save(&mut self, saved: &ClipboardEntry) -> Result<(), io::Error> {
            if self.fail_saves {
                return Err(io::Error::other("disk full"));
            }
            // Like the real store, a re-copy keeps the stored pin.
            let was_pinned = self
                .entries
                .iter()
                .any(|existing| existing.content.hash() == saved.content.hash() && existing.pinned);
            self.entries
                .retain(|existing| existing.content.hash() != saved.content.hash());
            let mut saved = saved.clone();
            saved.pinned |= was_pinned;
            self.entries.insert(0, saved);
            Ok(())
        }

        fn set_pinned(&mut self, content_hash: &[u8; 32], pinned: bool) -> Result<(), io::Error> {
            for stored in &mut self.entries {
                if stored.content.hash() == *content_hash {
                    stored.pinned = pinned;
                }
            }
            Ok(())
        }

        fn trim_to(&mut self, max_entries: usize) -> Result<Trimmed, io::Error> {
            let mut unpinned = 0;
            let (kept, removed_entries): (Vec<_>, Vec<_>) =
                self.entries.drain(..).partition(|stored| {
                    if stored.pinned {
                        return true;
                    }
                    unpinned += 1;
                    unpinned <= max_entries
                });
            self.entries = kept;
            Ok(Trimmed {
                removed: removed_entries.len(),
                image_ids: removed_entries
                    .iter()
                    .filter_map(|removed| removed.content.as_image())
                    .map(|image| image.id.clone())
                    .collect(),
            })
        }

        fn delete(&mut self, content_hash: &[u8; 32]) -> Result<(), io::Error> {
            self.entries
                .retain(|existing| existing.content.hash() != *content_hash);
            Ok(())
        }
    }

    const FULL_SUFFIX: &str = ".png";
    const THUMBNAIL_SUFFIX: &str = ".thumb.png";

    /// In-memory stand-in for the image directory: holds file names, two per image,
    /// so tests can check that both files of an image come and go together.
    #[derive(Default)]
    struct FakeImageFiles {
        files: RefCell<BTreeSet<String>>,
        fail_writes: bool,
    }

    impl FakeImageFiles {
        fn holds(&self, image_id: &str) -> (bool, bool) {
            let files = self.files.borrow();
            (
                files.contains(&format!("{image_id}{FULL_SUFFIX}")),
                files.contains(&format!("{image_id}{THUMBNAIL_SUFFIX}")),
            )
        }
    }

    impl ImageFiles for FakeImageFiles {
        type Error = io::Error;

        fn write(&self, image: &EncodedImage) -> Result<(), io::Error> {
            if self.fail_writes {
                return Err(io::Error::other("disk full"));
            }
            let mut files = self.files.borrow_mut();
            files.insert(format!("{}{THUMBNAIL_SUFFIX}", image.info.id));
            files.insert(format!("{}{FULL_SUFFIX}", image.info.id));
            Ok(())
        }

        fn remove(&self, image_id: &str) -> Result<(), io::Error> {
            let mut files = self.files.borrow_mut();
            files.remove(&format!("{image_id}{THUMBNAIL_SUFFIX}"));
            files.remove(&format!("{image_id}{FULL_SUFFIX}"));
            Ok(())
        }

        fn remove_orphans(&self, referenced: &HashSet<&str>) -> Result<usize, io::Error> {
            let mut files = self.files.borrow_mut();
            let before = files.len();
            files.retain(|file_name| {
                let image_id = file_name.split('.').next().unwrap_or_default();
                referenced.contains(image_id)
            });
            Ok(before - files.len())
        }
    }

    type TestRecorder = Recorder<FakeStore, FakeImageFiles>;

    fn entry(content: &str) -> ClipboardEntry {
        ClipboardEntry {
            content: content.into(),
            copied_at: SystemTime::UNIX_EPOCH,
            expires_at: None,
            pinned: false,
        }
    }

    /// An already-encoded image; `shade` decides its id, so equal shades mean equal pixels.
    fn test_image(width: u32, height: u32, shade: u8) -> EncodedImage {
        let png = vec![shade; 64];
        EncodedImage {
            info: ImageInfo {
                id: format!("{shade:064x}"),
                width,
                height,
                png_bytes: png.len(),
            },
            png,
            thumbnail_png: vec![shade; 16],
        }
    }

    /// Text as itself, images by their dimensions.
    fn describe(entry: &ClipboardEntry) -> String {
        entry.content.preview(usize::MAX)
    }

    fn history_contents(recorder: &TestRecorder) -> Vec<String> {
        recorder.history().iter().map(describe).collect()
    }

    fn open(store: FakeStore, capacity: usize, limits: SizeLimits) -> (TestRecorder, usize) {
        Recorder::open(store, FakeImageFiles::default(), capacity, limits).unwrap()
    }

    fn image_files_exist(recorder: &TestRecorder, image_id: &str) -> (bool, bool) {
        recorder.images().holds(image_id)
    }

    #[test]
    fn pinning_is_saved_and_reported() {
        let (mut recorder, _) = open(FakeStore::with_contents(&["a", "b"]), 10, LIMITS);

        assert_eq!(recorder.set_pinned(&"b".into(), true).unwrap(), Some(true));
        assert_eq!(recorder.store.pinned_contents(), ["b"]);
        assert_eq!(
            recorder.set_pinned(&"b".into(), false).unwrap(),
            Some(false)
        );
        assert!(recorder.store.pinned_contents().is_empty());
    }

    #[test]
    fn secrets_and_unknown_values_cannot_be_pinned() {
        let mut recorder = secret_recorder(FakeStore::default());
        recorder
            .record_text("hunter2-not-really".into(), true, at_second(0))
            .unwrap();

        assert_eq!(
            recorder
                .set_pinned(&"hunter2-not-really".into(), true)
                .unwrap(),
            None
        );
        assert_eq!(recorder.set_pinned(&"missing".into(), true).unwrap(), None);
    }

    #[test]
    fn pinned_entries_survive_new_copies_in_memory_and_in_the_store() {
        let (mut recorder, _) = open(FakeStore::default(), 2, LIMITS);
        recorder.record("keep".into()).unwrap();
        recorder.set_pinned(&"keep".into(), true).unwrap();

        for text in ["a", "b", "c"] {
            recorder.record(text.into()).unwrap();
        }

        assert_eq!(history_contents(&recorder), ["c", "b", "keep"]);
        assert_eq!(recorder.store.contents(), ["c", "b", "keep"]);
    }

    #[test]
    fn unpinning_trims_what_no_longer_fits_including_image_files() {
        let (mut recorder, _) = open(FakeStore::default(), 1, LIMITS);
        let image = test_image(4, 4, 7);
        recorder.record_image(&image).unwrap();
        recorder
            .set_pinned(&EntryContent::Image(image.info.clone()), true)
            .unwrap();
        recorder.record("newer".into()).unwrap();

        recorder
            .set_pinned(&EntryContent::Image(image.info.clone()), false)
            .unwrap();

        assert_eq!(history_contents(&recorder), ["newer"]);
        assert_eq!(recorder.store.contents(), ["newer"]);
        assert_eq!(image_files_exist(&recorder, &image.info.id), (false, false));
    }

    #[test]
    fn a_pinned_value_copied_again_as_a_secret_loses_its_pin() {
        let mut recorder = secret_recorder(FakeStore::default());
        recorder.record("plainvalue".into()).unwrap();
        recorder
            .set_pinned(&EntryContent::Text("plainvalue".into()), true)
            .unwrap();

        recorder
            .record_text("plainvalue".into(), true, at_second(1))
            .unwrap();

        let newest = recorder.history().newest().unwrap();
        assert!(newest.is_secret());
        assert!(!newest.pinned);
        assert!(recorder.store.contents().is_empty());
    }

    #[test]
    fn open_restores_pinned_entries_beyond_capacity() {
        let mut store = FakeStore::with_contents(&["n1", "n2", "p"]);
        store.entries[2].pinned = true;

        let (recorder, removed) = open(store, 1, LIMITS);

        assert_eq!(history_contents(&recorder), ["n1", "p"]);
        assert_eq!(removed, 1);
    }

    #[test]
    fn open_restores_stored_entries_newest_first() {
        let store = FakeStore::with_contents(&["new", "old"]);

        let (recorder, removed) = open(store, 10, LIMITS);

        assert_eq!(history_contents(&recorder), vec!["new", "old"]);
        assert_eq!(removed, 0);
    }

    #[test]
    fn open_trims_store_when_capacity_was_lowered() {
        let store = FakeStore::with_contents(&["c", "b", "a"]);

        let (recorder, removed) = open(store, 2, LIMITS);

        assert_eq!(history_contents(&recorder), vec!["c", "b"]);
        assert_eq!(removed, 1);
        assert_eq!(recorder.store.contents(), vec!["c", "b"]);
    }

    #[test]
    fn record_persists_new_value() {
        let (mut recorder, _) = open(FakeStore::default(), 10, LIMITS);

        assert_eq!(recorder.record("hello".into()).unwrap(), PushOutcome::Added);

        assert_eq!(recorder.store.contents(), vec!["hello"]);
    }

    #[test]
    fn record_persists_repeat_as_most_recent() {
        let store = FakeStore::with_contents(&["b", "a"]);
        let (mut recorder, _) = open(store, 10, LIMITS);

        assert_eq!(
            recorder.record("a".into()).unwrap(),
            PushOutcome::MovedToFront
        );

        assert_eq!(recorder.store.contents(), vec!["a", "b"]);
    }

    #[test]
    fn record_does_not_persist_ignored_or_too_large_values() {
        let limits = SizeLimits {
            max_text_bytes: 4,
            ..LIMITS
        };
        let (mut recorder, _) = open(FakeStore::default(), 10, limits);

        assert_eq!(recorder.record("   ".into()).unwrap(), PushOutcome::Ignored);
        assert_eq!(
            recorder.record("too long".into()).unwrap(),
            PushOutcome::TooLarge
        );

        assert!(recorder.store.contents().is_empty());
    }

    #[test]
    fn record_keeps_store_within_capacity() {
        let (mut recorder, _) = open(FakeStore::default(), 2, LIMITS);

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
        let (mut recorder, _) = open(store, 10, LIMITS);

        assert!(matches!(
            recorder.record("unsaved".into()),
            Err(RecorderError::Store(_))
        ));

        assert_eq!(history_contents(&recorder), vec!["unsaved"]);
    }

    #[test]
    fn record_image_writes_files_and_persists_entry() {
        let (mut recorder, _) = open(FakeStore::default(), 10, LIMITS);
        let image = test_image(8, 4, 1);

        assert_eq!(recorder.record_image(&image).unwrap(), PushOutcome::Added);

        assert_eq!(recorder.store.contents(), vec!["image 8×4"]);
        assert_eq!(image_files_exist(&recorder, &image.info.id), (true, true));
    }

    #[test]
    fn failed_image_write_records_nothing() {
        let images = FakeImageFiles {
            fail_writes: true,
            ..FakeImageFiles::default()
        };
        let (mut recorder, _) = Recorder::open(FakeStore::default(), images, 10, LIMITS).unwrap();

        assert!(matches!(
            recorder.record_image(&test_image(8, 4, 1)),
            Err(RecorderError::ImageWrite(_))
        ));

        // The files are written before the row, so a failed write leaves no row
        // pointing to a missing file.
        assert!(recorder.store.contents().is_empty());
        assert!(history_contents(&recorder).is_empty());
    }

    #[test]
    fn recording_the_same_image_again_moves_it_to_front() {
        let (mut recorder, _) = open(FakeStore::default(), 10, LIMITS);
        let image = test_image(8, 4, 1);
        recorder.record_image(&image).unwrap();
        recorder.record("text".into()).unwrap();

        assert_eq!(
            recorder.record_image(&test_image(8, 4, 1)).unwrap(),
            PushOutcome::MovedToFront
        );

        assert_eq!(recorder.store.contents(), vec!["image 8×4", "text"]);
    }

    #[test]
    fn image_over_the_limit_is_too_large_and_writes_no_files() {
        let image = test_image(8, 4, 1);
        let limits = SizeLimits {
            max_image_bytes: image.info.png_bytes - 1,
            ..LIMITS
        };
        let (mut recorder, _) = open(FakeStore::default(), 10, limits);

        assert_eq!(
            recorder.record_image(&image).unwrap(),
            PushOutcome::TooLarge
        );

        assert!(recorder.store.contents().is_empty());
        assert_eq!(image_files_exist(&recorder, &image.info.id), (false, false));
    }

    #[test]
    fn trimming_an_image_entry_deletes_both_files() {
        let (mut recorder, _) = open(FakeStore::default(), 1, LIMITS);
        let image = test_image(8, 4, 1);
        recorder.record_image(&image).unwrap();

        recorder.record("newer".into()).unwrap();

        assert_eq!(recorder.store.contents(), vec!["newer"]);
        assert_eq!(image_files_exist(&recorder, &image.info.id), (false, false));
    }

    #[test]
    fn open_with_lower_capacity_deletes_files_of_trimmed_images() {
        let images = FakeImageFiles::default();
        let image = test_image(8, 4, 2);
        images.write(&image).unwrap();
        let mut store = FakeStore::with_contents(&["newest"]);
        store.entries.push(ClipboardEntry {
            content: EntryContent::Image(image.info.clone()),
            copied_at: SystemTime::UNIX_EPOCH,
            expires_at: None,
            pinned: false,
        });

        let (recorder, removed) = Recorder::open(store, images, 1, LIMITS).unwrap();

        assert_eq!(removed, 1);
        assert_eq!(image_files_exist(&recorder, &image.info.id), (false, false));
    }

    #[test]
    fn remove_orphan_images_keeps_only_files_of_history_entries() {
        let (mut recorder, _) = open(FakeStore::default(), 10, LIMITS);
        let referenced = test_image(8, 4, 1);
        let orphan = test_image(8, 4, 2);
        recorder.record_image(&referenced).unwrap();
        recorder.images().write(&orphan).unwrap();

        assert_eq!(recorder.remove_orphan_images().unwrap(), 2);

        assert_eq!(
            image_files_exist(&recorder, &referenced.info.id),
            (true, true)
        );
        assert_eq!(
            image_files_exist(&recorder, &orphan.info.id),
            (false, false)
        );
    }

    // A dummy with the shape of an AWS access key id, so pattern detection flags it.
    const DETECTED_SECRET: &str = "AKIAIOSFODNN7EXAMPLE";
    const TTL: Duration = Duration::from_secs(30);

    fn at_second(second: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(second)
    }

    fn secret_recorder(store: FakeStore) -> TestRecorder {
        let (mut recorder, _) = open(store, 10, LIMITS);
        recorder.set_secret_ttl(TTL);
        recorder
    }

    fn newest_expiry(recorder: &TestRecorder) -> Option<SystemTime> {
        recorder.history().newest().unwrap().expires_at
    }

    #[test]
    fn detected_secret_stays_in_memory_with_an_expiry_and_is_not_saved() {
        let mut recorder = secret_recorder(FakeStore::default());

        let outcome = recorder
            .record_text(DETECTED_SECRET.into(), false, at_second(100))
            .unwrap();

        assert_eq!(outcome, PushOutcome::Added);
        assert!(recorder.store.contents().is_empty());
        assert_eq!(history_contents(&recorder), vec![DETECTED_SECRET]);
        assert_eq!(newest_expiry(&recorder), Some(at_second(130)));
    }

    #[test]
    fn hinted_secret_is_not_saved_even_without_a_known_pattern() {
        let mut recorder = secret_recorder(FakeStore::default());

        recorder
            .record_text("hunter2".into(), true, at_second(100))
            .unwrap();

        assert!(recorder.store.contents().is_empty());
        assert_eq!(newest_expiry(&recorder), Some(at_second(130)));
    }

    #[test]
    fn secret_stored_earlier_as_plain_text_is_deleted_from_the_store() {
        let mut recorder = secret_recorder(FakeStore::with_contents(&["hunter2", "notes"]));

        let outcome = recorder
            .record_text("hunter2".into(), true, at_second(100))
            .unwrap();

        assert_eq!(outcome, PushOutcome::MovedToFront);
        assert_eq!(recorder.store.contents(), vec!["notes"]);
        assert_eq!(newest_expiry(&recorder), Some(at_second(130)));
    }

    #[test]
    fn secret_is_removed_from_memory_when_its_ttl_expires() {
        let mut recorder = secret_recorder(FakeStore::default());
        recorder.record("notes".into()).unwrap();
        recorder
            .record_text(DETECTED_SECRET.into(), false, at_second(100))
            .unwrap();

        assert!(recorder.expire_secrets(at_second(129)).is_empty());
        assert_eq!(
            recorder.expire_secrets(at_second(130)),
            vec![EntryContent::from(DETECTED_SECRET).hash()]
        );

        assert_eq!(history_contents(&recorder), vec!["notes"]);
        assert!(recorder.expire_secrets(at_second(200)).is_empty());
    }

    #[test]
    fn recapturing_a_secret_restarts_its_ttl_and_keeps_it_off_disk() {
        let mut recorder = secret_recorder(FakeStore::default());
        recorder
            .record_text("hunter2".into(), true, at_second(100))
            .unwrap();

        // Pasted back from the picker: the clipboard no longer carries the hint.
        let outcome = recorder
            .record_text("hunter2".into(), false, at_second(120))
            .unwrap();

        assert_eq!(outcome, PushOutcome::MovedToFront);
        assert!(recorder.store.contents().is_empty());
        assert!(recorder.expire_secrets(at_second(130)).is_empty());
        assert_eq!(recorder.expire_secrets(at_second(150)).len(), 1);
    }

    #[test]
    fn images_are_never_secrets() {
        let mut recorder = secret_recorder(FakeStore::default());

        recorder.record_image(&test_image(8, 4, 1)).unwrap();

        assert_eq!(newest_expiry(&recorder), None);
        assert_eq!(recorder.store.contents(), vec!["image 8×4"]);
    }

    #[test]
    fn ordinary_text_is_still_saved_without_an_expiry() {
        let mut recorder = secret_recorder(FakeStore::default());

        let outcome = recorder
            .record_text("hello".into(), false, at_second(100))
            .unwrap();

        assert_eq!(outcome, PushOutcome::Added);
        assert_eq!(recorder.store.contents(), vec!["hello"]);
        assert_eq!(newest_expiry(&recorder), None);
        assert!(recorder.expire_secrets(at_second(10_000)).is_empty());
    }
}
