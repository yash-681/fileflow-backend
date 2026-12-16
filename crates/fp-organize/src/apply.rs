//! Applying a plan. Before anything changes, every file must still look as
//! it did in the preview and every folder must still be granted. Each change
//! is journalled before it's made.

use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use fp_core::dto::{
    ActionKind, ConflictPolicy, ItemOutcome, OperationKind, OperationStatus, PlanKind,
};
use fp_core::events::{self as ev, emit, EventSink, OpCompleted, OpPhase, OpProgress};
use fp_core::{time, AppError, ErrorCode};
use fp_store::ops::{JournalRow, OperationRecord};
use fp_store::Store;
use tokio_util::sync::CancellationToken;

use crate::plan::{PlanItem, StoredPlan};

/// Where Replace sends existing files: the OS Trash in the app, a folder in
/// tests.
/// Returns where the file landed, when known (macOS), so undo can restore it.
pub type TrashFn<'a> = dyn Fn(&Path) -> Result<Option<PathBuf>, String> + Send + Sync + 'a;

pub struct Env<'a> {
    pub store: &'a Store,
    pub sink: &'a dyn EventSink,
    pub trash: &'a TrashFn<'a>,
}

pub fn op_kind(k: PlanKind) -> OperationKind {
    match k {
        PlanKind::Categorize => OperationKind::Categorize,
        PlanKind::Duplicates => OperationKind::Duplicates,
        PlanKind::Rule => OperationKind::Rule,
        PlanKind::Undo => OperationKind::Undo,
    }
}

pub(crate) fn mtime_of(p: &Path) -> Option<String> {
    std::fs::metadata(p)
        .ok()?
        .modified()
        .ok()
        .map(time::to_rfc3339)
}

fn lexically_inside(p: &Path, roots: &[PathBuf]) -> bool {
    !p.components().any(|c| matches!(c, Component::ParentDir))
        && roots.iter().any(|r| p.starts_with(r))
}

/// Everything that must hold before the first change: replace confirmed,
/// folders still granted and present, every file unchanged since preview.
pub fn check_ready(store: &Store, sp: &StoredPlan, confirm_replace: bool) -> Result<(), AppError> {
    if sp.plan.needs_replace_confirmation && !confirm_replace {
        return Err(AppError::invalid_input(
            "Some existing files would be replaced. Confirm that they'll be moved to the Trash, or preview again with Keep both.",
        ));
    }
    let mut roots = Vec::new();
    for id in &sp.folder_ids {
        let f = store.folder_get(id)?.ok_or_else(|| {
            AppError::new(
                ErrorCode::PathNotAllowed,
                "A folder in this plan is no longer in FilePorter. Preview again.",
            )
        })?;
        roots.push(std::fs::canonicalize(&f.path).map_err(|_| {
            AppError::new(
                ErrorCode::DestUnavailable,
                format!(
                    "“{}” isn't available. Reconnect the drive and preview again.",
                    f.display_name
                ),
            )
        })?);
    }
    let mut changed = 0u32;
    for it in sp.items.iter().filter(|i| i.policy != ConflictPolicy::Skip) {
        let ok = std::fs::symlink_metadata(&it.src)
            .ok()
            .filter(|m| m.is_file())
            .is_some_and(|m| {
                m.len() == it.size && (it.mtime.is_none() || mtime_of(&it.src) == it.mtime)
            });
        if !ok {
            changed += 1;
            continue;
        }
        // Paths were built from canonical roots; refuse anything that drifted.
        let src_ok =
            std::fs::canonicalize(&it.src).is_ok_and(|c| roots.iter().any(|r| c.starts_with(r)));
        let dst_ok = it.dst.as_ref().is_none_or(|d| lexically_inside(d, &roots));
        if !src_ok || !dst_ok {
            return Err(AppError::new(
                ErrorCode::PathNotAllowed,
                "A file in this plan is outside the folders FilePorter may change.",
            ));
        }
    }
    for (path, size) in &sp.keepers {
        if !std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() == *size) {
            changed += 1;
        }
    }
    if changed > 0 {
        return Err(AppError::new(
            ErrorCode::PlanStale,
            format!(
                "{changed} file{} changed, moved or disappeared since the preview, so nothing was changed. Preview again.",
                if changed == 1 { "" } else { "s" }
            ),
        )
        .with_details(serde_json::json!({ "changedItems": changed })));
    }
    Ok(())
}

