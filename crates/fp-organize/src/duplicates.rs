//! Duplicate detection (size → first 64 KB → full BLAKE3) and plans that
//! remove duplicates while always keeping at least one copy.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use fp_core::dto::{
    ActionKind, ConflictPolicy, DuplicateAction, DuplicateGroup, DuplicatesListRequest,
    DuplicatesPage, DuplicatesPreviewRequest, OperationStatus, PlanKind, DUPLICATE_GROUP_FILES,
};
use fp_core::events::{self as ev, emit, EventSink, OpCompleted, OpPhase, OpProgress};
use fp_core::AppError;
use fp_fs::hash::{hash_file, PARTIAL};
use fp_store::files::FileRecord;
use fp_store::Store;
use tokio_util::sync::CancellationToken;

use crate::plan::{completed_scan, Builder, StoredPlan};
use crate::undo::REVIEW_FOLDER;

fn progress(sink: &dyn EventSink, op: &str, done: u32, total: u32, bytes: u64, bytes_total: u64) {
    emit(
        sink,
        ev::OP_PROGRESS,
        &OpProgress {
            operation_id: op.to_string(),
            phase: OpPhase::Hashing,
            completed: done,
            total: Some(total),
            bytes_done: Some(bytes),
            bytes_total: Some(bytes_total),
        },
    );
}

/// Hash the scan's same-size files and record content hashes. Blocking.
/// Not a file change, so it isn't listed in History.
pub fn find(
    store: &Store,
    sink: &dyn EventSink,
    op: &str,
    scan_id: &str,
    token: &CancellationToken,
) -> OpCompleted {
    let result = run_find(store, sink, op, scan_id, token);
    let done = match result {
        Ok((groups, freeable, skipped, cancelled)) => {
            let mut detail = if cancelled {
                "Duplicate check cancelled. Results from the last finished check are kept."
                    .to_string()
            } else if groups == 0 {
                "No duplicates found.".to_string()
            } else {
                format!(
                    "Found {groups} group{} of duplicates. {} can be freed.",
                    if groups == 1 { "" } else { "s" },
                    human_bytes(freeable)
                )
            };
            if skipped > 0 {
                detail.push_str(&format!(
                    " {skipped} file{} couldn't be read or changed since the scan.",
                    if skipped == 1 { "" } else { "s" }
                ));
            }
            OpCompleted {
                operation_id: op.to_string(),
                status: if cancelled {
                    OperationStatus::Cancelled
                } else {
                    OperationStatus::Completed
                },
                succeeded: groups,
                failed: 0,
                skipped,
                detail,
                error: None,
            }
        }
        Err(e) => OpCompleted {
            operation_id: op.to_string(),
            status: OperationStatus::Failed,
            succeeded: 0,
            failed: 0,
            skipped: 0,
            detail: e.message.clone(),
            error: Some(e),
        },
    };
    tracing::info!(operation = op, status = ?done.status, groups = done.succeeded, "duplicate check finished");
    emit(sink, ev::OP_COMPLETED, &done);
    done
}

fn human_bytes(b: u64) -> String {
    match b {
        b if b < 1_000 => format!("{b} B"),
        b if b < 1_000_000 => format!("{:.0} KB", b as f64 / 1e3),
        b if b < 1_000_000_000 => format!("{:.1} MB", b as f64 / 1e6),
        b => format!("{:.2} GB", b as f64 / 1e9),
    }
}

/// Unchanged since the scan (same size and modified time)? One `lstat`.
fn fresh(f: &FileRecord) -> bool {
    let Ok(m) = std::fs::symlink_metadata(f.abs_path()) else {
        return false;
    };
    m.is_file()
        && m.len() == f.item.size_bytes
        && (f.item.modified_at.is_none()
            || m.modified().ok().map(fp_core::time::to_rfc3339) == f.item.modified_at)
}

/// Files loaded from the database at a time. Candidates are processed a few
/// sizes at a time so memory stays flat however large the scan is.
const CHUNK_FILES: u32 = 2000;

