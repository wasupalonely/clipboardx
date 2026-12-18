//! Copied images on disk, kept apart from the database.
//!
//! Each image is stored twice, named after its pixel hash: `<id>.png` at full
//! resolution and `<id>.thumb.png`, a precomputed thumbnail so previews never
//! have to decode a full screenshot.
//!
//! Security: the directory is `0700` and files are `0600`, created with
//! `O_NOFOLLOW` through a fresh temporary file, the same guarantees as the
//! history database. Ids are validated before they become file names, so a
//! tampered database row cannot point outside the directory.

use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::io::{self, Cursor, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use image::codecs::png::{PngDecoder, PngEncoder};
use image::{DynamicImage, ExtendedColorType, ImageDecoder, ImageEncoder, RgbaImage, imageops};

use crate::domain::history::{EncodedImage, ImageInfo};
use crate::domain::recorder::ImageFiles;
use crate::storage::sqlite_store::{PRIVATE_FILE_MODE, StoreError, prepare_private_dir};

/// Longest side of a thumbnail, in pixels.
pub(crate) const THUMBNAIL_MAX_SIDE: u32 = 256;

const FULL_SUFFIX: &str = ".png";
const THUMBNAIL_SUFFIX: &str = ".thumb.png";
const TEMPORARY_SUFFIX: &str = ".tmp";
const IMAGE_ID_HEX_LEN: usize = 64;
const RGBA_BYTES_PER_PIXEL: u64 = 4;
/// Largest image file read back: above the 50 MB maximum of `history.max_image_size_kb`.
const MAX_IMAGE_FILE_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug)]
pub(crate) enum ImageError {
    /// The pixel buffer does not match `width × height` RGBA pixels.
    InvalidDimensions {
        width: usize,
        height: usize,
        bytes: usize,
    },
    /// The raw image is too big to process safely, whatever its PNG size would be.
    TooLargeToProcess {
        width: usize,
        height: usize,
    },
    Encode(image::ImageError),
    Decode(image::ImageError),
}

impl fmt::Display for ImageError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidDimensions {
                width,
                height,
                bytes,
            } => write!(
                formatter,
                "image of {width}×{height} pixels cannot hold {bytes} bytes of RGBA data"
            ),
            Self::TooLargeToProcess { width, height } => {
                write!(formatter, "image {width}×{height} is too large to process")
            }
            Self::Encode(source) => write!(formatter, "cannot encode image as PNG: {source}"),
            Self::Decode(source) => write!(formatter, "cannot decode stored PNG: {source}"),
        }
    }
}

impl std::error::Error for ImageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidDimensions { .. } | Self::TooLargeToProcess { .. } => None,
            Self::Encode(source) | Self::Decode(source) => Some(source),
        }
    }
}

/// Encodes raw RGBA pixels (as read from the clipboard) into a PNG and its thumbnail.
/// 256 MB of raw RGBA: an 8K screenshot (7680×4320) is about 133 MB.
const MAX_RAW_IMAGE_BYTES: u64 = 256 * 1024 * 1024;

pub(crate) fn encode_image(
    width: usize,
    height: usize,
    rgba: Vec<u8>,
) -> Result<EncodedImage, ImageError> {
    let byte_count = rgba.len();
    let invalid = || ImageError::InvalidDimensions {
        width,
        height,
        bytes: byte_count,
    };
    // Checked before touching the pixels: encoding a giant screenshot would hold the
    // raw buffer, the PNG and the thumbnail in memory before the PNG size limit applies.
    let expected_bytes = raw_rgba_bytes(width as u64, height as u64, MAX_RAW_IMAGE_BYTES)
        .ok_or(ImageError::TooLargeToProcess { width, height })?;
    let pixel_width = u32::try_from(width).map_err(|_| invalid())?;
    let pixel_height = u32::try_from(height).map_err(|_| invalid())?;
    if pixel_width == 0 || pixel_height == 0 || expected_bytes != byte_count as u64 {
        return Err(invalid());
    }

    let id = blake3::hash(&rgba).to_hex().to_string();
    let pixels = RgbaImage::from_raw(pixel_width, pixel_height, rgba).ok_or_else(invalid)?;

    let png = encode_png(&pixels)?;
    let (thumb_width, thumb_height) = thumbnail_size(pixel_width, pixel_height);
    let thumbnail_png = encode_png(&imageops::thumbnail(&pixels, thumb_width, thumb_height))?;

    Ok(EncodedImage {
        info: ImageInfo {
            id,
            width: pixel_width,
            height: pixel_height,
            png_bytes: png.len(),
        },
        png,
        thumbnail_png,
    })
}