struct Progress {
    total: u32,
    bytes_total: u64,
    last: Option<Instant>,
}

impl Progress {
    fn emit(
        &mut self,
        env: &Env<'_>,
        op: &str,
        phase: OpPhase,
        done: u32,
        bytes: u64,
        force: bool,
    ) {
        if !force
            && self
                .last
                .is_some_and(|l| l.elapsed() < Duration::from_millis(100))
        {
            return;
        }
        self.last = Some(Instant::now());
        emit(
            env.sink,
            ev::OP_PROGRESS,
            &OpProgress {
                operation_id: op.to_string(),
                phase,
                completed: done,
                total: Some(self.total),
                bytes_done: Some(bytes),
                bytes_total: Some(self.bytes_total),
            },
        );
    }
}

pub(crate) struct Counts {
    pub succeeded: u32,
    pub failed: u32,
    pub skipped: u32,
    pub first_error: Option<AppError>,
}

pub(crate) enum Step {
    Done(PathBuf),
    Skipped,
    Failed(AppError),
}

/// Send `path` to the Trash, journalled. The journal keeps where it landed
/// (when the OS says) so undo can put it back.
pub(crate) fn journaled_trash(env: &Env<'_>, op: &str, seq: &mut u32, path: &Path) -> Step {
    let my_seq = *seq;
    *seq += 1;
    let meta = std::fs::symlink_metadata(path);
    let row = JournalRow {
        seq: my_seq,
        action: ActionKind::Trash,
        src: path.to_string_lossy().into_owned(),
        dst: None,
        size: meta.as_ref().map(|m| m.len()).unwrap_or(0),
        mtime: mtime_of(path),
        status: ItemOutcome::Pending,
        error_code: None,
    };
    if let Err(e) = env.store.journal_begin(op, &row) {
        return Step::Failed(e.into());
    }
    match (env.trash)(path) {
        Ok(at) => {
            let d = at.as_ref().map(|p| p.to_string_lossy().into_owned());
            let _ = env
                .store
                .journal_end(op, my_seq, ItemOutcome::Done, d.as_deref(), None, None);
            Step::Done(at.unwrap_or_default())
        }
        Err(msg) => {
            tracing::warn!(error = %msg, "couldn't move a file to the Trash");
            let err = if path.exists() {
                AppError::new(
                    ErrorCode::FileInUse,
                    "The file couldn't be moved to the Trash. It may be open in another app.",
                )
            } else {
                AppError::new(ErrorCode::PathNotFound, "The file wasn't there any more.")
            };
            let _ = env.store.journal_end(
                op,
                my_seq,
                ItemOutcome::Failed,
                None,
                None,
                Some(err.code.as_str()),
            );
            Step::Failed(err)
        }
    }
}

/// Move (or copy, or rename) `src` to `dst`, resolving a clash with
/// `policy`. Journals the change, and for Replace the trashing of the file
/// that was there.
#[allow(clippy::too_many_arguments)]
pub(crate) fn journaled_change(
    env: &Env<'_>,
    op: &str,
    seq: &mut u32,
    kind: ActionKind,
    src: &Path,
    dst: &Path,
    size: u64,
    policy: ConflictPolicy,
) -> Step {
    let my_seq = *seq;
    *seq += 1;
    let row = JournalRow {
        seq: my_seq,
        action: kind,
        src: src.to_string_lossy().into_owned(),
        dst: Some(dst.to_string_lossy().into_owned()),
        size,
        mtime: None,
        status: ItemOutcome::Pending,
        error_code: None,
    };
    if let Err(e) = env.store.journal_begin(op, &row) {
        return Step::Failed(e.into());
    }
    let finish = |status: ItemOutcome, dst: Option<&Path>, err: Option<&AppError>| {
        let d = dst.map(|d| d.to_string_lossy().into_owned());
        let m = dst.and_then(mtime_of);
        let _ = env.store.journal_end(
            op,
            my_seq,
            status,
            d.as_deref(),
            m.as_deref(),
            err.map(|e| e.code.as_str()),
        );
    };
    if let Some(parent) = dst.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            let err = AppError::from_io(&e);
            finish(ItemOutcome::Failed, None, Some(&err));
            return Step::Failed(err);
        }
    }
    let mut target = dst.to_path_buf();
    let mut replaced = false;
    for _ in 0..1000 {
        let res = if kind == ActionKind::Copy {
            fp_fs::ops::copy_file(src, &target)
        } else {
            fp_fs::ops::move_file(src, &target)
        };
        match res {
            Ok(()) => {
                finish(ItemOutcome::Done, Some(&target), None);
                return Step::Done(target);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => match policy {
                ConflictPolicy::Skip => {
                    finish(ItemOutcome::Skipped, None, None);
                    return Step::Skipped;
                }
                ConflictPolicy::Replace
                    if !replaced && std::fs::metadata(&target).is_ok_and(|m| m.is_file()) =>
                {
                    replaced = true;
                    if let Step::Failed(_) = journaled_trash(env, op, seq, &target) {
                        let err = AppError::new(ErrorCode::FileInUse, "The file being replaced couldn't be moved to the Trash, so it was left alone.");
                        finish(ItemOutcome::Failed, None, Some(&err));
                        return Step::Failed(err);
                    }
                }
                // Keep both, or something reappeared after a replace.
                _ => target = fp_fs::ops::unique_name(dst, 2, &|_| false),
            },
            Err(e) => {
                let err = AppError::from_io(&e);
                finish(ItemOutcome::Failed, None, Some(&err));
                return Step::Failed(err);
            }
        }
    }
    let err = AppError::internal("Couldn't find a free name.");
    finish(ItemOutcome::Failed, None, Some(&err));
    Step::Failed(err)
}

