//! Copied images on disk, kept apart from the database.
//!
//! Each image is stored twice: `<name>.enc` at full resolution and
//! `<name>.thumb.enc`, a precomputed thumbnail so previews never have to decode a
//! full screenshot. Both are PNGs encrypted with the history key (see `crypto`), and
//! `<name>` is a keyed hash of the image's pixel hash, so neither the pixels nor
//! their hash can be read from the directory without the key.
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
use std::sync::Arc;

use image::codecs::png::{PngDecoder, PngEncoder};
use image::{DynamicImage, ExtendedColorType, ImageDecoder, ImageEncoder, RgbaImage, imageops};

use crate::domain::history::{EncodedImage, ImageInfo};
use crate::domain::recorder::ImageFiles;
use crate::storage::crypto::{Cipher, image_file_aad};
use crate::storage::sqlite_store::{PRIVATE_FILE_MODE, StoreError, prepare_private_dir};

/// Longest side of a thumbnail, in pixels.
pub(crate) const THUMBNAIL_MAX_SIDE: u32 = 256;

const FULL_SUFFIX: &str = ".enc";
const THUMBNAIL_SUFFIX: &str = ".thumb.enc";
/// Plaintext names used before encryption at rest (schema v2 and older).
const LEGACY_FULL_SUFFIX: &str = ".png";
const LEGACY_THUMBNAIL_SUFFIX: &str = ".thumb.png";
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

/// The private directory holding image files, encrypted with the history's key.
#[derive(Debug, Clone)]
pub(crate) struct ImageStore {
    dir: PathBuf,
    cipher: Arc<Cipher>,
}