/// Size of `width × height` RGBA pixels, or `None` when it overflows or exceeds `max_bytes`.
fn raw_rgba_bytes(width: u64, height: u64, max_bytes: u64) -> Option<u64> {
    width
        .checked_mul(height)
        .and_then(|pixels| pixels.checked_mul(RGBA_BYTES_PER_PIXEL))
        .filter(|&raw_bytes| raw_bytes <= max_bytes)
}

/// Raw RGBA pixels decoded from a stored PNG, ready for the clipboard.
#[derive(Debug)]
pub(crate) struct DecodedImage {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

/// Decodes a stored PNG back into RGBA pixels, refusing anything over the raw-size cap.
pub(crate) fn decode_png(png: &[u8]) -> Result<DecodedImage, ImageError> {
    decode_png_within(png, MAX_RAW_IMAGE_BYTES)
}

fn decode_png_within(png: &[u8], max_raw_bytes: u64) -> Result<DecodedImage, ImageError> {
    let pixels = decode_checked(png, max_raw_bytes)?.into_rgba8();
    Ok(DecodedImage {
        width: pixels.width() as usize,
        height: pixels.height() as usize,
        rgba: pixels.into_raw(),
    })
}

/// Thumbnails are at most 256×256 RGBA (256 KB); anything far bigger is not ours.
const MAX_THUMBNAIL_RAW_BYTES: u64 = 4 * 1024 * 1024;

/// Decodes a stored thumbnail for display, with the same header-first size check.
pub(crate) fn decode_thumbnail(png: &[u8]) -> Result<DynamicImage, ImageError> {
    decode_thumbnail_within(png, MAX_THUMBNAIL_RAW_BYTES)
}

fn decode_thumbnail_within(png: &[u8], max_raw_bytes: u64) -> Result<DynamicImage, ImageError> {
    decode_checked(png, max_raw_bytes)
}

/// Reads only the PNG header first: a small file can expand to gigabytes of pixels.
/// The decoder allocates in the PNG's native format (16-bit channels take twice the
/// memory of RGBA8), so the cap uses its real bytes per pixel, never less than RGBA8.
fn decode_checked(png: &[u8], max_raw_bytes: u64) -> Result<DynamicImage, ImageError> {
    let decoder = PngDecoder::new(Cursor::new(png)).map_err(ImageError::Decode)?;
    let (width, height) = decoder.dimensions();
    let bytes_per_pixel =
        u64::from(decoder.color_type().bytes_per_pixel()).max(RGBA_BYTES_PER_PIXEL);
    let fits = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|pixel_count| pixel_count.checked_mul(bytes_per_pixel))
        .is_some_and(|raw_bytes| raw_bytes <= max_raw_bytes);
    if !fits {
        return Err(ImageError::TooLargeToProcess {
            width: width as usize,
            height: height as usize,
        });
    }
    DynamicImage::from_decoder(decoder).map_err(ImageError::Decode)
}