/// One-line summary for History and the completion toast, e.g.
/// "12 files moved to the Trash. 2 skipped.".
pub fn describe(verb: &str, succeeded: u32, skipped: u32, failed: u32, cancelled: bool) -> String {
    let files = |n: u32| format!("{n} file{}", if n == 1 { "" } else { "s" });
    let mut s = format!("{} {verb}.", files(succeeded));
    if skipped > 0 {
        s.push_str(&format!(" {skipped} skipped."));
    }
    if failed > 0 {
        s.push_str(&format!(" {failed} couldn't be changed."));
    }
    if cancelled {
        s.push_str(" Cancelled before the rest.");
    }
    s
}

pub(crate) fn final_status(c: &Counts, cancelled: bool) -> OperationStatus {
    if cancelled {
        OperationStatus::Cancelled
    } else if c.failed == 0 {
        OperationStatus::Completed
    } else if c.succeeded == 0 && c.skipped == 0 {
        OperationStatus::Failed
    } else {
        OperationStatus::Partial
    }
}

/// A change on disk, for keeping a scan's file list current.
#[derive(Debug, Clone)]
pub(crate) enum Change {
    Moved(PathBuf, PathBuf),
    Copied(PathBuf, PathBuf),
    Removed(PathBuf),
    Restored(PathBuf),
}

fn rel(root: &Path, p: &Path) -> Option<String> {
    let r = p.strip_prefix(root).ok()?;
    let parts: Vec<String> = r
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    Some(parts.join("/"))
}

/// Keep the scan's file list matching the disk.
pub(crate) fn sync_records(store: &Store, sp: &StoredPlan, changes: &[Change]) {
    let (Some(scan), Some(root)) = (&sp.scan_id, &sp.scan_root) else {
        return;
    };
    for c in changes {
        let res = match c {
            Change::Moved(from, to) => match (rel(root, from), rel(root, to)) {
                (Some(f), Some(t)) => store
                    .file_move_rel(scan, &f, &t)
                    .and_then(|_| store.file_set_removed(scan, &t, false)),
                (Some(f), None) => store.file_set_removed(scan, &f, true),
                (None, Some(t)) => store.file_set_removed(scan, &t, false),
                (None, None) => Ok(()),
            },
            Change::Copied(from, to) => match (rel(root, from), rel(root, to)) {
                (Some(f), Some(t)) => store.file_copy_rel(scan, &f, &t),
                _ => Ok(()),
            },
            Change::Removed(p) => {
                rel(root, p).map_or(Ok(()), |r| store.file_set_removed(scan, &r, true))
            }
            Change::Restored(p) => {
                rel(root, p).map_or(Ok(()), |r| store.file_set_removed(scan, &r, false))
            }
        };
        if let Err(e) = res {
            tracing::warn!(error = %e, "scan record not updated");
        }
    }
}