impl ImageStore {
    /// Opens (or creates) the image directory with private permissions.
    pub fn open(dir: &Path, cipher: Arc<Cipher>) -> Result<Self, StoreError> {
        prepare_private_dir(dir)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            cipher,
        })
    }

    /// Path of the encrypted full-resolution PNG for `image_id`.
    pub fn full_path(&self, image_id: &str) -> io::Result<PathBuf> {
        self.file_path(image_id, FULL_SUFFIX)
    }

    /// Path of the encrypted thumbnail PNG for `image_id`.
    pub fn thumbnail_path(&self, image_id: &str) -> io::Result<PathBuf> {
        self.file_path(image_id, THUMBNAIL_SUFFIX)
    }

    /// Files are named after a keyed hash of the id, so the pixel hash is not on disk.
    fn file_path(&self, image_id: &str, suffix: &str) -> io::Result<PathBuf> {
        let stem = self.file_stem(image_id)?;
        Ok(self.dir.join(format!("{stem}{suffix}")))
    }

    fn file_stem(&self, image_id: &str) -> io::Result<String> {
        validate_image_id(image_id)?;
        Ok(self.cipher.image_file_stem(image_id))
    }

    /// Writes both files of `image`. Writing an image that is already stored does nothing.
    pub fn write(&self, image: &EncodedImage) -> io::Result<()> {
        let full_path = self.full_path(&image.info.id)?;
        if fs::symlink_metadata(&full_path).is_ok() {
            return Ok(());
        }
        // The full file goes last: once it exists, the thumbnail is guaranteed to exist too.
        self.write_sealed(&image.info.id, FileRole::Thumbnail, &image.thumbnail_png)?;
        self.write_sealed(&image.info.id, FileRole::Full, &image.png)?;
        Ok(())
    }

    /// Encrypts `png` bound to its role and name, then writes it in place atomically.
    fn write_sealed(&self, image_id: &str, role: FileRole, png: &[u8]) -> io::Result<PathBuf> {
        let stem = self.file_stem(image_id)?;
        let path = self.dir.join(format!("{stem}{}", role.suffix()));
        let sealed = self
            .cipher
            .seal(png, &image_file_aad(role.name(), &stem))
            .map_err(|seal_error| {
                io::Error::other(format!("cannot encrypt {}: {seal_error}", path.display()))
            })?;
        write_private_file(&path, &sealed)?;
        Ok(path)
    }

    /// Reads and decrypts one file; a file that fails to decrypt is an error naming it.
    fn read_sealed(&self, image_id: &str, role: FileRole) -> io::Result<Vec<u8>> {
        let stem = self.file_stem(image_id)?;
        let path = self.dir.join(format!("{stem}{}", role.suffix()));
        let sealed = read_image_file(&path)?;
        self.cipher
            .open(&sealed, &image_file_aad(role.name(), &stem))
            .map_err(|open_error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("cannot decrypt {}: {open_error}", path.display()),
                )
            })
    }

    /// The decrypted thumbnail PNG of `image_id`.
    pub fn read_thumbnail(&self, image_id: &str) -> io::Result<Vec<u8>> {
        self.read_sealed(image_id, FileRole::Thumbnail)
    }

    /// The decrypted full-resolution PNG of `image_id`.
    pub fn read_full_image(&self, image_id: &str) -> io::Result<Vec<u8>> {
        self.read_sealed(image_id, FileRole::Full)
    }

    /// Deletes both files of `image_id`; files that are already gone are not an error.
    pub fn remove(&self, image_id: &str) -> io::Result<()> {
        remove_if_present(&self.thumbnail_path(image_id)?)?;
        remove_if_present(&self.full_path(image_id)?)
    }

    /// Deletes every file that is not a finished encrypted file of an image in
    /// `referenced`: leftovers of interrupted writes, and plaintext files from older
    /// versions that a migration could not delete. Returns how many files were removed.
    pub fn remove_orphans(&self, referenced: &HashSet<&str>) -> io::Result<usize> {
        let kept_names: HashSet<String> = referenced
            .iter()
            .filter_map(|image_id| self.file_stem(image_id).ok())
            .flat_map(|stem| {
                [
                    format!("{stem}{FULL_SUFFIX}"),
                    format!("{stem}{THUMBNAIL_SUFFIX}"),
                ]
            })
            .collect();
        let mut removed = 0;
        for dir_entry in fs::read_dir(&self.dir)? {
            let dir_entry = dir_entry?;
            if dir_entry.file_type()?.is_dir() {
                continue;
            }
            let file_name = dir_entry.file_name();
            if !kept_names.contains(file_name.to_string_lossy().as_ref()) {
                remove_if_present(&dir_entry.path())?;
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Encrypts the plaintext files clipboardx ≤ 0.2 wrote for `image_id` under their
    /// new names, leaving the plaintext files in place (they are deleted only after the
    /// database migration commits). A missing plaintext file is skipped: its entry was
    /// already without it. Every path written is pushed to `written` as soon as it
    /// exists, even when a later file fails, so a failed migration can undo them all.
    pub(crate) fn encrypt_legacy_files(
        &self,
        image_id: &str,
        written: &mut Vec<PathBuf>,
    ) -> io::Result<()> {
        // Thumbnail first, like `write`: once the full file exists, the thumbnail does too.
        for role in [FileRole::Thumbnail, FileRole::Full] {
            let legacy_path = image_file_path(&self.dir, image_id, role.legacy_suffix())?;
            let png = match read_image_file(&legacy_path) {
                Ok(png) => png,
                Err(missing) if missing.kind() == io::ErrorKind::NotFound => continue,
                Err(read_error) => {
                    return Err(io::Error::new(
                        read_error.kind(),
                        format!("{}: {read_error}", legacy_path.display()),
                    ));
                }
            };
            written.push(self.write_sealed(image_id, role, &png)?);
        }
        Ok(())
    }

    /// Deletes the plaintext files an older clipboardx wrote for `image_id`.
    pub(crate) fn remove_legacy_files(&self, image_id: &str) -> io::Result<()> {
        for role in [FileRole::Thumbnail, FileRole::Full] {
            remove_if_present(&image_file_path(&self.dir, image_id, role.legacy_suffix())?)?;
        }
        Ok(())
    }
}

/// Which of an image's two files; part of the associated data, so a thumbnail
/// cannot be swapped in as the full image or the other way round.
#[derive(Debug, Clone, Copy)]
enum FileRole {
    Full,
    Thumbnail,
}

impl FileRole {
    fn name(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Thumbnail => "thumbnail",
        }
    }

    fn suffix(self) -> &'static str {
        match self {
            Self::Full => FULL_SUFFIX,
            Self::Thumbnail => THUMBNAIL_SUFFIX,
        }
    }

    fn legacy_suffix(self) -> &'static str {
        match self {
            Self::Full => LEGACY_FULL_SUFFIX,
            Self::Thumbnail => LEGACY_THUMBNAIL_SUFFIX,
        }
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

fn validate_image_id(image_id: &str) -> io::Result<()> {
    if is_valid_image_id(image_id) {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("invalid image id {image_id:?}"),
    ))
}