fn encode_png(pixels: &RgbaImage) -> Result<Vec<u8>, ImageError> {
    let mut png = Vec::new();
    PngEncoder::new(&mut png)
        .write_image(
            pixels.as_raw(),
            pixels.width(),
            pixels.height(),
            ExtendedColorType::Rgba8,
        )
        .map_err(ImageError::Encode)?;
    Ok(png)
}

/// Scales so the longest side is at most `THUMBNAIL_MAX_SIDE`, keeping the aspect ratio.
fn thumbnail_size(width: u32, height: u32) -> (u32, u32) {
    let longest_side = width.max(height);
    if longest_side <= THUMBNAIL_MAX_SIDE {
        return (width, height);
    }
    let scale = |side: u32| {
        let scaled = u64::from(side) * u64::from(THUMBNAIL_MAX_SIDE) / u64::from(longest_side);
        u32::try_from(scaled).unwrap_or(THUMBNAIL_MAX_SIDE).max(1)
    };
    (scale(width), scale(height))
}

/// The private directory holding image files.
#[derive(Debug)]
pub(crate) struct ImageStore {
    dir: PathBuf,
}

impl ImageStore {
    /// Opens (or creates) the image directory with private permissions.
    pub fn open(dir: &Path) -> Result<Self, StoreError> {
        prepare_private_dir(dir)?;
        Ok(Self {
            dir: dir.to_path_buf(),
        })
    }

    /// Path of the full-resolution PNG for `image_id`.
    pub fn full_path(&self, image_id: &str) -> io::Result<PathBuf> {
        self.file_path(image_id, FULL_SUFFIX)
    }

    /// Path of the thumbnail PNG for `image_id`.
    pub fn thumbnail_path(&self, image_id: &str) -> io::Result<PathBuf> {
        self.file_path(image_id, THUMBNAIL_SUFFIX)
    }

    fn file_path(&self, image_id: &str, suffix: &str) -> io::Result<PathBuf> {
        image_file_path(&self.dir, image_id, suffix)
    }

    /// Writes both files of `image`. Writing an image that is already stored does nothing.
    pub fn write(&self, image: &EncodedImage) -> io::Result<()> {
        let full_path = self.full_path(&image.info.id)?;
        if fs::symlink_metadata(&full_path).is_ok() {
            return Ok(());
        }
        // The full file goes last: once it exists, the thumbnail is guaranteed to exist too.
        write_private_file(&self.thumbnail_path(&image.info.id)?, &image.thumbnail_png)?;
        write_private_file(&full_path, &image.png)
    }

    /// Deletes both files of `image_id`; files that are already gone are not an error.
    pub fn remove(&self, image_id: &str) -> io::Result<()> {
        remove_if_present(&self.thumbnail_path(image_id)?)?;
        remove_if_present(&self.full_path(image_id)?)
    }

    /// Deletes every file whose image id is not in `referenced`, including leftovers
    /// of interrupted writes. Returns how many files were removed.
    pub fn remove_orphans(&self, referenced: &HashSet<&str>) -> io::Result<usize> {
        let mut removed = 0;
        for dir_entry in fs::read_dir(&self.dir)? {
            let dir_entry = dir_entry?;
            if dir_entry.file_type()?.is_dir() {
                continue;
            }
            let file_name = dir_entry.file_name();
            let file_name = file_name.to_string_lossy();
            let image_id = file_name.split('.').next().unwrap_or_default();
            // Only finished `.png` / `.thumb.png` files are kept; a leftover `.tmp` from an
            // interrupted write is garbage even when its image is referenced.
            let is_finished_file = file_name.ends_with(".png");
            if !is_finished_file || !referenced.contains(image_id) {
                remove_if_present(&dir_entry.path())?;
                removed += 1;
            }
        }
        Ok(removed)
    }
}

/// Lets the recorder drive the real image directory through its domain port.
impl ImageFiles for ImageStore {
    type Error = io::Error;

    fn write(&self, image: &EncodedImage) -> io::Result<()> {
        ImageStore::write(self, image)
    }

