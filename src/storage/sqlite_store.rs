//! SQLite implementation of `HistoryStore`.
//!
//! Security notes:
//! - Since schema v3 every entry's content is encrypted (see `crypto`), and the
//!   `content_hash` column holds a keyed hash, so equal contents still deduplicate
//!   while the plain hash of what you copied is not on disk. Metadata stays in clear:
//!   kind, timestamps, order, image dimensions and sizes.
//! - The database file is created with `0600` and its directory with `0700`, so other
//!   users on the machine cannot read it at all.
//! - `secure_delete` overwrites removed entries with zeros, so trimmed ciphertext
//!   does not linger inside the file.
//! - Known limit: SQLite's rollback journal (`history.db-journal`) briefly holds old page
//!   images and is unlinked, not overwritten. Since v3 those pages hold ciphertext; only
//!   the one-time migration from a plaintext v2 database can leave plaintext residue in
//!   free disk blocks.

use std::fmt;
use std::fs;
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
#[cfg(test)]
use std::time::UNIX_EPOCH;

use rusqlite::{Connection, Transaction, TransactionBehavior, params};

use crate::domain::history::{
    ClipboardEntry, EntryContent, ImageInfo, content_hash, from_unix_millis, image_content_hash,
    to_unix_millis,
};
use crate::domain::recorder::{HistoryStore, Trimmed};
use crate::storage::crypto::{Cipher, CryptoError, entry_aad};
use crate::storage::image_store::ImageStore;
use crate::storage::key_store::{KeyError, KeySource, resolve_key};

/// Bump when the schema changes, and add the matching step to `migrate`.
pub(crate) const SCHEMA_VERSION: i64 = 4;
/// First schema whose rows hold ciphertext.
const ENCRYPTED_SCHEMA_VERSION: i64 = 3;

/// Permissions for every file holding clipboard data (database, images).
pub(crate) const PRIVATE_FILE_MODE: u32 = 0o600;
const PRIVATE_DIR_MODE: u32 = 0o700;

const KIND_TEXT: &str = "text";
const KIND_IMAGE: &str = "image";
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub(crate) enum StoreError {
    Io {
        path: PathBuf,
        source: io::Error,
    },
    Sqlite(rusqlite::Error),
    UnsupportedSchema {
        found: i64,
        supported: i64,
    },
    SymlinkRefused {
        path: PathBuf,
    },
    /// The history key could not be obtained from the system keyring.
    Key(KeyError),
    /// A stored entry could not be encrypted or decrypted.
    Crypto {
        entry: String,
        source: CryptoError,
    },
    /// A stored entry decrypted to something that is not a valid entry.
    CorruptEntry {
        entry: String,
        reason: String,
    },
    /// The image files of an entry could not be encrypted during the migration.
    ImageMigration {
        image_id: String,
        source: io::Error,
    },
}

impl fmt::Display for StoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => {
                write!(formatter, "cannot prepare {}: {source}", path.display())
            }
            Self::Sqlite(source) => write!(formatter, "history database error: {source}"),
            Self::UnsupportedSchema { found, supported } => write!(
                formatter,
                "history database uses schema version {found}, but this clipboardx \
                 only supports up to {supported}; it was probably created by a newer version"
            ),
            Self::SymlinkRefused { path } => write!(
                formatter,
                "refusing to use {} because it is a symbolic link",
                path.display()
            ),
            Self::Key(source) => write!(formatter, "{source}"),
            Self::Crypto { entry, source } => {
                write!(formatter, "history entry {entry}: {source}")
            }
            Self::CorruptEntry { entry, reason } => {
                write!(formatter, "history entry {entry} is corrupt: {reason}")
            }
            Self::ImageMigration { image_id, source } => write!(
                formatter,
                "cannot encrypt the files of image {image_id}; the history was left \
                 unencrypted and unchanged: {source}"
            ),
        }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } | Self::ImageMigration { source, .. } => Some(source),
            Self::Sqlite(source) => Some(source),
            Self::Key(source) => Some(source),
            Self::Crypto { source, .. } => Some(source),
            Self::UnsupportedSchema { .. }
            | Self::SymlinkRefused { .. }
            | Self::CorruptEntry { .. } => None,
        }
    }
}

impl From<rusqlite::Error> for StoreError {
    fn from(source: rusqlite::Error) -> Self {
        Self::Sqlite(source)
    }
}

pub(crate) struct SqliteStore {
    connection: Connection,
    cipher: Arc<Cipher>,
}

/// The history database and its image directory, sharing one key.
pub(crate) struct OpenedHistory {
    pub store: SqliteStore,
    pub images: ImageStore,
}

impl SqliteStore {
    /// Opens (or creates) the database at `db_path` with private file permissions,
    /// takes its key from `keys`, and migrates older databases (and their image files
    /// in `images_dir`) to the encrypted schema.
    pub fn open(
        db_path: &Path,
        images_dir: &Path,
        keys: &dyn KeySource,
    ) -> Result<OpenedHistory, StoreError> {
        prepare_private_file(db_path)?;

        let mut connection = Connection::open(db_path)?;
        connection.busy_timeout(BUSY_TIMEOUT)?;
        connection.pragma_update(None, "secure_delete", true)?;
        // Keep temporary tables and sorts in RAM instead of spilling clipboard data to /tmp.
        connection.pragma_update(None, "temp_store", "MEMORY")?;
        let opened = migrate(&mut connection, images_dir, keys)?;
        // The migration is already committed: a failed scrub must not make the now
        // encrypted history look unusable. secure_delete already zeroed the dropped pages.
        if opened.encrypted_plaintext_rows
            && let Err(scrub_error) = scrub_free_pages(&connection)
        {
            eprintln!(
                "clipboardx: warning: could not compact the history after encrypting it: {scrub_error}"
            );
        }
        Ok(OpenedHistory {
            store: Self {
                connection,
                cipher: opened.cipher,
            },
            images: opened.images,
        })
    }
}

/// Creates the parent directory (0700) and the database file (0600) before SQLite
/// touches them, so there is never a moment where the file is readable by others.
/// Symbolic links are refused so a planted link cannot redirect writes or `chmod`
/// to another file.
fn prepare_private_file(path: &Path) -> Result<(), StoreError> {
    let io_error = |source| StoreError::Io {
        path: path.to_path_buf(),
        source,
    };

    if let Some(parent_dir) = path.parent() {
        prepare_private_dir(parent_dir)?;
    }

    let db_file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(PRIVATE_FILE_MODE)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(io_error)?;
    // `mode` only applies when the file is new; tighten files created by older versions too.
    // Changing permissions through the open handle avoids racing a path swap.
    db_file
        .set_permissions(fs::Permissions::from_mode(PRIVATE_FILE_MODE))
        .map_err(io_error)
}

