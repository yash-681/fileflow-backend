//! Plans (what the user previewed), operations (what ran) and the journal
//! (every file change, written before it happens).

use fp_core::dto::{
    ActionKind, ItemOutcome, OperationKind, OperationStatus, PageRequest, PlanKind,
};
use rusqlite::{params, OptionalExtension, Row};

use crate::files::parse_cursor;
use crate::{Store, StoreResult};

fn enum_str<T: serde::Serialize>(v: &T) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn enum_parse<T: serde::de::DeserializeOwned>(s: &str) -> Option<T> {
    serde_json::from_value(serde_json::Value::String(s.to_owned())).ok()
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlanRecord {
    pub id: String,
    pub kind: PlanKind,
    pub created_at: String,
    pub expires_at: String,
    /// open | applied
    pub status: String,
    /// Opaque JSON owned by fp-organize.
    pub payload: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OperationRecord {
    pub id: String,
    pub plan_id: Option<String>,
    pub kind: OperationKind,
    pub title: String,
    pub status: OperationStatus,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub undo_of: Option<String>,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct JournalRow {
    pub seq: u32,
    pub action: ActionKind,
    pub src: String,
    pub dst: Option<String>,
    pub size: u64,
    /// mtime of the file after the change (for undo safety checks).
    pub mtime: Option<String>,
    pub status: ItemOutcome,
    pub error_code: Option<String>,
}

/// One page of operations and the cursor for the next.
pub type OpPage = (Vec<OperationRecord>, Option<String>);

const OP_COLS: &str = "id, plan_id, kind, title, status, started_at, finished_at, undo_of, detail";

fn op_from_row(r: &Row<'_>) -> rusqlite::Result<OperationRecord> {
    Ok(OperationRecord {
        id: r.get(0)?,
        plan_id: r.get(1)?,
        kind: enum_parse(&r.get::<_, String>(2)?).unwrap_or(OperationKind::Categorize),
        title: r.get(3)?,
        status: enum_parse(&r.get::<_, String>(4)?).unwrap_or(OperationStatus::Failed),
        started_at: r.get(5)?,
        finished_at: r.get(6)?,
        undo_of: r.get(7)?,
        detail: r.get(8)?,
    })
}

fn journal_from_row(r: &Row<'_>) -> rusqlite::Result<JournalRow> {
    Ok(JournalRow {
        seq: r.get(0)?,
        action: enum_parse(&r.get::<_, String>(1)?).unwrap_or(ActionKind::Move),
        src: r.get(2)?,
        dst: r.get(3)?,
        size: r.get::<_, i64>(4)? as u64,
        mtime: r.get(5)?,
        status: enum_parse(&r.get::<_, String>(6)?).unwrap_or(ItemOutcome::Failed),
        error_code: r.get(7)?,
    })
}

/// Per-operation counts (see `journal_counts`). Trash rows that belong to a
/// Replace aren't counted as items.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JournalCounts {
    pub items: u32,
    pub succeeded: u32,
    pub failed: u32,
    pub skipped: u32,
    /// Rows of any action still `done` (what an undo would reverse).
    pub done_rows: u32,
}

impl Store {
    // ---------------------------------------------------------------- plans

    pub fn plan_insert(&self, p: &PlanRecord) -> StoreResult<()> {
        self.conn().execute(
            "INSERT INTO plans(id, kind, created_at, expires_at, status, payload) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![p.id, enum_str(&p.kind), p.created_at, p.expires_at, p.status, p.payload],
        )?;
        Ok(())
    }

    pub fn plan_get(&self, id: &str) -> StoreResult<Option<PlanRecord>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT id, kind, created_at, expires_at, status, payload FROM plans WHERE id = ?1",
                params![id],
                |r| {
                    Ok(PlanRecord {
                        id: r.get(0)?,
                        kind: enum_parse(&r.get::<_, String>(1)?).unwrap_or(PlanKind::Categorize),
                        created_at: r.get(2)?,
                        expires_at: r.get(3)?,
                        status: r.get(4)?,
                        payload: r.get(5)?,
                    })
                },
            )
            .optional()?)
    }

    /// Mark a plan applied. Returns false if it wasn't open (already applied
    /// by a double click, say), so it can't run twice.
    pub fn plan_take(&self, id: &str) -> StoreResult<bool> {
        Ok(self.conn().execute(
            "UPDATE plans SET status = 'applied' WHERE id = ?1 AND status = 'open'",
            params![id],
        )? == 1)
    }

    /// Drop expired, unapplied plans.
    pub fn plans_prune(&self, now: &str) -> StoreResult<usize> {
        Ok(self.conn().execute(
            "DELETE FROM plans WHERE status = 'open' AND expires_at < ?1
               AND id NOT IN (SELECT plan_id FROM operations WHERE plan_id IS NOT NULL)",
            params![now],
        )?)
    }

    // ----------------------------------------------------------- operations

    pub fn operation_insert(&self, o: &OperationRecord) -> StoreResult<()> {
        self.conn().execute(
            &format!(
                "INSERT INTO operations({OP_COLS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)"
            ),
            params![
                o.id,
                o.plan_id,
                enum_str(&o.kind),
                o.title,
                enum_str(&o.status),
                o.started_at,
                o.finished_at,
                o.undo_of,
                o.detail
            ],
        )?;
        Ok(())
    }

    pub fn operation_finish(
        &self,
        id: &str,
        status: OperationStatus,
        detail: &str,
    ) -> StoreResult<()> {
        self.conn().execute(
            "UPDATE operations SET status = ?2, detail = ?3, finished_at = ?4 WHERE id = ?1",
            params![id, enum_str(&status), detail, fp_core::time::now()],
        )?;
        Ok(())
    }

    /// Set status only (e.g. `undone` after a successful undo).
    pub fn operation_set_status(&self, id: &str, status: OperationStatus) -> StoreResult<()> {
        self.conn().execute(
            "UPDATE operations SET status = ?2 WHERE id = ?1",
            params![id, enum_str(&status)],
        )?;
        Ok(())
    }

    pub fn operation_get(&self, id: &str) -> StoreResult<Option<OperationRecord>> {
        Ok(self
            .conn()
            .query_row(
                &format!("SELECT {OP_COLS} FROM operations WHERE id = ?1"),
                params![id],
                op_from_row,
            )
            .optional()?)
    }

    /// File-changing operations, newest first (scans aren't listed).
    pub fn operations_list(
        &self,
        page: &PageRequest,
    ) -> StoreResult<Result<OpPage, fp_core::AppError>> {
        let offset = match parse_cursor(page.cursor.as_deref()) {
            Ok(o) => o,
            Err(e) => return Ok(Err(e)),
        };
        let limit = page.limit.unwrap_or(50).clamp(1, 500);
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {OP_COLS} FROM operations WHERE kind != 'scan'
             ORDER BY started_at DESC, rowid DESC LIMIT ?1 OFFSET ?2"
        ))?;
        let mut items = stmt
            .query_map(params![limit + 1, offset], op_from_row)?
            .collect::<Result<Vec<_>, _>>()?;
        let next_cursor = (items.len() > limit as usize).then(|| {
            items.truncate(limit as usize);
            format!("o{}", offset + limit)
        });
        Ok(Ok((items, next_cursor)))
    }

    // -------------------------------------------------------------- journal

    /// Record a change before making it (status `pending`).
    pub fn journal_begin(&self, op: &str, row: &JournalRow) -> StoreResult<()> {
        self.conn().execute(
            "INSERT INTO journal(operation_id, seq, action, src_path, dst_path, size_bytes, mtime, status, error_code)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                op,
                row.seq,
                enum_str(&row.action),
                row.src,
                row.dst,
                row.size as i64,
                row.mtime,
                enum_str(&row.status),
                row.error_code
            ],
        )?;
        Ok(())
    }

    /// Record the outcome (and the final destination, which may differ from
    /// the planned one after a Keep both rename).
    pub fn journal_end(
        &self,
        op: &str,
        seq: u32,
        status: ItemOutcome,
        dst: Option<&str>,
        mtime: Option<&str>,
        error_code: Option<&str>,
    ) -> StoreResult<()> {
        self.conn().execute(
            "UPDATE journal SET status = ?3, dst_path = COALESCE(?4, dst_path),
               mtime = COALESCE(?5, mtime), error_code = ?6
             WHERE operation_id = ?1 AND seq = ?2",
            params![op, seq, enum_str(&status), dst, mtime, error_code],
        )?;
        Ok(())
    }

    pub fn journal_rows(&self, op: &str) -> StoreResult<Vec<JournalRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT seq, action, src_path, dst_path, size_bytes, mtime, status, error_code
             FROM journal WHERE operation_id = ?1 ORDER BY seq",
        )?;
        let rows = stmt
            .query_map(params![op], journal_from_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// One page of an operation's journal, in order.
    pub fn journal_page(&self, op: &str, offset: u32, limit: u32) -> StoreResult<Vec<JournalRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT seq, action, src_path, dst_path, size_bytes, mtime, status, error_code
             FROM journal WHERE operation_id = ?1 ORDER BY seq LIMIT ?2 OFFSET ?3",
        )?;
        let rows = stmt
            .query_map(params![op, limit, offset], journal_from_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Counts for an operation's summary, without loading its rows.
    pub fn journal_counts(&self, op: &str) -> StoreResult<JournalCounts> {
        Ok(self.conn().query_row(
            "SELECT
                COALESCE(SUM(action <> 'trash'), 0),
                COALESCE(SUM(action <> 'trash' AND status IN ('done', 'undone')), 0),
                COALESCE(SUM(action <> 'trash' AND status = 'failed'), 0),
                COALESCE(SUM(action <> 'trash' AND status = 'skipped'), 0),
                COALESCE(SUM(status = 'done'), 0)
             FROM journal WHERE operation_id = ?1",
            params![op],
            |r| {
                Ok(JournalCounts {
                    items: r.get(0)?,
                    succeeded: r.get(1)?,
                    failed: r.get(2)?,
                    skipped: r.get(3)?,
                    done_rows: r.get(4)?,
                })
            },
        )?)
    }

    /// Operations left `running` by a crash or forced quit, with their
    /// journal rows still `pending`.
    pub fn operations_interrupted(&self) -> StoreResult<Vec<OperationRecord>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {OP_COLS} FROM operations WHERE status = 'running' AND kind != 'scan'"
        ))?;
        let rows = stmt
            .query_map([], op_from_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn op(id: &str, at: &str) -> OperationRecord {
        OperationRecord {
            id: id.into(),
            plan_id: None,
            kind: OperationKind::Categorize,
            title: "Organize".into(),
            status: OperationStatus::Running,
            started_at: at.into(),
            finished_at: None,
            undo_of: None,
            detail: String::new(),
        }
    }

    #[test]
    fn plans_ops_and_journal_round_trip() {
        let s = Store::open_in_memory().unwrap();
        let plan = PlanRecord {
            id: "plan-1".into(),
            kind: PlanKind::Categorize,
            created_at: "2026-01-01T00:00:00Z".into(),
            expires_at: "2026-01-01T00:30:00Z".into(),
            status: "open".into(),
            payload: "{}".into(),
        };
        s.plan_insert(&plan).unwrap();
        assert!(s.plan_take("plan-1").unwrap());
        assert!(!s.plan_take("plan-1").unwrap(), "a plan applies once");

        s.operation_insert(&op("op-a", "2026-01-01T00:00:00Z"))
            .unwrap();
        s.operation_insert(&op("op-b", "2026-01-01T00:00:00Z"))
            .unwrap();
        let row = JournalRow {
            seq: 0,
            action: ActionKind::Move,
            src: "/a/x".into(),
            dst: Some("/a/Documents/x".into()),
            size: 5,
            mtime: None,
            status: ItemOutcome::Pending,
            error_code: None,
        };
        s.journal_begin("op-a", &row).unwrap();
        assert_eq!(s.operations_interrupted().unwrap().len(), 2);
        s.journal_end(
            "op-a",
            0,
            ItemOutcome::Done,
            Some("/a/Documents/x (2)"),
            Some("t"),
            None,
        )
        .unwrap();
        let rows = s.journal_rows("op-a").unwrap();
        assert_eq!(rows[0].status, ItemOutcome::Done);
        assert_eq!(rows[0].dst.as_deref(), Some("/a/Documents/x (2)"));

        s.operation_finish("op-a", OperationStatus::Completed, "1 moved.")
            .unwrap();
        let list = s.operations_list(&PageRequest::default()).unwrap().unwrap();
        assert_eq!(list.0[0].id, "op-b", "same second: newest insert first");
        assert_eq!(s.operation_get("op-a").unwrap().unwrap().detail, "1 moved.");
    }
}
