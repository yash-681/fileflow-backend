//! Startup recovery: settle operations a crash or forced quit interrupted,
//! using the journal to see which changes happened.

use std::path::Path;

use fp_core::dto::{ActionKind, ItemOutcome, OperationStatus};
use fp_core::ErrorCode;
use fp_store::Store;

use crate::apply::{describe, mtime_of};

fn exists(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok()
}

/// Two names for one file (a move linked the new name but hadn't yet
/// removed the old one). Works on macOS, Linux and Windows.
fn same_file(a: &Path, b: &Path) -> bool {
    same_file::is_same_file(a, b).unwrap_or(false)
}

/// Returns how many operations were settled.
pub fn recover(store: &Store) -> usize {
    let ops = match store.operations_interrupted() {
        Ok(o) => o,
        Err(e) => {
            tracing::error!(error = %e, "couldn't check for interrupted operations");
            return 0;
        }
    };
    for op in &ops {
        let rows = store.journal_rows(&op.id).unwrap_or_default();
        for r in rows.iter().filter(|r| r.status == ItemOutcome::Pending) {
            let src = Path::new(&r.src);
            let (status, dst) = match (r.action, r.dst.as_deref().map(Path::new)) {
                (ActionKind::Copy, Some(dst)) => {
                    let mut tmp = dst.as_os_str().to_os_string();
                    tmp.push(fp_fs::ops::TMP_SUFFIX);
                    let _ = std::fs::remove_file(&tmp);
                    // A copy only appears under its name once complete.
                    if exists(dst) {
                        (ItemOutcome::Done, Some(dst))
                    } else {
                        (ItemOutcome::Failed, None)
                    }
                }
                (ActionKind::Move | ActionKind::Rename, Some(dst)) => {
                    // Leftover from a cross-volume copy.
                    let mut tmp = dst.as_os_str().to_os_string();
                    tmp.push(fp_fs::ops::TMP_SUFFIX);
                    let _ = std::fs::remove_file(&tmp);
                    match (exists(src), exists(dst)) {
                        (false, true) => (ItemOutcome::Done, Some(dst)),
                        // Linked but the old name not yet removed: undo the link.
                        (true, true) if same_file(src, dst) => {
                            let _ = std::fs::remove_file(dst);
                            (ItemOutcome::Failed, None)
                        }
                        _ => (ItemOutcome::Failed, None),
                    }
                }
                (ActionKind::Trash, _) => (
                    if exists(src) {
                        ItemOutcome::Failed
                    } else {
                        ItemOutcome::Done
                    },
                    None,
                ),
                _ => (ItemOutcome::Failed, None),
            };
            let code = (status == ItemOutcome::Failed).then_some(ErrorCode::Cancelled.as_str());
            let d = dst.map(|d| d.to_string_lossy().into_owned());
            let m = dst.and_then(mtime_of);
            let _ = store.journal_end(&op.id, r.seq, status, d.as_deref(), m.as_deref(), code);
        }
        let rows = store.journal_rows(&op.id).unwrap_or_default();
        let primary: Vec<_> = rows
            .iter()
            .filter(|r| r.action != ActionKind::Trash)
            .collect();
        let ok = primary
            .iter()
            .filter(|r| r.status == ItemOutcome::Done)
            .count() as u32;
        let failed = primary
            .iter()
            .filter(|r| r.status == ItemOutcome::Failed)
            .count() as u32;
        let skipped = primary
            .iter()
            .filter(|r| r.status == ItemOutcome::Skipped)
            .count() as u32;
        let status = if ok == 0 {
            OperationStatus::Failed
        } else {
            OperationStatus::Partial
        };
        let detail = describe("changed", ok, skipped, failed, false)
            + " Interrupted: FilePorter closed before it finished.";
        let _ = store.operation_finish(&op.id, status, &detail);
        tracing::warn!(operation = %op.id, ok, failed, "settled an interrupted operation");
    }
    ops.len()
}