/// Path of a legacy plaintext file, named by the id itself. Ids are validated before
/// they become file names, so a tampered row cannot escape `dir`.
fn image_file_path(dir: &Path, image_id: &str, suffix: &str) -> io::Result<PathBuf> {
    validate_image_id(image_id)?;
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
pub(crate) mod tests {
    use super::*;
    use tempfile::TempDir;

    /// A solid-color RGBA image of the given size.
    fn test_image(width: usize, height: usize, shade: u8) -> EncodedImage {
        let rgba = [shade, 0, 255 - shade, 255].repeat(width * height);
        encode_image(width, height, rgba).unwrap()
    }

    pub(crate) fn test_cipher() -> Arc<Cipher> {
        Arc::new(Cipher::new(&crate::storage::crypto::tests::test_key()))
    }

    fn open_store() -> (TempDir, ImageStore) {
        let scratch = tempfile::tempdir().unwrap();
        let store = ImageStore::open(
            &scratch.path().join("clipboardx").join("images"),
            test_cipher(),
        )
        .unwrap();
        (scratch, store)
    }

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        haystack
            .windows(needle.len())
            .any(|window| window == needle)
    }

    const PNG_SIGNATURE: &[u8] = b"\x89PNG";

    /// Writes the plaintext files an older clipboardx left for `image`.
    fn write_legacy_files(dir: &Path, image: &EncodedImage) {
        fs::write(dir.join(format!("{}.png", image.info.id)), &image.png).unwrap();
        fs::write(
            dir.join(format!("{}.thumb.png", image.info.id)),
            &image.thumbnail_png,
        )
        .unwrap();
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
        let full_png = store.read_full_image(&image.info.id).unwrap();
        assert_eq!(decoded_size(&full_png), (600, 300));
        assert_eq!(full_png.len(), image.info.png_bytes);
        assert_eq!(
            decoded_size(&store.read_thumbnail(&image.info.id).unwrap()),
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

        let open_error = ImageStore::open(&images_dir, test_cipher()).unwrap_err();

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
        let store = ImageStore::open(&scratch.path().join("images"), test_cipher()).unwrap();
        let encoded = encode_image(2, 2, vec![7; 16]).unwrap();
        store.write(&encoded).unwrap();
        let leftover = store
            .full_path(&encoded.info.id)
            .unwrap()
            .with_extension("enc.tmp");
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
        let leftover = store.dir.join(format!(
            "{}.tmp",
            store.full_path(&orphan.info.id).unwrap().display()
        ));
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

        assert_eq!(
            store.read_thumbnail(&image.info.id).unwrap(),
            image.thumbnail_png
        );
    }

    #[test]
    fn read_full_image_returns_the_stored_png_bytes() {
        let (_scratch, store) = open_store();
        let image = test_image(3, 3, 5);
        store.write(&image).unwrap();

        assert_eq!(store.read_full_image(&image.info.id).unwrap(), image.png);
    }

    #[test]
    fn files_on_disk_have_keyed_names_and_hold_no_png() {
        let (_scratch, store) = open_store();
        let image = test_image(20, 10, 5);
        store.write(&image).unwrap();

        let mut names = Vec::new();
        for dir_entry in fs::read_dir(&store.dir).unwrap() {
            let dir_entry = dir_entry.unwrap();
            let bytes = fs::read(dir_entry.path()).unwrap();
            assert!(!contains(&bytes, PNG_SIGNATURE), "{:?}", dir_entry.path());
            assert!(!contains(&bytes, &image.png[16..]));
            names.push(dir_entry.file_name().to_string_lossy().into_owned());
        }
        names.sort();
        assert_eq!(names.len(), 2);
        assert!(
            names.iter().all(|name| !name.contains(&image.info.id)),
            "{names:?}"
        );
        let stem = test_cipher().image_file_stem(&image.info.id);
        assert_eq!(
            names,
            vec![format!("{stem}.enc"), format!("{stem}.thumb.enc")]
        );
    }

    #[test]
    fn files_cannot_be_read_with_another_key() {
        let (_scratch, store) = open_store();
        let image = test_image(4, 4, 5);
        store.write(&image).unwrap();
        let other_key = crate::storage::crypto::MasterKey::from_bytes([9; 32]);
        let full_path = store.full_path(&image.info.id).unwrap();
        let sealed = fs::read(&full_path).unwrap();
        let stem = test_cipher().image_file_stem(&image.info.id);

        let opened = Cipher::new(&other_key).open(&sealed, &image_file_aad("full", &stem));

        assert!(opened.is_err());
    }

    #[test]
    fn thumbnail_swapped_with_the_full_image_fails_with_an_error_naming_the_file() {
        let (_scratch, store) = open_store();
        let image = test_image(4, 4, 5);
        store.write(&image).unwrap();
        let full_path = store.full_path(&image.info.id).unwrap();
        let thumbnail_path = store.thumbnail_path(&image.info.id).unwrap();
        fs::copy(&full_path, &thumbnail_path).unwrap();

        let read_error = store.read_thumbnail(&image.info.id).unwrap_err();

        assert_eq!(read_error.kind(), io::ErrorKind::InvalidData);
        let message = read_error.to_string();
        assert!(message.starts_with("cannot decrypt"), "{message}");
        assert!(
            message.contains(&thumbnail_path.display().to_string()),
            "{message}"
        );
    }

    #[test]
    fn legacy_plaintext_files_are_encrypted_under_the_new_names_and_then_removed() {
        let (_scratch, store) = open_store();
        let image = test_image(30, 20, 5);
        write_legacy_files(&store.dir, &image);

        let mut written = Vec::new();
        store
            .encrypt_legacy_files(&image.info.id, &mut written)
            .unwrap();

        assert_eq!(written.len(), 2);
        assert_eq!(store.read_full_image(&image.info.id).unwrap(), image.png);
        assert_eq!(
            store.read_thumbnail(&image.info.id).unwrap(),
            image.thumbnail_png
        );
        // Plaintext stays until the database commits; then it is deleted.
        assert!(store.dir.join(format!("{}.png", image.info.id)).exists());
        store.remove_legacy_files(&image.info.id).unwrap();
        assert!(!store.dir.join(format!("{}.png", image.info.id)).exists());
        assert!(
            !store
                .dir
                .join(format!("{}.thumb.png", image.info.id))
                .exists()
        );
        // An image whose plaintext files are already gone is skipped, not an error.
        let mut none_written = Vec::new();
        store
            .encrypt_legacy_files(&"cd".repeat(32), &mut none_written)
            .unwrap();
        assert!(none_written.is_empty());
    }

    #[test]
    fn orphan_cleanup_removes_leftover_plaintext_files_of_referenced_images() {
        let (_scratch, store) = open_store();
        let image = test_image(4, 4, 5);
        store.write(&image).unwrap();
        write_legacy_files(&store.dir, &image);

        let removed = store
            .remove_orphans(&HashSet::from([image.info.id.as_str()]))
            .unwrap();

        assert_eq!(removed, 2);
        assert!(store.full_path(&image.info.id).unwrap().exists());
        assert!(store.thumbnail_path(&image.info.id).unwrap().exists());
    }

    #[test]
    fn reading_refuses_a_symlink_planted_under_the_image_name() {
        let (scratch, store) = open_store();
        let victim = scratch.path().join("victim.png");
        fs::write(&victim, b"secret").unwrap();
        let image_id = "ab".repeat(32);
        std::os::unix::fs::symlink(&victim, store.thumbnail_path(&image_id).unwrap()).unwrap();
        std::os::unix::fs::symlink(&victim, store.full_path(&image_id).unwrap()).unwrap();

        assert!(store.read_thumbnail(&image_id).is_err());
        assert!(store.read_full_image(&image_id).is_err());
    }

    #[test]
    fn reading_refuses_invalid_ids() {
        let (_scratch, store) = open_store();

        let refused = store.read_thumbnail("../../etc/passwd").unwrap_err();

        assert_eq!(refused.kind(), io::ErrorKind::InvalidInput);
        assert!(store.read_full_image(&"A".repeat(64)).is_err());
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
