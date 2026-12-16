//! Scan records. Only the latest completed scan of each folder keeps its file
//! rows; older ones are deleted when a new scan completes.

use fp_core::dto::ScanSummary;
use rusqlite::{params, OptionalExtension};

use crate::folders::FolderRecord;
use crate::{Store, StoreResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanStatus {
    Running,
    Completed,
    Cancelled,
    Failed,
}

impl ScanStatus {
    fn as_str(self) -> &'static str {
        match self {
            ScanStatus::Running => "running",
            ScanStatus::Completed => "completed",
            ScanStatus::Cancelled => "cancelled",
            ScanStatus::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanCounts {
    pub files: u32,
    pub folders: u32,
    pub bytes: u64,
    pub skipped: u32,
}

/// A scan joined with its folder, for commands that need the root path.
#[derive(Debug, Clone)]
pub struct ScanRecord {
    pub id: String,
    pub status: String,
    pub folder: FolderRecord,
}

impl Store {
    pub fn scan_create(
        &self,
        scan_id: &str,
        operation_id: &str,
        folder_id: &str,
        include_hidden: bool,
    ) -> StoreResult<()> {
        self.conn().execute(
            "INSERT INTO scans(id, folder_id, operation_id, include_hidden, started_at, status)
             VALUES (?1, ?2, ?3, ?4, ?5, 'running')",
            params![
                scan_id,
                folder_id,
                operation_id,
                include_hidden,
                fp_core::time::now()
            ],
        )?;
        Ok(())
    }

    /// Mark a scan completed and drop file rows of the folder's older scans.
    pub fn scan_complete(&self, scan_id: &str, counts: ScanCounts) -> StoreResult<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE scans SET status = 'completed', finished_at = ?2, files_scanned = ?3,
                    folders_scanned = ?4, total_bytes = ?5, skipped_entries = ?6
             WHERE id = ?1",
            params![
                scan_id,
                fp_core::time::now(),
                counts.files,
                counts.folders,
                counts.bytes as i64,
                counts.skipped
            ],
        )?;
        // Incremental hashing: a file at the same path with the same size and
        // modified time as in the previous scan keeps its content hash, so
        // the next duplicate check doesn't read it again. (The check still
        // confirms size and modified time on disk before trusting it.)
        tx.execute(
            "UPDATE files AS n SET content_hash = o.content_hash, hashed_at = o.hashed_at,
                    partial_hash = o.partial_hash
             FROM (SELECT f.rel_path, f.size_bytes, f.modified_at, f.content_hash, f.hashed_at, f.partial_hash
                   FROM files f JOIN scans s ON s.id = f.scan_id
                   WHERE s.folder_id = (SELECT folder_id FROM scans WHERE id = ?1) AND s.id <> ?1
                     AND (f.content_hash IS NOT NULL OR f.partial_hash IS NOT NULL)
                     AND f.removed_at IS NULL) AS o
             WHERE n.scan_id = ?1 AND n.rel_path = o.rel_path AND n.size_bytes = o.size_bytes
               AND n.modified_at = o.modified_at AND n.removed_at IS NULL",
            params![scan_id],
        )?;
        tx.execute(
            "DELETE FROM scans WHERE folder_id = (SELECT folder_id FROM scans WHERE id = ?1) AND id <> ?1",
            params![scan_id],
        )?;
        tx.commit()?;
        drop(conn);
        self.compact();
        Ok(())
    }

    /// Mark a scan cancelled or failed and delete its partial file rows.
    pub fn scan_abort(&self, scan_id: &str, status: ScanStatus) -> StoreResult<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM files WHERE scan_id = ?1", params![scan_id])?;
        tx.execute(
            "UPDATE scans SET status = ?2, finished_at = ?3 WHERE id = ?1",
            params![scan_id, status.as_str(), fp_core::time::now()],
        )?;
        tx.commit()?;
        drop(conn);
        self.compact();
        Ok(())
    }

    /// Operation ID of a scan of this folder that is still running, if any.
    pub fn scan_running_for(&self, folder_id: &str) -> StoreResult<Option<String>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT operation_id FROM scans WHERE folder_id = ?1 AND status = 'running' LIMIT 1",
                params![folder_id],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// At startup: scans left `running` by a crash become `failed`.
    pub fn scans_reconcile_interrupted(&self) -> StoreResult<usize> {
        let ids: Vec<String> = {
            let conn = self.conn();
            let mut stmt = conn.prepare("SELECT id FROM scans WHERE status = 'running'")?;
            let rows = stmt
                .query_map([], |r| r.get(0))?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };
        for id in &ids {
            self.scan_abort(id, ScanStatus::Failed)?;
        }
        Ok(ids.len())
    }

    /// A scan with its (active) folder. `None` if unknown or the folder was revoked.
    pub fn scan_get(&self, scan_id: &str) -> StoreResult<Option<ScanRecord>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT s.id, s.status, f.id, f.path, f.display_name, f.granted_at
                 FROM scans s JOIN granted_folders f ON f.id = s.folder_id
                 WHERE s.id = ?1 AND f.revoked_at IS NULL",
                params![scan_id],
                |r| {
                    Ok(ScanRecord {
                        id: r.get(0)?,
                        status: r.get(1)?,
                        folder: FolderRecord {
                            id: r.get(2)?,
                            path: r.get::<_, String>(3)?.into(),
                            display_name: r.get(4)?,
                            granted_at: r.get(5)?,
                        },
                    })
                },
            )
            .optional()?)
    }

    pub fn scan_summary(&self, scan_id: &str) -> StoreResult<Option<ScanSummary>> {
        self.summary_where("s.id = ?1", params![scan_id])
    }

    /// Most recent completed scan of any active folder (Overview screen).
    pub fn scan_latest(&self) -> StoreResult<Option<ScanSummary>> {
        self.summary_where("1 = 1", params![])
    }

    fn summary_where(
        &self,
        cond: &str,
        p: impl rusqlite::Params,
    ) -> StoreResult<Option<ScanSummary>> {
        Ok(self
            .conn()
            .query_row(
                &format!(
                    "SELECT s.id, s.folder_id, f.display_name, s.files_scanned, s.folders_scanned,
                            s.total_bytes, s.finished_at
                     FROM scans s JOIN granted_folders f ON f.id = s.folder_id
                     WHERE s.status = 'completed' AND f.revoked_at IS NULL AND {cond}
                     ORDER BY s.finished_at DESC, s.rowid DESC LIMIT 1"
                ),
                p,
                |r| {
                    Ok(ScanSummary {
                        scan_id: r.get(0)?,
                        folder_id: r.get(1)?,
                        folder_name: r.get(2)?,
                        files_scanned: r.get(3)?,
                        folders_scanned: r.get(4)?,
                        total_bytes: r.get::<_, i64>(5)? as u64,
                        finished_at: r.get(6)?,
                    })
                },
            )
            .optional()?)
    }
}