/// Creates `dir` if needed and makes it private (0700), refusing a symbolic link
/// so a planted link cannot redirect where clipboard data is written.
pub(crate) fn prepare_private_dir(dir: &Path) -> Result<(), StoreError> {
    let io_error = |source| StoreError::Io {
        path: dir.to_path_buf(),
        source,
    };
    fs::create_dir_all(dir).map_err(io_error)?;
    refuse_symlink(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(PRIVATE_DIR_MODE)).map_err(io_error)
}

pub(crate) fn refuse_symlink(path: &Path) -> Result<(), StoreError> {
    let metadata = fs::symlink_metadata(path).map_err(|source| StoreError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if metadata.file_type().is_symlink() {
        return Err(StoreError::SymlinkRefused {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

/// What `migrate` hands back: the image store sharing the key, and whether plaintext
/// rows were just encrypted (their old pages must then be scrubbed from the file).
struct Migrated {
    images: ImageStore,
    cipher: Arc<Cipher>,
    encrypted_plaintext_rows: bool,
}

fn migrate(
    connection: &mut Connection,
    images_dir: &Path,
    keys: &dyn KeySource,
) -> Result<Migrated, StoreError> {
    // IMMEDIATE takes the write lock before reading the version, so two daemons
    // starting at once cannot both decide to create the schema.
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let found: i64 = transaction.pragma_query_value(None, "user_version", |row| row.get(0))?;

    if found > SCHEMA_VERSION {
        return Err(StoreError::UnsupportedSchema {
            found,
            supported: SCHEMA_VERSION,
        });
    }

    // Decided before any change: a missing key over an encrypted database is fatal,
    // and a new key is only created (and verified) for plaintext or empty histories.
    let key = resolve_key(keys, found >= ENCRYPTED_SCHEMA_VERSION).map_err(StoreError::Key)?;
    let cipher = Arc::new(Cipher::new(&key));
    drop(key);
    let images = ImageStore::open(images_dir, Arc::clone(&cipher))?;

    if found < 1 {
        // `recency` orders entries by when they were last copied; timestamps alone
        // can tie when two copies happen within the same millisecond.
        transaction.execute_batch(
            "CREATE TABLE entries (
                 id           INTEGER PRIMARY KEY,
                 content_hash BLOB    NOT NULL UNIQUE,
                 content      TEXT    NOT NULL,
                 copied_at_ms INTEGER NOT NULL,
                 recency      INTEGER NOT NULL
             );
             CREATE INDEX entries_by_recency ON entries (recency DESC);
             PRAGMA user_version = 1;",
        )?;
    }
    if found < 2 {
        // Images: `content` holds the image id (its PNG lives in the images directory)
        // and the image columns describe it. Existing rows keep their text untouched.
        transaction.execute_batch(
            "ALTER TABLE entries ADD COLUMN kind TEXT NOT NULL DEFAULT 'text'
                 CHECK (kind IN ('text', 'image'));
             ALTER TABLE entries ADD COLUMN image_width     INTEGER;
             ALTER TABLE entries ADD COLUMN image_height    INTEGER;
             ALTER TABLE entries ADD COLUMN image_png_bytes INTEGER;
             PRAGMA user_version = 2;",
        )?;
    }
    let mut v3_migration = None;
    if found < 3 {
        match encrypt_to_v3(&transaction, &cipher, &images) {
            Ok(migration) => v3_migration = Some(migration),
            Err((migration_error, written_files)) => {
                undo_written_files(&written_files);
                return Err(migration_error);
            }
        }
    }
    // Every step commits together: dropping an uncommitted transaction rolls it back,
    // so a failed step leaves the previous schema intact.
    let upgraded = if found < 4 {
        // Pinned entries are kept apart from `max_entries` and listed first.
        transaction
            .execute_batch(
                "ALTER TABLE entries ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0
                     CHECK (pinned IN (0, 1));
                 PRAGMA user_version = 4;",
            )
            .map_err(StoreError::from)
    } else {
        Ok(())
    };
    let committed = upgraded.and_then(|()| transaction.commit().map_err(StoreError::from));
    if let Err(upgrade_error) = committed {
        if let Some(migration) = &v3_migration {
            undo_written_files(&migration.written_files);
        }
        return Err(upgrade_error);
    }
    let encrypted_plaintext_rows = v3_migration
        .as_ref()
        .is_some_and(|migration| migration.row_count > 0);
    let migrated_image_ids = v3_migration
        .map(|migration| migration.image_ids)
        .unwrap_or_default();
    remove_legacy_image_files(&images, &migrated_image_ids);
    Ok(Migrated {
        images,
        cipher,
        encrypted_plaintext_rows,
    })
}

/// Rows and image files converted by `encrypt_to_v3`.
struct V3Migration {
    row_count: usize,
    image_ids: Vec<String>,
    written_files: Vec<PathBuf>,
}

/// A v2 row as read before encryption.
struct PlainRow {
    id: i64,
    content: String,
    copied_at_ms: i64,
    recency: i64,
    kind: String,
    image_width: Option<i64>,
    image_height: Option<i64>,
    image_png_bytes: Option<i64>,
}

/// Schema v3: rebuilds `entries` with encrypted contents and keyed hashes, and writes
/// every image's encrypted files under their new names, all before the caller commits.
/// On failure the transaction is rolled back by the caller, so the database stays a
/// valid v2, and the error carries the files already written so they can be removed.
fn encrypt_to_v3(
    transaction: &Transaction<'_>,
    cipher: &Cipher,
    images: &ImageStore,
) -> Result<V3Migration, (StoreError, Vec<PathBuf>)> {
    let mut migration = V3Migration {
        row_count: 0,
        image_ids: Vec::new(),
        written_files: Vec::new(),
    };
    let outcome = encrypt_rows(transaction, cipher, images, &mut migration);
    match outcome {
        Ok(()) => Ok(migration),
        Err(migration_error) => Err((migration_error, migration.written_files)),
    }
}

fn encrypt_rows(
    transaction: &Transaction<'_>,
    cipher: &Cipher,
    images: &ImageStore,
    migration: &mut V3Migration,
) -> Result<(), StoreError> {
    let plain_rows = read_plain_rows(transaction)?;
    transaction.execute_batch(
        "CREATE TABLE entries_v3 (
             id              INTEGER PRIMARY KEY,
             content_hash    BLOB    NOT NULL UNIQUE,
             content         BLOB    NOT NULL,
             copied_at_ms    INTEGER NOT NULL,
             recency         INTEGER NOT NULL,
             kind            TEXT    NOT NULL CHECK (kind IN ('text', 'image')),
             image_width     INTEGER,
             image_height    INTEGER,
             image_png_bytes INTEGER
         );",
    )?;
    for row in &plain_rows {
        // Recomputed from the content rather than trusted from the old column.
        let plain_hash = match row.kind.as_str() {
            KIND_IMAGE => image_content_hash(&row.content),
            _ => content_hash(&row.content),
        };
        let entry_key = cipher.entry_key(&plain_hash);
        let sealed = seal_content(cipher, &row.kind, &entry_key, &row.content, row.id)?;
        transaction.execute(
            "INSERT INTO entries_v3 (id, content_hash, content, copied_at_ms, recency,
                                     kind, image_width, image_height, image_png_bytes)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                row.id,
                entry_key.as_slice(),
                sealed,
                row.copied_at_ms,
                row.recency,
                row.kind,
                row.image_width,
                row.image_height,
                row.image_png_bytes,
            ],
        )?;
        if row.kind == KIND_IMAGE {
            images
                .encrypt_legacy_files(&row.content, &mut migration.written_files)
                .map_err(|source| StoreError::ImageMigration {
                    image_id: row.content.clone(),
                    source,
                })?;
            migration.image_ids.push(row.content.clone());
        }
        migration.row_count += 1;
    }
    // Dropping the old table frees its pages; `secure_delete` zeroes them.
    transaction.execute_batch(
        "DROP TABLE entries;
         ALTER TABLE entries_v3 RENAME TO entries;
         CREATE INDEX entries_by_recency ON entries (recency DESC);
         PRAGMA user_version = 3;",
    )?;
    Ok(())
}

fn read_plain_rows(transaction: &Transaction<'_>) -> Result<Vec<PlainRow>, StoreError> {
    let mut statement = transaction.prepare(
        "SELECT id, content, copied_at_ms, recency, kind,
                image_width, image_height, image_png_bytes
         FROM entries",
    )?;
    let rows = statement.query_map([], |row| {
        Ok(PlainRow {
            id: row.get(0)?,
            content: row.get(1)?,
            copied_at_ms: row.get(2)?,
            recency: row.get(3)?,
            kind: row.get(4)?,
            image_width: row.get(5)?,
            image_height: row.get(6)?,
            image_png_bytes: row.get(7)?,
        })
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// Best effort after a failed migration: the encrypted copies are useless while the
/// database stays v2, and the next start writes them again. A file that cannot be
/// removed is harmless ciphertext, swept by the next orphan cleanup.
fn undo_written_files(written_files: &[PathBuf]) {
    for path in written_files {
        if let Err(remove_error) = fs::remove_file(path) {
            eprintln!(
                "[ warn ] could not remove {} after a failed migration: {remove_error}",
                path.display()
            );
        }
    }
}

/// After the encrypted rows are committed the plaintext files are no longer needed.
/// A failure here is not fatal: the daemon's startup orphan cleanup deletes every
/// file that is not an encrypted image file and reports what it could not remove.
fn remove_legacy_image_files(images: &ImageStore, image_ids: &[String]) {
    for image_id in image_ids {
        if let Err(remove_error) = images.remove_legacy_files(image_id) {
            eprintln!(
                "[ warn ] could not delete the plaintext files of an image yet \
                 (orphan cleanup will retry): {remove_error}"
            );
        }
    }
}

/// Rewrites the database file so pages that held plaintext before the migration do
/// not survive in it: the WAL (if one was ever used) is emptied, then VACUUM rebuilds
/// the file from the live, encrypted rows only.
fn scrub_free_pages(connection: &Connection) -> Result<(), StoreError> {
    connection.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
    connection.execute_batch("VACUUM")?;
    Ok(())
}

fn seal_content(
    cipher: &Cipher,
    kind: &str,
    entry_key: &[u8; 32],
    content: &str,
    row_id: i64,
) -> Result<Vec<u8>, StoreError> {
    cipher
        .seal(content.as_bytes(), &entry_aad(kind, entry_key))
        .map_err(|source| StoreError::Crypto {
            entry: format!("#{row_id}"),
            source,
        })
}

/// SQLite integers are signed 64-bit; counts beyond that saturate.
fn to_sql_limit(count: usize) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX)
}

/// An `entries` row as stored: content still encrypted.
struct SealedRow {
    id: i64,
    kind: String,
    entry_key: Vec<u8>,
    sealed: Vec<u8>,
    copied_at_ms: i64,
    image_width: Option<u32>,
    image_height: Option<u32>,
    image_png_bytes: Option<i64>,
    pinned: bool,
}

const SEALED_ROW_COLUMNS: &str = "id, kind, content_hash, content, copied_at_ms, \
                                  image_width, image_height, image_png_bytes, pinned";

fn sealed_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SealedRow> {
    Ok(SealedRow {
        id: row.get(0)?,
        kind: row.get(1)?,
        entry_key: row.get(2)?,
        sealed: row.get(3)?,
        copied_at_ms: row.get(4)?,
        image_width: row.get(5)?,
        image_height: row.get(6)?,
        image_png_bytes: row.get(7)?,
        pinned: row.get(8)?,
    })
}

impl SealedRow {
    fn label(&self) -> String {
        format!("#{}", self.id)
    }

    fn corrupt(&self, reason: impl Into<String>) -> StoreError {
        StoreError::CorruptEntry {
            entry: self.label(),
            reason: reason.into(),
        }
    }

    /// Decrypts the content; a failure names the row instead of returning garbage.
    fn open_content(&self, cipher: &Cipher) -> Result<String, StoreError> {
        let entry_key: [u8; 32] = self
            .entry_key
            .as_slice()
            .try_into()
            .map_err(|_| self.corrupt("its content hash is not 32 bytes"))?;
        let plaintext = cipher
            .open(&self.sealed, &entry_aad(&self.kind, &entry_key))
            .map_err(|source| StoreError::Crypto {
                entry: self.label(),
                source,
            })?;
        String::from_utf8(plaintext).map_err(|_| self.corrupt("its content is not UTF-8"))
    }

    fn into_entry(self, cipher: &Cipher) -> Result<ClipboardEntry, StoreError> {
        let content = self.open_content(cipher)?;
        let entry_content = match self.kind.as_str() {
            KIND_TEXT => EntryContent::Text(content),
            KIND_IMAGE => EntryContent::Image(self.image_info(content)?),
            unknown_kind => return Err(self.corrupt(format!("unknown kind {unknown_kind:?}"))),
        };
        Ok(ClipboardEntry {
            content: entry_content,
            copied_at: from_unix_millis(self.copied_at_ms),
            expires_at: None,
            pinned: self.pinned,
        })
    }

    fn image_info(&self, image_id: String) -> Result<ImageInfo, StoreError> {
        let (Some(width), Some(height), Some(png_bytes)) =
            (self.image_width, self.image_height, self.image_png_bytes)
        else {
            return Err(self.corrupt("an image entry without its dimensions"));
        };
        Ok(ImageInfo {
            id: image_id,
            width,
            height,
            png_bytes: usize::try_from(png_bytes)
                .map_err(|_| self.corrupt("a negative image size"))?,
        })
    }
}

/// Rows still encrypted; `sql_after_from` filters and orders them using `?1` = `limit`.
fn select_sealed_rows(
    connection: &Connection,
    sql_after_from: &str,
    limit: i64,
) -> Result<Vec<SealedRow>, StoreError> {
    let sql = format!("SELECT {SEALED_ROW_COLUMNS} FROM entries {sql_after_from}");
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map([limit], sealed_row)?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

impl HistoryStore for SqliteStore {
    type Error = StoreError;

    fn load_recent(&self, limit: usize) -> Result<Vec<ClipboardEntry>, StoreError> {
        select_sealed_rows(
            &self.connection,
            "WHERE pinned = 1
                OR id IN (SELECT id FROM entries WHERE pinned = 0
                          ORDER BY recency DESC LIMIT ?1)
             ORDER BY recency DESC",
            to_sql_limit(limit),
        )?
        .into_iter()
        .map(|row| row.into_entry(&self.cipher))
        .collect()
    }

    fn save(&mut self, entry: &ClipboardEntry) -> Result<(), StoreError> {
        let (kind, content, image) = match &entry.content {
            EntryContent::Text(text) => (KIND_TEXT, text.as_str(), None),
            EntryContent::Image(image) => (KIND_IMAGE, image.id.as_str(), Some(image)),
        };
        let entry_key = self.cipher.entry_key(&entry.content.hash());
        let sealed = self
            .cipher
            .seal(content.as_bytes(), &entry_aad(kind, &entry_key))
            .map_err(|source| StoreError::Crypto {
                entry: "being saved".into(),
                source,
            })?;
        // A duplicate keeps its stored ciphertext and pin, and only moves to the front.
        self.connection.execute(
            "INSERT INTO entries (content_hash, content, copied_at_ms, recency,
                                  kind, image_width, image_height, image_png_bytes, pinned)
             VALUES (?1, ?2, ?3, (SELECT COALESCE(MAX(recency), 0) + 1 FROM entries),
                     ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT (content_hash) DO UPDATE SET
                 copied_at_ms = excluded.copied_at_ms,
                 recency      = excluded.recency",
            params![
                entry_key.as_slice(),
                sealed,
                to_unix_millis(entry.copied_at),
                kind,
                image.map(|image| image.width),
                image.map(|image| image.height),
                image.map(|image| to_sql_limit(image.png_bytes)),
                entry.pinned,
            ],
        )?;
        Ok(())
    }

    fn trim_to(&mut self, max_entries: usize) -> Result<Trimmed, StoreError> {
        let limit = to_sql_limit(max_entries);
        // One transaction so the reported image ids are exactly the rows deleted.
        let transaction = self.connection.transaction()?;
        let image_rows = select_sealed_rows(
            &transaction,
            "WHERE kind = 'image' AND pinned = 0
               AND id NOT IN (SELECT id FROM entries WHERE pinned = 0
                              ORDER BY recency DESC LIMIT ?1)",
            limit,
        )?;
        let image_ids = image_rows
            .iter()
            .map(|row| row.open_content(&self.cipher))
            .collect::<Result<Vec<_>, _>>()?;
        let removed = transaction.execute(
            "DELETE FROM entries
             WHERE pinned = 0
               AND id NOT IN (SELECT id FROM entries WHERE pinned = 0
                              ORDER BY recency DESC LIMIT ?1)",
            [limit],
        )?;
        transaction.commit()?;
        Ok(Trimmed { removed, image_ids })
    }

    fn set_pinned(&mut self, content_hash: &[u8; 32], pinned: bool) -> Result<(), StoreError> {
        let entry_key = self.cipher.entry_key(content_hash);
        self.connection.execute(
            "UPDATE entries SET pinned = ?2 WHERE content_hash = ?1",
            params![entry_key.as_slice(), pinned],
        )?;
        Ok(())
    }

    fn delete(&mut self, content_hash: &[u8; 32]) -> Result<(), StoreError> {
        // `secure_delete` (set in `open`) zeroes the freed row, so no ciphertext lingers.
        let entry_key = self.cipher.entry_key(content_hash);
        self.connection.execute(
            "DELETE FROM entries WHERE content_hash = ?1",
            [entry_key.as_slice()],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::crypto::MasterKey;
    use crate::storage::crypto::tests::test_key;
    use crate::storage::image_store::encode_image;
    use crate::storage::key_store::tests::MemoryKeySource;
    use tempfile::TempDir;

    fn images_dir_of(db_path: &Path) -> PathBuf {
        db_path.with_file_name("images")
    }

    fn open_with(db_path: &Path, keys: &dyn KeySource) -> Result<OpenedHistory, StoreError> {
        SqliteStore::open(db_path, &images_dir_of(db_path), keys)
    }

    /// Opens with the fixed test key, as if the keyring already held it.
    fn open_at(db_path: &Path) -> Result<SqliteStore, StoreError> {
        open_with(db_path, &MemoryKeySource::with_key(&test_key())).map(|opened| opened.store)
    }

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        haystack
            .windows(needle.len())
            .any(|window| window == needle)
    }

    /// Every byte SQLite keeps for the database: the file plus any WAL or journal.
    fn raw_database_bytes(db_path: &Path) -> Vec<u8> {
        let mut bytes = fs::read(db_path).unwrap();
        for suffix in ["-wal", "-journal"] {
            let mut side_file = db_path.as_os_str().to_owned();
            side_file.push(suffix);
            if let Ok(side_bytes) = fs::read(PathBuf::from(side_file)) {
                bytes.extend(side_bytes);
            }
        }
        bytes
    }

    fn assert_not_on_disk(db_path: &Path, needle: &[u8], what: &str) {
        assert!(
            !contains(&raw_database_bytes(db_path), needle),
            "{what} is readable in the database files"
        );
    }

    struct TestDb {
        // Kept alive so the directory is deleted only when the test ends.
        _scratch: TempDir,
        path: PathBuf,
    }

    fn test_db() -> TestDb {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("clipboardx").join("history.db");
        TestDb {
            _scratch: scratch,
            path,
        }
    }

    fn entry_at(content: &str, millis: u64) -> ClipboardEntry {
        ClipboardEntry {
            content: content.into(),
            copied_at: UNIX_EPOCH + Duration::from_millis(millis),
            expires_at: None,
            pinned: false,
        }
    }

    fn image_entry_at(image_id: &str, millis: u64) -> ClipboardEntry {
        ClipboardEntry {
            content: EntryContent::Image(ImageInfo {
                id: image_id.to_owned(),
                width: 1920,
                height: 1080,
                png_bytes: 4_242,
            }),
            copied_at: UNIX_EPOCH + Duration::from_millis(millis),
            expires_at: None,
            pinned: false,
        }
    }

    /// Text entries by content; image entries as `image:<id>`.
    fn contents(entries: &[ClipboardEntry]) -> Vec<String> {
        entries
            .iter()
            .map(|entry| match &entry.content {
                EntryContent::Text(text) => text.clone(),
                EntryContent::Image(image) => format!("image:{}", image.id),
            })
            .collect()
    }

    fn user_version(path: &Path) -> i64 {
        Connection::open(path)
            .unwrap()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap()
    }

    /// Builds a database exactly as clipboardx 0.1 (schema v1) left it.
    fn create_v1_database(path: &Path, newest_last: &[&str]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let connection = Connection::open(path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE entries (
                     id           INTEGER PRIMARY KEY,
                     content_hash BLOB    NOT NULL UNIQUE,
                     content      TEXT    NOT NULL,
                     copied_at_ms INTEGER NOT NULL,
                     recency      INTEGER NOT NULL
                 );
                 CREATE INDEX entries_by_recency ON entries (recency DESC);
                 PRAGMA user_version = 1;",
            )
            .unwrap();
        for (recency, content) in newest_last.iter().enumerate() {
            connection
                .execute(
                    "INSERT INTO entries (content_hash, content, copied_at_ms, recency)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![
                        crate::domain::history::content_hash(content),
                        content,
                        recency as i64 * 10,
                        recency as i64 + 1
                    ],
                )
                .unwrap();
        }
    }

    #[test]
    fn v1_database_is_migrated_to_the_current_schema_keeping_text_entries() {
        let db = test_db();
        create_v1_database(&db.path, &["old", "ñandú\nnew"]);

        let mut store = open_at(&db.path).unwrap();

        assert_eq!(user_version(&db.path), 4);
        let loaded = store.load_recent(10).unwrap();
        assert_eq!(contents(&loaded), vec!["ñandú\nnew", "old"]);
        assert_eq!(loaded[0].copied_at, UNIX_EPOCH + Duration::from_millis(10));
        let kinds: Vec<String> = Connection::open(&db.path)
            .unwrap()
            .prepare("SELECT kind FROM entries")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(kinds, vec!["text", "text"]);

        // Migrated rows keep deduplicating against new copies of the same text.
        store.save(&entry_at("old", 99)).unwrap();
        assert_eq!(
            contents(&store.load_recent(10).unwrap()),
            vec!["old", "ñandú\nnew"]
        );
    }

    #[test]
    fn new_database_is_created_at_schema_version_4() {
        let db = test_db();

        open_at(&db.path).unwrap();

        assert_eq!(user_version(&db.path), 4);
    }

    /// Turns a current database back into the v3 layout clipboardx 0.5 wrote.
    fn downgrade_to_v3(path: &Path) {
        Connection::open(path)
            .unwrap()
            .execute_batch(
                "ALTER TABLE entries DROP COLUMN pinned;
                 PRAGMA user_version = 3;",
            )
            .unwrap();
    }

    #[test]
    fn v3_database_gains_unpinned_entries_and_keeps_its_contents() {
        let db = test_db();
        let mut store = open_at(&db.path).unwrap();
        store.save(&entry_at("old", 1)).unwrap();
        store.save(&entry_at("new", 2)).unwrap();
        drop(store);
        downgrade_to_v3(&db.path);

        let mut store = open_at(&db.path).unwrap();

        assert_eq!(user_version(&db.path), 4);
        let loaded = store.load_recent(10).unwrap();
        assert_eq!(contents(&loaded), ["new", "old"]);
        assert!(loaded.iter().all(|entry| !entry.pinned));
        store
            .set_pinned(&EntryContent::from("old").hash(), true)
            .unwrap();
        assert!(store.load_recent(10).unwrap()[1].pinned);
    }

    #[test]
    fn pins_survive_reopening_and_recopying() {
        let db = test_db();
        let mut store = open_at(&db.path).unwrap();
        store.save(&entry_at("keep", 1)).unwrap();
        store
            .set_pinned(&EntryContent::from("keep").hash(), true)
            .unwrap();
        store.save(&entry_at("keep", 5)).unwrap();
        drop(store);

        let loaded = open_at(&db.path).unwrap().load_recent(10).unwrap();

        assert_eq!(contents(&loaded), ["keep"]);
        assert!(loaded[0].pinned);
    }

    #[test]
    fn trimming_and_loading_leave_pinned_entries_out_of_the_count() {
        let db = test_db();
        let mut store = open_at(&db.path).unwrap();
        store.save(&image_entry_at(&"ab".repeat(32), 1)).unwrap();
        store
            .set_pinned(
                &EntryContent::Image(ImageInfo {
                    id: "ab".repeat(32),
                    width: 1920,
                    height: 1080,
                    png_bytes: 4_242,
                })
                .hash(),
                true,
            )
            .unwrap();
        for (text, millis) in [("a", 2), ("b", 3), ("c", 4)] {
            store.save(&entry_at(text, millis)).unwrap();
        }

        let trimmed = store.trim_to(2).unwrap();

        assert_eq!(trimmed.removed, 1);
        assert!(trimmed.image_ids.is_empty(), "the pinned image stays");
        let expected = [
            "c".to_owned(),
            "b".to_owned(),
            format!("image:{}", "ab".repeat(32)),
        ];
        assert_eq!(contents(&store.load_recent(2).unwrap()), expected);
        assert_eq!(
            contents(&store.load_recent(1).unwrap()),
            ["c".to_owned(), format!("image:{}", "ab".repeat(32))]
        );
    }

    /// Adds the v2 columns to a v1 database, like clipboardx 0.2 did, then stores
    /// `images` as image rows with their plaintext PNG files under the old names.
    fn create_v2_database(
        path: &Path,
        texts_newest_last: &[&str],
        images: &[&EncodedImageFixture],
    ) {
        create_v1_database(path, texts_newest_last);
        let connection = Connection::open(path).unwrap();
        connection
            .execute_batch(
                "ALTER TABLE entries ADD COLUMN kind TEXT NOT NULL DEFAULT 'text'
                     CHECK (kind IN ('text', 'image'));
                 ALTER TABLE entries ADD COLUMN image_width     INTEGER;
                 ALTER TABLE entries ADD COLUMN image_height    INTEGER;
                 ALTER TABLE entries ADD COLUMN image_png_bytes INTEGER;
                 PRAGMA user_version = 2;",
            )
            .unwrap();
        let images_dir = images_dir_of(path);
        fs::create_dir_all(&images_dir).unwrap();
        for (offset, image) in images.iter().enumerate() {
            let recency = (texts_newest_last.len() + offset) as i64 + 1;
            connection
                .execute(
                    "INSERT INTO entries (content_hash, content, copied_at_ms, recency,
                                          kind, image_width, image_height, image_png_bytes)
                     VALUES (?1, ?2, ?3, ?4, 'image', ?5, ?6, ?7)",
                    params![
                        image_content_hash(&image.encoded.info.id),
                        image.encoded.info.id,
                        recency * 10,
                        recency,
                        image.encoded.info.width,
                        image.encoded.info.height,
                        image.encoded.info.png_bytes as i64,
                    ],
                )
                .unwrap();
            fs::write(image.legacy_full(&images_dir), &image.encoded.png).unwrap();
            fs::write(
                image.legacy_thumbnail(&images_dir),
                &image.encoded.thumbnail_png,
            )
            .unwrap();
        }
    }

    struct EncodedImageFixture {
        encoded: crate::domain::history::EncodedImage,
    }

    impl EncodedImageFixture {
        fn new(shade: u8) -> Self {
            let rgba = [shade, 10, 200, 255].repeat(30 * 20);
            Self {
                encoded: encode_image(30, 20, rgba).unwrap(),
            }
        }

        fn legacy_full(&self, images_dir: &Path) -> PathBuf {
            images_dir.join(format!("{}.png", self.encoded.info.id))
        }

        fn legacy_thumbnail(&self, images_dir: &Path) -> PathBuf {
            images_dir.join(format!("{}.thumb.png", self.encoded.info.id))
        }
    }

    const TEXT_MARKER: &str = "PLAINTEXT-MARKER-v2-9c41";

    #[test]
    fn v2_database_with_text_and_images_migrates_to_v3_keeping_everything_encrypted() {
        let db = test_db();
        let image = EncodedImageFixture::new(1);
        create_v2_database(&db.path, &["older", TEXT_MARKER], &[&image]);
        let images_dir = images_dir_of(&db.path);

        let opened = open_with(&db.path, &MemoryKeySource::with_key(&test_key())).unwrap();

        assert_eq!(user_version(&db.path), 4);
        let loaded = opened.store.load_recent(10).unwrap();
        assert_eq!(
            contents(&loaded),
            vec![
                format!("image:{}", image.encoded.info.id),
                TEXT_MARKER.into(),
                "older".into()
            ]
        );
        assert_eq!(
            loaded[0].content,
            EntryContent::Image(image.encoded.info.clone())
        );
        assert_eq!(loaded[1].copied_at, UNIX_EPOCH + Duration::from_millis(10));
        let image_id = &image.encoded.info.id;
        assert_eq!(
            opened.images.read_full_image(image_id).unwrap(),
            image.encoded.png
        );
        assert_eq!(
            opened.images.read_thumbnail(image_id).unwrap(),
            image.encoded.thumbnail_png
        );
        assert!(!image.legacy_full(&images_dir).exists());
        assert!(!image.legacy_thumbnail(&images_dir).exists());
        for dir_entry in fs::read_dir(&images_dir).unwrap() {
            let path = dir_entry.unwrap().path();
            let bytes = fs::read(&path).unwrap();
            assert!(
                !contains(&bytes, b"\x89PNG"),
                "{} holds a PNG",
                path.display()
            );
            assert!(!path.to_string_lossy().contains(image_id.as_str()));
        }
        // VACUUM rebuilt the file: no free page that held plaintext is left in it.
        let free_pages: i64 = Connection::open(&db.path)
            .unwrap()
            .pragma_query_value(None, "freelist_count", |row| row.get(0))
            .unwrap();
        assert_eq!(free_pages, 0);
        assert_not_on_disk(&db.path, TEXT_MARKER.as_bytes(), "migrated text");
        assert_not_on_disk(
            &db.path,
            &content_hash(TEXT_MARKER),
            "the unkeyed text hash",
        );
        assert_not_on_disk(&db.path, image_id.as_bytes(), "the image id");
        assert_not_on_disk(
            &db.path,
            &image_content_hash(image_id),
            "the unkeyed image hash",
        );
    }

    #[test]
    fn migrated_history_cannot_be_read_with_another_key() {
        let db = test_db();
        create_v2_database(&db.path, &["only text"], &[]);
        open_at(&db.path).unwrap();

        let other_key = MasterKey::from_bytes([42; 32]);
        let reopened = open_with(&db.path, &MemoryKeySource::with_key(&other_key)).unwrap();
        let load_error = reopened.store.load_recent(10).unwrap_err();

        assert!(matches!(load_error, StoreError::Crypto { .. }));
        assert_eq!(
            load_error.to_string(),
            "history entry #1: decryption failed (wrong key, or the data was modified or moved)"
        );
    }

    #[test]
    fn failed_migration_leaves_a_valid_v2_database_and_plaintext_files_untouched() {
        let db = test_db();
        let readable = EncodedImageFixture::new(1);
        let broken = EncodedImageFixture::new(2);
        create_v2_database(&db.path, &[TEXT_MARKER], &[&readable, &broken]);
        let images_dir = images_dir_of(&db.path);
        // Injected failure: the second image's file cannot be read as a regular file.
        fs::remove_file(broken.legacy_full(&images_dir)).unwrap();
        fs::create_dir(broken.legacy_full(&images_dir)).unwrap();

        let open_error = open_at(&db.path).err().unwrap();

        assert!(
            matches!(open_error, StoreError::ImageMigration { .. }),
            "{open_error}"
        );
        assert_eq!(user_version(&db.path), 2);
        let raw = Connection::open(&db.path).unwrap();
        let stored_text: String = raw
            .query_row(
                "SELECT content FROM entries WHERE kind = 'text'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored_text, TEXT_MARKER);
        let row_count: i64 = raw
            .query_row("SELECT COUNT(*) FROM entries", [], |row| row.get(0))
            .unwrap();
        assert_eq!(row_count, 3);
        assert_eq!(
            fs::read(readable.legacy_full(&images_dir)).unwrap(),
            readable.encoded.png
        );
        assert_eq!(
            fs::read(readable.legacy_thumbnail(&images_dir)).unwrap(),
            readable.encoded.thumbnail_png
        );
        let leftover_encrypted = fs::read_dir(&images_dir)
            .unwrap()
            .filter(|dir_entry| {
                dir_entry
                    .as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".enc")
            })
            .count();
        assert_eq!(leftover_encrypted, 0);
    }

    #[test]
    fn encrypted_database_without_its_key_is_refused_and_no_key_is_created() {
        let db = test_db();
        open_at(&db.path).unwrap();
        let empty_keyring = MemoryKeySource::default();

        let open_error = open_with(&db.path, &empty_keyring).err().unwrap();

        assert!(
            matches!(open_error, StoreError::Key(KeyError::Missing)),
            "{open_error}"
        );
        assert!(empty_keyring.stored_key().is_none());
    }

    #[test]
    fn unavailable_keyring_stops_before_touching_a_plaintext_database() {
        let db = test_db();
        create_v2_database(&db.path, &[TEXT_MARKER], &[]);
        let locked = MemoryKeySource {
            fail_load: true,
            ..MemoryKeySource::default()
        };

        let open_error = open_with(&db.path, &locked).err().unwrap();

        assert!(matches!(
            open_error,
            StoreError::Key(KeyError::Unavailable(_))
        ));
        assert!(open_error.to_string().contains("system keyring"));
        assert_eq!(user_version(&db.path), 2);
    }

    #[test]
    fn first_start_generates_and_stores_a_key_that_reopens_the_history() {
        let db = test_db();
        let keyring = MemoryKeySource::default();
        {
            let mut opened = open_with(&db.path, &keyring).unwrap();
            opened.store.save(&entry_at("kept", 1)).unwrap();
        }

        assert!(keyring.stored_key().is_some());
        let reopened = open_with(&db.path, &keyring).unwrap();
        assert_eq!(
            contents(&reopened.store.load_recent(10).unwrap()),
            vec!["kept"]
        );
    }

    #[test]
    fn saved_entries_are_encrypted_and_their_plain_hash_is_not_on_disk() {
        let db = test_db();
        let image_id = "ef".repeat(32);
        {
            let mut store = open_at(&db.path).unwrap();
            store.save(&entry_at(TEXT_MARKER, 1)).unwrap();
            store.save(&image_entry_at(&image_id, 2)).unwrap();
        }

        assert_not_on_disk(&db.path, TEXT_MARKER.as_bytes(), "saved text");
        assert_not_on_disk(
            &db.path,
            &content_hash(TEXT_MARKER),
            "the unkeyed text hash",
        );
        assert_not_on_disk(&db.path, image_id.as_bytes(), "the image id");
        assert_not_on_disk(
            &db.path,
            &image_content_hash(&image_id),
            "the unkeyed image hash",
        );
    }

    #[test]
    fn rows_swapped_between_entries_fail_to_decrypt_instead_of_returning_the_wrong_text() {
        let db = test_db();
        {
            let mut store = open_at(&db.path).unwrap();
            store.save(&entry_at("first", 1)).unwrap();
            store.save(&entry_at("second", 2)).unwrap();
        }
        Connection::open(&db.path)
            .unwrap()
            .execute(
                "UPDATE entries SET content = (SELECT content FROM entries WHERE id = 2)
                 WHERE id = 1",
                [],
            )
            .unwrap();

        let load_error = open_at(&db.path).unwrap().load_recent(10).unwrap_err();

        assert!(
            load_error.to_string().starts_with("history entry #1:"),
            "{load_error}"
        );
    }

    #[test]
    fn image_entries_round_trip_and_deduplicate() {
        let db = test_db();
        let image_id = "ab".repeat(32);
        let mut store = open_at(&db.path).unwrap();

        store.save(&image_entry_at(&image_id, 1)).unwrap();
        store.save(&entry_at("text", 2)).unwrap();
        store.save(&image_entry_at(&image_id, 3)).unwrap();

        let loaded = store.load_recent(10).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0], image_entry_at(&image_id, 3));
    }

    #[test]
    fn text_equal_to_an_image_id_is_a_separate_entry() {
        let db = test_db();
        let image_id = "cd".repeat(32);
        let mut store = open_at(&db.path).unwrap();

        store.save(&image_entry_at(&image_id, 1)).unwrap();
        store.save(&entry_at(&image_id, 2)).unwrap();

        assert_eq!(
            contents(&store.load_recent(10).unwrap()),
            vec![image_id.clone(), format!("image:{image_id}")]
        );
    }

    #[test]
    fn trim_to_reports_ids_of_removed_images_only() {
        let db = test_db();
        let removed_image = "01".repeat(32);
        let kept_image = "02".repeat(32);
        let mut store = open_at(&db.path).unwrap();
        store.save(&image_entry_at(&removed_image, 1)).unwrap();
        store.save(&entry_at("old text", 2)).unwrap();
        store.save(&image_entry_at(&kept_image, 3)).unwrap();

        let trimmed = store.trim_to(1).unwrap();

        assert_eq!(trimmed.removed, 2);
        assert_eq!(trimmed.image_ids, vec![removed_image]);
        assert_eq!(
            contents(&store.load_recent(10).unwrap()),
            vec![format!("image:{kept_image}")]
        );
    }

    fn mode_of(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn saved_entries_load_newest_first() {
        let db = test_db();
        let mut store = open_at(&db.path).unwrap();

        store.save(&entry_at("first", 1)).unwrap();
        store.save(&entry_at("second", 2)).unwrap();

        assert_eq!(
            contents(&store.load_recent(10).unwrap()),
            vec!["second", "first"]
        );
    }

    #[test]
    fn saving_duplicate_moves_it_to_front_without_new_row() {
        let db = test_db();
        let mut store = open_at(&db.path).unwrap();
        store.save(&entry_at("a", 1)).unwrap();
        store.save(&entry_at("b", 2)).unwrap();

        store.save(&entry_at("a", 3)).unwrap();

        let loaded = store.load_recent(10).unwrap();
        assert_eq!(contents(&loaded), vec!["a", "b"]);
        assert_eq!(loaded[0].copied_at, UNIX_EPOCH + Duration::from_millis(3));
    }

    #[test]
    fn order_follows_save_order_even_with_identical_timestamps() {
        let db = test_db();
        let mut store = open_at(&db.path).unwrap();

        store.save(&entry_at("x", 5)).unwrap();
        store.save(&entry_at("y", 5)).unwrap();
        store.save(&entry_at("x", 5)).unwrap();

        assert_eq!(contents(&store.load_recent(10).unwrap()), vec!["x", "y"]);
    }

    #[test]
    fn load_recent_respects_limit() {
        let db = test_db();
        let mut store = open_at(&db.path).unwrap();
        for (index, content) in ["a", "b", "c"].iter().enumerate() {
            store.save(&entry_at(content, index as u64)).unwrap();
        }

        assert_eq!(contents(&store.load_recent(2).unwrap()), vec!["c", "b"]);
    }

    #[test]
    fn trim_to_keeps_most_recent_and_reports_removed_count() {
        let db = test_db();
        let mut store = open_at(&db.path).unwrap();
        for (index, content) in ["a", "b", "c", "d"].iter().enumerate() {
            store.save(&entry_at(content, index as u64)).unwrap();
        }

        assert_eq!(store.trim_to(2).unwrap().removed, 2);

        assert_eq!(contents(&store.load_recent(10).unwrap()), vec!["d", "c"]);
        assert_eq!(store.trim_to(2).unwrap().removed, 0);
    }

    #[test]
    fn entries_survive_reopening_the_database() {
        let db = test_db();
        {
            let mut store = open_at(&db.path).unwrap();
            store.save(&entry_at("persisted", 7)).unwrap();
        }

        let reopened = open_at(&db.path).unwrap();

        assert_eq!(
            reopened.load_recent(10).unwrap(),
            vec![entry_at("persisted", 7)]
        );
    }

    #[test]
    fn unicode_and_multiline_content_round_trips_exactly() {
        let db = test_db();
        let mut store = open_at(&db.path).unwrap();
        let content = "ñandú 🦀\nline two\t\"quoted\"";

        store.save(&entry_at(content, 1)).unwrap();

        assert_eq!(store.load_recent(1).unwrap()[0].content, content.into());
    }

    #[test]
    fn new_database_is_private_to_the_user() {
        let db = test_db();

        open_at(&db.path).unwrap();

        assert_eq!(mode_of(&db.path), 0o600);
        assert_eq!(mode_of(db.path.parent().unwrap()), 0o700);
    }

    #[test]
    fn existing_database_with_loose_permissions_is_tightened() {
        let db = test_db();
        open_at(&db.path).unwrap();
        fs::set_permissions(&db.path, fs::Permissions::from_mode(0o644)).unwrap();

        open_at(&db.path).unwrap();

        assert_eq!(mode_of(&db.path), 0o600);
    }

    #[test]
    fn symlink_at_database_path_is_refused_and_target_untouched() {
        let db = test_db();
        let parent = db.path.parent().unwrap();
        fs::create_dir_all(parent).unwrap();
        let victim = parent.join("victim.txt");
        fs::write(&victim, "do not touch").unwrap();
        fs::set_permissions(&victim, fs::Permissions::from_mode(0o644)).unwrap();
        std::os::unix::fs::symlink(&victim, &db.path).unwrap();

        assert!(open_at(&db.path).is_err());

        assert_eq!(fs::read_to_string(&victim).unwrap(), "do not touch");
        assert_eq!(mode_of(&victim), 0o644);
    }

    #[test]
    fn symlinked_database_directory_is_refused() {
        let db = test_db();
        let parent = db.path.parent().unwrap();
        let real_dir = parent.with_file_name("elsewhere");
        fs::create_dir_all(&real_dir).unwrap();
        fs::set_permissions(&real_dir, fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(&real_dir, parent).unwrap();

        let open_error = open_at(&db.path).err().unwrap();

        assert!(matches!(open_error, StoreError::SymlinkRefused { .. }));
        assert_eq!(mode_of(&real_dir), 0o755);
        assert!(!real_dir.join("history.db").exists());
    }

    #[test]
    fn concurrent_first_opens_create_schema_once() {
        for _attempt in 0..20 {
            let db = test_db();
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));

            let openers: Vec<_> = (0..4)
                .map(|_| {
                    let path = db.path.clone();
                    let barrier = barrier.clone();
                    std::thread::spawn(move || {
                        barrier.wait();
                        open_at(&path).map(|_| ())
                    })
                })
                .collect();

            for opener in openers {
                let open_result = opener.join().unwrap();
                assert!(
                    open_result.is_ok(),
                    "concurrent open failed: {open_result:?}"
                );
            }
        }
    }

    #[test]
    fn new_database_records_current_schema_version() {
        let db = test_db();
        open_at(&db.path).unwrap();

        let raw = Connection::open(&db.path).unwrap();
        let version: i64 = raw
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();

        assert_eq!(version, SCHEMA_VERSION);
    }

    #[test]
    fn database_from_newer_version_is_rejected() {
        let db = test_db();
        open_at(&db.path).unwrap();
        Connection::open(&db.path)
            .unwrap()
            .pragma_update(None, "user_version", 99)
            .unwrap();

        let open_error = open_at(&db.path).err().unwrap();

        assert!(matches!(
            open_error,
            StoreError::UnsupportedSchema { found: 99, .. }
        ));
    }

    #[test]
    fn trimmed_content_does_not_remain_in_the_file() {
        let db = test_db();
        let secret = "SECRET-MARKER-7f3a9c";
        {
            let mut store = open_at(&db.path).unwrap();
            store.save(&entry_at(secret, 1)).unwrap();
            store.save(&entry_at("harmless", 2)).unwrap();
            store.trim_to(1).unwrap();
        }

        let file_bytes = fs::read(&db.path).unwrap();

        let leaked = file_bytes
            .windows(secret.len())
            .any(|window| window == secret.as_bytes());
        assert!(
            !leaked,
            "trimmed content is still readable in the database file"
        );
    }

    #[test]
    fn delete_removes_only_the_matching_entry_and_leaves_no_trace_in_the_file() {
        let db = test_db();
        let secret = "SECRET-MARKER-delete-4b1e";
        {
            let mut store = open_at(&db.path).unwrap();
            store.save(&entry_at(secret, 1)).unwrap();
            store.save(&entry_at("harmless", 2)).unwrap();

            store.delete(&EntryContent::from(secret).hash()).unwrap();
            // Deleting something that is not stored is not an error.
            store.delete(&EntryContent::from("absent").hash()).unwrap();

            assert_eq!(contents(&store.load_recent(10).unwrap()), vec!["harmless"]);
        }

        let file_bytes = fs::read(&db.path).unwrap();
        let leaked = file_bytes
            .windows(secret.len())
            .any(|window| window == secret.as_bytes());
        assert!(
            !leaked,
            "deleted content is still readable in the database file"
        );
    }
}
