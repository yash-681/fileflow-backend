//! Plan → apply → history → undo against a real temp folder.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use fp_core::dto::*;
use fp_core::events::{Recorder, OP_COMPLETED};
use fp_core::ErrorCode;
use fp_organize::apply::{self, Env};
use fp_organize::{file_cleanup, history, plan, recover, suggest, undo};
use fp_store::ops::{JournalRow, OperationRecord};
use fp_store::scans::ScanCounts;
use fp_store::Store;
use tokio_util::sync::CancellationToken;

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    store: Store,
    scan_id: String,
    rec: Recorder,
    trashed: Mutex<Vec<PathBuf>>,
    bin: tempfile::TempDir,
    /// Whether the fake Trash reports locations (macOS does; others don't).
    known: std::sync::atomic::AtomicBool,
}

fn detail_req(id: &str) -> OperationDetailRequest {
    OperationDetailRequest {
        id: id.into(),
        page: Default::default(),
    }
}

fn write(root: &Path, rel: &str, body: &[u8]) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, body).unwrap();
}

fn fixture(files: &[(&str, &[u8])]) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = fp_fs::paths::canonicalize(dir.path()).unwrap();
    for (rel, body) in files {
        write(&root, rel, body);
    }
    let store = Store::open_in_memory().unwrap();
    let scan_id = rescan(&store, &root);
    Fixture {
        _dir: dir,
        root,
        store,
        scan_id,
        rec: Recorder::default(),
        trashed: Mutex::new(vec![]),
        bin: tempfile::tempdir().unwrap(),
        known: std::sync::atomic::AtomicBool::new(true),
    }
}

fn rescan(store: &Store, root: &Path) -> String {
    rescan_marking(store, root, &[])
}

/// [`rescan`], recording the files at `online_only` as cloud placeholders
/// (iCloud / OneDrive files not downloaded), as the scanner would.
fn rescan_marking(store: &Store, root: &Path, online_only: &[&str]) -> String {
    let folder = match store.folders_list().unwrap().into_iter().next() {
        Some(f) => f,
        None => store.folder_grant(root, "Downloads").unwrap(),
    };
    let scan_id = fp_core::ids::new_id("scan");
    store
        .scan_create(&scan_id, "op-scan", &folder.id, false)
        .unwrap();
    let mut found = vec![];
    fp_fs::scan(
        root,
        &Default::default(),
        &|| false,
        &mut |f| found.push(f),
        &mut |_| {},
    )
    .unwrap();
    for f in &mut found {
        f.is_placeholder = online_only.contains(&f.rel_path.as_str());
    }
    store.files_insert(&scan_id, &found).unwrap();
    store
        .scan_complete(
            &scan_id,
            ScanCounts {
                files: found.len() as u32,
                folders: 0,
                bytes: 0,
                skipped: 0,
                ..Default::default()
            },
        )
        .unwrap();
    scan_id
}

impl Fixture {
    fn preview(&self, policy: ConflictPolicy) -> plan::StoredPlan {
        plan::categorize(
            &self.store,
            &CategorizePreviewRequest {
                scan_id: self.scan_id.clone(),
                dest_folder_id: None,
                kinds: None,
                conflict_policy: Some(policy),
                ..Default::default()
            },
        )
        .unwrap()
    }
}

#[test]
fn selected_categorization_applies_only_approved_files_and_validates_ids() {
    let fx = fixture(&[("song.mp3", b"song"), ("report.pdf", b"report")]);
    let sp = fx.preview(ConflictPolicy::KeepBoth);
    let song = sp
        .plan
        .actions
        .iter()
        .find(|action| action.name == "song.mp3")
        .unwrap();
    let id = song.action_id.clone();
    assert_eq!(
        sp.clone().select_actions(&[]).unwrap_err().code,
        ErrorCode::InvalidInput
    );
    assert_eq!(
        sp.clone()
            .select_actions(&["missing".into()])
            .unwrap_err()
            .code,
        ErrorCode::InvalidInput
    );
    assert_eq!(
        sp.clone()
            .select_actions(&[id.clone(), id.clone()])
            .unwrap_err()
            .code,
        ErrorCode::InvalidInput
    );
    let selected = sp.select_actions(&[id]).unwrap();
    assert_eq!(selected.plan.action_count, 1);
    assert_eq!(selected.plan.total_bytes, 4);
    apply::check_ready(&fx.store, &selected, false).unwrap();
    let done =
        fx.run(|env| apply::apply(env, "op-selection", &selected, &CancellationToken::new()));
    assert_eq!(done.succeeded, 1);
    assert!(fx.exists("Audio/song.mp3"));
    assert!(fx.exists("report.pdf"));
    assert!(!fx.exists("Documents/report.pdf"));
}

#[test]
fn selected_categorization_only_requires_confirmation_for_selected_replacements() {
    let fx = fixture(&[
        ("song.mp3", b"new"),
        ("Audio/song.mp3", b"old"),
        ("report.pdf", b"report"),
    ]);
    let sp = fx.preview(ConflictPolicy::Replace);
    let song = sp
        .plan
        .actions
        .iter()
        .find(|action| action.name == "song.mp3")
        .unwrap()
        .action_id
        .clone();
    let report = sp
        .plan
        .actions
        .iter()
        .find(|action| action.name == "report.pdf")
        .unwrap()
        .action_id
        .clone();
    let safe = sp.clone().select_actions(&[report]).unwrap();
    assert!(!safe.plan.needs_replace_confirmation);
    apply::check_ready(&fx.store, &safe, false).unwrap();
    let replace = sp.select_actions(&[song]).unwrap();
    assert!(replace.plan.needs_replace_confirmation);
    assert_eq!(
        apply::check_ready(&fx.store, &replace, false)
            .unwrap_err()
            .code,
        ErrorCode::InvalidInput
    );
}

impl Fixture {
    fn run<T>(&self, f: impl FnOnce(&Env<'_>) -> T) -> T {
        let trash = |p: &Path| {
            self.trashed.lock().unwrap().push(p.to_path_buf());
            let at = fp_fs::trash::move_to_folder(self.bin.path(), p)?;
            Ok(at.filter(|_| self.known.load(std::sync::atomic::Ordering::SeqCst)))
        };
        let env = Env {
            store: &self.store,
            sink: &self.rec,
            trash: &trash,
        };
        f(&env)
    }

    fn apply(
        &self,
        plan_id: &str,
        confirm: bool,
    ) -> Result<fp_core::events::OpCompleted, fp_core::AppError> {
        let sp = plan::StoredPlan::load(&self.store, plan_id)?;
        apply::check_ready(&self.store, &sp, confirm)?;
        assert!(self.store.plan_take(plan_id).unwrap());
        Ok(self.run(|env| apply::apply(env, "op-1", &sp, &CancellationToken::new())))
    }

    fn exists(&self, rel: &str) -> bool {
        self.root.join(rel).exists()
    }
}

#[test]
fn preview_apply_history_undo_round_trip() {
    let fx = fixture(&[
        ("Work/Q3 Deck.pptx", b"deck"),
        ("IMG_1.HEIC", b"img"),
        ("song.mp3", b"mp3"),
        ("Documents/already.pdf", b"pdf"),
    ]);
    let sp = fx.preview(ConflictPolicy::KeepBoth);
    let p = &sp.plan;
    assert_eq!(p.kind, PlanKind::Categorize);
    assert_eq!(
        p.action_count, 3,
        "already-sorted file isn't moved: {:?}",
        p.actions
    );
    assert_eq!(p.conflict_count, 0);
    assert!(!p.needs_replace_confirmation);
    assert!(!fx.exists("Images"), "preview changes nothing");

    let done = fx.apply(&p.plan_id, false).unwrap();
    assert_eq!(done.status, OperationStatus::Completed);
    assert_eq!(done.succeeded, 3);
    assert_eq!(
        fx.rec.names().last().map(String::as_str),
        Some(OP_COMPLETED)
    );
    assert!(
        fx.exists("Documents/Q3 Deck.pptx")
            && fx.exists("Images/IMG_1.HEIC")
            && fx.exists("Audio/song.mp3")
    );
    assert!(!fx.exists("IMG_1.HEIC"));

    // The scan follows the files.
    let recs = fx.store.files_for_scan(&fx.scan_id).unwrap();
    assert!(recs.iter().any(|r| r.rel_path == "Images/IMG_1.HEIC"));

    // A plan runs once.
    assert_eq!(
        plan::StoredPlan::load(&fx.store, &p.plan_id)
            .unwrap_err()
            .code,
        ErrorCode::InvalidInput
    );

    let page = history::list(&fx.store, &HistoryListRequest::default()).unwrap();
    assert_eq!(page.items.len(), 1);
    let row = &page.items[0];
    assert_eq!((row.item_count, row.succeeded, row.undoable), (3, 3, true));
    assert_eq!(row.detail, "3 files moved into category folders.");
    let det = history::detail(&fx.store, &detail_req("op-1")).unwrap();
    assert_eq!(det.items.len(), 3);
    assert!(det.items.iter().all(|i| i.outcome == ItemOutcome::Done));

    let chk = undo::check(&fx.store, "op-1").unwrap();
    let u = fx.run(|env| undo::undo(env, "op-undo", &chk, &CancellationToken::new()));
    assert_eq!(u.status, OperationStatus::Completed, "{u:?}");
    assert_eq!(u.succeeded, 3);
    assert!(fx.exists("Work/Q3 Deck.pptx") && fx.exists("IMG_1.HEIC") && fx.exists("song.mp3"));
    assert!(
        !fx.exists("Images") && !fx.exists("Audio"),
        "empty category folders removed"
    );
    assert!(
        fx.exists("Documents/already.pdf"),
        "pre-existing folder with files kept"
    );
    let recs = fx.store.files_for_scan(&fx.scan_id).unwrap();
    assert!(recs.iter().any(|r| r.rel_path == "IMG_1.HEIC"));

    let page = history::list(&fx.store, &HistoryListRequest::default()).unwrap();
    assert_eq!(page.items.len(), 2);
    assert_eq!(page.items[0].kind, OperationKind::Undo);
    assert!(!page.items[0].undoable);
    let orig = page
        .items
        .iter()
        .find(|o| o.operation_id == "op-1")
        .unwrap();
    assert_eq!(orig.status, OperationStatus::Undone);
    assert_eq!(
        undo::check(&fx.store, "op-1").unwrap_err().code,
        ErrorCode::UndoUnavailable
    );
}

#[test]
fn conflicts_keep_both_skip_and_replace() {
    let files: &[(&str, &[u8])] = &[
        ("a/IMG.HEIC", b"new-1"),
        ("b/IMG.HEIC", b"new-2"),
        ("Images/IMG.HEIC", b"old"),
    ];

    // Keep both: two incoming files with the same name plus an existing one.
    let fx = fixture(files);
    let sp = fx.preview(ConflictPolicy::KeepBoth);
    assert_eq!(sp.plan.conflict_count, 2);
    let names: Vec<_> = sp
        .plan
        .actions
        .iter()
        .filter_map(|a| a.conflict.as_ref()?.resolved_name.clone())
        .collect();
    assert_eq!(names, ["IMG (2).HEIC", "IMG (3).HEIC"]);
    fx.apply(&sp.plan.plan_id, false).unwrap();
    assert_eq!(fs::read(fx.root.join("Images/IMG.HEIC")).unwrap(), b"old");
    assert!(fx.exists("Images/IMG (2).HEIC") && fx.exists("Images/IMG (3).HEIC"));

    // Skip.
    let fx = fixture(files);
    let sp = fx.preview(ConflictPolicy::Skip);
    let done = fx.apply(&sp.plan.plan_id, false).unwrap();
    assert_eq!((done.succeeded, done.skipped), (0, 2));
    assert_eq!(done.status, OperationStatus::Completed);
    assert!(fx.exists("a/IMG.HEIC"));

    // Replace: needs confirmation; the second same-named file keeps both.
    let fx = fixture(files);
    let sp = fx.preview(ConflictPolicy::Replace);
    assert!(sp.plan.needs_replace_confirmation);
    let err = fx.apply(&sp.plan.plan_id, false).unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidInput);
    let done = fx.apply(&sp.plan.plan_id, true).unwrap();
    assert_eq!(done.succeeded, 2, "{done:?}");
    assert_eq!(fs::read(fx.root.join("Images/IMG.HEIC")).unwrap(), b"new-1");
    assert_eq!(
        fs::read(fx.root.join("Images/IMG (2).HEIC")).unwrap(),
        b"new-2"
    );
    assert_eq!(
        fx.trashed.lock().unwrap().len(),
        1,
        "the old file went to the Trash"
    );
    let det = history::detail(&fx.store, &detail_req("op-1")).unwrap();
    assert_eq!(
        det.items
            .iter()
            .filter(|i| i.action == ActionKind::Trash)
            .count(),
        1
    );
    // Undo puts the moved files back and restores the replaced one.
    let chk = undo::check(&fx.store, "op-1").unwrap();
    let u = fx.run(|env| undo::undo(env, "op-u", &chk, &CancellationToken::new()));
    assert_eq!(u.status, OperationStatus::Completed, "{u:?}");
    assert_eq!(u.succeeded, 3, "two moves back + one restore");
    assert_eq!(fs::read(fx.root.join("Images/IMG.HEIC")).unwrap(), b"old");
    assert_eq!(fs::read(fx.root.join("a/IMG.HEIC")).unwrap(), b"new-1");
    assert_eq!(fs::read(fx.root.join("b/IMG.HEIC")).unwrap(), b"new-2");

