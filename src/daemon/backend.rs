//! Answers the picker's requests from the shared history.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use arboard::{Clipboard, ImageData};

use super::{SharedRecorder, lock_recorder};
use crate::domain::history::{EntryContent, ImageInfo};
use crate::ipc::protocol::{WireEntry, content_id, wire_entry};
use crate::ipc::server::DaemonBackend;
use crate::storage::image_store::{DecodedImage, decode_png, read_full_image};

/// Answers client requests from the shared history.
pub(crate) struct HistoryBackend {
    pub(crate) recorder: SharedRecorder,
    /// Where the full-resolution PNGs live, to put images back on the clipboard.
    pub(crate) images_dir: PathBuf,
    pub(crate) clipboard: Mutex<Clipboard>,
}

impl DaemonBackend for HistoryBackend {
    fn list(&self, limit: usize) -> Result<Vec<WireEntry>, String> {
        let recorder = lock_recorder(&self.recorder);
        let now = SystemTime::now();
        Ok(recorder
            .history()
            .iter()
            .take(limit)
            .map(|entry| wire_entry(entry, now))
            .collect())
    }

    fn copy(&self, id: &str) -> Result<(), String> {
        // Cloned so the history lock is released before any disk or clipboard work.
        let content = lock_recorder(&self.recorder)
            .history()
            .iter()
            .find(|entry| content_id(&entry.content) == id)
            .map(|entry| entry.content.clone())
            .ok_or("no history entry with that id; it may have been removed")?;

        // Setting the clipboard triggers the watcher, which moves this entry to the front:
        // images decode to the same pixels, so they hash to the same id and dedup too.
        match content {
            EntryContent::Text(text) => self.set_clipboard(|clipboard| clipboard.set_text(text)),
            EntryContent::Image(image) => {
                let decoded = load_image_pixels(&self.images_dir, &image)?;
                self.set_clipboard(|clipboard| clipboard.set_image(to_image_data(decoded)))
            }
        }
    }
}

impl HistoryBackend {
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

/// Reads and decodes the stored full-resolution PNG of `image`.
fn load_image_pixels(images_dir: &Path, image: &ImageInfo) -> Result<DecodedImage, String> {
    let png = read_full_image(images_dir, &image.id)
        .map_err(|read_error| format!("cannot read stored image: {read_error}"))?;
    decode_png(&png).map_err(|decode_error| decode_error.to_string())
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
    use crate::storage::image_store::{ImageStore, encode_image};

    #[test]
    fn stored_image_loads_back_to_its_original_pixels() {
        let scratch = tempfile::tempdir().unwrap();
        let images_dir = scratch.path().join("images");
        let store = ImageStore::open(&images_dir).unwrap();
        let rgba = [1, 2, 3, 255, 4, 5, 6, 128].repeat(3);
        let encoded = encode_image(3, 2, rgba.clone()).unwrap();
        store.write(&encoded).unwrap();

        let image_data = to_image_data(load_image_pixels(&images_dir, &encoded.info).unwrap());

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

        let load_error = load_image_pixels(scratch.path(), &image).unwrap_err();

        assert!(
            load_error.starts_with("cannot read stored image"),
            "{load_error}"
        );
    }
}
