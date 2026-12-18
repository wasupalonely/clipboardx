//! SQLite implementation of `HistoryStore`.
//!
//! Security notes:
//! - The database file is created with `0600` and its directory with `0700`, so other
//!   users on the machine cannot read what you copied.
//! - `secure_delete` overwrites removed entries with zeros, so trimmed clipboard
//!   content does not linger inside the file.
//! - Known limit: SQLite's rollback journal (`history.db-journal`) briefly holds old page
//!   images and is unlinked, not overwritten, so deleted text may survive in free disk
//!   blocks. Encrypting entries at rest (planned) makes that residue unreadable.

use std::fmt;
use std::fs;
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;
#[cfg(test)]
use std::time::UNIX_EPOCH;

use rusqlite::{Connection, TransactionBehavior, params};

use crate::domain::history::{
    ClipboardEntry, EntryContent, ImageInfo, from_unix_millis, to_unix_millis,
};
use crate::domain::recorder::{HistoryStore, Trimmed};

/// Bump when the schema changes, and add the matching step to `migrate`.
pub(crate) const SCHEMA_VERSION: i64 = 2;

/// Permissions for every file holding clipboard data (database, images).
pub(crate) const PRIVATE_FILE_MODE: u32 = 0o600;
const PRIVATE_DIR_MODE: u32 = 0o700;

const KIND_TEXT: &str = "text";
const KIND_IMAGE: &str = "image";
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub(crate) enum StoreError {
    Io { path: PathBuf, source: io::Error },
    Sqlite(rusqlite::Error),
    UnsupportedSchema { found: i64, supported: i64 },
    SymlinkRefused { path: PathBuf },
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
        }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Sqlite(source) => Some(source),
            Self::UnsupportedSchema { .. } | Self::SymlinkRefused { .. } => None,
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
}

impl SqliteStore {
    /// Opens (or creates) the database at `path` with private file permissions.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        prepare_private_file(path)?;

        let mut connection = Connection::open(path)?;
        connection.busy_timeout(BUSY_TIMEOUT)?;
        connection.pragma_update(None, "secure_delete", true)?;
        // Keep temporary tables and sorts in RAM instead of spilling clipboard data to /tmp.
        connection.pragma_update(None, "temp_store", "MEMORY")?;
        migrate(&mut connection)?;
        Ok(Self { connection })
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

fn migrate(connection: &mut Connection) -> Result<(), StoreError> {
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
    // Dropping an uncommitted transaction rolls it back, so a failed step leaves no half schema.
    transaction.commit()?;
    Ok(())
}

/// SQLite integers are signed 64-bit; counts beyond that saturate.
fn to_sql_limit(count: usize) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX)
}

/// Reads one `entries` row selected as (kind, content, copied_at_ms, width, height, png_bytes).
fn entry_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ClipboardEntry> {
    let kind: String = row.get(0)?;
    let content: String = row.get(1)?;
    let entry_content = match kind.as_str() {
        KIND_TEXT => EntryContent::Text(content),
        KIND_IMAGE => EntryContent::Image(ImageInfo {
            id: content,
            width: row.get(3)?,
            height: row.get(4)?,
            png_bytes: usize::try_from(row.get::<_, i64>(5)?).map_err(|conversion_error| {
                rusqlite::Error::FromSqlConversionFailure(
                    5,
                    rusqlite::types::Type::Integer,
                    Box::new(conversion_error),
                )
            })?,
        }),
        unknown_kind => {
            return Err(rusqlite::Error::FromSqlConversionFailure(
                0,
                rusqlite::types::Type::Text,
                format!("unknown entry kind {unknown_kind:?}").into(),
            ));
        }
    };
    Ok(ClipboardEntry {
        content: entry_content,
        copied_at: from_unix_millis(row.get(2)?),
        expires_at: None,
    })
}

impl HistoryStore for SqliteStore {
    type Error = StoreError;

