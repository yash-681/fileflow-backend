//! Scan job: walks a granted folder, stores file rows in batches and emits
//! `scan://progress`, then `scan://completed` or `op://completed`.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use fp_core::dto::OperationStatus;
use fp_core::events::{self, OpCompleted, ScanCompleted, ScanProgress};
use fp_core::{AppError, ErrorCode};
use fp_fs::scan::{ScanError, ScanOptions, ScanStats, ScannedFile};
use fp_store::scans::{ScanCounts, ScanStatus};
use fp_store::Store;
use tokio_util::sync::CancellationToken;

use crate::events::{emit, EventSink};
use crate::jobs::Throttle;

/// Rows written per database transaction. Benchmarked in `scan_bench`.
pub(crate) static BATCH: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(5000);

fn batch_size() -> usize {
    BATCH.load(std::sync::atomic::Ordering::Relaxed)
}

pub struct ScanJob<'a> {
    pub scan_id: &'a str,
    pub operation_id: &'a str,
    pub root: &'a Path,
    pub include_hidden: bool,
}

/// Run a scan to the end (blocking). The scan row must already exist.
pub fn run(store: &Store, sink: &dyn EventSink, job: ScanJob<'_>, token: &CancellationToken) {
    let started = Instant::now();
    let opts = ScanOptions {
        include_hidden: job.include_hidden,
        ..Default::default()
    };
    let batch_len = batch_size();
    let mut throttle = Throttle::default();

    let progress = |stats: &ScanStats| ScanProgress {
        operation_id: job.operation_id.to_string(),
        scan_id: job.scan_id.to_string(),
        files_scanned: stats.files,
        folders_scanned: stats.folders,
        total: None,
    };

    // Two-stage pipeline: this thread writes batches to the database while a
    // walker thread reads the next ones from disk. The channel holds at most
    // two batches, so memory stays bounded (a few thousand rows) whichever
    // side is slower. A database error stops the walker.
    let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<ScannedFile>>(2);
    let stop = AtomicBool::new(false);
    let mut store_err: Option<fp_store::StoreError> = None;
    let result = std::thread::scope(|scope| {
        let (stop, progress, opts) = (&stop, &progress, &opts);
        let walker = scope.spawn(move || {
            let is_cancelled = || token.is_cancelled() || stop.load(Ordering::Relaxed);
            let mut batch: Vec<ScannedFile> = Vec::with_capacity(batch_len);
            let mut on_file = |f: ScannedFile| {
                batch.push(f);
                if batch.len() >= batch_len {
                    let full = std::mem::replace(&mut batch, Vec::with_capacity(batch_len));
                    // Fails only if the writer stopped; `stop` ends the walk.
                    let _ = tx.send(full);
                }
            };
            let mut on_progress = |stats: &ScanStats| {
                if throttle.ready() {
                    emit(sink, events::SCAN_PROGRESS, &progress(stats));
                }
            };
            let result = fp_fs::scan(
                job.root,
                opts,
                &is_cancelled,
                &mut on_file,
                &mut on_progress,
            );
            if result.is_ok() && !batch.is_empty() {
                let _ = tx.send(batch);
            }
            result
        });
        for batch in rx {
            if store_err.is_some() {
                continue; // drain so the walker never blocks
            }
            if let Err(e) = store.files_insert(job.scan_id, &batch) {
                store_err = Some(e);
                stop.store(true, Ordering::Relaxed);
            }
        }
        walker
            .join()
            .unwrap_or_else(|p| std::panic::resume_unwind(p))
    });

    let elapsed_ms = started.elapsed().as_millis().min(u32::MAX as u128) as u32;
    match (result, store_err) {
        (Ok(stats), None) => {
            let counts = ScanCounts {
                files: stats.files,
                folders: stats.folders,
                bytes: stats.bytes,
                skipped: stats.skipped,
            };
            let summary = store
                .scan_complete(job.scan_id, counts)
                .and_then(|()| store.scan_summary(job.scan_id));
            match summary {
                Ok(Some(summary)) => {
                    emit(sink, events::SCAN_PROGRESS, &progress(&stats));
                    tracing::info!(
                        files = stats.files,
                        folders = stats.folders,
                        skipped = stats.skipped,
                        elapsed_ms,
                        "scan completed"
                    );
                    emit(
                        sink,
                        events::SCAN_COMPLETED,
                        &ScanCompleted {
                            operation_id: job.operation_id.to_string(),
                            summary,
                            elapsed_ms,
                            skipped_entries: stats.skipped,
                        },
                    );
                }
                Ok(None) => fail(
                    store,
                    sink,
                    &job,
                    AppError::not_found("The folder was removed while scanning."),
                ),
                Err(e) => fail(store, sink, &job, e.into()),
            }
        }
        (Err(ScanError::Cancelled), None) => {
            let _ = store.scan_abort(job.scan_id, ScanStatus::Cancelled);
            tracing::info!(elapsed_ms, "scan cancelled");
            emit(
                sink,
                events::OP_COMPLETED,
                &OpCompleted {
                    operation_id: job.operation_id.to_string(),
                    status: OperationStatus::Cancelled,
                    succeeded: 0,
                    failed: 0,
                    skipped: 0,
                    detail: "Scan cancelled. Nothing was changed.".into(),
                    error: None,
                },
            );
        }
        (Err(ScanError::Root(io)), None) => fail(store, sink, &job, root_error(&io)),
        (_, Some(e)) => fail(store, sink, &job, e.into()),
    }
}

