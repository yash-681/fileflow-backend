//! Local SQLite database for FilePorter.
//!
//! One file in the app data directory. Migrations are embedded SQL scripts
//! applied in order and tracked with `PRAGMA user_version`. Access is
//! synchronous; callers in async code should use `spawn_blocking`.

pub mod devices;
pub mod files;
pub mod folders;
mod migrations;
pub mod ops;
pub mod rules;
pub mod scans;
pub mod settings;
pub mod transfers;

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use fp_core::AppError;
use rusqlite::Connection;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("stored JSON is invalid: {0}")]
    Json(#[from] serde_json::Error),
    #[error("database schema version {found} is newer than this app supports ({supported})")]
    TooNew { found: i64, supported: i64 },
}

impl From<StoreError> for AppError {
    fn from(e: StoreError) -> Self {
        tracing::error!(error = %e, "store error");
        AppError::internal("FilePorter couldn't read or update its local database.")
    }
}

pub type StoreResult<T> = Result<T, StoreError>;

/// Handle to the database. Cheap to share behind an `Arc`.
/// Largest WAL file kept between checkpoints.
const JOURNAL_LIMIT: i64 = 8 * 1024 * 1024;

pub struct Store {
    conn: Mutex<Connection>,
    path: Option<PathBuf>,
}

impl Store {
    /// Open (creating if needed) the database at `path` and migrate it.
    pub fn open(path: &Path) -> StoreResult<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let conn = Connection::open(path)?;
        Self::init(conn, Some(path.to_path_buf()))
    }

    /// In-memory database, for tests.
    pub fn open_in_memory() -> StoreResult<Self> {
        Self::init(Connection::open_in_memory()?, None)
    }

    fn init(mut conn: Connection, path: Option<PathBuf>) -> StoreResult<Self> {
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let mut convert = false;
        if path.is_some() {
            // Give space back as scans are replaced (a new database picks this
            // up before its first table; an older one is converted below).
            let auto_vacuum: i64 = conn.query_row("PRAGMA auto_vacuum", [], |r| r.get(0))?;
            if auto_vacuum != 2 {
                conn.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
                let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
                convert = version > 0;
            }
            // WAL keeps readers unblocked while the executor writes journal rows.
            conn.pragma_update(None, "journal_mode", "WAL")?;
            conn.pragma_update(None, "synchronous", "NORMAL")?;
            // Truncate the WAL file after checkpoints instead of keeping its
            // largest size forever.
            conn.pragma_update(None, "journal_size_limit", JOURNAL_LIMIT)?;
            conn.pragma_update(None, "temp_store", "MEMORY")?;
        }
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        migrations::run(&mut conn)?;
        if convert {
            // One-off rewrite of a database created before auto-vacuum.
            // The rebuilt copy goes to a temporary file, not memory: with
            // temp_store=MEMORY a 200 MB database peaked the app at ~230 MB.
            conn.execute_batch("PRAGMA temp_store = FILE; VACUUM; PRAGMA temp_store = MEMORY;")?;
            tracing::info!("database compacted and switched to incremental auto-vacuum");
        }
        let store = Self {
            conn: Mutex::new(conn),
            path,
        };
        store.compact();
        Ok(store)
    }

    /// Return free pages to the OS and shrink the WAL. Cheap; called after
    /// large deletes (a scan replacing the previous one, an aborted scan).
    pub fn compact(&self) {
        if self.path.is_none() {
            return;
        }
        let conn = self.conn();
        // incremental_vacuum frees pages as it is stepped: run it to the end.
        let res = conn
            .prepare("PRAGMA incremental_vacuum")
            .and_then(|mut st| {
                let mut rows = st.query([])?;
                while rows.next()?.is_some() {}
                Ok(())
            })
            .and_then(|_| conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(())));
        if let Err(e) = res {
            tracing::debug!(error = %e, "compact skipped");
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn schema_version(&self) -> StoreResult<i64> {
        Ok(self
            .conn()
            .query_row("PRAGMA user_version", [], |r| r.get(0))?)
    }

    /// Lock the connection. Keep the guard short-lived.
    pub(crate) fn conn(&self) -> MutexGuard<'_, Connection> {
        // A poisoned lock means a panic mid-query; the connection itself is
        // still valid (SQLite rolls back the open transaction).
        self.conn.lock().unwrap_or_else(|p| p.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_and_migrates_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("fileporter.db");
        let store = Store::open(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), migrations::LATEST);

        // Reopening is a no-op migration.
        drop(store);
        let again = Store::open(&path).unwrap();
        assert_eq!(again.schema_version().unwrap(), migrations::LATEST);
    }

    #[test]
    fn creates_all_tables() {
        let store = Store::open_in_memory().unwrap();
        let conn = store.conn();
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
            .unwrap();
        let names: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        for t in [
            "devices",
            "files",
            "granted_folders",
            "journal",
            "operations",
            "plans",
            "rules",
            "scans",
            "settings",
            "transfer_items",
            "transfers",
        ] {
            assert!(names.iter().any(|n| n == t), "missing table {t}");
        }
    }
}