    fn remove(&self, image_id: &str) -> io::Result<()> {
        ImageStore::remove(self, image_id)
    }

    fn remove_orphans(&self, referenced: &HashSet<&str>) -> io::Result<usize> {
        ImageStore::remove_orphans(self, referenced)
    }
}

/// Reads the thumbnail of `image_id` without creating or changing anything, so the
/// picker can preview images while leaving the daemon's data directory untouched.
pub(crate) fn read_thumbnail(images_dir: &Path, image_id: &str) -> io::Result<Vec<u8>> {
    read_image_file(&image_file_path(images_dir, image_id, THUMBNAIL_SUFFIX)?)
}

/// Reads the full-resolution PNG of `image_id`, read-only like `read_thumbnail`.
pub(crate) fn read_full_image(images_dir: &Path, image_id: &str) -> io::Result<Vec<u8>> {
    read_image_file(&image_file_path(images_dir, image_id, FULL_SUFFIX)?)
}

/// Ids are validated before they become file names, so a tampered row cannot escape `dir`.
fn image_file_path(dir: &Path, image_id: &str, suffix: &str) -> io::Result<PathBuf> {
    if !is_valid_image_id(image_id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid image id {image_id:?}"),
        ));
    }
    Ok(dir.join(format!("{image_id}{suffix}")))
}

/// `O_NOFOLLOW` refuses a symlink planted under the image name, and the size check keeps
/// a file swapped in by someone else from being read into memory whole.
fn read_image_file(path: &Path) -> io::Result<Vec<u8>> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is not a regular file", path.display()),
        ));
    }
    if metadata.len() > MAX_IMAGE_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} is larger than {MAX_IMAGE_FILE_BYTES} bytes",
                path.display()
            ),
        ));
    }
    let mut contents = Vec::new();
    file.take(MAX_IMAGE_FILE_BYTES).read_to_end(&mut contents)?;
    Ok(contents)
}