struct Hasher<'a> {
    token: &'a CancellationToken,
    skipped: u32,
    done: u32,
    total: u32,
    bytes: u64,
    bytes_total: u64,
    /// Hash results waiting to be written (one transaction per chunk).
    out: Vec<(String, Option<String>, Option<String>)>,
}

/// `Err(())` means cancelled.
type Step<T> = Result<T, ()>;

/// Hex digits of the first-64-KB hash that are stored. It only picks which
/// files get a full hash (a rare prefix collision costs one extra read);
/// duplicates are always decided by the full hash.
const PARTIAL_DIGITS: usize = 16;

/// A file in a size group, with what is known about its content.
struct Item<'a> {
    file: &'a FileRecord,
    partial: String,
    full: Option<String>,
    /// Hashes computed now that need writing back.
    dirty: bool,
}

impl Hasher<'_> {
    fn hash(&mut self, f: &FileRecord, limit: Option<u64>) -> Step<Option<String>> {
        let token = self.token;
        let bytes = &mut self.bytes;
        match hash_file(&f.abs_path(), limit, &|| token.is_cancelled(), &mut |n| {
            *bytes += n
        }) {
            Ok(h) => Ok(Some(h)),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => Err(()),
            Err(_) => {
                self.skipped += 1;
                self.done += 1;
                self.out.push((f.item.id.clone(), None, None));
                Ok(None)
            }
        }
    }

    /// One size group (two or more files of `size` bytes). Stage 1: hash of
    /// the first 64 KB (the whole file when smaller). Stage 2: full hash only
    /// for files whose first 64 KB matches another file's. Hashes carried over
    /// from the previous scan (unchanged files) are reused without reading.
    fn group(&mut self, size: u64, files: &[FileRecord]) -> Step<()> {
        let first = size.min(PARTIAL);
        let mut items: Vec<Item> = Vec::with_capacity(files.len());
        for f in files {
            if self.token.is_cancelled() {
                return Err(());
            }
            if !fresh(f) {
                self.skipped += 1;
                self.done += 1;
                self.bytes_total -= first;
                self.out.push((f.item.id.clone(), None, None));
                continue;
            }
            let small_known = (size <= PARTIAL).then(|| f.content_hash.clone()).flatten();
            let known = f.partial_hash.clone().or_else(|| {
                small_known
                    .as_ref()
                    .map(|h| h[..PARTIAL_DIGITS.min(h.len())].to_string())
            });
            if let Some(partial) = known {
                self.bytes_total -= first;
                items.push(Item {
                    file: f,
                    partial,
                    full: f.content_hash.clone(),
                    dirty: false,
                });
                continue;
            }
            let Some(h) = self.hash(f, Some(PARTIAL))? else {
                continue;
            };
            let partial = h[..PARTIAL_DIGITS].to_string();
            // Up to 64 KB, the first-64-KB hash is the whole file's hash.
            let full = (size <= PARTIAL).then_some(h);
            items.push(Item {
                file: f,
                partial,
                full,
                dirty: true,
            });
        }
        items.sort_by(|a, b| a.partial.cmp(&b.partial));
        for same in items.chunk_by_mut(|a, b| a.partial == b.partial) {
            if same.len() > 1 {
                for it in same.iter_mut().filter(|it| it.full.is_none()) {
                    self.bytes_total += size;
                    let Some(h) = self.hash(it.file, None)? else {
                        it.dirty = false; // recorded as unreadable
                        it.partial.clear();
                        continue;
                    };
                    it.full = Some(h);
                    it.dirty = true;
                }
            }
            for it in same.iter() {
                if it.partial.is_empty() {
                    continue;
                }
                self.done += 1;
                if it.dirty {
                    self.out.push((
                        it.file.item.id.clone(),
                        Some(it.partial.clone()),
                        it.full.clone(),
                    ));
                }
            }
        }
        Ok(())
    }
}

