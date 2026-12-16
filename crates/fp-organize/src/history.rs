//! History rows and operation detail, built from operations + journal.

use std::path::Path;

use fp_core::dto::{
    HistoryListRequest, OperationDetail, OperationDetailRequest, OperationItem, OperationSummary,
    Page,
};
use fp_core::{AppError, ErrorCode};
use fp_store::ops::OperationRecord;
use fp_store::Store;

fn file_name(p: &str) -> String {
    Path::new(p)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.to_string())
}

/// Above this many changed files, History rows answer "can this be undone?"
/// from the journal alone instead of checking every file on disk (that took
/// seconds per row for big operations). Undo always runs the full check.
const QUICK_UNDO_ROWS: u32 = 500;

fn summarize(
    store: &Store,
    op: OperationRecord,
    verify_files: bool,
) -> Result<OperationSummary, AppError> {
    let c = store.journal_counts(&op.id)?;
    let (undoable, reason) = if verify_files || c.done_rows <= QUICK_UNDO_ROWS {
        match crate::undo::check(store, &op.id) {
            Ok(_) => (true, None),
            Err(e) => (false, Some(e.message)),
        }
    } else {
        match crate::undo::precheck(&op) {
            Ok(()) => (true, None),
            Err(e) => (false, Some(e.message)),
        }
    };
    Ok(OperationSummary {
        operation_id: op.id,
        kind: op.kind,
        title: op.title,
        status: op.status,
        item_count: c.items,
        succeeded: c.succeeded,
        failed: c.failed,
        skipped: c.skipped,
        started_at: op.started_at,
        finished_at: op.finished_at,
        undoable,
        undo_unavailable_reason: reason,
        detail: op.detail,
    })
}

pub fn list(store: &Store, req: &HistoryListRequest) -> Result<Page<OperationSummary>, AppError> {
    let (ops, next_cursor) = store.operations_list(&req.page)??;
    let mut items = Vec::with_capacity(ops.len());
    for op in ops {
        items.push(summarize(store, op, false)?);
    }
    Ok(Page { items, next_cursor })
}

const DETAIL_PAGE: u32 = 100;
const DETAIL_PAGE_MAX: u32 = 500;

/// An operation's summary and one page of its files. The first page runs the
/// full undo check; later pages reuse the quick one.
pub fn detail(store: &Store, req: &OperationDetailRequest) -> Result<OperationDetail, AppError> {
    let op = store
        .operation_get(&req.id)?
        .ok_or_else(|| AppError::not_found("That operation isn't in History any more."))?;
    let offset = fp_store::files::parse_cursor(req.page.cursor.as_deref())?;
    let limit = req
        .page
        .limit
        .unwrap_or(DETAIL_PAGE)
        .clamp(1, DETAIL_PAGE_MAX);
    let rows = store.journal_page(&op.id, offset, limit + 1)?;
    let more = rows.len() > limit as usize;
    let items = rows
        .iter()
        .take(limit as usize)
        .map(|r| OperationItem {
            action: r.action,
            name: file_name(&r.src),
            from: r.src.clone(),
            to: r.dst.clone(),
            outcome: r.status,
            error: r.error_code.as_deref().map(error_for),
        })
        .collect();
    Ok(OperationDetail {
        summary: summarize(store, op, offset == 0)?,
        items,
        next_cursor: more.then(|| format!("o{}", offset + limit)),
    })
}

fn error_for(code: &str) -> AppError {
    let code: ErrorCode = serde_json::from_value(serde_json::Value::String(code.to_string()))
        .unwrap_or(ErrorCode::Internal);
    let msg = match code {
        ErrorCode::PermissionDenied => "FilePorter wasn't allowed to change this file.",
        ErrorCode::FileInUse => "The file was in use or couldn't be moved to the Trash.",
        ErrorCode::NotFound => "The file wasn't there any more.",
        ErrorCode::DiskFull => "There wasn't enough space.",
        ErrorCode::Cancelled => "FilePorter closed before this file was finished.",
        _ => "This file couldn't be changed.",
    };
    AppError::new(code, msg)
}