pub(crate) fn phase_for(a: ActionKind) -> OpPhase {
    match a {
        ActionKind::Move => OpPhase::Moving,
        ActionKind::Copy => OpPhase::Copying,
        ActionKind::Rename => OpPhase::Renaming,
        ActionKind::Trash => OpPhase::Trashing,
    }
}

/// Run a plan that passed `check_ready`. Blocking; call on a worker thread.
pub fn apply(env: &Env<'_>, op: &str, sp: &StoredPlan, token: &CancellationToken) -> OpCompleted {
    let kind = op_kind(sp.plan.kind);
    let rec = OperationRecord {
        id: op.to_string(),
        plan_id: Some(sp.plan.plan_id.clone()),
        kind,
        title: sp.plan.title.clone(),
        status: OperationStatus::Running,
        started_at: time::now(),
        finished_at: None,
        undo_of: None,
        detail: String::new(),
    };
    if let Err(e) = env.store.operation_insert(&rec) {
        return finished(
            env,
            op,
            kind,
            Counts {
                succeeded: 0,
                failed: 0,
                skipped: 0,
                first_error: Some(e.into()),
            },
            false,
            OperationStatus::Failed,
            "changed",
            "",
        );
    }
    let mut prog = Progress {
        total: sp.items.len() as u32,
        bytes_total: sp.plan.total_bytes,
        last: None,
    };
    let mut c = Counts {
        succeeded: 0,
        failed: 0,
        skipped: 0,
        first_error: None,
    };
    let (mut seq, mut bytes, mut cancelled) = (0u32, 0u64, false);
    let mut moved = Vec::new();

    for (i, it) in sp.items.iter().enumerate() {
        if token.is_cancelled() {
            cancelled = true;
            break;
        }
        prog.emit(env, op, phase_for(it.action), i as u32, bytes, i == 0);
        match run_item(env, op, &mut seq, it) {
            Step::Done(to) => {
                c.succeeded += 1;
                bytes += it.size;
                moved.push(match it.action {
                    ActionKind::Copy => Change::Copied(it.src.clone(), to),
                    ActionKind::Trash => Change::Removed(it.src.clone()),
                    _ => Change::Moved(it.src.clone(), to),
                });
            }
            Step::Skipped => c.skipped += 1,
            Step::Failed(e) => {
                c.failed += 1;
                c.first_error.get_or_insert(e);
            }
        }
    }
    let last_phase = sp
        .items
        .first()
        .map_or(OpPhase::Moving, |i| phase_for(i.action));
    prog.emit(
        env,
        op,
        last_phase,
        c.succeeded + c.failed + c.skipped,
        bytes,
        true,
    );
    sync_records(env.store, sp, &moved);
    let status = final_status(&c, cancelled);
    let verb = if sp.verb.is_empty() {
        "changed"
    } else {
        &sp.verb
    };
    finished(env, op, kind, c, cancelled, status, verb, "")
}

fn run_item(env: &Env<'_>, op: &str, seq: &mut u32, it: &PlanItem) -> Step {
    match (it.action, &it.dst) {
        (ActionKind::Move | ActionKind::Rename | ActionKind::Copy, Some(dst)) => {
            journaled_change(env, op, seq, it.action, &it.src, dst, it.size, it.policy)
        }
        (ActionKind::Trash, _) => journaled_trash(env, op, seq, &it.src),
        _ => Step::Failed(AppError::internal(
            "This change is missing its destination.",
        )),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn finished(
    env: &Env<'_>,
    op: &str,
    kind: OperationKind,
    c: Counts,
    cancelled: bool,
    status: OperationStatus,
    verb: &str,
    note: &str,
) -> OpCompleted {
    let detail = describe(verb, c.succeeded, c.skipped, c.failed, cancelled) + note;
    if let Err(e) = env.store.operation_finish(op, status, &detail) {
        tracing::error!(error = %e, "operation result not saved");
    }
    tracing::info!(
        operation = op,
        ?kind,
        ?status,
        succeeded = c.succeeded,
        failed = c.failed,
        skipped = c.skipped,
        "operation finished"
    );
    let done = OpCompleted {
        operation_id: op.to_string(),
        status,
        succeeded: c.succeeded,
        failed: c.failed,
        skipped: c.skipped,
        detail,
        error: if matches!(status, OperationStatus::Failed | OperationStatus::Partial) {
            c.first_error
        } else {
            None
        },
    };
    emit(env.sink, ev::OP_COMPLETED, &done);
    done
}
