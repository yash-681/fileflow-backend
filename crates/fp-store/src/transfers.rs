//! Transfer history (Transfers & Inbox), both directions.

use fp_core::dto::{Page, PageRequest, TransferDirection, TransferState, TransferSummary};
use fp_core::{AppError, ErrorCode};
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

pub fn is_terminal(s: TransferState) -> bool {
    matches!(
        s,
        TransferState::Completed
            | TransferState::Failed
            | TransferState::Cancelled
            | TransferState::Declined
    )
}

const COLS: &str = "id, direction, device_id, device_name, title, state, file_count, total_bytes,
                    verified, started_at, finished_at, error_code, error_message";

fn from_row(r: &Row<'_>) -> rusqlite::Result<TransferSummary> {
    let code: Option<String> = r.get(11)?;
    let message: Option<String> = r.get(12)?;
    let error = code.and_then(|c| enum_parse::<ErrorCode>(&c)).map(|code| {
        AppError::new(
            code,
            message.unwrap_or_else(|| "The transfer didn't finish.".into()),
        )
    });
    Ok(TransferSummary {
        transfer_id: r.get(0)?,
        direction: enum_parse(&r.get::<_, String>(1)?).unwrap_or(TransferDirection::Sent),
        device_id: r.get(2)?,
        device_name: r.get(3)?,
        title: r.get(4)?,
        state: enum_parse(&r.get::<_, String>(5)?).unwrap_or(TransferState::Failed),
        file_count: r.get(6)?,
        total_bytes: r.get::<_, i64>(7)? as u64,
        verified: r.get(8)?,
        started_at: r.get(9)?,
        finished_at: r.get(10)?,
        error,
    })
}