fn is_valid_image_id(image_id: &str) -> bool {
    image_id.len() == IMAGE_ID_HEX_LEN
        && image_id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Writes through a fresh temporary file and renames it into place, so a crash never
/// leaves a truncated file under the final name. `create_new` + `O_NOFOLLOW` refuse
/// to write through a planted symlink, and `rename` replaces a link instead of following it.
fn write_private_file(path: &Path, contents: &[u8]) -> io::Result<()> {
    let mut temporary_name = path.as_os_str().to_owned();
    temporary_name.push(TEMPORARY_SUFFIX);
    let temporary_path = PathBuf::from(temporary_name);
    remove_if_present(&temporary_path)?;

    let write_result = create_private_file(&temporary_path)
        .and_then(|mut file| file.write_all(contents).and_then(|()| file.sync_all()))
        .and_then(|()| fs::rename(&temporary_path, path));
    if write_result.is_err() {
        // Best effort: the original error matters more, and orphan cleanup at
        // the next start removes anything left behind.
        let _ = fs::remove_file(&temporary_path);
    }
    write_result
}

fn create_private_file(path: &Path) -> io::Result<fs::File> {
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(PRIVATE_FILE_MODE)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    // `mode` is filtered by the umask; force the exact permissions through the handle.
    file.set_permissions(fs::Permissions::from_mode(PRIVATE_FILE_MODE))?;
    Ok(file)
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(remove_error) if remove_error.kind() != io::ErrorKind::NotFound => Err(remove_error),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// A solid-color RGBA image of the given size.
    fn test_image(width: usize, height: usize, shade: u8) -> EncodedImage {
        let rgba = [shade, 0, 255 - shade, 255].repeat(width * height);
        encode_image(width, height, rgba).unwrap()
    }

    fn open_store() -> (TempDir, ImageStore) {
        let scratch = tempfile::tempdir().unwrap();
        let store = ImageStore::open(&scratch.path().join("clipboardx").join("images")).unwrap();
        (scratch, store)
    }

    fn mode_of(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn decoded_size(png: &[u8]) -> (u32, u32) {
        let decoded = image::load_from_memory_with_format(png, image::ImageFormat::Png).unwrap();
        (decoded.width(), decoded.height())
    }

    #[test]
    fn sixteen_bit_png_counts_its_real_memory_against_the_cap() {
        // 4×4 RGBA16 decodes to 128 bytes natively, twice its 64 bytes as RGBA8.
        let pixels =
            image::ImageBuffer::<image::Rgba<u16>, _>::from_pixel(4, 4, image::Rgba([1, 2, 3, 4]));
        let mut png = Vec::new();
        PngEncoder::new(&mut png)
            .write_image(
                pixels
                    .as_raw()
                    .iter()
                    .flat_map(|c| c.to_be_bytes())
                    .collect::<Vec<u8>>()
                    .as_slice(),
                4,
                4,
                image::ExtendedColorType::Rgba16,
            )
            .unwrap();

        assert!(matches!(
            decode_png_within(&png, 100),
            Err(ImageError::TooLargeToProcess { .. })
        ));
        assert!(decode_png_within(&png, 128).is_ok());
    }

    #[test]
    fn thumbnail_decode_refuses_oversized_dimensions() {
        let encoded = encode_image(2, 2, vec![9; 16]).unwrap();

        assert!(decode_thumbnail_within(&encoded.thumbnail_png, 15).is_err());
        assert!(decode_thumbnail_within(&encoded.thumbnail_png, 16).is_ok());
    }

    #[test]
    fn encode_rejects_buffer_that_does_not_match_dimensions() {
        assert!(matches!(
            encode_image(2, 2, vec![0; 15]),
            Err(ImageError::InvalidDimensions { .. })
        ));
        assert!(encode_image(0, 0, Vec::new()).is_err());
    }

    #[test]
    fn identical_pixels_get_the_same_id() {
        assert_eq!(test_image(3, 2, 9).info.id, test_image(3, 2, 9).info.id);
        assert_ne!(test_image(3, 2, 9).info.id, test_image(3, 2, 10).info.id);
        assert_eq!(test_image(3, 2, 9).info.id.len(), IMAGE_ID_HEX_LEN);
    }

    #[test]
    fn write_stores_full_image_and_thumbnail_privately() {
        let (_scratch, store) = open_store();
        let image = test_image(600, 300, 40);

        store.write(&image).unwrap();

        let full_path = store.full_path(&image.info.id).unwrap();
        let thumbnail_path = store.thumbnail_path(&image.info.id).unwrap();
        assert_eq!(decoded_size(&fs::read(&full_path).unwrap()), (600, 300));
        assert_eq!(fs::read(&full_path).unwrap().len(), image.info.png_bytes);
        assert_eq!(
            decoded_size(&fs::read(&thumbnail_path).unwrap()),
            (256, 128)
        );
        assert_eq!(mode_of(&full_path), 0o600);
        assert_eq!(mode_of(&thumbnail_path), 0o600);
        assert_eq!(mode_of(&store.dir), 0o700);
    }

    #[test]
    fn thumbnail_keeps_small_images_unscaled_and_tall_images_within_limit() {
        assert_eq!(thumbnail_size(100, 50), (100, 50));
        assert_eq!(thumbnail_size(300, 3000), (25, 256));
        assert_eq!(thumbnail_size(10_000, 1), (256, 1));
    }

    #[test]
    fn writing_an_existing_id_is_a_no_op() {
        let (_scratch, store) = open_store();
        let image = test_image(4, 4, 1);
        store.write(&image).unwrap();
        let full_path = store.full_path(&image.info.id).unwrap();
        fs::write(&full_path, b"sentinel").unwrap();

        store.write(&image).unwrap();

        assert_eq!(fs::read(&full_path).unwrap(), b"sentinel");
    }

    #[test]
    fn symlinked_images_directory_is_refused() {
        let scratch = tempfile::tempdir().unwrap();
        let real_dir = scratch.path().join("elsewhere");
        fs::create_dir_all(&real_dir).unwrap();
        fs::set_permissions(&real_dir, fs::Permissions::from_mode(0o755)).unwrap();
        let images_dir = scratch.path().join("images");
        std::os::unix::fs::symlink(&real_dir, &images_dir).unwrap();

        let open_error = ImageStore::open(&images_dir).unwrap_err();

        assert!(matches!(open_error, StoreError::SymlinkRefused { .. }));
        assert_eq!(mode_of(&real_dir), 0o755);
    }

    #[test]
    fn write_replaces_a_planted_symlink_without_touching_its_target() {
        let (scratch, store) = open_store();
        let image = test_image(2, 2, 7);
        let victim = scratch.path().join("victim.txt");
        fs::write(&victim, "do not touch").unwrap();
        let thumbnail_path = store.thumbnail_path(&image.info.id).unwrap();
        std::os::unix::fs::symlink(&victim, &thumbnail_path).unwrap();

        store.write(&image).unwrap();

        assert_eq!(fs::read_to_string(&victim).unwrap(), "do not touch");
        assert!(!fs::symlink_metadata(&thumbnail_path).unwrap().is_symlink());
    }

    #[test]
    fn remove_deletes_both_files_and_tolerates_missing_ones() {
        let (_scratch, store) = open_store();
        let image = test_image(2, 2, 3);
        store.write(&image).unwrap();

        store.remove(&image.info.id).unwrap();
        store.remove(&image.info.id).unwrap();

        assert!(!store.full_path(&image.info.id).unwrap().exists());
        assert!(!store.thumbnail_path(&image.info.id).unwrap().exists());
    }

    #[test]
    fn invalid_ids_never_become_paths() {
        let (_scratch, store) = open_store();

        assert!(store.full_path("../../etc/passwd").is_err());
        assert!(store.remove(&"A".repeat(64)).is_err());
    }

    #[test]
    fn huge_image_is_refused_before_any_processing() {
        // 20000×20000 RGBA would need 1.6 GB; the buffer is never even inspected.
        let refused = encode_image(20_000, 20_000, Vec::new());

        assert!(matches!(refused, Err(ImageError::TooLargeToProcess { .. })));
    }

    #[test]
    fn dimensions_whose_size_overflows_are_refused_without_panicking() {
        let refused = encode_image(u32::MAX as usize, u32::MAX as usize, Vec::new());

        assert!(matches!(refused, Err(ImageError::TooLargeToProcess { .. })));
    }

    #[test]
    fn leftover_temp_file_of_a_referenced_image_is_removed() {
        let scratch = tempfile::tempdir().unwrap();
        let store = ImageStore::open(&scratch.path().join("images")).unwrap();
        let encoded = encode_image(2, 2, vec![7; 16]).unwrap();
        store.write(&encoded).unwrap();
        let leftover = store
            .full_path(&encoded.info.id)
            .unwrap()
            .with_extension("png.tmp");
        fs::write(&leftover, "partial").unwrap();
        let referenced: HashSet<&str> = [encoded.info.id.as_str()].into_iter().collect();

        store.remove_orphans(&referenced).unwrap();

        assert!(!leftover.exists());
        assert!(store.full_path(&encoded.info.id).unwrap().exists());
    }

    #[test]
    fn remove_orphans_deletes_unreferenced_files_and_keeps_referenced_ones() {
        let (_scratch, store) = open_store();
        let kept = test_image(2, 2, 1);
        let orphan = test_image(2, 2, 2);
        store.write(&kept).unwrap();
        store.write(&orphan).unwrap();
        let leftover = store.dir.join(format!("{}.png.tmp", orphan.info.id));
        fs::write(&leftover, b"partial").unwrap();

        let removed = store
            .remove_orphans(&HashSet::from([kept.info.id.as_str()]))
            .unwrap();

        assert_eq!(removed, 3);
        assert!(store.full_path(&kept.info.id).unwrap().exists());
        assert!(store.thumbnail_path(&kept.info.id).unwrap().exists());
        assert!(!store.full_path(&orphan.info.id).unwrap().exists());
        assert!(!store.thumbnail_path(&orphan.info.id).unwrap().exists());
        assert!(!leftover.exists());
    }

    #[test]
    fn read_thumbnail_returns_the_stored_thumbnail_bytes() {
        let (_scratch, store) = open_store();
        let image = test_image(600, 300, 5);
        store.write(&image).unwrap();

        let thumbnail = read_thumbnail(&store.dir, &image.info.id).unwrap();

        assert_eq!(thumbnail, image.thumbnail_png);
    }

    #[test]
    fn read_full_image_returns_the_stored_png_bytes() {
        let (_scratch, store) = open_store();
        let image = test_image(3, 3, 5);
        store.write(&image).unwrap();

        assert_eq!(
            read_full_image(&store.dir, &image.info.id).unwrap(),
            image.png
        );
    }

    #[test]
    fn reading_refuses_a_symlink_planted_under_the_image_name() {
        let (scratch, store) = open_store();
        let victim = scratch.path().join("victim.png");
        fs::write(&victim, b"secret").unwrap();
        let image_id = "ab".repeat(32);
        std::os::unix::fs::symlink(&victim, store.thumbnail_path(&image_id).unwrap()).unwrap();
        std::os::unix::fs::symlink(&victim, store.full_path(&image_id).unwrap()).unwrap();

        assert!(read_thumbnail(&store.dir, &image_id).is_err());
        assert!(read_full_image(&store.dir, &image_id).is_err());
    }

    #[test]
    fn reading_refuses_invalid_ids() {
        let (_scratch, store) = open_store();

        let refused = read_thumbnail(&store.dir, "../../etc/passwd").unwrap_err();

        assert_eq!(refused.kind(), io::ErrorKind::InvalidInput);
        assert!(read_full_image(&store.dir, &"A".repeat(64)).is_err());
    }

    #[test]
    fn reading_never_creates_a_missing_images_directory() {
        let scratch = tempfile::tempdir().unwrap();
        let images_dir = scratch.path().join("clipboardx").join("images");

        let missing = read_thumbnail(&images_dir, &"ab".repeat(32)).unwrap_err();

        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
        assert!(!scratch.path().join("clipboardx").exists());
    }

    #[test]
    fn decode_png_round_trips_to_the_original_rgba() {
        let rgba: Vec<u8> = (0..3 * 2 * 4).map(|value| (value * 10) as u8).collect();
        let encoded = encode_image(3, 2, rgba.clone()).unwrap();

        let decoded = decode_png(&encoded.png).unwrap();

        assert_eq!((decoded.width, decoded.height), (3, 2));
        assert_eq!(decoded.rgba, rgba);
        // Same pixels → same id, so the watcher dedups the re-copied image.
        assert_eq!(
            blake3::hash(&decoded.rgba).to_hex().to_string(),
            encoded.info.id
        );
    }

    #[test]
    fn decode_png_refuses_images_over_the_raw_size_cap() {
        let encoded = test_image(4, 4, 1);

        let refused = decode_png_within(&encoded.png, 4 * 4 * 4 - 1);

        assert!(matches!(
            refused,
            Err(ImageError::TooLargeToProcess {
                width: 4,
                height: 4
            })
        ));
        assert!(decode_png_within(&encoded.png, 4 * 4 * 4).is_ok());
    }

    #[test]
    fn decode_png_rejects_garbage() {
        assert!(matches!(
            decode_png(b"not a png"),
            Err(ImageError::Decode(_))
        ));
    }
}