/// (groups, freeable bytes, skipped, cancelled)
fn run_find(
    store: &Store,
    sink: &dyn EventSink,
    op: &str,
    scan_id: &str,
    token: &CancellationToken,
) -> Result<(u32, u64, u32, bool), AppError> {
    completed_scan(store, scan_id)?;
    let sizes = store.dup_sizes(scan_id)?;
    let mut h = Hasher {
        token,
        skipped: 0,
        done: 0,
        total: sizes.iter().map(|(_, n)| n).sum(),
        bytes: 0,
        bytes_total: sizes.iter().map(|(s, n)| s.min(&PARTIAL) * *n as u64).sum(),
        out: Vec::new(),
    };
    let mut last = Instant::now() - Duration::from_secs(1);
    let mut tick = |h: &Hasher, force: bool| {
        if force || last.elapsed() >= Duration::from_millis(100) {
            last = Instant::now();
            progress(sink, op, h.done, h.total, h.bytes, h.bytes_total);
        }
    };
    tick(&h, true);

    let mut i = 0;
    while i < sizes.len() {
        // The next few sizes, about CHUNK_FILES files in all.
        let start = i;
        let mut n = 0;
        while i < sizes.len() && (i == start || n + sizes[i].1 <= CHUNK_FILES) {
            n += sizes[i].1;
            i += 1;
        }
        let wanted = &sizes[start..i];
        let rows =
            store.dup_candidates_between(scan_id, wanted[0].0, wanted[wanted.len() - 1].0)?;
        let mut cancelled = false;
        for group in rows.chunk_by(|a, b| a.item.size_bytes == b.item.size_bytes) {
            let size = group[0].item.size_bytes;
            if group.len() < 2 || wanted.binary_search_by_key(&size, |w| w.0).is_err() {
                continue;
            }
            if h.group(size, group).is_err() {
                cancelled = true;
                break;
            }
            tick(&h, false);
        }
        // Keep what was hashed even when cancelled: the next check reuses it.
        store.files_set_hashes(&std::mem::take(&mut h.out))?;
        if cancelled {
            return Ok((0, 0, h.skipped, true));
        }
    }
    tick(&h, true);
    store.scan_mark_dupes_checked(scan_id)?;
    let (groups, _, freeable) = store.dup_totals(scan_id)?;
    Ok((groups, freeable, h.skipped, false))
}

fn group_dto(size: u64, hash: &str, count: u32, files: Vec<FileRecord>) -> DuplicateGroup {
    // `dup_group_files` puts the suggested copy first.
    let keep = files[0].item.id.clone();
    DuplicateGroup {
        group_id: format!("dup-{}", &hash[..hash.len().min(16)]),
        content_hash: hash.to_string(),
        size_bytes: size,
        recoverable_bytes: size * (count as u64 - 1),
        suggested_keep_id: keep,
        file_count: count,
        files: files.into_iter().map(|f| f.item).collect(),
    }
}

/// One page of duplicate groups from the last finished check, most space to
/// free first, with totals for all groups. Each group lists at most
/// [`DUPLICATE_GROUP_FILES`] files (the suggested copy first).
pub fn page(store: &Store, req: &DuplicatesListRequest) -> Result<DuplicatesPage, AppError> {
    completed_scan(store, &req.scan_id)?;
    let offset = fp_store::files::parse_cursor(req.page.cursor.as_deref())?;
    let limit = req
        .page
        .limit
        .unwrap_or(GROUPS_PAGE)
        .clamp(1, GROUPS_PAGE_MAX);
    let (group_count, file_count, recoverable_bytes) = store.dup_totals(&req.scan_id)?;
    let keys = store.dup_group_keys(&req.scan_id, offset, limit)?;
    let mut items = Vec::with_capacity(keys.len());
    for (size, hash, count) in keys {
        let files = store.dup_group_files(
            &req.scan_id,
            size,
            &hash,
            Some(DUPLICATE_GROUP_FILES as u32),
        )?;
        if !files.is_empty() {
            items.push(group_dto(size, &hash, count, files));
        }
    }
    let next_cursor = (offset + limit < group_count).then(|| format!("o{}", offset + limit));
    Ok(DuplicatesPage {
        items,
        next_cursor,
        group_count,
        file_count,
        recoverable_bytes,
    })
}

