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
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, TransactionBehavior, params};

use crate::history::ClipboardEntry;
use crate::recorder::HistoryStore;

/// Bump when the schema changes, and add the matching step to `migrate`.
pub const SCHEMA_VERSION: i64 = 1;

const DB_FILE_MODE: u32 = 0o600;
const DB_DIR_MODE: u32 = 0o700;
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub enum StoreError {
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

pub struct SqliteStore {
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
        fs::create_dir_all(parent_dir).map_err(io_error)?;
        refuse_symlink(parent_dir)?;
        fs::set_permissions(parent_dir, fs::Permissions::from_mode(DB_DIR_MODE))
            .map_err(io_error)?;
    }

    let db_file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(DB_FILE_MODE)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(io_error)?;
    // `mode` only applies when the file is new; tighten files created by older versions too.
    // Changing permissions through the open handle avoids racing a path swap.
    db_file
        .set_permissions(fs::Permissions::from_mode(DB_FILE_MODE))
        .map_err(io_error)
}

fn refuse_symlink(path: &Path) -> Result<(), StoreError> {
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
    // Dropping an uncommitted transaction rolls it back, so a failed step leaves no half schema.
    transaction.commit()?;
    Ok(())
}

fn content_hash(content: &str) -> [u8; 32] {
    *blake3::hash(content.as_bytes()).as_bytes()
}

fn to_unix_millis(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .map(|since_epoch| i64::try_from(since_epoch.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn from_unix_millis(millis: i64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(u64::try_from(millis).unwrap_or(0))
}

fn to_sql_limit(count: usize) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX)
}

impl HistoryStore for SqliteStore {
    type Error = StoreError;

    fn load_recent(&self, limit: usize) -> Result<Vec<ClipboardEntry>, StoreError> {
        let mut statement = self
            .connection
            .prepare("SELECT content, copied_at_ms FROM entries ORDER BY recency DESC LIMIT ?1")?;
        let rows = statement.query_map([to_sql_limit(limit)], |row| {
            Ok(ClipboardEntry {
                content: row.get(0)?,
                copied_at: from_unix_millis(row.get(1)?),
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)
    }

    fn save(&mut self, entry: &ClipboardEntry) -> Result<(), StoreError> {
        self.connection.execute(
            "INSERT INTO entries (content_hash, content, copied_at_ms, recency)
             VALUES (?1, ?2, ?3, (SELECT COALESCE(MAX(recency), 0) + 1 FROM entries))
             ON CONFLICT (content_hash) DO UPDATE SET
                 copied_at_ms = excluded.copied_at_ms,
                 recency      = excluded.recency",
            params![
                content_hash(&entry.content),
                entry.content,
                to_unix_millis(entry.copied_at)
            ],
        )?;
        Ok(())
    }

    fn trim_to(&mut self, max_entries: usize) -> Result<usize, StoreError> {
        let removed = self.connection.execute(
            "DELETE FROM entries
             WHERE id NOT IN (SELECT id FROM entries ORDER BY recency DESC LIMIT ?1)",
            [to_sql_limit(max_entries)],
        )?;
        Ok(removed)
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
            content: content.to_owned(),
            copied_at: UNIX_EPOCH + Duration::from_millis(millis),
        }
    }

    fn contents(entries: &[ClipboardEntry]) -> Vec<&str> {
        entries.iter().map(|entry| entry.content.as_str()).collect()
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

        assert_eq!(store.trim_to(2).unwrap(), 2);

        assert_eq!(contents(&store.load_recent(10).unwrap()), vec!["d", "c"]);
        assert_eq!(store.trim_to(2).unwrap(), 0);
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

        assert_eq!(store.load_recent(1).unwrap()[0].content, content);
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
}