/// User-facing error for a folder that can't be read at all.
pub fn root_error(io: &std::io::Error) -> AppError {
    match io.kind() {
        std::io::ErrorKind::PermissionDenied => AppError::new(
            ErrorCode::PermissionDenied,
            if cfg!(target_os = "macos") {
                "macOS hasn't given FilePorter access to this folder. Allow it in System Settings › Privacy & Security › Files and Folders, then try again."
            } else if cfg!(windows) {
                "Windows blocked FilePorter from reading this folder. Allow FilePorter in Windows Security › Ransomware protection, then try again."
            } else {
                "FilePorter doesn't have permission to read this folder."
            },
        )
        .with_details(serde_json::json!({ "os": io.to_string() })),
        std::io::ErrorKind::NotFound => AppError::new(ErrorCode::PathNotFound, "This folder no longer exists or its drive is disconnected."),
        _ => AppError::from_io(io),
    }
}

fn fail(store: &Store, sink: &dyn EventSink, job: &ScanJob<'_>, error: AppError) {
    let _ = store.scan_abort(job.scan_id, ScanStatus::Failed);
    tracing::warn!(code = %error.code, "scan failed");
    emit(
        sink,
        events::OP_COMPLETED,
        &OpCompleted {
            operation_id: job.operation_id.to_string(),
            status: OperationStatus::Failed,
            succeeded: 0,
            failed: 0,
            skipped: 0,
            detail: error.message.clone(),
            error: Some(error),
        },
    );
}

#[cfg(test)]
mod tests {
    use fp_core::dto::{FileListRequest, PageRequest};

    use super::*;
    use crate::events::testing::Recorder;

    fn setup(n_files: usize) -> (tempfile::TempDir, Store, String) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        for i in 0..n_files {
            std::fs::write(dir.path().join("sub").join(format!("f{i}.txt")), b"hello").unwrap();
        }
        let store = Store::open_in_memory().unwrap();
        let folder = store.folder_grant(dir.path(), "Test").unwrap();
        (dir, store, folder.id)
    }

    fn list_all(store: &Store, scan_id: &str) -> usize {
        let req = FileListRequest {
            scan_id: scan_id.into(),
            kind: None,
            query: None,
            sort: None,
            direction: None,
            page: PageRequest {
                cursor: None,
                limit: Some(500),
            },
        };
        let mut n = 0;
        let mut page = store.files_list(&req).unwrap().unwrap();
        loop {
            n += page.items.len();
            let Some(c) = page.next_cursor.clone() else {
                break;
            };
            let mut r = req.clone();
            r.page.cursor = Some(c);
            page = store.files_list(&r).unwrap().unwrap();
        }
        n
    }

    #[test]
    fn completed_scan_stores_files_in_batches_and_emits_summary() {
        let (dir, store, folder) = setup(1203); // > 2 batches
        store.scan_create("scan-a", "op-a", &folder, false).unwrap();
        let rec = Recorder::default();
        run(
            &store,
            &rec,
            ScanJob {
                scan_id: "scan-a",
                operation_id: "op-a",
                root: dir.path(),
                include_hidden: false,
            },
            &CancellationToken::new(),
        );

        let done = rec.last(events::SCAN_COMPLETED).expect("scan://completed");
        assert_eq!(done["operationId"], "op-a");
        assert_eq!(done["summary"]["filesScanned"], 1203);
        assert_eq!(done["summary"]["foldersScanned"], 1);
        assert_eq!(done["summary"]["totalBytes"], 1203 * 5);
        assert_eq!(
            rec.last(events::SCAN_PROGRESS).unwrap()["filesScanned"],
            1203,
            "final progress is exact"
        );
        assert!(rec.last(events::OP_COMPLETED).is_none());
        assert_eq!(list_all(&store, "scan-a"), 1203);
        assert_eq!(store.scan_latest().unwrap().unwrap().scan_id, "scan-a");
    }

    #[test]
    fn cancelled_scan_keeps_nothing_and_reports_cancelled() {
        let (dir, store, folder) = setup(10);
        store.scan_create("scan-b", "op-b", &folder, false).unwrap();
        let token = CancellationToken::new();
        token.cancel();
        let rec = Recorder::default();
        run(
            &store,
            &rec,
            ScanJob {
                scan_id: "scan-b",
                operation_id: "op-b",
                root: dir.path(),
                include_hidden: false,
            },
            &token,
        );

        let done = rec.last(events::OP_COMPLETED).unwrap();
        assert_eq!(done["status"], "cancelled");
        assert!(rec.last(events::SCAN_COMPLETED).is_none());
        assert_eq!(store.files_count("scan-b").unwrap(), 0);
        assert!(store.scan_latest().unwrap().is_none());
    }

    #[test]
    fn missing_folder_fails_with_path_not_found() {
        let (dir, store, folder) = setup(1);
        store.scan_create("scan-c", "op-c", &folder, false).unwrap();
        let rec = Recorder::default();
        let gone = dir.path().join("gone");
        run(
            &store,
            &rec,
            ScanJob {
                scan_id: "scan-c",
                operation_id: "op-c",
                root: &gone,
                include_hidden: false,
            },
            &CancellationToken::new(),
        );

        let done = rec.last(events::OP_COMPLETED).unwrap();
        assert_eq!(done["status"], "failed");
        assert_eq!(done["error"]["code"], "E_PATH_NOT_FOUND");
        assert_eq!(
            rec.names(),
            vec![events::OP_COMPLETED.to_string()],
            "no progress before a root failure"
        );
    }

    #[test]
    fn permission_error_message_is_platform_specific_and_retryable() {
        let e = root_error(&std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        assert_eq!(e.code, ErrorCode::PermissionDenied);
        assert!(e.retryable);
        assert!(!e.message.contains('/'), "no paths in the message");
    }
}
