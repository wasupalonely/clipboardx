//! Answers the picker's requests from the shared history.

use std::borrow::Cow;
use std::sync::Mutex;
use std::time::SystemTime;

use arboard::{Clipboard, ImageData};

use super::{SharedRecorder, lock_recorder};
use crate::domain::history::{ClipboardEntry, EntryContent, ImageInfo};
use crate::domain::transform::TextAction;
use crate::ipc::protocol::{WireEntry, content_id, wire_entry};
use crate::ipc::server::DaemonBackend;
use crate::storage::image_store::{DecodedImage, ImageStore, decode_png};

/// Answers client requests from the shared history.
pub(crate) struct HistoryBackend {
    pub(crate) recorder: SharedRecorder,
    /// The encrypted image files: full PNGs to put images back on the clipboard, and
    /// thumbnails for the picker, which never holds the key itself.
    pub(crate) images: ImageStore,
    pub(crate) clipboard: Mutex<Clipboard>,
}

impl DaemonBackend for HistoryBackend {
    fn list(&self, limit: usize) -> Result<Vec<WireEntry>, String> {
        let recorder = lock_recorder(&self.recorder);
        let now = SystemTime::now();
        Ok(recorder
            .history()
            .listed()
            .take(limit)
            .map(|entry| wire_entry(entry, now))
            .collect())
    }

    fn copy(&self, id: &str) -> Result<(), String> {
        let content = self.find_content(id)?;

        // Setting the clipboard triggers the watcher, which moves this entry to the front:
        // images decode to the same pixels, so they hash to the same id and dedup too.
        match content {
            EntryContent::Text(text) => self.set_clipboard(|clipboard| clipboard.set_text(text)),
            EntryContent::Image(image) => {
                let decoded = load_image_pixels(&self.images, &image)?;
                self.set_clipboard(|clipboard| clipboard.set_image(to_image_data(decoded)))
            }
        }
    }

    fn paste_into_previous_window(&self) -> Result<(), String> {
        super::paste::schedule_paste()
    }

    fn transform(&self, id: &str, action: TextAction) -> Result<(), String> {
        let entry = lock_recorder(&self.recorder)
            .history()
            .iter()
            .find(|entry| content_id(&entry.content) == id)
            .cloned()
            .ok_or("no history entry with that id; it may have been removed")?;
        // Computed before touching the clipboard, so a failure leaves it as it was. The
        // watcher then records the result as a new entry, like any other copy.
        let text = transformed_text(&entry, action)?;
        self.set_clipboard(|clipboard| clipboard.set_text(text))
    }

    fn toggle_pin(&self, id: &str) -> Result<bool, String> {
        let mut recorder = lock_recorder(&self.recorder);
        let entry = recorder
            .history()
            .iter()
            .find(|entry| content_id(&entry.content) == id)
            .ok_or("no history entry with that id; it may have been removed")?;
        if entry.is_secret() {
            return Err("secrets cannot be pinned: they are never stored".into());
        }
        let (content, pin) = (entry.content.clone(), !entry.pinned);
        recorder
            .set_pinned(&content, pin)
            .map_err(|pin_error| pin_error.to_string())?
            .ok_or_else(|| "no history entry with that id; it may have been removed".into())
    }

    fn thumbnail(&self, id: &str) -> Result<Vec<u8>, String> {
        // Text, and secrets in particular, have no thumbnail: nothing is decrypted for them.
        match self.find_content(id)? {
            EntryContent::Image(image) => load_thumbnail(&self.images, &image),
            EntryContent::Text(_) => Err("that history entry is not an image".into()),
        }
    }
}

impl HistoryBackend {
    /// Cloned so the history lock is released before any disk or clipboard work.
    fn find_content(&self, id: &str) -> Result<EntryContent, String> {
        lock_recorder(&self.recorder)
            .history()
            .iter()
            .find(|entry| content_id(&entry.content) == id)
            .map(|entry| entry.content.clone())
            .ok_or_else(|| "no history entry with that id; it may have been removed".into())
    }

    fn set_clipboard(
        &self,
        set: impl FnOnce(&mut Clipboard) -> Result<(), arboard::Error>,
    ) -> Result<(), String> {
        let mut clipboard = self
            .clipboard
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        set(&mut clipboard).map_err(|set_error| format!("cannot set clipboard: {set_error}"))
    }
}