/// Every duplicate group with every file, in page order. For tests and small
/// scans; the UI pages with [`page`].
pub fn list(store: &Store, scan_id: &str) -> Result<Vec<DuplicateGroup>, AppError> {
    completed_scan(store, scan_id)?;
    let mut out = Vec::new();
    for (size, hash, count) in store.dup_group_keys(scan_id, 0, u32::MAX)? {
        let files = store.dup_group_files(scan_id, size, &hash, None)?;
        if !files.is_empty() {
            out.push(group_dto(size, &hash, count, files));
        }
    }
    Ok(out)
}

const GROUPS_PAGE: u32 = 50;
const GROUPS_PAGE_MAX: u32 = 200;

/// Plan removing the chosen duplicates. Refuses a plan that would remove
/// every copy in a group, or files that aren't known duplicates.
pub fn preview(store: &Store, req: &DuplicatesPreviewRequest) -> Result<StoredPlan, AppError> {
    let (scan, root) = completed_scan(store, &req.scan_id)?;
    if req.file_ids.is_empty() {
        return Err(
            AppError::invalid_input("Choose at least one duplicate to remove.")
                .with_details(serde_json::json!({ "field": "fileIds" })),
        );
    }
    // Only the groups the chosen files belong to, not every group.
    let groups = store.dup_groups_for_files(&req.scan_id, &req.file_ids)?;
    let wanted: HashSet<&str> = req.file_ids.iter().map(String::as_str).collect();
    let known: HashSet<&str> = groups
        .iter()
        .flatten()
        .map(|f| f.item.id.as_str())
        .collect();
    if let Some(bad) = req.file_ids.iter().find(|id| !known.contains(id.as_str())) {
        return Err(AppError::invalid_input(
            "Only files found as duplicates can be removed here. Run the duplicate check again.",
        )
        .with_details(serde_json::json!({ "fileId": bad })));
    }
    let mut b = Builder::new(ConflictPolicy::KeepBoth);
    let mut keepers = Vec::new();
    let mut count = 0u32;
    for g in &groups {
        let chosen: Vec<&FileRecord> = g
            .iter()
            .filter(|f| wanted.contains(f.item.id.as_str()))
            .collect();
        if chosen.is_empty() {
            continue;
        }
        if chosen.len() == g.len() {
            let hash = g[0].content_hash.clone().unwrap_or_default();
            return Err(AppError::invalid_input("At least one copy in each group must be kept.")
                .with_details(serde_json::json!({ "groupId": format!("dup-{}", &hash[..hash.len().min(16)]) })));
        }
        for f in g.iter().filter(|f| !wanted.contains(f.item.id.as_str())) {
            keepers.push((
                fp_fs::scan::rel_to_path(&root, &f.rel_path),
                f.item.size_bytes,
            ));
        }
        for f in chosen {
            let src = fp_fs::scan::rel_to_path(&root, &f.rel_path);
            match req.action {
                DuplicateAction::Trash => b.add(f, ActionKind::Trash, src, None),
                DuplicateAction::MoveToReview => {
                    let dst = root.join(REVIEW_FOLDER).join(&f.item.name);
                    b.add(f, ActionKind::Move, src, Some(dst));
                }
            }
            count += 1;
        }
    }
    let n = |n: u32| format!("{n} duplicate{}", if n == 1 { "" } else { "s" });
    let (title, verb) = match req.action {
        DuplicateAction::Trash => (format!("Move {} to Trash", n(count)), "moved to the Trash"),
        DuplicateAction::MoveToReview => (
            format!("Move {} to review folder", n(count)),
            "moved to the review folder",
        ),
    };
    b.finish(
        store,
        PlanKind::Duplicates,
        title,
        verb,
        vec![scan.folder.id],
        &req.scan_id,
        root,
        keepers,
    )
}