    // Where the Trash doesn't say (Windows), undo says to restore by hand.
    let fx = fixture(files);
    fx.known.store(false, std::sync::atomic::Ordering::SeqCst);
    let sp = fx.preview(ConflictPolicy::Replace);
    fx.apply(&sp.plan.plan_id, true).unwrap();
    let chk = undo::check(&fx.store, "op-1").unwrap();
    let u = fx.run(|env| undo::undo(env, "op-u", &chk, &CancellationToken::new()));
    assert!(u.detail.contains("still in the Trash"), "{}", u.detail);
}

#[test]
fn stale_plan_changes_nothing() {
    let fx = fixture(&[("a.pdf", b"one"), ("b.jpg", b"two")]);
    let sp = fx.preview(ConflictPolicy::KeepBoth);
    write(&fx.root, "b.jpg", b"edited after preview");
    let err = fx.apply(&sp.plan.plan_id, false).unwrap_err();
    assert_eq!(err.code, ErrorCode::PlanStale);
    assert!(
        fx.exists("a.pdf") && !fx.exists("Documents"),
        "all or nothing"
    );

    // Missing file is stale too.
    let fx = fixture(&[("a.pdf", b"one")]);
    let sp = fx.preview(ConflictPolicy::KeepBoth);
    fs::remove_file(fx.root.join("a.pdf")).unwrap();
    assert_eq!(
        fx.apply(&sp.plan.plan_id, false).unwrap_err().code,
        ErrorCode::PlanStale
    );
}

#[test]
fn unknown_and_revoked_are_refused() {
    let fx = fixture(&[("a.pdf", b"one")]);
    assert_eq!(
        plan::StoredPlan::load(&fx.store, "plan-nope")
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );
    let err = plan::categorize(
        &fx.store,
        &CategorizePreviewRequest {
            scan_id: "scan-nope".into(),
            dest_folder_id: None,
            kinds: None,
            conflict_policy: None,
            ..Default::default()
        },
    )
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);

    let sp = fx.preview(ConflictPolicy::KeepBoth);
    let folder = fx.store.folders_list().unwrap()[0].id.clone();
    fx.store.folder_revoke(&folder).unwrap();
    let sp2 = plan::StoredPlan::load(&fx.store, &sp.plan.plan_id).unwrap();
    assert_eq!(
        apply::check_ready(&fx.store, &sp2, false).unwrap_err().code,
        ErrorCode::PathNotAllowed
    );
}

