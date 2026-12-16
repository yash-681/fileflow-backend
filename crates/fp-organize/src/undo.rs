//! Undo: reverse an operation, only if every file is still exactly where the
//! operation left it. Undo is itself an operation with its own journal.
//!
//! - moves and renames are moved back;
//! - copies are moved to the Trash;
//! - files sent to the Trash are put back when the OS told us where they
//!   went (macOS). Otherwise the user restores them from the Trash.

use std::path::{Path, PathBuf};

use fp_core::dto::{ActionKind, ConflictPolicy, ItemOutcome, OperationKind, OperationStatus};
use fp_core::events::{self as ev, emit, OpCompleted, OpPhase, OpProgress};
use fp_core::{time, AppError, ErrorCode};
use fp_store::ops::{JournalRow, OperationRecord};
use fp_store::Store;
use tokio_util::sync::CancellationToken;

use crate::apply::{
    finished, journaled_change, journaled_trash, mtime_of, sync_records, Change, Counts, Env, Step,
};
use crate::plan::{category_folder, StoredPlan, ALL_KINDS};

/// Folder duplicates are moved to with "Move to review folder".
pub const REVIEW_FOLDER: &str = "FilePorter Review";

/// What undo would reverse, or why it can't.
#[derive(Debug)]
pub struct UndoCheck {
    pub op: OperationRecord,
    /// Moves, renames and copies, in journal order.
    pub changes: Vec<JournalRow>,
    /// Files sent to the Trash whose location is known.
    pub restores: Vec<JournalRow>,
    /// Files sent to the Trash that must be restored by hand.
    pub unrestorable: u32,
}

fn unchanged(p: &Path, size: u64, mtime: &Option<String>) -> bool {
    std::fs::symlink_metadata(p)
        .ok()
        .filter(|m| m.is_file())
        .is_some_and(|m| m.len() == size && (mtime.is_none() || mtime_of(p) == *mtime))
}

fn plural(n: u32, one: &str, many: &str) -> String {
    format!(
        "{n} file{} {}",
        if n == 1 { "" } else { "s" },
        if n == 1 { one } else { many }
    )
}

/// The checks that need no journal rows or disk access.
pub(crate) fn precheck(op: &OperationRecord) -> Result<(), AppError> {
    let unavailable = |msg: &str| Err(AppError::new(ErrorCode::UndoUnavailable, msg));
    match op.status {
        OperationStatus::Running => return unavailable("This operation is still running."),
        OperationStatus::Undone => return unavailable("This was already undone."),
        _ => {}
    }
    match op.kind {
        OperationKind::Undo => {
            unavailable("An undo can't be undone. Run the original change again instead.")
        }
        OperationKind::Scan => unavailable("Scans don't change files."),
        _ => Ok(()),
    }
}

pub fn check(store: &Store, op_id: &str) -> Result<UndoCheck, AppError> {
    let op = store
        .operation_get(op_id)?
        .ok_or_else(|| AppError::not_found("That operation isn't in History any more."))?;
    let unavailable = |msg: String| AppError::new(ErrorCode::UndoUnavailable, msg);
    precheck(&op)?;
    let done: Vec<JournalRow> = store
        .journal_rows(op_id)?
        .into_iter()
        .filter(|r| r.status == ItemOutcome::Done)
        .collect();
    let (trashed, changes): (Vec<_>, Vec<_>) = done
        .into_iter()
        .partition(|r| r.action == ActionKind::Trash);
    let (restores, lost): (Vec<_>, Vec<_>) = trashed.into_iter().partition(|r| r.dst.is_some());
    let unrestorable = lost.len() as u32;
    if changes.is_empty() && restores.is_empty() {
        return Err(unavailable(if unrestorable > 0 {
            format!(
                "{} in the Trash. Restore {} from there.",
                plural(unrestorable, "is", "are"),
                if unrestorable == 1 { "it" } else { "them" }
            )
        } else {
            "Nothing was changed, so there's nothing to undo.".into()
        }));
    }
    // Places the reversed moves free up (a Replace trashed what was there).
    let freed: Vec<&str> = changes
        .iter()
        .filter(|r| r.action != ActionKind::Copy)
        .filter_map(|r| r.dst.as_deref())
        .collect();
    let mut changed = 0u32;
    for r in &changes {
        let Some(dst) = r.dst.as_deref().map(Path::new) else {
            changed += 1;
            continue;
        };
        let ok = unchanged(dst, r.size, &r.mtime)
            && (r.action == ActionKind::Copy || std::fs::symlink_metadata(&r.src).is_err());
        if !ok {
            changed += 1;
        }
    }
    for r in &restores {
        let at = Path::new(r.dst.as_deref().unwrap_or_default());
        let src_free =
            std::fs::symlink_metadata(&r.src).is_err() || freed.contains(&r.src.as_str());
        if !std::fs::symlink_metadata(at).is_ok_and(|m| m.len() == r.size) || !src_free {
            changed += 1;
        }
    }
    if changed > 0 {
        return Err(unavailable(format!(
            "{} been moved, changed or replaced since, so undo could put the wrong thing back.",
            plural(changed, "has", "have")
        ))
        .with_details(serde_json::json!({ "changedItems": changed })));
    }
    Ok(UndoCheck {
        op,
        changes,
        restores,
        unrestorable,
    })
}