impl Store {
    pub fn transfer_insert(&self, t: &TransferSummary) -> StoreResult<()> {
        self.conn().execute(
            "INSERT INTO transfers(id, direction, device_id, device_name, title, state, file_count,
               total_bytes, verified, started_at, finished_at, error_code, error_message)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                t.transfer_id,
                enum_str(&t.direction),
                t.device_id,
                t.device_name,
                t.title,
                enum_str(&t.state),
                t.file_count,
                t.total_bytes as i64,
                t.verified,
                t.started_at,
                t.finished_at,
                t.error.as_ref().map(|e| e.code.as_str()),
                t.error.as_ref().map(|e| e.message.clone()),
            ],
        )?;
        Ok(())
    }

    /// Move a transfer to a new state. Terminal states also set `finished_at`.
    pub fn transfer_set_state(
        &self,
        id: &str,
        state: TransferState,
        verified: bool,
        error: Option<&AppError>,
    ) -> StoreResult<()> {
        let finished = is_terminal(state).then(fp_core::time::now);
        self.conn().execute(
            "UPDATE transfers SET state = ?2, verified = ?3, finished_at = COALESCE(?4, finished_at),
               error_code = ?5, error_message = ?6 WHERE id = ?1",
            params![
                id,
                enum_str(&state),
                verified,
                finished,
                error.map(|e| e.code.as_str()),
                error.map(|e| e.message.clone()),
            ],
        )?;
        Ok(())
    }

    /// Remember what a sent transfer was built from (for Retry after restart).
    pub fn transfer_set_source(&self, id: &str, paths: &[std::path::PathBuf]) -> StoreResult<()> {
        let json = serde_json::to_string(
            &paths
                .iter()
                .map(|p| p.to_string_lossy())
                .collect::<Vec<_>>(),
        )
        .unwrap_or_else(|_| "[]".into());
        self.conn().execute(
            "UPDATE transfers SET source_paths = ?2 WHERE id = ?1",
            params![id, json],
        )?;
        Ok(())
    }

    pub fn transfer_source(&self, id: &str) -> StoreResult<Option<Vec<std::path::PathBuf>>> {
        let json: Option<String> = self
            .conn()
            .query_row(
                "SELECT source_paths FROM transfers WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        Ok(json
            .and_then(|j| serde_json::from_str::<Vec<String>>(&j).ok())
            .map(|v| v.into_iter().map(std::path::PathBuf::from).collect()))
    }

    pub fn transfer_get(&self, id: &str) -> StoreResult<Option<TransferSummary>> {
        Ok(self
            .conn()
            .query_row(
                &format!("SELECT {COLS} FROM transfers WHERE id = ?1"),
                params![id],
                from_row,
            )
            .optional()?)
    }

    /// Newest first.
    pub fn transfers_list(
        &self,
        page: &PageRequest,
    ) -> StoreResult<Result<Page<TransferSummary>, AppError>> {
        let offset = match parse_cursor(page.cursor.as_deref()) {
            Ok(o) => o,
            Err(e) => return Ok(Err(e)),
        };
        let limit = page.limit.unwrap_or(50).clamp(1, 500);
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {COLS} FROM transfers ORDER BY started_at DESC, rowid DESC LIMIT ?1 OFFSET ?2"
        ))?;
        let mut items = stmt
            .query_map(params![limit + 1, offset], from_row)?
            .collect::<Result<Vec<_>, _>>()?;
        let next_cursor = (items.len() > limit as usize).then(|| {
            items.truncate(limit as usize);
            format!("o{}", offset + limit)
        });
        Ok(Ok(Page { items, next_cursor }))
    }

    /// At startup: transfers that were running when the app quit can't
    /// resume (they restart from the beginning on retry), so mark them failed.
    pub fn transfers_reconcile_interrupted(&self) -> StoreResult<usize> {
        Ok(self.conn().execute(
            "UPDATE transfers SET state = 'failed', finished_at = ?1, error_code = 'E_PEER_DISCONNECTED',
               error_message = 'FilePorter was closed before the transfer finished.'
             WHERE state NOT IN ('completed', 'failed', 'cancelled', 'declined')",
            params![fp_core::time::now()],
        )?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(id: &str, at: &str) -> TransferSummary {
        TransferSummary {
            transfer_id: id.into(),
            direction: TransferDirection::Received,
            device_id: "d".into(),
            device_name: "Desk PC".into(),
            title: "notes.txt".into(),
            file_count: 1,
            total_bytes: 5_000_000_000,
            state: TransferState::AwaitingApproval,
            verified: false,
            started_at: at.into(),
            finished_at: None,
            error: None,
        }
    }

    #[test]
    fn insert_state_list_reconcile() {
        let s = Store::open_in_memory().unwrap();
        s.transfer_insert(&t("a", "2026-01-01T00:00:00Z")).unwrap();
        s.transfer_insert(&t("b", "2026-01-02T00:00:00Z")).unwrap();
        s.transfer_insert(&t("c", "2026-01-03T00:00:00Z")).unwrap();

        let err = AppError::new(ErrorCode::IntegrityFailed, "1 file was damaged.");
        s.transfer_set_state("a", TransferState::Failed, false, Some(&err))
            .unwrap();
        let a = s.transfer_get("a").unwrap().unwrap();
        assert_eq!(a.state, TransferState::Failed);
        assert_eq!(a.error.unwrap().message, "1 file was damaged.");
        assert!(a.finished_at.is_some());
        assert_eq!(a.total_bytes, 5_000_000_000);

        s.transfer_set_state("b", TransferState::Completed, true, None)
            .unwrap();
        assert!(s.transfer_get("b").unwrap().unwrap().verified);

        let p1 = s
            .transfers_list(&PageRequest {
                cursor: None,
                limit: Some(2),
            })
            .unwrap()
            .unwrap();
        assert_eq!(
            p1.items
                .iter()
                .map(|t| t.transfer_id.as_str())
                .collect::<Vec<_>>(),
            ["c", "b"]
        );
        let p2 = s
            .transfers_list(&PageRequest {
                cursor: p1.next_cursor,
                limit: Some(2),
            })
            .unwrap()
            .unwrap();
        assert_eq!(p2.items[0].transfer_id, "a");
        assert!(p2.next_cursor.is_none());

        assert_eq!(s.transfers_reconcile_interrupted().unwrap(), 1);
        let c = s.transfer_get("c").unwrap().unwrap();
        assert_eq!(c.state, TransferState::Failed);
        assert_eq!(c.error.unwrap().code, ErrorCode::PeerDisconnected);
    }
}