    fn load_recent(&self, limit: usize) -> Result<Vec<ClipboardEntry>, StoreError> {
        let mut statement = self.connection.prepare(
            "SELECT kind, content, copied_at_ms, image_width, image_height, image_png_bytes
             FROM entries ORDER BY recency DESC LIMIT ?1",
        )?;
        let rows = statement.query_map([to_sql_limit(limit)], entry_from_row)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)
    }

    fn save(&mut self, entry: &ClipboardEntry) -> Result<(), StoreError> {
        let (kind, content, image) = match &entry.content {
            EntryContent::Text(text) => (KIND_TEXT, text.as_str(), None),
            EntryContent::Image(image) => (KIND_IMAGE, image.id.as_str(), Some(image)),
        };
        self.connection.execute(
            "INSERT INTO entries (content_hash, content, copied_at_ms, recency,
                                  kind, image_width, image_height, image_png_bytes)
             VALUES (?1, ?2, ?3, (SELECT COALESCE(MAX(recency), 0) + 1 FROM entries),
                     ?4, ?5, ?6, ?7)
             ON CONFLICT (content_hash) DO UPDATE SET
                 copied_at_ms = excluded.copied_at_ms,
                 recency      = excluded.recency",
            params![
                entry.content.hash(),
                content,
                to_unix_millis(entry.copied_at),
                kind,
                image.map(|image| image.width),
                image.map(|image| image.height),
                image.map(|image| to_sql_limit(image.png_bytes)),
            ],
        )?;
        Ok(())
    }

    fn trim_to(&mut self, max_entries: usize) -> Result<Trimmed, StoreError> {
        // One transaction so the reported image ids are exactly the rows deleted.
        let transaction = self.connection.transaction()?;
        let image_ids = {
            let mut statement = transaction.prepare(
                "SELECT content FROM entries
                 WHERE kind = 'image'
                   AND id NOT IN (SELECT id FROM entries ORDER BY recency DESC LIMIT ?1)",
            )?;
            let rows = statement.query_map([to_sql_limit(max_entries)], |row| row.get(0))?;
            rows.collect::<Result<Vec<String>, _>>()?
        };
        let removed = transaction.execute(
            "DELETE FROM entries
             WHERE id NOT IN (SELECT id FROM entries ORDER BY recency DESC LIMIT ?1)",
            [to_sql_limit(max_entries)],
        )?;
        transaction.commit()?;
        Ok(Trimmed { removed, image_ids })
    }

    fn delete(&mut self, content_hash: &[u8; 32]) -> Result<(), StoreError> {
        // `secure_delete` (set in `open`) zeroes the freed row, so the text does not linger.
        self.connection.execute(
            "DELETE FROM entries WHERE content_hash = ?1",
            [content_hash.as_slice()],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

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
    fn v1_database_is_migrated_to_v2_keeping_text_entries() {
        let db = test_db();
        create_v1_database(&db.path, &["old", "ñandú\nnew"]);

        let mut store = SqliteStore::open(&db.path).unwrap();

        assert_eq!(user_version(&db.path), 2);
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
    fn new_database_is_created_at_schema_version_2() {
        let db = test_db();

        SqliteStore::open(&db.path).unwrap();

        assert_eq!(user_version(&db.path), 2);
    }

    #[test]
    fn image_entries_round_trip_and_deduplicate() {
        let db = test_db();
        let image_id = "ab".repeat(32);
        let mut store = SqliteStore::open(&db.path).unwrap();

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
        let mut store = SqliteStore::open(&db.path).unwrap();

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
        let mut store = SqliteStore::open(&db.path).unwrap();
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
        let mut store = SqliteStore::open(&db.path).unwrap();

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
        let mut store = SqliteStore::open(&db.path).unwrap();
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
        let mut store = SqliteStore::open(&db.path).unwrap();

        store.save(&entry_at("x", 5)).unwrap();
        store.save(&entry_at("y", 5)).unwrap();
        store.save(&entry_at("x", 5)).unwrap();

        assert_eq!(contents(&store.load_recent(10).unwrap()), vec!["x", "y"]);
    }

    #[test]
    fn load_recent_respects_limit() {
        let db = test_db();
        let mut store = SqliteStore::open(&db.path).unwrap();
        for (index, content) in ["a", "b", "c"].iter().enumerate() {
            store.save(&entry_at(content, index as u64)).unwrap();
        }

        assert_eq!(contents(&store.load_recent(2).unwrap()), vec!["c", "b"]);
    }

    #[test]
    fn trim_to_keeps_most_recent_and_reports_removed_count() {
        let db = test_db();
        let mut store = SqliteStore::open(&db.path).unwrap();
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
            let mut store = SqliteStore::open(&db.path).unwrap();
            store.save(&entry_at("persisted", 7)).unwrap();
        }

        let reopened = SqliteStore::open(&db.path).unwrap();

        assert_eq!(
            reopened.load_recent(10).unwrap(),
            vec![entry_at("persisted", 7)]
        );
    }

    #[test]
    fn unicode_and_multiline_content_round_trips_exactly() {
        let db = test_db();
        let mut store = SqliteStore::open(&db.path).unwrap();
        let content = "ñandú 🦀\nline two\t\"quoted\"";

        store.save(&entry_at(content, 1)).unwrap();

        assert_eq!(store.load_recent(1).unwrap()[0].content, content.into());
    }

    #[test]
    fn new_database_is_private_to_the_user() {
        let db = test_db();

        SqliteStore::open(&db.path).unwrap();

        assert_eq!(mode_of(&db.path), 0o600);
        assert_eq!(mode_of(db.path.parent().unwrap()), 0o700);
    }

    #[test]
    fn existing_database_with_loose_permissions_is_tightened() {
        let db = test_db();
        SqliteStore::open(&db.path).unwrap();
        fs::set_permissions(&db.path, fs::Permissions::from_mode(0o644)).unwrap();

        SqliteStore::open(&db.path).unwrap();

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

        assert!(SqliteStore::open(&db.path).is_err());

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

        let open_error = SqliteStore::open(&db.path).err().unwrap();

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
                        SqliteStore::open(&path).map(|_| ())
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
        SqliteStore::open(&db.path).unwrap();

        let raw = Connection::open(&db.path).unwrap();
        let version: i64 = raw
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();

        assert_eq!(version, SCHEMA_VERSION);
    }

    #[test]
    fn database_from_newer_version_is_rejected() {
        let db = test_db();
        SqliteStore::open(&db.path).unwrap();
        Connection::open(&db.path)
            .unwrap()
            .pragma_update(None, "user_version", 99)
            .unwrap();

        let open_error = SqliteStore::open(&db.path).err().unwrap();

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
            let mut store = SqliteStore::open(&db.path).unwrap();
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
            let mut store = SqliteStore::open(&db.path).unwrap();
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