/// Reverse an operation that passed `check`. Blocking.
pub fn undo(
    env: &Env<'_>,
    undo_op: &str,
    chk: &UndoCheck,
    token: &CancellationToken,
) -> OpCompleted {
    let rec = OperationRecord {
        id: undo_op.to_string(),
        plan_id: None,
        kind: OperationKind::Undo,
        title: format!("Undo: {}", chk.op.title),
        status: OperationStatus::Running,
        started_at: time::now(),
        finished_at: None,
        undo_of: Some(chk.op.id.clone()),
        detail: String::new(),
    };
    let mut c = Counts {
        succeeded: 0,
        failed: 0,
        skipped: 0,
        first_error: None,
    };
    if let Err(e) = env.store.operation_insert(&rec) {
        c.first_error = Some(e.into());
        return finished(
            env,
            undo_op,
            OperationKind::Undo,
            c,
            false,
            OperationStatus::Failed,
            "put back",
            "",
        );
    }
    let total = (chk.changes.len() + chk.restores.len()) as u32;
    let (mut seq, mut cancelled, mut i) = (0u32, false, 0u32);
    let mut log: Vec<Change> = Vec::new();
    let mut emptied: Vec<PathBuf> = Vec::new();
    let tally = |step: Step, c: &mut Counts| match step {
        Step::Done(_) => {
            c.succeeded += 1;
            true
        }
        Step::Skipped => {
            c.skipped += 1;
            false
        }
        Step::Failed(e) => {
            c.failed += 1;
            c.first_error.get_or_insert(e);
            false
        }
    };
    // Pass 1: moves, renames and copies, newest first. Pass 2: restore
    // trashed files (a Replace's old file goes back where the new one was).
    let passes = chk.changes.iter().rev().chain(chk.restores.iter().rev());
    for r in passes {
        if token.is_cancelled() {
            cancelled = true;
            break;
        }
        emit(
            env.sink,
            ev::OP_PROGRESS,
            &OpProgress {
                operation_id: undo_op.to_string(),
                phase: OpPhase::Undoing,
                completed: i,
                total: Some(total),
                bytes_done: None,
                bytes_total: None,
            },
        );
        i += 1;
        let dst = PathBuf::from(r.dst.as_deref().unwrap_or_default());
        let src = PathBuf::from(&r.src);
        match r.action {
            ActionKind::Copy => {
                if tally(journaled_trash(env, undo_op, &mut seq, &dst), &mut c) {
                    log.push(Change::Removed(dst.clone()));
                    emptied.push(dst);
                }
            }
            ActionKind::Trash => {
                // Never overwrite: if something now sits at the original place, skip.
                if tally(
                    journaled_change(
                        env,
                        undo_op,
                        &mut seq,
                        ActionKind::Move,
                        &dst,
                        &src,
                        r.size,
                        ConflictPolicy::Skip,
                    ),
                    &mut c,
                ) {
                    log.push(Change::Restored(src));
                }
            }
            _ => {
                if tally(
                    journaled_change(
                        env,
                        undo_op,
                        &mut seq,
                        ActionKind::Move,
                        &dst,
                        &src,
                        r.size,
                        ConflictPolicy::Skip,
                    ),
                    &mut c,
                ) {
                    log.push(Change::Moved(dst.clone(), src));
                    emptied.push(dst);
                }
            }
        }
    }
    // Remove folders FilePorter created (category / review) if now empty.
    for p in &emptied {
        if let Some(parent) = p.parent() {
            let ours = parent.file_name().is_some_and(|n| {
                n == REVIEW_FOLDER || ALL_KINDS.iter().any(|k| n == category_folder(*k))
            });
            if ours {
                let _ = std::fs::remove_dir(parent);
            }
        }
    }
    if let Some(sp) = chk
        .op
        .plan_id
        .as_deref()
        .and_then(|p| env.store.plan_get(p).ok().flatten())
        .and_then(|rec| serde_json::from_str::<StoredPlan>(&rec.payload).ok())
    {
        sync_records(env.store, &sp, &log);
    }
    let status = crate::apply::final_status(&c, cancelled);
    if status == OperationStatus::Completed {
        let _ = env
            .store
            .operation_set_status(&chk.op.id, OperationStatus::Undone);
    }
    let note = if chk.unrestorable > 0 && status == OperationStatus::Completed {
        format!(
            " {} still in the Trash.",
            plural(chk.unrestorable, "is", "are")
        )
    } else {
        String::new()
    };
    finished(
        env,
        undo_op,
        OperationKind::Undo,
        c,
        cancelled,
        status,
        "put back",
        &note,
    )
}
