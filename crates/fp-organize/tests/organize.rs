//! Plan → apply → history → undo against a real temp folder.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use fp_core::dto::*;
use fp_core::events::{Recorder, OP_COMPLETED};
use fp_core::ErrorCode;
use fp_organize::apply::{self, Env};
use fp_organize::{history, plan, recover, undo};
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
    let root = fs::canonicalize(dir.path()).unwrap();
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
    store.files_insert(&scan_id, &found).unwrap();
    store
        .scan_complete(
            &scan_id,
            ScanCounts {
                files: found.len() as u32,
                folders: 0,
                bytes: 0,
                skipped: 0,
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
        .folder_grant(&fs::canonicalize(other.path()).unwrap(), "Sorted")
        .unwrap();
    let sp = plan::categorize(
        &fx.store,
        &CategorizePreviewRequest {
            scan_id: fx.scan_id.clone(),
            dest_folder_id: Some(dest.id),
            kinds: Some(vec![FileKind::Image]),
            conflict_policy: None,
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
    let row = &history::list(&fx.store, &HistoryListRequest::default())
        .unwrap()
        .items[0];
    assert!(!row.undoable);
    assert!(row
        .undo_unavailable_reason
        .as_deref()
        .unwrap()
        .contains("1 file has been"));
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

fn dup_fixture() -> Fixture {
    let big = vec![7u8; 100_000];
    let mut near = big.clone();
    near[99_999] = 8; // same size and first 64 KB, different content
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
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
    assert_eq!(img.recoverable_bytes, 200_000);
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
    let root = fs::canonicalize(dir.path()).unwrap();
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
    };
    let p1 = duplicates::page(&store, &req(None)).unwrap();
    assert_eq!((p1.group_count, p1.file_count), (3, 64));
    assert_eq!(p1.recoverable_bytes, 59 * 1000 + 50_000 + 10);
    // Most space to free first: 59 x 1000 bytes, then 50,000.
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
        conditions,
        action,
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
            &f("Notes.TXT").item.modified_at.clone().unwrap()[..10]
        )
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
    let pics_root = fs::canonicalize(pics.path()).unwrap();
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
        .folder_grant(&fs::canonicalize(other.path()).unwrap(), "Other")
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