#[test]
fn kinds_filter_and_dest_folder() {
    let fx = fixture(&[("a.pdf", b"1"), ("b.jpg", b"2")]);
    let other = tempfile::tempdir().unwrap();
    let dest = fx
        .store
        .folder_grant(&fp_fs::paths::canonicalize(other.path()).unwrap(), "Sorted")
        .unwrap();
    let sp = plan::categorize(
        &fx.store,
        &CategorizePreviewRequest {
            scan_id: fx.scan_id.clone(),
            dest_folder_id: Some(dest.id),
            kinds: Some(vec![FileKind::Image]),
            conflict_policy: None,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(sp.plan.action_count, 1);
    fx.apply(&sp.plan.plan_id, false).unwrap();
    assert!(other.path().join("Images/b.jpg").exists());
    assert!(fx.exists("a.pdf"));
    // Left the scanned folder: no longer in the scan's list.
    assert_eq!(fx.store.files_for_scan(&fx.scan_id).unwrap().len(), 1);
}

#[test]
fn undo_refused_when_a_file_changed() {
    let fx = fixture(&[("a.pdf", b"one"), ("b.jpg", b"two")]);
    let sp = fx.preview(ConflictPolicy::KeepBoth);
    fx.apply(&sp.plan.plan_id, false).unwrap();
    write(&fx.root, "Images/b.jpg", b"edited later on");
    let err = undo::check(&fx.store, "op-1").unwrap_err();
    assert_eq!(err.code, ErrorCode::UndoUnavailable);
    // The History list only runs the quick check (no disk access), so it
    // still offers Undo; opening the operation runs the full check.
    let row = &history::list(&fx.store, &HistoryListRequest::default())
        .unwrap()
        .items[0];
    assert!(row.undoable, "{row:?}");
    let det = history::detail(&fx.store, &detail_req("op-1")).unwrap();
    assert!(!det.summary.undoable);
    assert!(det
        .summary
        .undo_unavailable_reason
        .as_deref()
        .unwrap()
        .contains("1 file has been"));
}

#[test]
fn history_list_quick_check_uses_journal_state_only() {
    let fx = fixture(&[("a.pdf", b"a"), ("b.jpg", b"b")]);
    let sp = fx.preview(ConflictPolicy::KeepBoth);
    fx.apply(&sp.plan.plan_id, false).unwrap();
    // Every moved file deleted since: the list still offers Undo (it never
    // looks at the disk), but the full check, detail and Undo refuse.
    fs::remove_dir_all(fx.root.join("Images")).unwrap();
    fs::remove_dir_all(fx.root.join("Documents")).unwrap();
    let row = &history::list(&fx.store, &HistoryListRequest::default())
        .unwrap()
        .items[0];
    assert!(row.undoable && row.undo_unavailable_reason.is_none());
    let det = history::detail(&fx.store, &detail_req("op-1")).unwrap();
    assert!(!det.summary.undoable);
    assert_eq!(
        undo::check(&fx.store, "op-1").unwrap_err().code,
        ErrorCode::UndoUnavailable
    );
    // Later detail pages reuse the quick check.
    let mut later = detail_req("op-1");
    later.page.cursor = Some("o1".into());
    later.page.limit = Some(1);
    assert!(history::detail(&fx.store, &later).unwrap().summary.undoable);
}

#[test]
fn cancel_stops_between_files() {
    let fx = fixture(&[("a.pdf", b"1"), ("b.jpg", b"2")]);
    let sp = fx.preview(ConflictPolicy::KeepBoth);
    let s = plan::StoredPlan::load(&fx.store, &sp.plan.plan_id).unwrap();
    let t = CancellationToken::new();
    t.cancel();
    let done = fx.run(|env| apply::apply(env, "op-c", &s, &t));
    assert_eq!(done.status, OperationStatus::Cancelled);
    assert_eq!(done.succeeded, 0);
}

#[test]
fn crash_mid_apply_is_recovered() {
    let fx = fixture(&[("done.pdf", b"1"), ("todo.jpg", b"2"), ("linked.mp3", b"3")]);
    let r = &fx.root;
    fs::create_dir_all(r.join("Documents")).unwrap();
    fs::create_dir_all(r.join("Audio")).unwrap();
    // State a crash could leave: one move finished, one not started, one
    // half-done (new name linked, old not yet removed).
    fs::rename(r.join("done.pdf"), r.join("Documents/done.pdf")).unwrap();
    fs::hard_link(r.join("linked.mp3"), r.join("Audio/linked.mp3")).unwrap();
    fx.store
        .operation_insert(&OperationRecord {
            id: "op-x".into(),
            plan_id: None,
            kind: OperationKind::Categorize,
            title: "Organize".into(),
            status: OperationStatus::Running,
            started_at: fp_core::time::now(),
            finished_at: None,
            undo_of: None,
            detail: String::new(),
        })
        .unwrap();
    for (seq, (src, dst)) in [
        ("done.pdf", "Documents/done.pdf"),
        ("todo.jpg", "Images/todo.jpg"),
        ("linked.mp3", "Audio/linked.mp3"),
    ]
    .iter()
    .enumerate()
    {
        fx.store
            .journal_begin(
                "op-x",
                &JournalRow {
                    seq: seq as u32,
                    action: ActionKind::Move,
                    src: r.join(src).to_string_lossy().into(),
                    dst: Some(r.join(dst).to_string_lossy().into()),
                    size: 1,
                    mtime: None,
                    status: ItemOutcome::Pending,
                    error_code: None,
                },
            )
            .unwrap();
    }
    assert_eq!(recover::recover(&fx.store), 1);
    let det = history::detail(&fx.store, &detail_req("op-x")).unwrap();
    let outcomes: Vec<_> = det.items.iter().map(|i| i.outcome).collect();
    assert_eq!(
        outcomes,
        [ItemOutcome::Done, ItemOutcome::Failed, ItemOutcome::Failed]
    );
    assert_eq!(det.summary.status, OperationStatus::Partial);
    assert!(det.summary.detail.contains("Interrupted"));
    assert!(
        fx.exists("linked.mp3") && !fx.exists("Audio/linked.mp3"),
        "half-done move rolled back"
    );
    assert!(fx.exists("todo.jpg"));
    // The finished move can be undone.
    assert!(
        det.summary.undoable,
        "{:?}",
        det.summary.undo_unavailable_reason
    );
    assert_eq!(recover::recover(&fx.store), 0, "settled once");
}

#[test]
fn rescan_after_apply_matches_disk() {
    let fx = fixture(&[("a.pdf", b"1")]);
    let sp = fx.preview(ConflictPolicy::KeepBoth);
    fx.apply(&sp.plan.plan_id, false).unwrap();
    let new_scan = rescan(&fx.store, &fx.root);
    let recs = fx.store.files_for_scan(&new_scan).unwrap();
    assert_eq!(recs[0].rel_path, "Documents/a.pdf");
}

// ------------------------------------------------------------ duplicates

use fp_organize::{duplicates, rules};

fn set_mtime(p: &Path, days_ago: u64) {
    let t = std::time::SystemTime::now() - std::time::Duration::from_secs(days_ago * 86_400);
    fs::File::options()
        .write(true)
        .open(p)
        .unwrap()
        .set_modified(t)
        .unwrap();
}

fn find_dupes(fx: &Fixture) -> fp_core::events::OpCompleted {
    duplicates::find(
        &fx.store,
        &fx.rec,
        "op-find",
        &fx.scan_id,
        &CancellationToken::new(),
    )
}

fn allocated_recoverable_bytes(store: &Store, scan_id: &str, paths: &[String]) -> u64 {
    let files = store.files_for_scan(scan_id).unwrap();
    let mut identities = Vec::new();
    let allocations: Vec<u64> = paths
        .iter()
        .map(|path| {
            let file = files
                .iter()
                .find(|file| file.rel_path == *path)
                .unwrap_or_else(|| panic!("missing scanned fixture file {path}"));
            assert!(file.hard_link_count.is_none_or(|count| count == 1));
            if let Some(identity) = &file.file_identity {
                assert!(
                    !identities.contains(identity),
                    "fixture paths unexpectedly share a hard-link identity"
                );
                identities.push(identity.clone());
            }
            file.item.allocated_bytes.unwrap_or(file.item.size_bytes)
        })
        .collect();
    allocations.iter().sum::<u64>() - allocations.iter().max().copied().unwrap_or(0)
}

fn dup_fixture() -> Fixture {
    let big = vec![7u8; 100_000];
    let mut near = big.clone();
    near[99_999] = 8; // same size and first 64 KB, different content
    let dir = tempfile::tempdir().unwrap();
    let root = fp_fs::paths::canonicalize(dir.path()).unwrap();
    write(&root, "IMG.jpg", &big);
    write(&root, "copies/IMG copy.jpg", &big);
    write(&root, "IMG (1).jpg", &big);
    write(&root, "near.jpg", &near);
    write(&root, "a.txt", b"hello");
    write(&root, "b.txt", b"hello");
    write(&root, "c.txt", b"world!");
    write(&root, "empty1.txt", b"");
    write(&root, "empty2.txt", b"");
    set_mtime(&root.join("copies/IMG copy.jpg"), 30); // the oldest copy
    let store = Store::open_in_memory().unwrap();
    let scan_id = rescan(&store, &root);
    Fixture {
        _dir: dir,
        root,
        store,
        scan_id,
        rec: Recorder::default(),
        trashed: Mutex::new(vec![]),
        bin: tempfile::tempdir().unwrap(),
        known: std::sync::atomic::AtomicBool::new(true),
    }
}

#[test]
fn duplicate_detection_groups_and_suggests_oldest() {
    let fx = dup_fixture();
    assert!(
        duplicates::list(&fx.store, &fx.scan_id).unwrap().is_empty(),
        "nothing until checked"
    );
    let done = find_dupes(&fx);
    assert_eq!(done.status, OperationStatus::Completed, "{done:?}");
    assert_eq!(done.succeeded, 2, "{}", done.detail);
    assert!(fx.rec.names().iter().any(|n| n == "op://progress"));
    let groups = duplicates::list(&fx.store, &fx.scan_id).unwrap();
    assert_eq!(groups.len(), 2);
    let img = &groups[0];
    assert_eq!(
        img.files.len(),
        3,
        "near.jpg differs after 64 KB: not a duplicate"
    );
    assert_eq!(img.size_bytes, 100_000);
    let image_paths = ["IMG.jpg", "copies/IMG copy.jpg", "IMG (1).jpg"].map(str::to_string);
    assert_eq!(
        img.recoverable_bytes,
        allocated_recoverable_bytes(&fx.store, &fx.scan_id, &image_paths)
    );
    let keep = img
        .files
        .iter()
        .find(|f| f.id == img.suggested_keep_id)
        .unwrap();
    assert_eq!(keep.name, "IMG copy.jpg", "oldest copy suggested");
    assert_eq!(
        img.content_hash,
        blake3::hash(&vec![7u8; 100_000]).to_hex().to_string()
    );
    let txt = &groups[1];
    assert_eq!(
        txt.files
            .iter()
            .map(|f| f.name.as_str())
            .collect::<Vec<_>>(),
        ["a.txt", "b.txt"]
    );
    // Running again gives the same answer.
    find_dupes(&fx);
    assert_eq!(duplicates::list(&fx.store, &fx.scan_id).unwrap().len(), 2);
}

/// Bytes read by the last duplicate check (from its final progress event).
fn bytes_read(rec: &Recorder) -> u64 {
    rec.last("op://progress").unwrap()["bytesDone"]
        .as_u64()
        .unwrap()
}

#[test]
fn rescan_reuses_hashes_of_unchanged_files_only() {
    let fx = dup_fixture();
    find_dupes(&fx);
    // 3 IMG copies + near.jpg (64 KB, then all 100 KB each) + a/b.txt (5 B each).
    assert_eq!(bytes_read(&fx.rec), 4 * (65_536 + 100_000) + 10);

    // Same folder later: one new copy, one copy edited in place (same size,
    // new content and modified time), the rest untouched.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let big = vec![7u8; 100_000];
    write(&fx.root, "new copy.jpg", &big);
    let mut edited = big.clone();
    edited[0] = 9;
    write(&fx.root, "IMG (1).jpg", &edited);
    let scan2 = rescan(&fx.store, &fx.root);
    let rec = Recorder::default();
    let done = duplicates::find(
        &fx.store,
        &rec,
        "op-find-2",
        &scan2,
        &CancellationToken::new(),
    );
    assert_eq!(done.status, OperationStatus::Completed, "{done:?}");
    // Only the new and the edited file are read. The new copy's first 64 KB
    // matches the stored hash of the others, so it is hashed in full; the
    // edited one differs in its first 64 KB, so that is all that's read.
    assert_eq!(bytes_read(&rec), (65_536 + 100_000) + 65_536);
    let groups = duplicates::list(&fx.store, &scan2).unwrap();
    let names = |i: usize| {
        let mut n: Vec<&str> = groups[i].files.iter().map(|f| f.name.as_str()).collect();
        n.sort();
        n
    };
    assert_eq!(groups.len(), 2);
    assert_eq!(
        names(0),
        ["IMG copy.jpg", "IMG.jpg", "new copy.jpg"],
        "edited copy left out, new copy found"
    );
    assert_eq!(names(1), ["a.txt", "b.txt"]);
}

#[test]
fn duplicate_groups_are_paged_and_large_groups_capped() {
    let dir = tempfile::tempdir().unwrap();
    let root = fp_fs::paths::canonicalize(dir.path()).unwrap();
    for i in 0..60 {
        write(&root, &format!("many/copy {i:02}.bin"), &[1u8; 1000]);
    }
    set_mtime(&root.join("many/copy 37.bin"), 30); // oldest: the one to keep
    write(&root, "big1.bin", &[2u8; 50_000]);
    write(&root, "big2.bin", &[2u8; 50_000]);
    write(&root, "small1.bin", &[3u8; 10]);
    write(&root, "small2.bin", &[3u8; 10]);
    let store = Store::open_in_memory().unwrap();
    let scan_id = rescan(&store, &root);
    let done = duplicates::find(
        &store,
        &Recorder::default(),
        "op-f",
        &scan_id,
        &CancellationToken::new(),
    );
    assert_eq!(done.succeeded, 3, "{}", done.detail);

    let req = |cursor: Option<String>| DuplicatesListRequest {
        scan_id: scan_id.clone(),
        page: PageRequest {
            cursor,
            limit: Some(2),
        },
        // These files are small: show every size.
        min_size_bytes: Some(0),
        ..Default::default()
    };
    let p1 = duplicates::page(&store, &req(None)).unwrap();
    assert_eq!((p1.group_count, p1.file_count), (3, 64));
    let many_paths: Vec<String> = (0..60).map(|i| format!("many/copy {i:02}.bin")).collect();
    let expected_recoverable_bytes = allocated_recoverable_bytes(&store, &scan_id, &many_paths)
        + allocated_recoverable_bytes(&store, &scan_id, &["big1.bin".into(), "big2.bin".into()])
        + allocated_recoverable_bytes(
            &store,
            &scan_id,
            &["small1.bin".into(), "small2.bin".into()],
        );
    assert_eq!(p1.recoverable_bytes, expected_recoverable_bytes);
    // The many-copy group has the largest estimated recovery.
    assert_eq!(p1.items[0].file_count, 60);
    assert_eq!(p1.items[0].files.len(), DUPLICATE_GROUP_FILES, "capped");
    assert_eq!(
        p1.items[0].files[0].name, "copy 37.bin",
        "suggested copy first"
    );
    assert_eq!(p1.items[0].suggested_keep_id, p1.items[0].files[0].id);
    assert_eq!(p1.items[1].size_bytes, 50_000);
    let p2 = duplicates::page(&store, &req(p1.next_cursor.clone())).unwrap();
    assert_eq!(p2.items.len(), 1);
    assert_eq!(p2.items[0].size_bytes, 10);
    assert!(p2.next_cursor.is_none());

    // A file beyond the listed 50 can still be chosen, and the whole group
    // is checked so at least one copy stays.
    let all = &duplicates::list(&store, &scan_id).unwrap()[0];
    assert_eq!(all.files.len(), 60);
    let ids: Vec<String> = all.files.iter().map(|f| f.id.clone()).collect();
    let preview = |ids: Vec<String>| {
        duplicates::preview(
            &store,
            &DuplicatesPreviewRequest {
                scan_id: scan_id.clone(),
                file_ids: ids,
                action: DuplicateAction::Trash,
                scope: None,
            },
        )
    };
    assert!(preview(ids.clone()).is_err(), "can't remove every copy");
    assert_eq!(preview(ids[1..].to_vec()).unwrap().plan.action_count, 59);
}

#[test]
fn files_changed_since_scan_are_skipped() {
    let fx = dup_fixture();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    write(&fx.root, "b.txt", b"HELLO"); // same size, new content and mtime
    let done = find_dupes(&fx);
    assert_eq!(done.skipped, 1, "{}", done.detail);
    assert_eq!(duplicates::list(&fx.store, &fx.scan_id).unwrap().len(), 1);
}

#[test]
fn duplicate_preview_keeps_a_copy_trash_and_undo() {
    let fx = dup_fixture();
    find_dupes(&fx);
    let g = duplicates::list(&fx.store, &fx.scan_id).unwrap().remove(0);
    let ids: Vec<String> = g.files.iter().map(|f| f.id.clone()).collect();
    let req = |file_ids: Vec<String>, action| DuplicatesPreviewRequest {
        scan_id: fx.scan_id.clone(),
        file_ids,
        action,
        scope: None,
    };

    let e = duplicates::preview(&fx.store, &req(ids.clone(), DuplicateAction::Trash)).unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidInput);
    assert_eq!(e.details.unwrap()["groupId"], g.group_id.as_str());
    assert_eq!(
        duplicates::preview(
            &fx.store,
            &req(vec!["file-x".into()], DuplicateAction::Trash)
        )
        .unwrap_err()
        .code,
        ErrorCode::InvalidInput
    );
    assert_eq!(
        duplicates::preview(&fx.store, &req(vec![], DuplicateAction::Trash))
            .unwrap_err()
            .code,
        ErrorCode::InvalidInput
    );

    let remove: Vec<String> = ids
        .iter()
        .filter(|i| **i != g.suggested_keep_id)
        .cloned()
        .collect();
    let sp = duplicates::preview(&fx.store, &req(remove.clone(), DuplicateAction::Trash)).unwrap();
    assert_eq!(sp.plan.kind, PlanKind::Duplicates);
    assert_eq!(sp.plan.title, "Move 2 duplicates to Trash");
    assert!(sp
        .plan
        .actions
        .iter()
        .all(|a| a.action == ActionKind::Trash && a.to.is_none()));
    let done = fx.apply(&sp.plan.plan_id, false).unwrap();
    assert_eq!(done.detail, "2 files moved to the Trash.");
    assert!(!fx.exists("IMG.jpg") && !fx.exists("IMG (1).jpg") && fx.exists("copies/IMG copy.jpg"));
    assert_eq!(fx.trashed.lock().unwrap().len(), 2);
    let names: Vec<String> = fx
        .store
        .files_for_scan(&fx.scan_id)
        .unwrap()
        .into_iter()
        .map(|f| f.item.name)
        .collect();
    assert!(
        !names.contains(&"IMG.jpg".to_string()),
        "trashed files leave the list"
    );
    assert_eq!(
        duplicates::list(&fx.store, &fx.scan_id).unwrap().len(),
        1,
        "only the txt group is left"
    );

    let chk = undo::check(&fx.store, "op-1").unwrap();
    let u = fx.run(|env| undo::undo(env, "op-u", &chk, &CancellationToken::new()));
    assert_eq!(
        (u.status, u.succeeded),
        (OperationStatus::Completed, 2),
        "{u:?}"
    );
    assert!(fx.exists("IMG.jpg") && fx.exists("IMG (1).jpg"));
    assert_eq!(
        duplicates::list(&fx.store, &fx.scan_id).unwrap()[0]
            .files
            .len(),
        3,
        "back in the list"
    );
}

#[test]
fn duplicate_plan_refused_if_kept_copy_disappears() {
    let fx = dup_fixture();
    find_dupes(&fx);
    let g = duplicates::list(&fx.store, &fx.scan_id)
        .unwrap()
        .pop()
        .unwrap(); // a.txt / b.txt
    let sp = duplicates::preview(
        &fx.store,
        &DuplicatesPreviewRequest {
            scan_id: fx.scan_id.clone(),
            file_ids: vec![g.files[1].id.clone()],
            action: DuplicateAction::Trash,
            scope: None,
        },
    )
    .unwrap();
    fs::remove_file(fx.root.join("a.txt")).unwrap(); // the kept copy
    assert_eq!(
        fx.apply(&sp.plan.plan_id, false).unwrap_err().code,
        ErrorCode::PlanStale
    );
    assert!(fx.exists("b.txt"), "the last copy is never removed");
}

#[test]
fn duplicates_to_review_folder_and_back() {
    let fx = dup_fixture();
    find_dupes(&fx);
    let g = duplicates::list(&fx.store, &fx.scan_id)
        .unwrap()
        .pop()
        .unwrap();
    let sp = duplicates::preview(
        &fx.store,
        &DuplicatesPreviewRequest {
            scan_id: fx.scan_id.clone(),
            file_ids: vec![g.files[1].id.clone()],
            action: DuplicateAction::MoveToReview,
            scope: None,
        },
    )
    .unwrap();
    assert_eq!(sp.plan.title, "Move 1 duplicate to review folder");
    fx.apply(&sp.plan.plan_id, false).unwrap();
    assert!(fx.exists("FilePorter Review/b.txt") && !fx.exists("b.txt"));
    let chk = undo::check(&fx.store, "op-1").unwrap();
    fx.run(|env| undo::undo(env, "op-u", &chk, &CancellationToken::new()));
    assert!(fx.exists("b.txt") && !fx.exists("FilePorter Review"));
}

#[test]
fn trash_undo_without_known_location_is_refused_with_reason() {
    let fx = dup_fixture();
    fx.known.store(false, std::sync::atomic::Ordering::SeqCst);
    find_dupes(&fx);
    let g = duplicates::list(&fx.store, &fx.scan_id)
        .unwrap()
        .pop()
        .unwrap();
    let sp = duplicates::preview(
        &fx.store,
        &DuplicatesPreviewRequest {
            scan_id: fx.scan_id.clone(),
            file_ids: vec![g.files[1].id.clone()],
            action: DuplicateAction::Trash,
            scope: None,
        },
    )
    .unwrap();
    fx.apply(&sp.plan.plan_id, false).unwrap();
    let e = undo::check(&fx.store, "op-1").unwrap_err();
    assert_eq!(e.code, ErrorCode::UndoUnavailable);
    assert!(e.message.contains("Restore it from there"), "{}", e.message);
}

// ----------------------------------------------------------------- rules

fn rule(conditions: Vec<RuleCondition>, action: RuleAction) -> Rule {
    Rule {
        id: None,
        name: "Test rule".into(),
        enabled: true,
        match_mode: RuleMatch::All,
        conditions,
        action,
        trigger: RuleTrigger::Manual,
        order: 0,
    }
}

fn save(fx: &Fixture, r: &Rule) -> String {
    let r = rules::validate(&fx.store, r).unwrap();
    fx.store.rule_save(&r).unwrap().unwrap().id.unwrap()
}

fn rule_plan(fx: &Fixture, id: &str) -> plan::StoredPlan {
    rules::preview(
        &fx.store,
        &RulePreviewRequest {
            rule_id: id.into(),
            scan_id: fx.scan_id.clone(),
            conflict_policy: None,
        },
    )
    .unwrap()
}

#[test]
fn rule_validation() {
    let fx = fixture(&[("a.pdf", b"1")]);
    let folder = fx.store.folders_list().unwrap()[0].id.clone();
    let mv = |dest: &str, seg: &str| RuleAction::Move {
        dest_folder_id: dest.into(),
        destination: vec![seg.into()],
    };
    let starts = vec![RuleCondition::NameStartsWith {
        values: vec!["Screenshot".into()],
    }];
    let check = |r: Rule| rules::validate(&fx.store, &r).unwrap_err();

    let e = check(rule(vec![], mv(&folder, "Shots")));
    assert_eq!(
        (e.code, e.details.unwrap()["field"].clone()),
        (ErrorCode::InvalidInput, serde_json::json!("conditions"))
    );
    assert_eq!(
        check(rule(starts.clone(), mv("fld-nope", "Shots"))).code,
        ErrorCode::PathNotAllowed
    );
    assert_eq!(
        check(rule(starts.clone(), mv(&folder, "../escape"))).code,
        ErrorCode::InvalidInput
    );
    assert_eq!(
        check(rule(
            starts.clone(),
            RuleAction::Rename {
                pattern: "same".into()
            }
        ))
        .code,
        ErrorCode::InvalidInput
    );
    assert_eq!(
        check(rule(
            starts.clone(),
            RuleAction::Rename {
                pattern: "a/{name}".into()
            }
        ))
        .code,
        ErrorCode::InvalidInput
    );
    assert_eq!(
        check(rule(
            vec![RuleCondition::NameContains {
                values: vec!["  ".into()]
            }],
            mv(&folder, "x")
        ))
        .code,
        ErrorCode::InvalidInput
    );
    assert_eq!(
        check(rule(
            vec![RuleCondition::OlderThan { days: 0 }],
            mv(&folder, "x")
        ))
        .code,
        ErrorCode::InvalidInput
    );
    assert_eq!(
        check(Rule {
            name: " ".into(),
            ..rule(starts.clone(), mv(&folder, "x"))
        })
        .code,
        ErrorCode::InvalidInput
    );
    let ok = rules::validate(
        &fx.store,
        &rule(
            vec![RuleCondition::Extension {
                values: vec![" .PDF ".into()],
            }],
            mv(&folder, "Docs"),
        ),
    )
    .unwrap();
    assert_eq!(
        ok.conditions[0],
        RuleCondition::Extension {
            values: vec!["pdf".into()]
        }
    );

    // Names Windows can't open or delete are refused with a reason.
    for seg in ["CON", "aux.txt", "Lpt1", "nul.tar.gz", "Shots.", "a<b"] {
        let e = check(rule(starts.clone(), mv(&folder, seg)));
        assert_eq!(e.code, ErrorCode::InvalidInput, "{seg}");
        assert!(e.message.starts_with("Check the folder names."), "{seg}");
    }
    let e = check(rule(starts.clone(), mv(&folder, "aux")));
    assert!(e.message.contains("reserved by Windows"), "{}", e.message);
    for pattern in ["{name}.", "{n}:{name}", "con.{n}"] {
        let e = check(rule(
            starts.clone(),
            RuleAction::Rename {
                pattern: pattern.into(),
            },
        ));
        assert_eq!(e.code, ErrorCode::InvalidInput, "{pattern}");
    }
}

#[test]
fn rule_results_are_safe_names_everywhere() {
    // Files a Mac allows, which Windows would refuse to open or delete. On
    // Windows itself a file named `nul` can't be made (writing it writes to
    // the null device), so only `aux.c` is there; fp_core::names' own tests
    // cover `nul`.
    let fx = fixture(&[("aux.c", b"1"), ("nul", b"2"), ("ok.txt", b"3")]);
    let id = save(
        &fx,
        &rule(
            vec![RuleCondition::NameContains {
                values: vec!["u".into()],
            }],
            RuleAction::Rename {
                pattern: "{name}".into(),
            },
        ),
    );
    let sp = rule_plan(&fx, &id);
    let mut to: Vec<String> = sp
        .plan
        .actions
        .iter()
        .map(|a| {
            Path::new(a.to.as_deref().unwrap())
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    to.sort();
    let want: &[&str] = if cfg!(windows) {
        &["aux_.c"]
    } else {
        &["aux_.c", "nul_"]
    };
    assert_eq!(to, want);
    // A rule saved before names were checked is refused with the reason.
    let folder = fx.store.folders_list().unwrap()[0].id.clone();
    let mut r = rules::validate(
        &fx.store,
        &rule(
            vec![RuleCondition::Extension {
                values: vec!["txt".into()],
            }],
            RuleAction::Move {
                dest_folder_id: folder.clone(),
                destination: vec!["Docs".into()],
            },
        ),
    )
    .unwrap();
    r.action = RuleAction::Move {
        dest_folder_id: folder,
        destination: vec!["CON".into()],
    };
    let id = fx.store.rule_save(&r).unwrap().unwrap().id.unwrap();
    let req = RulePreviewRequest {
        rule_id: id,
        scan_id: fx.scan_id.clone(),
        conflict_policy: None,
    };
    let e = rules::preview(&fx.store, &req).unwrap_err();
    assert!(e.message.contains("reserved by Windows"), "{}", e.message);
}

#[test]
fn rule_matching_conditions() {
    let fx = fixture(&[
        ("Screenshot 1.png", b"1"),
        ("old.zip", b"1234567890"),
        ("Notes.TXT", b"1"),
    ]);
    set_mtime(&fx.root.join("old.zip"), 400);
    let scan_id = rescan(&fx.store, &fx.root);
    let files = fx.store.files_for_scan(&scan_id).unwrap();
    let f = |n: &str| files.iter().find(|f| f.item.name == n).unwrap();
    let now = std::time::SystemTime::now();
    let r = |c: RuleCondition| {
        rule(
            vec![c],
            RuleAction::Rename {
                pattern: "{name}".into(),
            },
        )
    };
    assert!(rules::matches(
        &r(RuleCondition::NameStartsWith {
            values: vec!["screenshot".into()]
        }),
        f("Screenshot 1.png"),
        now
    ));
    assert!(rules::matches(
        &r(RuleCondition::NameContains {
            values: vec!["SHOT".into()]
        }),
        f("Screenshot 1.png"),
        now
    ));
    assert!(rules::matches(
        &r(RuleCondition::Extension {
            values: vec!["txt".into()]
        }),
        f("Notes.TXT"),
        now
    ));
    assert!(rules::matches(
        &r(RuleCondition::OlderThan { days: 365 }),
        f("old.zip"),
        now
    ));
    assert!(!rules::matches(
        &r(RuleCondition::OlderThan { days: 365 }),
        f("Notes.TXT"),
        now
    ));
    assert!(rules::matches(
        &r(RuleCondition::LargerThan { bytes: 5 }),
        f("old.zip"),
        now
    ));
    assert!(rules::matches(
        &r(RuleCondition::Kind {
            values: vec![FileKind::Archive]
        }),
        f("old.zip"),
        now
    ));
    // All conditions must match.
    let both = rule(
        vec![
            RuleCondition::Kind {
                values: vec![FileKind::Archive],
            },
            RuleCondition::LargerThan { bytes: 100 },
        ],
        RuleAction::Rename {
            pattern: "{n}".into(),
        },
    );
    assert!(!rules::matches(&both, f("old.zip"), now));
    assert_eq!(
        rules::render_name("{date} {name}", f("Notes.TXT"), 1),
        format!(
            "{} Notes.TXT",
            plan::local_date(f("Notes.TXT").item.modified_at.as_deref().unwrap()).unwrap()
        ),
        "local date, like the date folders"
    );
    assert_eq!(
        rules::render_name("Trip_{n}", f("Screenshot 1.png"), 7),
        "Trip_7.png"
    );
    assert_eq!(
        rules::render_name("{name}-{n}.{ext}", f("old.zip"), 2),
        "old-2.zip"
    );
}

#[test]
fn move_rule_to_another_folder_then_undo() {
    let fx = fixture(&[
        ("Screenshot 1.png", b"1"),
        ("Screenshot 2.png", b"2"),
        ("notes.txt", b"3"),
    ]);
    let pics = tempfile::tempdir().unwrap();
    let pics_root = fp_fs::paths::canonicalize(pics.path()).unwrap();
    let dest = fx.store.folder_grant(&pics_root, "Pictures").unwrap();
    write(&pics_root, "Screenshots/Screenshot 2.png", b"existing");
    let id = save(
        &fx,
        &rule(
            vec![RuleCondition::NameStartsWith {
                values: vec!["Screenshot".into()],
            }],
            RuleAction::Move {
                dest_folder_id: dest.id,
                destination: vec!["Screenshots".into()],
            },
        ),
    );
    let sp = rule_plan(&fx, &id);
    assert_eq!(
        (sp.plan.kind, sp.plan.action_count, sp.plan.conflict_count),
        (PlanKind::Rule, 2, 1)
    );
    let done = fx.apply(&sp.plan.plan_id, false).unwrap();
    assert_eq!(done.detail, "2 files moved.");
    assert!(pics_root.join("Screenshots/Screenshot 1.png").exists());
    assert_eq!(
        fs::read(pics_root.join("Screenshots/Screenshot 2.png")).unwrap(),
        b"existing"
    );
    assert!(pics_root.join("Screenshots/Screenshot 2 (2).png").exists());
    assert_eq!(
        fx.store.files_for_scan(&fx.scan_id).unwrap().len(),
        1,
        "moved out of the scanned folder"
    );
    let chk = undo::check(&fx.store, "op-1").unwrap();
    fx.run(|env| undo::undo(env, "op-u", &chk, &CancellationToken::new()));
    assert!(fx.exists("Screenshot 1.png") && fx.exists("Screenshot 2.png"));
    assert_eq!(
        fx.store.files_for_scan(&fx.scan_id).unwrap().len(),
        3,
        "back in the list"
    );
    // A second preview of the same rule after undo works again.
    assert_eq!(rule_plan(&fx, &id).plan.action_count, 2);
}

#[test]
fn copy_rule_and_undo_trashes_the_copies() {
    let fx = fixture(&[("a.pdf", b"aaa"), ("b.pdf", b"bbb"), ("c.txt", b"c")]);
    let folder = fx.store.folders_list().unwrap()[0].id.clone();
    let id = save(
        &fx,
        &rule(
            vec![RuleCondition::Extension {
                values: vec!["pdf".into()],
            }],
            RuleAction::Copy {
                dest_folder_id: folder,
                destination: vec!["Backup".into(), "PDFs".into()],
            },
        ),
    );
    let sp = rule_plan(&fx, &id);
    assert!(sp.plan.actions.iter().all(|a| a.action == ActionKind::Copy));
    let done = fx.apply(&sp.plan.plan_id, false).unwrap();
    assert_eq!(done.detail, "2 files copied.");
    assert!(fx.exists("a.pdf") && fx.exists("Backup/PDFs/a.pdf"));
    assert_eq!(fs::read(fx.root.join("Backup/PDFs/b.pdf")).unwrap(), b"bbb");
    assert_eq!(
        fx.store.files_for_scan(&fx.scan_id).unwrap().len(),
        5,
        "copies join the list"
    );
    // Copies are already in place: the rule doesn't copy them again.
    assert_eq!(
        rule_plan(&fx, &id)
            .plan
            .actions
            .iter()
            .filter(|a| a.from.contains("Backup"))
            .count(),
        0
    );
    let chk = undo::check(&fx.store, "op-1").unwrap();
    let u = fx.run(|env| undo::undo(env, "op-u", &chk, &CancellationToken::new()));
    assert_eq!(u.succeeded, 2);
    assert!(!fx.exists("Backup/PDFs/a.pdf") && fx.exists("a.pdf"));
    assert_eq!(fx.store.files_for_scan(&fx.scan_id).unwrap().len(), 3);
}

#[test]
fn rename_rule_and_undo() {
    let fx = fixture(&[
        ("IMG_1.jpg", b"1"),
        ("IMG_2.jpg", b"2"),
        ("Trip_2.jpg", b"x"),
    ]);
    let id = save(
        &fx,
        &rule(
            vec![RuleCondition::NameStartsWith {
                values: vec!["IMG_".into()],
            }],
            RuleAction::Rename {
                pattern: "Trip_{n}".into(),
            },
        ),
    );
    let sp = rule_plan(&fx, &id);
    assert!(sp
        .plan
        .actions
        .iter()
        .all(|a| a.action == ActionKind::Rename));
    let names: Vec<_> = sp
        .plan
        .actions
        .iter()
        .map(|a| a.to.clone().unwrap())
        .collect();
    assert!(names[0].ends_with("Trip_1.jpg"));
    assert!(
        names[1].ends_with("Trip_2 (2).jpg"),
        "clash with an existing file keeps both: {names:?}"
    );
    fx.apply(&sp.plan.plan_id, false).unwrap();
    assert!(fx.exists("Trip_1.jpg") && fx.exists("Trip_2 (2).jpg") && !fx.exists("IMG_1.jpg"));
    assert!(fx
        .store
        .files_for_scan(&fx.scan_id)
        .unwrap()
        .iter()
        .any(|f| f.item.name == "Trip_1.jpg"));
    let chk = undo::check(&fx.store, "op-1").unwrap();
    fx.run(|env| undo::undo(env, "op-u", &chk, &CancellationToken::new()));
    assert!(fx.exists("IMG_1.jpg") && fx.exists("IMG_2.jpg") && fx.exists("Trip_2.jpg"));
}

#[test]
fn deleted_rule_and_revoked_destination() {
    let fx = fixture(&[("a.pdf", b"1")]);
    let other = tempfile::tempdir().unwrap();
    let dest = fx
        .store
        .folder_grant(&fp_fs::paths::canonicalize(other.path()).unwrap(), "Other")
        .unwrap();
    let id = save(
        &fx,
        &rule(
            vec![RuleCondition::Extension {
                values: vec!["pdf".into()],
            }],
            RuleAction::Move {
                dest_folder_id: dest.id.clone(),
                destination: vec![],
            },
        ),
    );
    fx.store.folder_revoke(&dest.id).unwrap();
    let e = rules::preview(
        &fx.store,
        &RulePreviewRequest {
            rule_id: id.clone(),
            scan_id: fx.scan_id.clone(),
            conflict_policy: None,
        },
    )
    .unwrap_err();
    assert_eq!(e.code, ErrorCode::PathNotAllowed);
    fx.store.rule_delete(&id).unwrap();
    let e = rules::preview(
        &fx.store,
        &RulePreviewRequest {
            rule_id: id,
            scan_id: fx.scan_id.clone(),
            conflict_policy: None,
        },
    )
    .unwrap_err();
    assert_eq!(e.code, ErrorCode::NotFound);
}

/// Closing and reopening the app keeps History, Undo and the duplicate
/// results: everything lives in the database file, nothing only in memory.
#[test]
fn history_undo_and_duplicates_survive_a_restart() {
    let db_dir = tempfile::tempdir().unwrap();
    let db = db_dir.path().join("fileporter.db");
    let mut fx = dup_fixture();
    // Same files, but on a database file instead of in memory.
    fx.store = Store::open(&db).unwrap();
    fx.scan_id = rescan(&fx.store, &fx.root);
    find_dupes(&fx);
    let g = duplicates::list(&fx.store, &fx.scan_id).unwrap().remove(0);
    let remove: Vec<String> = g
        .files
        .iter()
        .map(|f| f.id.clone())
        .filter(|i| *i != g.suggested_keep_id)
        .collect();
    let sp = duplicates::preview(
        &fx.store,
        &DuplicatesPreviewRequest {
            scan_id: fx.scan_id.clone(),
            file_ids: remove,
            action: DuplicateAction::Trash,
            scope: None,
        },
    )
    .unwrap();
    let done = fx.apply(&sp.plan.plan_id, false).unwrap();
    assert_eq!(done.succeeded, 2);
    let groups_before = duplicates::list(&fx.store, &fx.scan_id).unwrap().len();

    // Quit and start again.
    fx.store = Store::open(&db).unwrap();

    let page = history::list(&fx.store, &HistoryListRequest::default()).unwrap();
    assert_eq!(page.items.len(), 1, "History is kept");
    let row = &page.items[0];
    assert_eq!(row.operation_id, "op-1");
    assert_eq!(row.status, OperationStatus::Completed);
    assert!(row.undoable, "Undo is still offered after a restart");
    assert_eq!(
        history::detail(&fx.store, &detail_req("op-1"))
            .unwrap()
            .items
            .len(),
        2
    );

    assert_eq!(fx.store.scan_latest().unwrap().unwrap().scan_id, fx.scan_id);
    let dup = duplicates::page(
        &fx.store,
        &DuplicatesListRequest {
            scan_id: fx.scan_id.clone(),
            min_size_bytes: Some(0),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(dup.checked, "no need to check for duplicates again");
    assert_eq!(dup.items.len(), groups_before);

    let chk = undo::check(&fx.store, "op-1").unwrap();
    let u = fx.run(|env| undo::undo(env, "op-u", &chk, &CancellationToken::new()));
    assert_eq!(
        (u.status, u.succeeded),
        (OperationStatus::Completed, 2),
        "{u:?}"
    );
    assert!(fx.exists("IMG.jpg") && fx.exists("IMG (1).jpg"));

    fx.store = Store::open(&db).unwrap();
    let page = history::list(&fx.store, &HistoryListRequest::default()).unwrap();
    assert_eq!(page.items.len(), 2);
    assert_eq!(page.items[1].status, OperationStatus::Undone);
}

// ------------------------------------------------------------ tabs (0.7.0)

impl Fixture {
    fn preview_with(&self, req: CategorizePreviewRequest) -> plan::StoredPlan {
        plan::categorize(
            &self.store,
            &CategorizePreviewRequest {
                scan_id: self.scan_id.clone(),
                ..req
            },
        )
        .unwrap()
    }

    fn undo_items(
        &self,
        op: &str,
        undo_op: &str,
        ids: Option<Vec<String>>,
    ) -> fp_core::events::OpCompleted {
        let chk = undo::check_items(&self.store, op, ids.as_deref()).unwrap();
        self.run(|env| undo::undo(env, undo_op, &chk, &CancellationToken::new()))
    }
}

#[test]
fn organise_by_date_and_undo_removes_date_folders() {
    let fx = fixture(&[("a.pdf", b"a"), ("b.jpg", b"b")]);
    set_mtime(&fx.root.join("a.pdf"), 400);
    let scan = rescan(&fx.store, &fx.root);
    let sp = plan::categorize(
        &fx.store,
        &CategorizePreviewRequest {
            scan_id: scan,
            layout: Some(OrganizeLayout::Date),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(sp.plan.title.ends_with("by date"), "{}", sp.plan.title);
    for a in &sp.plan.actions {
        let to = PathBuf::from(a.to.as_deref().unwrap());
        let month = to.parent().unwrap();
        let year = month.parent().unwrap();
        assert_eq!(year.parent().unwrap(), fx.root);
        assert_eq!(year.file_name().unwrap().len(), 4, "{to:?}");
        let m = month.file_name().unwrap().to_string_lossy().into_owned();
        assert!(m.as_bytes()[2] == b' ', "{m}");
    }
    let a_to = sp
        .plan
        .actions
        .iter()
        .find(|a| a.name == "a.pdf")
        .and_then(|a| a.to.clone())
        .unwrap();
    fx.apply(&sp.plan.plan_id, false).unwrap();
    assert!(Path::new(&a_to).exists());
    let u = fx.undo_items("op-1", "op-undo", None);
    assert_eq!(u.status, OperationStatus::Completed);
    assert!(fx.exists("a.pdf") && fx.exists("b.jpg"));
    let left: Vec<_> = fs::read_dir(&fx.root)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(left.len(), 2, "year and month folders removed: {left:?}");
}

#[test]
fn organise_leaves_out_excluded_folders_and_projects() {
    let fx = fixture(&[
        ("report.pdf", b"r"),
        ("Work/Clients/contract.pdf", b"c"),
        ("Work/notes.txt", b"n"),
        ("site/package.json", b"{}"),
        ("site/src/app.js", b"js"),
        ("tool/node_modules/x/index.js", b"x"),
    ]);
    let names = |sp: &plan::StoredPlan| {
        let mut n: Vec<String> = sp.plan.actions.iter().map(|a| a.name.clone()).collect();
        n.sort();
        n
    };
    let sp = fx.preview_with(CategorizePreviewRequest {
        exclude_paths: Some(vec!["work/clients".into()]),
        ..Default::default()
    });
    assert_eq!(names(&sp), ["notes.txt", "report.pdf"]);
    assert_eq!(sp.plan.skipped_projects, Some(2));
    // The stored plan carries the count too.
    let loaded = plan::StoredPlan::load(&fx.store, &sp.plan.plan_id).unwrap();
    assert_eq!(loaded.plan.skipped_projects, Some(2));

    let all = fx.preview_with(CategorizePreviewRequest {
        include_projects: Some(true),
        ..Default::default()
    });
    assert_eq!(all.plan.action_count, 6);
    assert_eq!(all.plan.skipped_projects, None);

    let err = plan::categorize(
        &fx.store,
        &CategorizePreviewRequest {
            scan_id: fx.scan_id.clone(),
            exclude_paths: Some(vec!["../etc".into()]),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidInput);
}

#[test]
fn partial_undo_puts_back_chosen_files_and_their_replaced_copies() {
    let fx = fixture(&[
        ("a.pdf", b"aaa"),
        ("b.pdf", b"new"),
        ("Documents/b.pdf", b"old"),
        ("c.jpg", b"ccc"),
    ]);
    let sp = fx.preview(ConflictPolicy::Replace);
    fx.apply(&sp.plan.plan_id, true).unwrap();
    assert_eq!(fs::read(fx.root.join("Documents/b.pdf")).unwrap(), b"new");

    let det = history::detail(&fx.store, &detail_req("op-1")).unwrap();
    let id_of = |from_name: &str, action: ActionKind| {
        det.items
            .iter()
            .find(|i| {
                i.action == action
                    && std::path::Path::new(&i.from).file_name()
                        == Some(std::ffi::OsStr::new(from_name))
            })
            .and_then(|i| i.item_id.clone())
            .unwrap()
    };
    let b_move = id_of("b.pdf", ActionKind::Move);
    let a_move = id_of("a.pdf", ActionKind::Move);
    assert!(det.items.iter().all(|i| i.item_id.is_some()));

    // Bad choices are refused.
    for bad in [vec![], vec!["i999".to_string()], vec!["nope".to_string()]] {
        assert_eq!(
            undo::check_items(&fx.store, "op-1", Some(&bad))
                .unwrap_err()
                .code,
            ErrorCode::InvalidInput
        );
    }

    // Undo b only: the old Documents/b.pdf comes back from the Trash too.
    let u = fx.undo_items("op-1", "op-u1", Some(vec![b_move.clone()]));
    assert_eq!(u.status, OperationStatus::Completed, "{u:?}");
    assert_eq!(u.succeeded, 2);
    assert_eq!(fs::read(fx.root.join("b.pdf")).unwrap(), b"new");
    assert_eq!(fs::read(fx.root.join("Documents/b.pdf")).unwrap(), b"old");
    assert!(fx.exists("Documents/a.pdf") && fx.exists("Images/c.jpg"));
    assert!(
        undo::check_items(&fx.store, "op-u1", None).is_err(),
        "an undo can't be undone"
    );
    let op = fx.store.operation_get("op-1").unwrap().unwrap();
    assert_eq!(op.status, OperationStatus::PartiallyUndone);
    let row = history::list(&fx.store, &HistoryListRequest::default())
        .unwrap()
        .items
        .into_iter()
        .find(|o| o.operation_id == "op-1")
        .unwrap();
    assert!(row.undoable, "the rest can still be undone");
    let title = &fx.store.operation_get("op-u1").unwrap().unwrap().title;
    assert!(title.starts_with("Undo 2 files:"), "{title}");

    // Choosing it again: nothing left for those files.
    let e = undo::check_items(&fx.store, "op-1", Some(&[b_move])).unwrap_err();
    assert_eq!(e.code, ErrorCode::UndoUnavailable);

    // A changed file blocks only undo that includes it.
    fs::write(fx.root.join("Images/c.jpg"), b"edited!").unwrap();
    assert!(undo::check(&fx.store, "op-1").is_err());
    let u = fx.undo_items("op-1", "op-u2", Some(vec![a_move]));
    assert_eq!(u.status, OperationStatus::Completed);
    assert!(fx.exists("a.pdf"));
    assert_eq!(
        fx.store.operation_get("op-1").unwrap().unwrap().status,
        OperationStatus::PartiallyUndone
    );

    // Put c back as it was (same size and modified time); undoing the
    // rest finishes the operation.
    let t = fs::metadata(fx.root.join("Images/c.jpg"))
        .unwrap()
        .modified()
        .unwrap();
    fs::write(fx.root.join("Images/c.jpg"), b"ccc").unwrap();
    fs::File::options()
        .write(true)
        .open(fx.root.join("Images/c.jpg"))
        .unwrap()
        .set_modified(t)
        .unwrap();
    let u = fx.undo_items("op-1", "op-u3", None);
    assert_eq!((u.status, u.succeeded), (OperationStatus::Completed, 1));
    assert_eq!(
        fx.store.operation_get("op-1").unwrap().unwrap().status,
        OperationStatus::Undone
    );
}

#[test]
fn full_undo_after_partial_marks_operation_undone() {
    let fx = fixture(&[("a.pdf", b"a"), ("c.jpg", b"c")]);
    let sp = fx.preview(ConflictPolicy::KeepBoth);
    fx.apply(&sp.plan.plan_id, false).unwrap();
    let det = history::detail(&fx.store, &detail_req("op-1")).unwrap();
    let first = det.items[0].item_id.clone().unwrap();
    fx.undo_items("op-1", "op-u1", Some(vec![first]));
    let u = fx.undo_items("op-1", "op-u2", None);
    assert_eq!((u.status, u.succeeded), (OperationStatus::Completed, 1));
    assert_eq!(
        fx.store.operation_get("op-1").unwrap().unwrap().status,
        OperationStatus::Undone
    );
    assert!(fx.exists("a.pdf") && fx.exists("c.jpg"));
    let det = history::detail(&fx.store, &detail_req("op-1")).unwrap();
    assert!(det.items.iter().all(|i| i.outcome == ItemOutcome::Undone));
}

#[test]
fn pruned_operations_keep_counts_but_cannot_be_undone() {
    let fx = fixture(&[("a.pdf", b"a"), ("c.jpg", b"c")]);
    let sp = fx.preview(ConflictPolicy::KeepBoth);
    fx.apply(&sp.plan.plan_id, false).unwrap();
    assert_eq!(fx.store.lifetime_totals().unwrap().files_organised, 2);
    let tomorrow = fp_core::time::to_rfc3339(
        std::time::SystemTime::now() + std::time::Duration::from_secs(86_400),
    );
    assert_eq!(fx.store.history_prune(&tomorrow).unwrap(), 1);
    let page = history::list(&fx.store, &HistoryListRequest::default()).unwrap();
    let row = &page.items[0];
    assert_eq!((row.item_count, row.succeeded, row.undoable), (2, 2, false));
    assert!(
        row.undo_unavailable_reason
            .as_deref()
            .is_some_and(|r| r.contains("clean-up")),
        "{row:?}"
    );
    assert!(history::detail(&fx.store, &detail_req("op-1"))
        .unwrap()
        .items
        .is_empty());
    assert_eq!(fx.store.lifetime_totals().unwrap().files_organised, 2);
}

#[test]
fn history_filters_by_kind_and_text() {
    let fx = fixture(&[("a.pdf", b"a")]);
    let sp = fx.preview(ConflictPolicy::KeepBoth);
    fx.apply(&sp.plan.plan_id, false).unwrap();
    let list = |req: HistoryListRequest| history::list(&fx.store, &req).unwrap().items.len();
    assert_eq!(list(HistoryListRequest::default()), 1);
    assert_eq!(
        list(HistoryListRequest {
            kind: Some(OperationKind::Duplicates),
            ..Default::default()
        }),
        0
    );
    assert_eq!(
        list(HistoryListRequest {
            query: Some("ORGANIZE".into()),
            status: Some(OperationStatus::Completed),
            ..Default::default()
        }),
        1
    );
}

#[test]
fn any_of_rules_and_triggered_rules_respect_order() {
    let fx = fixture(&[
        ("Screenshot 1.png", b"1"),
        ("invoice.pdf", b"2"),
        ("notes.txt", b"3"),
    ]);
    let dest = fx.store.folders_list().unwrap()[0].id.clone();
    let mut any = rule(
        vec![
            RuleCondition::NameStartsWith {
                values: vec!["Screenshot".into()],
            },
            RuleCondition::Extension {
                values: vec!["pdf".into()],
            },
        ],
        RuleAction::Move {
            dest_folder_id: dest.clone(),
            destination: vec!["Sorted".into()],
        },
    );
    any.match_mode = RuleMatch::Any;
    any.trigger = RuleTrigger::OnChange;
    let any_id = save(&fx, &any);
    assert_eq!(rule_plan(&fx, &any_id).plan.action_count, 2);
    let mut all = any.clone();
    all.match_mode = RuleMatch::All;
    let all_id = save(&fx, &all);
    assert_eq!(rule_plan(&fx, &all_id).plan.action_count, 0);

    // A later triggered rule leaves files to an earlier one.
    let pdfs = rule(
        vec![RuleCondition::Extension {
            values: vec!["pdf".into(), "txt".into()],
        }],
        RuleAction::Move {
            dest_folder_id: dest,
            destination: vec!["Docs".into()],
        },
    );
    let first = fx.store.rule_get(&any_id).unwrap().unwrap();
    let sp = rules::preview_triggered(&fx.store, &pdfs, &fx.scan_id, std::slice::from_ref(&first))
        .unwrap()
        .unwrap();
    let names: Vec<_> = sp.plan.actions.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["notes.txt"]);
    assert!(
        fp_core::time::parse(&sp.plan.expires_at).unwrap()
            > std::time::SystemTime::now() + std::time::Duration::from_secs(3600),
        "suggestions wait longer than a preview"
    );
    // Nothing to do: no plan.
    let only_txt = rule(
        vec![RuleCondition::Extension {
            values: vec!["pdf".into()],
        }],
        pdfs.action.clone(),
    );
    assert!(
        rules::preview_triggered(&fx.store, &only_txt, &fx.scan_id, &[first])
            .unwrap()
            .is_none()
    );

    // Daily times are checked and tidied.
    let mut daily = pdfs.clone();
    daily.trigger = RuleTrigger::Daily {
        time: "7:05".into(),
    };
    assert_eq!(
        rules::validate(&fx.store, &daily).unwrap().trigger,
        RuleTrigger::Daily {
            time: "07:05".into()
        }
    );
    daily.trigger = RuleTrigger::Daily {
        time: "25:00".into(),
    };
    let e = rules::validate(&fx.store, &daily).unwrap_err();
    assert_eq!(e.details.unwrap()["field"], "trigger");
}

/// Rescans must match the disk exactly after edits, adds, deletes and
/// renames (of files and folders), and only unchanged files keep a hash.
#[test]
fn rescan_matches_disk_after_edits_adds_deletes_and_renames() {
    // Same sizes, so the duplicate check hashes every file.
    let fx = fixture(&[
        ("keep.txt", b"aaaa"),
        ("keep2.txt", b"aaaa"),
        ("edit.txt", b"bbbbbb"),
        ("gone.txt", b"cc"),
        ("gone2.txt", b"cc"),
        ("old name.txt", b"bbbbbb"),
        ("Folder/inner.txt", b"bbbbbb"),
    ]);
    find_dupes(&fx);
    let hashed = |scan: &str| {
        fx.store
            .files_for_scan(scan)
            .unwrap()
            .into_iter()
            .filter(|f| f.content_hash.is_some() || f.partial_hash.is_some())
            .map(|f| f.rel_path)
            .collect::<std::collections::BTreeSet<_>>()
    };
    let before = hashed(&fx.scan_id);
    assert_eq!(before.len(), 7);

    std::thread::sleep(std::time::Duration::from_millis(1100));
    write(&fx.root, "edit.txt", b"after, longer");
    write(&fx.root, "new.txt", b"new");
    fs::remove_file(fx.root.join("gone.txt")).unwrap();
    // gone2.txt stays but its twin is gone: it keeps its hash anyway.
    fs::rename(fx.root.join("old name.txt"), fx.root.join("new name.txt")).unwrap();
    fs::rename(fx.root.join("Folder"), fx.root.join("Renamed")).unwrap();
    let scan2 = rescan(&fx.store, &fx.root);

    let mut on_disk: Vec<(String, u64)> = Vec::new();
    fp_fs::scan(
        &fx.root,
        &Default::default(),
        &|| false,
        &mut |f| on_disk.push((f.rel_path.clone(), f.size_bytes)),
        &mut |_| {},
    )
    .unwrap();
    on_disk.sort();
    let mut listed: Vec<(String, u64)> = fx
        .store
        .files_for_scan(&scan2)
        .unwrap()
        .into_iter()
        .map(|f| (f.rel_path, f.item.size_bytes))
        .collect();
    listed.sort();
    assert_eq!(listed, on_disk);
    let names: Vec<&str> = listed.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names,
        [
            "Renamed/inner.txt",
            "edit.txt",
            "gone2.txt",
            "keep.txt",
            "keep2.txt",
            "new name.txt",
            "new.txt"
        ]
    );
    assert_eq!(listed[1].1, 13, "edited size");

    // Hashes carry over only for files at the same path, size and time.
    let after = hashed(&scan2);
    for p in &after {
        assert!(before.contains(p), "{p} kept a hash it shouldn't have");
    }
    assert!(!after.contains("edit.txt"));
    assert!(!after.contains("new name.txt"));
    assert!(!after.contains("Renamed/inner.txt"));
    assert!(after.contains("keep.txt") && after.contains("keep2.txt"));
    // Older scan rows are gone; its file IDs are never reused.
    assert!(fx.store.files_for_scan(&fx.scan_id).unwrap().is_empty());
    let old_ids: std::collections::HashSet<String> = fx
        .store
        .files_for_scan(&scan2)
        .unwrap()
        .into_iter()
        .map(|f| f.item.id)
        .collect();
    assert_eq!(old_ids.len(), 7);
}

// --------------------------------------------------------------- cleanup

fn ids_of(fx: &Fixture, rels: &[&str]) -> Vec<String> {
    let recs = fx.store.files_for_scan(&fx.scan_id).unwrap();
    rels.iter()
        .map(|r| {
            recs.iter()
                .find(|f| f.rel_path == *r)
                .unwrap_or_else(|| panic!("{r} not scanned"))
                .item
                .id
                .clone()
        })
        .collect()
}

fn cleanup_req(fx: &Fixture, rels: &[&str], action: CleanupAction) -> CleanupPreviewRequest {
    CleanupPreviewRequest {
        scan_id: fx.scan_id.clone(),
        file_ids: ids_of(fx, rels),
        action,
        dest_folder_id: None,
        archive_name: None,
    }
}

fn summary(fx: &Fixture, op: &str) -> OperationSummary {
    history::detail(&fx.store, &detail_req(op)).unwrap().summary
}

#[test]
fn insight_cleanup_rechecks_each_item_after_prior_mutations() {
    for revoke_grant in [false, true] {
        let fx = fixture(&[("a.tmp", b"a"), ("b.tmp", b"b")]);
        let mut sp = file_cleanup::preview(
            &fx.store,
            &cleanup_req(&fx, &["a.tmp", "b.tmp"], CleanupAction::Trash),
        )
        .unwrap();
        sp.insight_roots = vec![fx.root.clone()];
        sp.insight_policy_version = 1;
        apply::check_ready(&fx.store, &sp, false).unwrap();
        let second = sp.items[1].src.clone();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let trash = |path: &Path| {
            if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                if revoke_grant {
                    fx.store.folder_revoke(&sp.folder_ids[0]).unwrap();
                } else {
                    fs::write(&second, b"changed").unwrap();
                }
            }
            fp_fs::trash::move_to_folder(fx.bin.path(), path)
        };
        let env = Env {
            store: &fx.store,
            sink: &fx.rec,
            trash: &trash,
        };
        let done = apply::apply(&env, "op-insight-check", &sp, &CancellationToken::new());
        assert_eq!(
            (done.status, done.succeeded, done.failed),
            (OperationStatus::Partial, 1, 1)
        );
        assert!(second.exists());
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        let detail = history::detail(&fx.store, &detail_req("op-insight-check")).unwrap();
        assert_eq!(detail.items.len(), 2);
        assert_eq!(detail.items[1].outcome, ItemOutcome::Failed);
    }
}

#[test]
fn cleanup_trash_and_move_with_undo() {
    let fx = fixture(&[("a.tmp", b"a"), ("dl/b.crdownload", b"bb"), ("c.txt", b"c")]);
    let sp = file_cleanup::preview(
        &fx.store,
        &cleanup_req(&fx, &["a.tmp", "dl/b.crdownload"], CleanupAction::Trash),
    )
    .unwrap();
    assert_eq!(sp.plan.kind, PlanKind::Cleanup);
    assert_eq!(sp.plan.title, "Move 2 files to Trash");
    let done = fx.apply(&sp.plan.plan_id, false).unwrap();
    assert_eq!(
        (done.status, done.succeeded),
        (OperationStatus::Completed, 2)
    );
    assert!(!fx.exists("a.tmp") && !fx.exists("dl/b.crdownload"));
    let s = summary(&fx, "op-1");
    assert_eq!(
        (s.kind, s.item_count, s.succeeded, s.undoable),
        (OperationKind::Cleanup, 2, 2, true)
    );
    let chk = undo::check(&fx.store, "op-1").unwrap();
    let u = fx.run(|env| undo::undo(env, "op-u", &chk, &CancellationToken::new()));
    assert_eq!(u.status, OperationStatus::Completed, "{u:?}");
    assert!(fx.exists("a.tmp") && fx.exists("dl/b.crdownload"));

    // Move: into the review folder by default; a file already there is left out.
    let fx = fixture(&[("x.bin", b"x"), ("FilePorter Review/y.bin", b"y")]);
    let req = cleanup_req(
        &fx,
        &["x.bin", "FilePorter Review/y.bin"],
        CleanupAction::MoveToFolder,
    );
    let sp = file_cleanup::preview(&fx.store, &req).unwrap();
    assert_eq!(sp.plan.action_count, 1);
    assert_eq!(sp.plan.title, "Move 1 file to “FilePorter Review”");
    fx.apply(&sp.plan.plan_id, false).unwrap();
    assert!(fx.exists("FilePorter Review/x.bin"));
    let only_there = cleanup_req(
        &fx,
        &["FilePorter Review/y.bin"],
        CleanupAction::MoveToFolder,
    );
    assert_eq!(
        file_cleanup::preview(&fx.store, &only_there)
            .unwrap_err()
            .code,
        ErrorCode::InvalidInput
    );
}

#[test]
fn cleanup_validates_input_and_keeps_a_duplicate() {
    let fx = dup_fixture();
    let mut req = cleanup_req(&fx, &["a.txt"], CleanupAction::Trash);
    req.file_ids = vec![];
    assert_eq!(
        file_cleanup::preview(&fx.store, &req).unwrap_err().code,
        ErrorCode::InvalidInput
    );
    req.file_ids = vec!["fil-nope".into()];
    assert_eq!(
        file_cleanup::preview(&fx.store, &req).unwrap_err().code,
        ErrorCode::NotFound
    );
    let mut bad = cleanup_req(&fx, &["a.txt"], CleanupAction::Archive);
    for name in [
        "",
        "a/b",
        "..",
        &"x".repeat(121),
        "CON",
        "aux.zip",
        "nul.tar",
    ] {
        bad.archive_name = Some(name.into());
        let e = file_cleanup::preview(&fx.store, &bad).unwrap_err();
        assert_eq!(e.details.unwrap()["field"], "archiveName", "{name:?}");
    }
    // Before a duplicate check, both copies may go (nothing is known).
    assert!(file_cleanup::preview(
        &fx.store,
        &cleanup_req(&fx, &["a.txt", "b.txt"], CleanupAction::Trash)
    )
    .is_ok());
    find_dupes(&fx);
    for action in [CleanupAction::Trash, CleanupAction::Archive] {
        let e = file_cleanup::preview(&fx.store, &cleanup_req(&fx, &["a.txt", "b.txt"], action))
            .unwrap_err();
        assert!(e.details.unwrap()["groupId"]
            .as_str()
            .unwrap()
            .starts_with("dup-"));
    }
    // One copy is fine; the kept copy must still be there at apply time.
    let sp = file_cleanup::preview(
        &fx.store,
        &cleanup_req(&fx, &["a.txt"], CleanupAction::Trash),
    )
    .unwrap();
    fs::remove_file(fx.root.join("b.txt")).unwrap();
    assert_eq!(
        fx.apply(&sp.plan.plan_id, false).unwrap_err().code,
        ErrorCode::PlanStale
    );
    assert!(fx.exists("a.txt"));
}

fn zip_bytes(p: &Path) -> Vec<u8> {
    fs::read(p).unwrap()
}

fn contains(hay: &[u8], needle: &str) -> bool {
    hay.windows(needle.len()).any(|w| w == needle.as_bytes())
}

#[test]
fn archive_zips_verifies_trashes_and_undoes() {
    let fx = fixture(&[
        ("old/report.txt", &[b'r'; 5000]),
        ("old/photo.jpg", b"jpg"),
        ("note.md", b"n"),
    ]);
    let mut req = cleanup_req(
        &fx,
        &["old/report.txt", "old/photo.jpg", "note.md"],
        CleanupAction::Archive,
    );
    req.archive_name = Some("Old stuff.zip".into());
    let sp = file_cleanup::preview(&fx.store, &req).unwrap();
    assert_eq!(sp.plan.title, "Archive 3 files into “Old stuff.zip”");
    assert!(sp
        .plan
        .actions
        .iter()
        .all(|a| a.action == ActionKind::Archive
            && a.to.as_deref().unwrap().ends_with("Old stuff.zip")));
    assert!(!fx.exists("Old stuff.zip"), "preview changes nothing");

    let done = fx.apply(&sp.plan.plan_id, false).unwrap();
    assert_eq!(
        (done.status, done.succeeded),
        (OperationStatus::Completed, 3),
        "{done:?}"
    );
    assert_eq!(done.detail, "3 files archived into “Old stuff.zip”.");
    let zip = fx.root.join("Old stuff.zip");
    let bytes = zip_bytes(&zip);
    assert!(contains(&bytes, "old/report.txt") && contains(&bytes, "note.md"));
    assert!(!fx.exists("old/report.txt") && !fx.exists("note.md"));
    assert!(!fx.root.join("Old stuff.zip.fporter-tmp").exists());
    assert!(fx
        .rec
        .names()
        .iter()
        .any(|n| n == fp_core::events::OP_PROGRESS));

    // History: 3 items (the zip row isn't one), 4 rows.
    let det = history::detail(&fx.store, &detail_req("op-1")).unwrap();
    assert_eq!((det.summary.item_count, det.summary.succeeded), (3, 3));
    assert_eq!(det.items.len(), 4);
    assert_eq!(det.items[0].action, ActionKind::Archive);
    assert_eq!(det.items[0].item_id.as_deref(), Some("i0"));
    assert!(
        det.summary.undoable,
        "{:?}",
        det.summary.undo_unavailable_reason
    );
    // Previews: none for the zip or trashed originals.
    assert_eq!(
        history::item_thumbnail(&fx.store, "op-1", "i0").unwrap(),
        None
    );
    assert_eq!(
        history::item_thumbnail(&fx.store, "op-1", "i1").unwrap(),
        None
    );
    assert_eq!(
        history::item_thumbnail(&fx.store, "op-1", "x")
            .unwrap_err()
            .code,
        ErrorCode::InvalidInput
    );
    assert_eq!(
        history::item_thumbnail(&fx.store, "op-1", "i99")
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );

    // Undo: originals back, then the zip to the Trash.
    let chk = undo::check(&fx.store, "op-1").unwrap();
    let u = fx.run(|env| undo::undo(env, "op-u", &chk, &CancellationToken::new()));
    assert_eq!(u.status, OperationStatus::Completed, "{u:?}");
    assert!(fx.exists("old/report.txt") && fx.exists("old/photo.jpg") && fx.exists("note.md"));
    assert_eq!(
        fs::read(fx.root.join("old/report.txt")).unwrap(),
        vec![b'r'; 5000]
    );
    assert!(!zip.exists(), "zip moved to the Trash");
    assert!(fx.trashed.lock().unwrap().contains(&zip));
}

#[test]
fn archive_undo_needs_known_trash_locations_and_an_unchanged_zip() {
    let fx = fixture(&[("a.txt", b"a"), ("b.txt", b"b")]);
    fx.known.store(false, std::sync::atomic::Ordering::SeqCst);
    let sp = file_cleanup::preview(
        &fx.store,
        &cleanup_req(&fx, &["a.txt", "b.txt"], CleanupAction::Archive),
    )
    .unwrap();
    fx.apply(&sp.plan.plan_id, false).unwrap();
    let e = undo::check(&fx.store, "op-1").unwrap_err();
    assert_eq!(e.code, ErrorCode::UndoUnavailable);
    assert!(e.message.contains("the zip was kept"), "{}", e.message);

    let fx = fixture(&[("a.txt", b"a")]);
    let sp = file_cleanup::preview(
        &fx.store,
        &cleanup_req(&fx, &["a.txt"], CleanupAction::Archive),
    )
    .unwrap();
    fx.apply(&sp.plan.plan_id, false).unwrap();
    let zip = PathBuf::from(sp.plan.actions[0].to.clone().unwrap());
    fs::write(&zip, b"replaced by the user").unwrap();
    let e = undo::check(&fx.store, "op-1").unwrap_err();
    assert!(
        e.message.contains("zip was moved or changed"),
        "{}",
        e.message
    );
}

#[test]
fn archive_changes_nothing_when_it_cannot_finish() {
    // Stale before apply.
    let fx = fixture(&[("a.txt", b"a"), ("b.txt", b"b")]);
    let sp = file_cleanup::preview(
        &fx.store,
        &cleanup_req(&fx, &["a.txt", "b.txt"], CleanupAction::Archive),
    )
    .unwrap();
    write(&fx.root, "b.txt", b"bigger now");
    assert_eq!(
        fx.apply(&sp.plan.plan_id, false).unwrap_err().code,
        ErrorCode::PlanStale
    );

    // The zip's name taken between preview and apply: failed, nothing changed.
    let fx = fixture(&[("a.txt", b"a"), ("b.txt", b"b")]);
    let sp = file_cleanup::preview(
        &fx.store,
        &cleanup_req(&fx, &["a.txt", "b.txt"], CleanupAction::Archive),
    )
    .unwrap();
    let zip = PathBuf::from(sp.plan.actions[0].to.clone().unwrap());
    fs::write(&zip, b"someone else's").unwrap();
    let done = fx.apply(&sp.plan.plan_id, false).unwrap();
    assert_eq!(done.status, OperationStatus::Failed);
    assert_eq!(done.error.unwrap().code, ErrorCode::PlanStale);
    assert_eq!(fs::read(&zip).unwrap(), b"someone else's");
    assert!(fx.exists("a.txt") && fx.exists("b.txt"));
    assert!(fx.trashed.lock().unwrap().is_empty());
    assert!(undo::check(&fx.store, "op-1").is_err());

    // Cancelled while zipping.
    let fx = fixture(&[("a.txt", b"a")]);
    let sp = file_cleanup::preview(
        &fx.store,
        &cleanup_req(&fx, &["a.txt"], CleanupAction::Archive),
    )
    .unwrap();
    let t = CancellationToken::new();
    t.cancel();
    let done = fx.run(|env| apply::apply(env, "op-c", &sp, &t));
    assert_eq!(done.status, OperationStatus::Cancelled);
    assert!(fx.exists("a.txt") && !PathBuf::from(sp.plan.actions[0].to.clone().unwrap()).exists());
}

fn running_op(fx: &Fixture, id: &str) {
    fx.store
        .operation_insert(&OperationRecord {
            id: id.into(),
            plan_id: None,
            kind: OperationKind::Cleanup,
            title: "Archive".into(),
            status: OperationStatus::Running,
            started_at: fp_core::time::now(),
            finished_at: None,
            undo_of: None,
            detail: String::new(),
        })
        .unwrap();
}

#[test]
fn interrupted_archive_is_recovered() {
    let fx = fixture(&[("a.txt", b"a")]);
    // Crash while writing: a temp file, no zip.
    let zip = fx.root.join("A.zip");
    let tmp = fp_fs::archive::temp_path(&zip);
    fs::write(&tmp, b"partial").unwrap();
    running_op(&fx, "op-a");
    let row = |seq, action, src: &Path, dst: Option<&Path>| JournalRow {
        seq,
        action,
        src: src.to_string_lossy().into(),
        dst: dst.map(|d| d.to_string_lossy().into()),
        size: 0,
        mtime: None,
        status: ItemOutcome::Pending,
        error_code: None,
    };
    fx.store
        .journal_begin("op-a", &row(0, ActionKind::Archive, &zip, Some(&zip)))
        .unwrap();
    assert_eq!(recover::recover(&fx.store), 1);
    assert!(!tmp.exists() && fx.exists("a.txt"));
    let s = summary(&fx, "op-a");
    assert_eq!(s.status, OperationStatus::Failed);
    assert!(!s.undoable);

    // Crash after the zip got its name, before any original was trashed:
    // the zip is kept (it was verified) and undo can remove it.
    let fx = fixture(&[("a.txt", b"a")]);
    let zip = fx.root.join("B.zip");
    fs::write(&zip, b"a verified zip").unwrap();
    running_op(&fx, "op-b");
    fx.store
        .journal_begin("op-b", &row(0, ActionKind::Archive, &zip, Some(&zip)))
        .unwrap();
    recover::recover(&fx.store);
    let det = history::detail(&fx.store, &detail_req("op-b")).unwrap();
    assert_eq!(det.items[0].outcome, ItemOutcome::Done);
    assert!(
        det.summary.undoable,
        "{:?}",
        det.summary.undo_unavailable_reason
    );
    let chk = undo::check(&fx.store, "op-b").unwrap();
    let u = fx.run(|env| undo::undo(env, "op-u", &chk, &CancellationToken::new()));
    assert_eq!(u.status, OperationStatus::Completed, "{u:?}");
    assert!(!zip.exists() && fx.exists("a.txt"));
}

#[test]
fn large_cleanup_pages_history_and_undoes() {
    let files: Vec<(String, Vec<u8>)> = (0..150)
        .map(|i| (format!("tmp/f{i:03}.tmp"), vec![b'x'; i + 1]))
        .collect();
    let refs: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(n, b)| (n.as_str(), b.as_slice()))
        .collect();
    let fx = fixture(&refs);
    let rels: Vec<&str> = files.iter().map(|(n, _)| n.as_str()).collect();
    let sp =
        file_cleanup::preview(&fx.store, &cleanup_req(&fx, &rels, CleanupAction::Trash)).unwrap();
    assert_eq!(sp.plan.action_count, 150);
    assert_eq!(
        sp.clone().into_preview().actions.len(),
        PLAN_PREVIEW_ACTIONS
    );
    let done = fx.apply(&sp.plan.plan_id, false).unwrap();
    assert_eq!(done.succeeded, 150);
    let d1 = history::detail(
        &fx.store,
        &OperationDetailRequest {
            id: "op-1".into(),
            page: PageRequest {
                cursor: None,
                limit: Some(100),
            },
        },
    )
    .unwrap();
    assert_eq!((d1.summary.item_count, d1.items.len()), (150, 100));
    let d2 = history::detail(
        &fx.store,
        &OperationDetailRequest {
            id: "op-1".into(),
            page: PageRequest {
                cursor: d1.next_cursor,
                limit: Some(100),
            },
        },
    )
    .unwrap();
    assert_eq!(d2.items.len(), 50);
    assert!(d2.next_cursor.is_none());
    let chk = undo::check(&fx.store, "op-1").unwrap();
    let u = fx.run(|env| undo::undo(env, "op-u", &chk, &CancellationToken::new()));
    assert_eq!(u.succeeded, 150);
    assert!(rels.iter().all(|r| fx.exists(r)));
}

#[test]
fn sixty_copy_group_cleanup_and_undo() {
    let files: Vec<String> = (0..60).map(|i| format!("many/copy {i:02}.bin")).collect();
    let refs: Vec<(&str, &[u8])> = files
        .iter()
        .map(|n| (n.as_str(), &[5u8; 2000][..]))
        .collect();
    let fx = fixture(&refs);
    find_dupes(&fx);
    let all: Vec<&str> = files.iter().map(String::as_str).collect();
    assert!(
        file_cleanup::preview(&fx.store, &cleanup_req(&fx, &all, CleanupAction::Trash)).is_err()
    );
    let sp = file_cleanup::preview(
        &fx.store,
        &cleanup_req(&fx, &all[1..], CleanupAction::Trash),
    )
    .unwrap();
    assert_eq!(sp.keepers.len(), 1);
    let done = fx.apply(&sp.plan.plan_id, false).unwrap();
    assert_eq!(done.succeeded, 59);
    assert_eq!(summary(&fx, "op-1").item_count, 59);
    let chk = undo::check(&fx.store, "op-1").unwrap();
    let u = fx.run(|env| undo::undo(env, "op-u", &chk, &CancellationToken::new()));
    assert_eq!(u.succeeded, 59);
    assert!(all.iter().all(|r| fx.exists(r)));
}

#[test]
fn expired_plan_and_partial_failure_then_undo() {
    let fx = fixture(&[("a.tmp", b"a"), ("b.tmp", b"b"), ("c.tmp", b"c")]);
    let sp = file_cleanup::preview(
        &fx.store,
        &cleanup_req(
            &fx,
            &["a.tmp", "b.tmp", "c.tmp"],
            CleanupAction::MoveToFolder,
        ),
    )
    .unwrap();
    // Same plan, stored again as already expired.
    let mut old = sp.clone();
    old.plan.plan_id = "plan-old".into();
    old.plan.expires_at = "2000-01-01T00:00:00Z".into();
    old.save(&fx.store).unwrap();
    assert_eq!(
        plan::StoredPlan::load(&fx.store, "plan-old")
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );

    // A file vanishes after the check: that item fails, the rest succeed.
    let loaded = plan::StoredPlan::load(&fx.store, &sp.plan.plan_id).unwrap();
    apply::check_ready(&fx.store, &loaded, false).unwrap();
    fs::remove_file(fx.root.join("b.tmp")).unwrap();
    let done = fx.run(|env| apply::apply(env, "op-p", &loaded, &CancellationToken::new()));
    assert_eq!(
        (done.status, done.succeeded, done.failed),
        (OperationStatus::Partial, 2, 1)
    );
    let s = summary(&fx, "op-p");
    assert_eq!((s.item_count, s.succeeded, s.failed), (3, 2, 1));
    let chk = undo::check(&fx.store, "op-p").unwrap();
    let u = fx.run(|env| undo::undo(env, "op-u", &chk, &CancellationToken::new()));
    assert_eq!(
        (u.status, u.succeeded),
        (OperationStatus::Completed, 2),
        "{u:?}"
    );
    assert!(fx.exists("a.tmp") && fx.exists("c.tmp") && !fx.exists("FilePorter Review"));
}

#[test]
fn installer_suggestion_uses_cleanup_preview_history_and_undo() {
    let mut fx = fixture(&[
        ("Downloads/setup.dmg", b"installer"),
        ("Downloads/fresh.pkg", b"new"),
        ("Documents/other.dmg", b"other"),
    ]);
    set_mtime(&fx.root.join("Downloads/setup.dmg"), 8);
    set_mtime(&fx.root.join("Documents/other.dmg"), 8);
    fx.scan_id = rescan(&fx.store, &fx.root);
    let page = suggest::list(
        &fx.store,
        &SuggestionsListRequest {
            scan_id: fx.scan_id.clone(),
            kinds: Some(vec![SuggestionKind::Installer]),
            large_file_bytes: None,
            older_than_days: None,
            page: Default::default(),
        },
    )
    .unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].name, "setup.dmg");
    assert!(page.items[0].reason.contains("check"));
    let sp = file_cleanup::preview(
        &fx.store,
        &CleanupPreviewRequest {
            scan_id: fx.scan_id.clone(),
            file_ids: vec![page.items[0].file_id.clone()],
            action: CleanupAction::Trash,
            dest_folder_id: None,
            archive_name: None,
        },
    )
    .unwrap();
    assert!(fx.exists("Downloads/setup.dmg"));
    assert_eq!(
        fx.apply(&sp.plan.plan_id, false).unwrap().status,
        OperationStatus::Completed
    );
    assert!(!fx.exists("Downloads/setup.dmg"));
    assert!(history::list(&fx.store, &Default::default()).unwrap().items[0].undoable);
    let check = undo::check(&fx.store, "op-1").unwrap();
    let done =
        fx.run(|env| undo::undo(env, "op-undo-installer", &check, &CancellationToken::new()));
    assert_eq!(done.status, OperationStatus::Completed);
    assert!(fx.exists("Downloads/setup.dmg"));
}

#[test]
fn suggestions_list_pages_across_kinds_and_dismissals() {
    let big = vec![1u8; 1_500_000];
    let fx = fixture(&[
        ("video.mov", &big),
        ("x.tmp", b"t"),
        ("y.part", b"pp"),
        ("keep.txt", b"k"),
    ]);
    let req = |kinds: Option<Vec<SuggestionKind>>, cursor: Option<String>, limit| {
        SuggestionsListRequest {
            scan_id: fx.scan_id.clone(),
            kinds,
            large_file_bytes: Some(1_000_000),
            older_than_days: None,
            page: PageRequest {
                cursor,
                limit: Some(limit),
            },
        }
    };
    let p1 = suggest::list(&fx.store, &req(None, None, 2)).unwrap();
    assert!(!p1.duplicates_checked);
    assert_eq!(
        p1.totals.iter().map(|t| t.count).collect::<Vec<_>>(),
        [1, 2, 0, 0, 0]
    );
    assert_eq!(p1.items[0].kind, SuggestionKind::Large);
    assert_eq!(p1.items[0].reason, "Large file (1.5 MB)");
    assert_eq!(p1.items[1].kind, SuggestionKind::Temporary);
    let p2 = suggest::list(&fx.store, &req(None, p1.next_cursor.clone(), 2)).unwrap();
    assert_eq!(p2.items.len(), 1);
    assert!(p2.next_cursor.is_none());
    // Kinds in the order asked.
    let t = suggest::list(
        &fx.store,
        &req(
            Some(vec![SuggestionKind::Temporary, SuggestionKind::Large]),
            None,
            10,
        ),
    )
    .unwrap();
    assert_eq!(t.items[0].kind, SuggestionKind::Temporary);
    assert_eq!(t.items.last().unwrap().kind, SuggestionKind::Large);
    // Validation.
    let mut bad = req(None, None, 2);
    bad.large_file_bytes = Some(10);
    assert_eq!(
        suggest::list(&fx.store, &bad).unwrap_err().details.unwrap()["field"],
        "largeFileBytes"
    );
    let dup = req(
        Some(vec![SuggestionKind::Old, SuggestionKind::Old]),
        None,
        2,
    );
    assert!(suggest::list(&fx.store, &dup).is_err());
    // Dismiss and restore.
    let id = p1.items[0].suggestion_id.clone();
    let d = suggest::dismiss(&fx.store, std::slice::from_ref(&id)).unwrap();
    assert_eq!((d.changed, d.dismissed_total), (1, 1));
    assert_eq!(
        suggest::list(&fx.store, &req(None, None, 10))
            .unwrap()
            .totals[0]
            .count,
        0
    );
    assert!(suggest::dismiss(&fx.store, &["nope".into()]).is_err());
    let r = suggest::restore(
        &fx.store,
        &SuggestionsRestoreRequest {
            suggestion_ids: None,
            all: Some(true),
        },
    )
    .unwrap();
    assert_eq!((r.changed, r.dismissed_total), (1, 0));
    assert!(suggest::restore(&fx.store, &SuggestionsRestoreRequest::default()).is_err());
}

#[test]
fn duplicate_suggestions_follow_groups_and_never_list_the_kept_copy() {
    let fx = dup_fixture();
    let req = |cursor: Option<String>, limit| SuggestionsListRequest {
        scan_id: fx.scan_id.clone(),
        kinds: Some(vec![SuggestionKind::Duplicates]),
        large_file_bytes: None,
        older_than_days: None,
        page: PageRequest {
            cursor,
            limit: Some(limit),
        },
    };
    let before = suggest::list(&fx.store, &req(None, 10)).unwrap();
    assert!(!before.duplicates_checked && before.items.is_empty());
    find_dupes(&fx);
    let groups = duplicates::list(&fx.store, &fx.scan_id).unwrap();
    let keeps: Vec<&str> = groups
        .iter()
        .map(|g| g.suggested_keep_id.as_str())
        .collect();
    let all = suggest::list(&fx.store, &req(None, 50)).unwrap();
    assert!(all.duplicates_checked);
    let expected: u32 = groups.iter().map(|g| g.file_count - 1).sum();
    assert_eq!(all.totals[0].count, expected);
    assert_eq!(all.items.len() as u32, expected);
    assert!(all
        .items
        .iter()
        .all(|i| !keeps.contains(&i.file_id.as_str())));
    assert!(all
        .items
        .iter()
        .all(|i| keeps.contains(&i.keep_file_id.as_deref().unwrap())));
    // The biggest group (3 photo copies) comes first, as on the Duplicates screen.
    assert!(all.items[0].name.ends_with(".jpg"), "{}", all.items[0].name);
    assert!(
        all.items[0].reason.contains("(3 copies)"),
        "{}",
        all.items[0].reason
    );
    // Paging one at a time gives the same list.
    let mut paged = vec![];
    let mut cursor = None;
    loop {
        let p = suggest::list(&fx.store, &req(cursor, 1)).unwrap();
        paged.extend(p.items.into_iter().map(|i| i.file_id));
        match p.next_cursor {
            Some(c) => cursor = Some(c),
            None => break,
        }
    }
    assert_eq!(
        paged,
        all.items
            .iter()
            .map(|i| i.file_id.clone())
            .collect::<Vec<_>>()
    );
    // A dismissal is left out of rows and totals.
    suggest::dismiss(&fx.store, std::slice::from_ref(&all.items[0].suggestion_id)).unwrap();
    let after = suggest::list(&fx.store, &req(None, 50)).unwrap();
    assert_eq!(after.totals[0].count, expected - 1);
    assert_eq!(
        after.totals[0].bytes,
        all.totals[0].bytes - all.items[0].size_bytes
    );
    assert_eq!(after.items.len() as u32, expected - 1);
    assert!(after
        .items
        .iter()
        .all(|i| i.suggestion_id != all.items[0].suggestion_id));
}

#[test]
fn online_only_files_are_never_downloaded_by_a_plan() {
    let mut fx = fixture(&[
        ("cloud.pdf", b"stub"),
        ("local.pdf", b"here"),
        ("cloud.png", b"stub"),
    ]);
    fx.scan_id = rescan_marking(&fx.store, &fx.root, &["cloud.pdf", "cloud.png"]);
    let folder = fx.store.folders_list().unwrap()[0].id.clone();
    let pdfs = vec![RuleCondition::Extension {
        values: vec!["pdf".into()],
    }];
    let froms = |sp: &plan::StoredPlan| -> Vec<String> {
        let mut v: Vec<String> = sp.plan.actions.iter().map(|a| a.name.clone()).collect();
        v.sort();
        v
    };

    // A copy would download it: left out, and the preview says so.
    let copy = save(
        &fx,
        &rule(
            pdfs.clone(),
            RuleAction::Copy {
                dest_folder_id: folder.clone(),
                destination: vec!["Backup".into()],
            },
        ),
    );
    let sp = rule_plan(&fx, &copy);
    assert_eq!(froms(&sp), ["local.pdf"]);
    assert_eq!(sp.plan.skipped_online_only, Some(1));

    // A move on the same drive is a rename: kept.
    let mv = save(
        &fx,
        &rule(
            pdfs.clone(),
            RuleAction::Move {
                dest_folder_id: folder,
                destination: vec!["PDFs".into()],
            },
        ),
    );
    let sp = rule_plan(&fx, &mv);
    assert_eq!(froms(&sp), ["cloud.pdf", "local.pdf"]);
    assert_eq!(sp.plan.skipped_online_only, None);
    let rn = save(
        &fx,
        &rule(
            pdfs,
            RuleAction::Rename {
                pattern: "{name}-{n}".into(),
            },
        ),
    );
    assert_eq!(rule_plan(&fx, &rn).plan.action_count, 2);

    // Organising on the same drive keeps them too.
    let sp = fx.preview(ConflictPolicy::KeepBoth);
    assert_eq!(sp.plan.action_count, 3);
    assert_eq!(sp.plan.skipped_online_only, None);
}

/// Shift a file's modified time by `secs` (negative: earlier).
fn shift_mtime(p: &Path, secs: i64) {
    let m = fs::metadata(p).unwrap().modified().unwrap();
    let d = std::time::Duration::from_secs(secs.unsigned_abs());
    let t = if secs < 0 { m - d } else { m + d };
    fs::File::options()
        .write(true)
        .open(p)
        .unwrap()
        .set_modified(t)
        .unwrap();
}

#[test]
fn daylight_saving_on_fat_drives_does_not_make_a_plan_stale() {
    // FAT/exFAT keep local time: a clock change between preview and apply
    // moves every file by exactly an hour; 2-second steps round too.
    let fx = fixture(&[("a.pdf", b"one"), ("b.jpg", b"two"), ("c.mp3", b"3")]);
    let sp = fx.preview(ConflictPolicy::KeepBoth);
    shift_mtime(&fx.root.join("a.pdf"), 3600);
    shift_mtime(&fx.root.join("b.jpg"), -3600);
    shift_mtime(&fx.root.join("c.mp3"), 2);
    let done = fx.apply(&sp.plan.plan_id, false).unwrap();
    assert_eq!(done.succeeded, 3, "{done:?}");
    // Undo tolerates the same (the files moved back).
    shift_mtime(&fx.root.join("Documents/a.pdf"), -3600);
    assert!(undo::check(&fx.store, "op-1").is_ok());

    // Any other difference is a change.
    let fx = fixture(&[("a.pdf", b"one")]);
    let sp = fx.preview(ConflictPolicy::KeepBoth);
    shift_mtime(&fx.root.join("a.pdf"), 3601);
    assert_eq!(
        fx.apply(&sp.plan.plan_id, false).unwrap_err().code,
        ErrorCode::PlanStale
    );
    let fx = fixture(&[("a.pdf", b"one")]);
    let sp = fx.preview(ConflictPolicy::KeepBoth);
    shift_mtime(&fx.root.join("a.pdf"), 5);
    assert_eq!(
        fx.apply(&sp.plan.plan_id, false).unwrap_err().code,
        ErrorCode::PlanStale
    );
}