/// The text of `entry` transformed by `action`. Secrets are refused so their text never
/// lands on the clipboard in another form.
fn transformed_text(entry: &ClipboardEntry, action: TextAction) -> Result<String, String> {
    match &entry.content {
        EntryContent::Text(_) if entry.is_secret() => Err("secrets have no actions".into()),
        EntryContent::Text(text) => action.apply(text),
        EntryContent::Image(_) => Err("images have no actions".into()),
    }
}

/// Reads, decrypts and decodes the stored full-resolution PNG of `image`.
fn load_image_pixels(images: &ImageStore, image: &ImageInfo) -> Result<DecodedImage, String> {
    let png = images
        .read_full_image(&image.id)
        .map_err(|read_error| format!("cannot read stored image: {read_error}"))?;
    decode_png(&png).map_err(|decode_error| decode_error.to_string())
}

/// The decrypted thumbnail PNG of `image`, as sent to the picker.
fn load_thumbnail(images: &ImageStore, image: &ImageInfo) -> Result<Vec<u8>, String> {
    images
        .read_thumbnail(&image.id)
        .map_err(|read_error| format!("cannot read stored thumbnail: {read_error}"))
}

fn to_image_data(decoded: DecodedImage) -> ImageData<'static> {
    ImageData {
        width: decoded.width,
        height: decoded.height,
        bytes: Cow::Owned(decoded.rgba),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::image_store::encode_image;
    use crate::storage::image_store::tests::test_cipher;

    #[test]
    fn text_entries_are_transformed() {
        let entry = ClipboardEntry::new("  x  ".into(), SystemTime::now());

        assert_eq!(
            transformed_text(&entry, TextAction::Trim),
            Ok("x".to_owned())
        );
        assert_eq!(
            transformed_text(&entry, TextAction::JsonPretty)
                .map_err(|error| error.starts_with("not valid JSON")),
            Err(true)
        );
    }

    #[test]
    fn secrets_and_images_are_refused() {
        let mut secret = ClipboardEntry::new("hunter2".into(), SystemTime::now());
        secret.expires_at = Some(SystemTime::now());
        let image = ClipboardEntry::new(
            EntryContent::Image(ImageInfo {
                id: "ab".repeat(32),
                width: 1,
                height: 1,
                png_bytes: 1,
            }),
            SystemTime::now(),
        );

        assert_eq!(
            transformed_text(&secret, TextAction::Uppercase),
            Err("secrets have no actions".to_owned())
        );
        assert_eq!(
            transformed_text(&image, TextAction::Uppercase),
            Err("images have no actions".to_owned())
        );
    }

    #[test]
    fn stored_image_loads_back_to_its_original_pixels() {
        let scratch = tempfile::tempdir().unwrap();
        let store = ImageStore::open(&scratch.path().join("images"), test_cipher()).unwrap();
        let rgba = [1, 2, 3, 255, 4, 5, 6, 128].repeat(3);
        let encoded = encode_image(3, 2, rgba.clone()).unwrap();
        store.write(&encoded).unwrap();

        let image_data = to_image_data(load_image_pixels(&store, &encoded.info).unwrap());

        assert_eq!((image_data.width, image_data.height), (3, 2));
        assert_eq!(image_data.bytes.as_ref(), rgba.as_slice());
    }

    #[test]
    fn missing_image_file_is_a_readable_error() {
        let scratch = tempfile::tempdir().unwrap();
        let image = ImageInfo {
            id: "ab".repeat(32),
            width: 1,
            height: 1,
            png_bytes: 10,
        };

        let store = ImageStore::open(scratch.path(), test_cipher()).unwrap();

        let load_error = load_image_pixels(&store, &image).unwrap_err();
        let thumbnail_error = load_thumbnail(&store, &image).unwrap_err();

        assert!(
            load_error.starts_with("cannot read stored image"),
            "{load_error}"
        );
        assert!(
            thumbnail_error.starts_with("cannot read stored thumbnail"),
            "{thumbnail_error}"
        );
    }

    #[test]
    fn stored_thumbnail_is_served_decrypted() {
        let scratch = tempfile::tempdir().unwrap();
        let store = ImageStore::open(scratch.path(), test_cipher()).unwrap();
        let encoded = encode_image(300, 100, vec![50; 300 * 100 * 4]).unwrap();
        store.write(&encoded).unwrap();

        assert_eq!(
            load_thumbnail(&store, &encoded.info).unwrap(),
            encoded.thumbnail_png
        );
    }
}
