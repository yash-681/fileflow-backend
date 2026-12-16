//! Project-aware duplicates, keep policies, exclusions, kept groups,
//! regenerable folders, whole-folder duplicates and the cross-folder scope,
//! against real temp folders.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use fp_core::dto::*;
use fp_core::events::Recorder;
use fp_core::ErrorCode;
use fp_fs::scan::rel_to_path;
use fp_organize::apply::{self, Env};
#[cfg(unix)]
use fp_organize::history;
use fp_organize::{cleanup, duplicates, file_cleanup, plan, undo};
use fp_store::scans::ScanCounts;
use fp_store::Store;
use tokio_util::sync::CancellationToken;

struct Fx {
    _dirs: Vec<tempfile::TempDir>,
    roots: Vec<PathBuf>,
    store: Store,
    scans: Vec<String>,
    bin: tempfile::TempDir,
    known: AtomicBool,
    ops: std::sync::atomic::AtomicU32,
}

fn write(root: &Path, rel: &str, body: &[u8]) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, body).unwrap();
}

fn set_age(p: &Path, days: u64) {
    let t = std::time::SystemTime::now() - std::time::Duration::from_secs(days * 86_400);
    fs::File::options()
        .write(true)
        .open(p)
        .unwrap()
        .set_modified(t)
        .unwrap();
}

/// Scan `root` (granting it if needed); returns the new scan id.
fn scan(store: &Store, root: &Path) -> String {
    scan_with_hidden(store, root, false)
}

fn scan_with_hidden(store: &Store, root: &Path, include_hidden: bool) -> String {
    let folder = match store
        .folders_list()
        .unwrap()
        .into_iter()
        .find(|f| f.path == root)
    {
        Some(f) => f,
        None => store
            .folder_grant(root, &root.file_name().unwrap().to_string_lossy())
            .unwrap(),
    };
    let id = fp_core::ids::new_id("scan");
    store
        .scan_create(&id, "op-scan", &folder.id, false)
        .unwrap();
    let mut found = vec![];
    fp_fs::scan(
        root,
        &fp_fs::scan::ScanOptions {
            include_hidden,
            ..Default::default()
        },
        &|| false,
        &mut |f| found.push(f),
        &mut |_| {},
    )
    .unwrap();
    store.files_insert(&id, &found).unwrap();
    store
        .scan_complete(
            &id,
            ScanCounts {
                files: found.len() as u32,
                ..Default::default()
            },
        )
        .unwrap();
    id
}

/// One folder per entry of `trees`, each scanned.
fn fx(trees: &[&[(&str, Vec<u8>)]]) -> Fx {
    fx_with(Store::open_in_memory().unwrap(), vec![], trees)
}

/// [`fx`] with the database in a file, so reads use the read-only
/// connections as in the app.
fn fx_disk(trees: &[&[(&str, Vec<u8>)]]) -> Fx {
    let d = tempfile::tempdir().unwrap();
    let store = Store::open(&d.path().join("fileporter.db")).unwrap();
    fx_with(store, vec![d], trees)
}

fn fx_with(store: Store, mut dirs: Vec<tempfile::TempDir>, trees: &[&[(&str, Vec<u8>)]]) -> Fx {
    let mut roots = vec![];
    let mut scans = vec![];
    for files in trees {
        let d = tempfile::tempdir().unwrap();
        let root = fp_fs::paths::canonicalize(d.path()).unwrap();
        for (rel, body) in files.iter() {
            write(&root, rel, body);
        }
        dirs.push(d);
        roots.push(root);
    }
    for r in &roots {
        scans.push(scan(&store, r));
    }
    Fx {
        _dirs: dirs,
        roots,
        store,
        scans,
        bin: tempfile::tempdir().unwrap(),
        known: AtomicBool::new(true),
        ops: std::sync::atomic::AtomicU32::new(0),
    }
}

impl Fx {
    fn root(&self) -> &Path {
        &self.roots[0]
    }
    fn scan_id(&self) -> &str {
        &self.scans[0]
    }
    fn find(&self, scope: DuplicateScope, ex: &DuplicateExclusions) {
        let done = duplicates::find_scoped(
            &self.store,
            &Recorder::default(),
            "op-find",
            self.scan_id(),
            scope,
            ex,
            &CancellationToken::new(),
        );
        assert_eq!(done.status, OperationStatus::Completed, "{done:?}");
    }
    fn rescan(&mut self) {
        self.scans[0] = scan(&self.store, &self.roots[0].clone());
    }
    fn page(&self, f: impl FnOnce(&mut DuplicatesListRequest)) -> DuplicatesPage {
        self.page_ex(f, &DuplicateExclusions::default()).unwrap()
    }
    fn page_ex(
        &self,
        f: impl FnOnce(&mut DuplicatesListRequest),
        ex: &DuplicateExclusions,
    ) -> Result<DuplicatesPage, fp_core::AppError> {
        let mut r = DuplicatesListRequest {
            scan_id: self.scan_id().to_string(),
            ..Default::default()
        };
        f(&mut r);
        duplicates::page_with(&self.store, &r, ex)
    }
    fn run<T>(&self, f: impl FnOnce(&Env<'_>) -> T) -> T {
        let trash = |p: &Path| {
            let at = fp_fs::trash::move_to_folder(self.bin.path(), p)?;
            Ok(at.filter(|_| self.known.load(Ordering::SeqCst)))
        };
        let env = Env {
            store: &self.store,
            sink: &Recorder::default(),
            trash: &trash,
        };
        f(&env)
    }
    /// Apply a plan; returns the operation id and its result.
    fn apply(
        &self,
        sp: &plan::StoredPlan,
    ) -> Result<(String, fp_core::events::OpCompleted), fp_core::AppError> {
        let sp = plan::StoredPlan::load(&self.store, &sp.plan.plan_id)?;
        apply::check_ready(&self.store, &sp, false)?;
        assert!(self.store.plan_take(&sp.plan.plan_id).unwrap());
        let n = self.ops.fetch_add(1, Ordering::SeqCst) + 1;
        let op = format!("op-{n}");
        let done = self.run(|env| apply::apply(env, &op, &sp, &CancellationToken::new()));
        Ok((op, done))
    }
    fn undo(&self, op: &str) -> fp_core::events::OpCompleted {
        let chk = undo::check(&self.store, op).unwrap();
        self.run(|env| undo::undo(env, "op-undo", &chk, &CancellationToken::new()))
    }
    fn exists(&self, rel: &str) -> bool {
        self.root().join(rel).exists()
    }
}

fn bytes(n: usize, b: u8) -> Vec<u8> {
    vec![b; n]
}

fn names(g: &DuplicateGroup) -> Vec<&str> {
    g.files.iter().map(|f| f.name.as_str()).collect()
}

fn all_contexts() -> Option<Vec<CopyContext>> {
    Some(vec![
        CopyContext::User,
        CopyContext::Project,
        CopyContext::Dependency,
    ])
}

// ------------------------------------------------------ project-aware

fn project_tree() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("photo.jpg", bytes(100_000, 1)),
        ("Pictures/photo.jpg", bytes(100_000, 1)),
        ("report.pdf", bytes(90_000, 2)),
        ("old/report (1).pdf", bytes(90_000, 2)),
        ("a/tool.py", bytes(80_000, 3)),
        ("b/helper.py", bytes(80_000, 3)),
        ("web/package.json", b"{}".to_vec()),
        ("web/src/logo.png", bytes(70_000, 4)),
        ("api/go.mod", b"module api".to_vec()),
        ("api/assets/logo.png", bytes(70_000, 4)),
        ("web/node_modules/ms/LICENSE", bytes(1_000, 5)),
        ("web/node_modules/debug/LICENSE", bytes(1_000, 5)),
        ("web/node_modules/@s/x/LICENSE", bytes(1_000, 5)),
        ("x.txt", bytes(10, 6)),
        ("y.txt", bytes(10, 6)),
    ]
}

#[test]
fn groups_get_context_confidence_reason_and_default_filters() {
    let f = fx(&[&project_tree()]);
    f.find(DuplicateScope::Scan, &Default::default());

    // Default: user files of at least 64 KB.
    let p = f.page(|_| {});
    assert!(p.checked);
    assert_eq!(p.group_count, 3, "{:?}", p.items);
    assert_eq!(p.file_count, 6);
    let files = f.store.files_for_scan(f.scan_id()).unwrap();
    let allocated = |path: &str| {
        let file = files.iter().find(|file| file.rel_path == path).unwrap();
        assert!(file.hard_link_count.is_none_or(|count| count == 1));
        file.item.allocated_bytes.unwrap_or(file.item.size_bytes)
    };
    let expected_recoverable_bytes = [
        ("photo.jpg", "Pictures/photo.jpg"),
        ("report.pdf", "old/report (1).pdf"),
        ("a/tool.py", "b/helper.py"),
    ]
    .into_iter()
    .map(|(first, second)| allocated(first).min(allocated(second)))
    .sum::<u64>();
    assert_eq!(p.recoverable_bytes, expected_recoverable_bytes);
    assert_eq!(p.small_group_count, 1, "x.txt / y.txt hidden by size");
    assert_eq!(p.kept_group_count, 0);
    let counts: Vec<(CopyContext, u32, u32)> = p
        .context_counts
        .iter()
        .map(|c| (c.context, c.group_count, c.file_count))
        .collect();
    assert_eq!(
        counts,
        [
            (CopyContext::User, 4, 8),
            (CopyContext::Project, 1, 2),
            (CopyContext::Dependency, 1, 3)
        ]
    );

    let photo = &p.items[0];
    assert_eq!(photo.context, CopyContext::User);
    assert_eq!(photo.confidence, DuplicateConfidence::Safe);
    assert!(photo.preselect);
    assert_eq!(
        photo.reason,
        "Same photo saved twice in 2 different folders"
    );
    let report = &p.items[1];
    assert_eq!(report.confidence, DuplicateConfidence::Safe);
    assert_eq!(report.reason, "“report (1).pdf” is a copy of “report.pdf”");
    let code = &p.items[2];
    assert_eq!(code.confidence, DuplicateConfidence::Review);
    assert!(!code.preselect);
    assert_eq!(
        code.reason,
        "Same code file saved twice in 2 different folders"
    );

    // Project and dependency groups, every size.
    let p = f.page(|r| {
        r.contexts = Some(vec![CopyContext::Project, CopyContext::Dependency]);
        r.min_size_bytes = Some(0);
    });
    assert_eq!(p.group_count, 2);
    let proj = &p.items[0];
    assert_eq!(proj.context, CopyContext::Project);
    assert_eq!(proj.confidence, DuplicateConfidence::Keep);
    assert!(!proj.preselect);
    assert_eq!(
        proj.reason,
        "2 copies of logo.png in 2 different code projects"
    );
    let dep = &p.items[1];
    assert_eq!(dep.context, CopyContext::Dependency);
    assert_eq!(
        dep.reason,
        "3 copies of LICENSE, each inside a different npm package"
    );
    // Default selection is unchanged: oldest copy suggested, listed first.
    assert_eq!(dep.files[0].id, dep.suggested_keep_id);

    // minSizeBytes 0 shows the tiny user group too.
    let p = f.page(|r| r.min_size_bytes = Some(0));
    assert_eq!((p.group_count, p.small_group_count), (4, 0));
    // Paging over the filtered set.
    let p1 = f.page(|r| {
        r.contexts = all_contexts();
        r.min_size_bytes = Some(0);
        r.page.limit = Some(4);
    });
    assert_eq!(p1.group_count, 6);
    let p2 = f.page(|r| {
        r.contexts = all_contexts();
        r.min_size_bytes = Some(0);
        r.page.limit = Some(4);
        r.page.cursor = p1.next_cursor.clone();
    });
    assert_eq!((p1.items.len(), p2.items.len()), (4, 2));
    assert!(p2.next_cursor.is_none());
}

#[test]
fn applied_changes_rebuild_the_groups() {
    let f = fx(&[&project_tree()]);
    f.find(DuplicateScope::Scan, &Default::default());
    let g = f.page(|_| {}).items.remove(0);
    let extra: Vec<String> = g
        .files
        .iter()
        .filter(|x| x.id != g.suggested_keep_id)
        .map(|x| x.id.clone())
        .collect();
    let sp = duplicates::preview(
        &f.store,
        &DuplicatesPreviewRequest {
            scan_id: f.scan_id().into(),
            file_ids: extra,
            action: DuplicateAction::Trash,
            scope: None,
        },
    )
    .unwrap();
    let (op, _) = f.apply(&sp).unwrap();
    assert_eq!(f.page(|_| {}).group_count, 2, "the photo group is gone");
    f.undo(&op);
    assert_eq!(f.page(|_| {}).group_count, 3, "and back after undo");
}

/// Every group of the set with its files, and the totals, as JSON.
fn snapshot(f: &Fx, scope: DuplicateScope) -> String {
    let p = f.page(|r| {
        r.scope = Some(scope);
        r.contexts = all_contexts();
        r.min_size_bytes = Some(0);
        r.include_kept = Some(true);
        r.page.limit = Some(200);
    });
    serde_json::to_string(&p).unwrap()
}

/// After a plan, only the changed groups are built again, and the set is
/// the same as one built from scratch; so is it after undo.
#[test]
fn applied_changes_update_their_groups_like_a_full_build() {
    let mut tree = project_tree();
    tree.push(("c/photo copy.jpg", bytes(100_000, 1)));
    tree.push(("d/report.pdf", bytes(90_000, 2)));
    tree.push(("e/report.pdf", bytes(90_000, 2)));
    let other = [("photo.jpg", bytes(100_000, 1)), ("z.txt", bytes(10, 6))];
    let f = fx_disk(&[&tree, &other]);
    for scope in [DuplicateScope::Scan, DuplicateScope::AllFolders] {
        f.find(scope, &Default::default());
    }
    let full = |scope| {
        f.store.dup_sets_mark_stale(f.scan_id()).unwrap();
        snapshot(&f, scope)
    };
    let before = [
        snapshot(&f, DuplicateScope::Scan),
        snapshot(&f, DuplicateScope::AllFolders),
    ];

    // Trash a copy from the two biggest groups.
    let p = f.page(|r| r.contexts = all_contexts());
    let ids: Vec<String> = p.items[..2].iter().map(|g| g.files[1].id.clone()).collect();
    let sp = duplicates::preview(
        &f.store,
        &DuplicatesPreviewRequest {
            scan_id: f.scan_id().into(),
            file_ids: ids,
            action: DuplicateAction::Trash,
            scope: None,
        },
    )
    .unwrap();
    let (op, _) = f.apply(&sp).unwrap();
    for scope in [DuplicateScope::Scan, DuplicateScope::AllFolders] {
        assert_eq!(
            f.store
                .dup_set_state(if scope == DuplicateScope::Scan {
                    f.scan_id()
                } else {
                    "all"
                })
                .unwrap()
                .map(|s| s.1),
            Some(true)
        );
        let updated = snapshot(&f, scope);
        assert_eq!(updated, full(scope), "{scope:?}: same as a full build");
    }
    assert_ne!(snapshot(&f, DuplicateScope::Scan), before[0]);

    f.undo(&op);
    assert_eq!(
        snapshot(&f, DuplicateScope::Scan),
        before[0],
        "undo brings it back"
    );
    assert_eq!(snapshot(&f, DuplicateScope::AllFolders), before[1]);
    assert_eq!(full(DuplicateScope::Scan), before[0]);
}

/// Removing a project's marker file changes other groups' context, so
/// the groups are built again whole.
#[test]
fn removing_a_project_marker_rebuilds_every_group() {
    let f = fx_disk(&[&project_tree()]);
    f.find(DuplicateScope::Scan, &Default::default());
    let logo = |f: &Fx| {
        f.page(|r| r.contexts = Some(vec![CopyContext::Project, CopyContext::User]))
            .items
            .into_iter()
            .find(|g| g.files[0].name == "logo.png")
            .unwrap()
            .reason
    };
    assert_eq!(
        logo(&f),
        "2 copies of logo.png in 2 different code projects"
    );
    let marker = f
        .store
        .files_for_scan(f.scan_id())
        .unwrap()
        .into_iter()
        .find(|x| x.rel_path == "web/package.json")
        .unwrap();
    let sp = file_cleanup::preview(
        &f.store,
        &CleanupPreviewRequest {
            scan_id: f.scan_id().into(),
            file_ids: vec![marker.item.id],
            action: CleanupAction::Trash,
            dest_folder_id: None,
            archive_name: None,
        },
    )
    .unwrap();
    f.apply(&sp).unwrap();
    assert!(!f.exists("web/package.json"));
    let after = logo(&f);
    assert_ne!(after, "2 copies of logo.png in 2 different code projects");
    let now = snapshot(&f, DuplicateScope::Scan);
    f.store.dup_sets_mark_stale(f.scan_id()).unwrap();
    assert_eq!(now, snapshot(&f, DuplicateScope::Scan));
}

// --------------------------------------------------------- keep policy

#[test]
fn keep_policies_pick_the_copy_and_order() {
    let f = fx(&[&[
        ("zz/long/path/c.bin", bytes(70_000, 9)),
        ("mid/a.bin", bytes(70_000, 9)),
        ("b.bin", bytes(70_000, 9)),
    ]]);
    set_age(&f.root().join("zz/long/path/c.bin"), 30);
    set_age(&f.root().join("b.bin"), 10);
    let f = {
        // Rescan so the new modified times are recorded.
        let mut f = f;
        f.rescan();
        f
    };
    f.find(DuplicateScope::Scan, &Default::default());
    let keep = |policy: KeepPolicy, folder: Option<String>| {
        let p = f.page(|r| {
            r.keep_policy = Some(policy);
            r.keep_folder_path = folder;
        });
        let g = p.items[0].clone();
        assert_eq!(g.files[0].id, g.suggested_keep_id, "suggested copy first");
        g
    };
    assert_eq!(
        names(&keep(KeepPolicy::Oldest, None)),
        ["c.bin", "b.bin", "a.bin"],
        "then by path"
    );
    assert_eq!(names(&keep(KeepPolicy::Newest, None))[0], "a.bin");
    assert_eq!(names(&keep(KeepPolicy::ShortestPath, None))[0], "b.bin");
    assert_eq!(
        names(&keep(KeepPolicy::InFolder, Some("mid".into())))[0],
        "a.bin"
    );
    let abs = f.root().join("zz").to_string_lossy().into_owned();
    assert_eq!(names(&keep(KeepPolicy::InFolder, Some(abs)))[0], "c.bin");
    let e = f
        .page_ex(
            |r| r.keep_policy = Some(KeepPolicy::InFolder),
            &Default::default(),
        )
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidInput);
    assert_eq!(e.details.unwrap()["field"], "keepFolderPath");
    let e = f
        .page_ex(
            |r| {
                r.keep_policy = Some(KeepPolicy::InFolder);
                // Absolute on every OS ("/somewhere" is relative on Windows),
                // and outside the scanned folder.
                r.keep_folder_path = Some(
                    std::env::temp_dir()
                        .join("fp-not-scanned-elsewhere")
                        .to_string_lossy()
                        .into_owned(),
                );
            },
            &Default::default(),
        )
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidInput);
}

// ------------------------------------------------ exclusions and kept

#[test]
fn exclusions_and_kept_groups_survive_a_rescan() {
    let mut f = fx(&[&[
        ("a/main.tf", bytes(70_000, 1)),
        ("b/main.tf", bytes(70_000, 1)),
        ("one.bin", bytes(80_000, 2)),
        ("two.bin", bytes(80_000, 2)),
        ("skip/three.bin", bytes(80_000, 2)),
        ("p.bin", bytes(90_000, 3)),
        ("skip/q.bin", bytes(90_000, 3)),
        ("k1.pdf", bytes(75_000, 4)),
        ("k2.pdf", bytes(75_000, 4)),
    ]]);
    let ex = DuplicateExclusions {
        folders: vec!["skip".into()],
        patterns: vec!["*.TF".into()],
    };
    f.find(DuplicateScope::Scan, &ex);
    let p = f.page_ex(|_| {}, &ex).unwrap();
    let mut got: Vec<Vec<&str>> = p.items.iter().map(names).collect();
    got.sort();
    assert_eq!(got, [vec!["k1.pdf", "k2.pdf"], vec!["one.bin", "two.bin"]]);
    // An excluded file can't be chosen.
    let all = duplicates::list(&f.store, f.scan_id()).unwrap();
    let three = all
        .iter()
        .flat_map(|g| &g.files)
        .find(|x| x.name == "three.bin")
        .unwrap()
        .id
        .clone();
    let e = duplicates::preview_with(
        &f.store,
        &DuplicatesPreviewRequest {
            scan_id: f.scan_id().into(),
            file_ids: vec![three],
            action: DuplicateAction::Trash,
            scope: None,
        },
        &ex,
    )
    .unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidInput);

    // Keep the pdf group: hidden by default, listed with includeKept.
    let pdf = p
        .items
        .iter()
        .find(|g| g.files[0].name.ends_with(".pdf"))
        .unwrap()
        .group_id
        .clone();
    let r = DuplicateGroupRef {
        scan_id: f.scan_id().into(),
        group_id: pdf.clone(),
    };
    duplicates::keep_group(&f.store, &r, true).unwrap();
    let p = f.page_ex(|_| {}, &ex).unwrap();
    assert_eq!((p.group_count, p.kept_group_count), (1, 1));
    assert_eq!(p.context_counts[0].group_count, 1, "kept not counted");

    // Rescan and check again: still kept, still excluded.
    f.rescan();
    f.find(DuplicateScope::Scan, &ex);
    let p = f.page_ex(|_| {}, &ex).unwrap();
    assert_eq!((p.group_count, p.kept_group_count), (1, 1));
    let p = f.page_ex(|r| r.include_kept = Some(true), &ex).unwrap();
    assert_eq!(p.group_count, 2);
    assert!(p.items.iter().any(|g| g.kept && g.group_id == pdf));

    // Unkeep (with the new scan id) brings it back.
    let r = DuplicateGroupRef {
        scan_id: f.scan_id().into(),
        group_id: pdf,
    };
    duplicates::keep_group(&f.store, &r, false).unwrap();
    assert_eq!(f.page_ex(|_| {}, &ex).unwrap().group_count, 2);
    let e = duplicates::keep_group(
        &f.store,
        &DuplicateGroupRef {
            scan_id: f.scan_id().into(),
            group_id: "dup-nope".into(),
        },
        true,
    )
    .unwrap_err();
    assert_eq!(e.code, ErrorCode::NotFound);

    // Changing the exclusions rebuilds the groups.
    let none = DuplicateExclusions::default();
    let p = f.page_ex(|_| {}, &none).unwrap();
    assert_eq!(p.group_count, 3, "p/q is back");
    // Folders holding *.tf files are Terraform projects.
    assert_eq!(
        p.context_counts[1].group_count, 1,
        "main.tf is back, as a project file"
    );
}

// ------------------------------------------------- regenerable folders

#[cfg(unix)]
fn regen_tree() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("web/package.json", b"{}".to_vec()),
        ("web/yarn.lock", b"".to_vec()),
        ("web/node_modules/a/index.js", bytes(500, 1)),
        ("web/node_modules/a/node_modules/b/x.js", bytes(300, 2)),
        ("tool/Cargo.toml", b"[package]".to_vec()),
        ("tool/target/debug/app", bytes(2_000, 3)),
        ("py/requirements.txt", b"requests".to_vec()),
        ("py/venv/pyvenv.cfg", b"home".to_vec()),
        ("py/venv/lib/x.py", bytes(100, 4)),
        ("notes/build/readme.txt", bytes(50, 5)),
        ("rust-less/target/out.bin", bytes(50, 6)),
    ]
}

#[cfg(unix)]
fn age_tree(path: &Path) {
    let metadata = fs::symlink_metadata(path).unwrap();
    if metadata.is_dir() {
        for entry in fs::read_dir(path).unwrap() {
            age_tree(&entry.unwrap().path());
        }
    }
    if !metadata.is_symlink() {
        let t = std::time::SystemTime::now() - std::time::Duration::from_secs(8 * 86_400);
        fs::File::open(path).unwrap().set_modified(t).unwrap();
    }
}

#[cfg(unix)]
fn aged_regen_fixture() -> Fx {
    let mut f = fx(&[&regen_tree()]);
    age_tree(f.root());
    f.rescan();
    f
}

#[cfg(unix)]
fn has_lsof() -> bool {
    std::process::Command::new("lsof")
        .arg("-v")
        .output()
        .is_ok_and(|out| out.status.success())
}

#[cfg(unix)]
#[test]
fn recently_created_dependencies_are_not_suggested_until_old_enough() {
    if !has_lsof() {
        return;
    }
    let tree = vec![
        ("web/package.json", b"{}".to_vec()),
        ("web/node_modules/a/LICENSE", bytes(900, 2)),
        ("web/node_modules/b/LICENSE", bytes(900, 2)),
    ];
    let mut f = fx(&[&tree]);
    let list = cleanup::regenerable_list(&f.store, f.scan_id()).unwrap();
    assert!(list.items.is_empty(), "fresh folders must not be suggested");

    age_tree(&f.root().join("web/node_modules"));
    f.rescan();
    let list = cleanup::regenerable_list(&f.store, f.scan_id()).unwrap();
    assert_eq!(list.items.len(), 1);
    assert_eq!(list.items[0].rel_path, "web/node_modules");
}

#[cfg(unix)]
#[test]
fn regenerable_folders_list_preview_apply_and_undo() {
    if !has_lsof() {
        return;
    }
    let f = aged_regen_fixture();
    let list = cleanup::regenerable_list(&f.store, f.scan_id()).unwrap();
    let got: Vec<(&str, RegenerableKind, &str, u32)> = list
        .items
        .iter()
        .map(|i| {
            (
                i.rel_path.as_str(),
                i.kind,
                i.restore_hint.as_str(),
                i.file_count,
            )
        })
        .collect();
    assert_eq!(
        got,
        [
            (
                "tool/target",
                RegenerableKind::BuildOutput,
                "cargo build",
                1
            ),
            (
                "web/node_modules",
                RegenerableKind::Packages,
                "yarn install",
                2
            ),
            (
                "py/venv",
                RegenerableKind::PythonEnv,
                "python -m venv venv, then pip install -r requirements.txt",
                2
            ),
        ],
        "top-most only; build/target without a project marker left out"
    );
    assert_eq!(list.items[1].size_bytes, 800);
    assert_eq!(list.items[1].project_name, "web");
    assert_eq!(list.total_bytes, 2_000 + 800 + 104);

    let req = |paths: &[&str]| FolderPathsRequest {
        scan_id: f.scan_id().into(),
        folder_paths: paths.iter().map(|p| p.to_string()).collect(),
    };
    for bad in [
        vec!["web/node_modules/a"],
        vec!["web/node_modules", "web/node_modules"],
        vec!["../x"],
        vec![],
    ] {
        let e = cleanup::regenerable_preview(&f.store, &req(&bad)).unwrap_err();
        assert_eq!(e.code, ErrorCode::InvalidInput, "{bad:?}");
    }
    let abs = f.root().join("tool/target").to_string_lossy().into_owned();
    let sp = cleanup::regenerable_preview(&f.store, &req(&["web/node_modules", &abs])).unwrap();
    let mut legacy = sp.clone();
    legacy.keepers.clear();
    assert_eq!(
        apply::check_ready(&f.store, &legacy, false)
            .unwrap_err()
            .code,
        ErrorCode::PlanStale
    );
    assert_eq!(sp.plan.title, "Move 2 dependency folders to Trash");
    assert!(sp
        .plan
        .actions
        .iter()
        .all(|a| a.action == ActionKind::TrashFolder));
    assert_eq!(sp.plan.total_bytes, 2_800);
    assert!(f.exists("web/node_modules"), "preview changes nothing");

    let (op, done) = f.apply(&sp).unwrap();
    assert_eq!(done.status, OperationStatus::Completed, "{done:?}");
    assert_eq!(done.detail, "2 folders moved to the Trash.");
    assert!(!f.exists("web/node_modules") && !f.exists("tool/target"));
    assert!(f.exists("web/package.json"));
    let left: Vec<String> = f
        .store
        .files_for_scan(f.scan_id())
        .unwrap()
        .into_iter()
        .map(|x| x.rel_path)
        .collect();
    assert!(!left.iter().any(|r| r.starts_with("web/node_modules/")));
    let row = &history::list(&f.store, &Default::default()).unwrap().items[0];
    assert!(row.undoable, "{row:?}");
    assert_eq!(row.item_count, 2);

    let u = f.undo(&op);
    assert_eq!(
        (u.status, u.succeeded),
        (OperationStatus::Completed, 2),
        "{u:?}"
    );
    assert_eq!(u.detail, "2 folders put back.");
    assert!(f.exists("web/node_modules/a/node_modules/b/x.js"));
    assert!(f.exists("tool/target/debug/app"));
    assert_eq!(
        cleanup::regenerable_list(&f.store, f.scan_id())
            .unwrap()
            .items
            .len(),
        3,
        "records follow the restore"
    );
    // History shows the folder clean-up as undone, not "moved, changed or
    // replaced since".
    let orig = history::list(&f.store, &Default::default())
        .unwrap()
        .items
        .into_iter()
        .find(|o| o.operation_id == op)
        .unwrap();
    assert_eq!(orig.status, OperationStatus::Undone, "{orig:?}");
    assert!(!orig.undoable);
    assert!(f
        .store
        .journal_rows(&op)
        .unwrap()
        .iter()
        .all(|r| r.status == ItemOutcome::Undone));
    let e = undo::check(&f.store, &op).unwrap_err();
    assert_eq!(e.message, "This was already undone.");
}

#[cfg(unix)]
#[test]
fn regenerable_folder_plan_is_refused_when_stale_and_undo_needs_location() {
    if !has_lsof() {
        return;
    }
    let f = aged_regen_fixture();
    let req = FolderPathsRequest {
        scan_id: f.scan_id().into(),
        folder_paths: vec!["py/venv".into()],
    };
    let sp = cleanup::regenerable_preview(&f.store, &req).unwrap();
    fs::remove_dir_all(f.root().join("py/venv")).unwrap();
    assert_eq!(f.apply(&sp).unwrap_err().code, ErrorCode::PlanStale);

    // Without a known Trash location (Windows/Linux), undo explains why not.
    f.known.store(false, Ordering::SeqCst);
    let req = FolderPathsRequest {
        scan_id: f.scan_id().into(),
        folder_paths: vec!["tool/target".into()],
    };
    let sp = cleanup::regenerable_preview(&f.store, &req).unwrap();
    let (op, _) = f.apply(&sp).unwrap();
    let e = undo::check(&f.store, &op).unwrap_err();
    assert_eq!(e.code, ErrorCode::UndoUnavailable);
    assert!(e.message.contains("Restore it from there"), "{}", e.message);
}

#[cfg(unix)]
#[test]
fn regenerable_safeguards_markers_content_age_open_files_and_staleness() {
    if !has_lsof() {
        return;
    }
    let tag = b"Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo.\n";
    let tree: Vec<(&str, Vec<u8>)> = vec![
        ("web/package.json", b"{}".to_vec()),
        ("web/.vite/cache.bin", bytes(10, 1)),
        ("web/build/notes.ts", bytes(10, 1)),
        ("nomarker/.vite/cache.bin", bytes(10, 1)),
        ("safe-cache/CACHEDIR.TAG", tag.to_vec()),
        ("safe-cache/data.bin", bytes(10, 1)),
        (
            "backup/CACHEDIR.TAG",
            b"Signature: 8a477f597d28d172789f06886806bc55\n# backup of cargo data\n".to_vec(),
        ),
        ("backup/data.bin", bytes(10, 1)),
        ("web/dist/secret.key", bytes(10, 1)),
        ("web/node_modules/pkg/x.js", bytes(10, 1)),
        ("web/.turbo/file.bin", bytes(10, 1)),
    ];
    let mut f = fx(&[&tree]);
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        f.root().join("web/package.json"),
        f.root().join("web/dist/link"),
    )
    .unwrap();
    age_tree(f.root());
    // A recent file makes its otherwise eligible folder ineligible.
    fs::File::open(f.root().join("web/.turbo/file.bin"))
        .unwrap()
        .set_modified(std::time::SystemTime::now())
        .unwrap();
    f.scans[0] = scan_with_hidden(&f.store, f.root(), true);
    let paths = || {
        cleanup::regenerable_list(&f.store, f.scan_id())
            .unwrap()
            .items
            .into_iter()
            .map(|i| i.rel_path)
            .collect::<Vec<_>>()
    };
    let listed = paths();
    assert!(listed.contains(&"web/.vite".into()), "{listed:?}");
    assert!(listed.contains(&"safe-cache".into()), "{listed:?}");
    for rejected in [
        "web/build",
        "web/dist",
        "nomarker/.vite",
        "backup",
        "web/.turbo",
    ] {
        assert!(!listed.contains(&rejected.into()), "{rejected}: {listed:?}");
    }

    let open = fs::File::open(f.root().join("web/node_modules/pkg/x.js")).unwrap();
    assert!(!paths().contains(&"web/node_modules".into()));
    drop(open);
    assert!(paths().contains(&"web/node_modules".into()));
    let req = FolderPathsRequest {
        scan_id: f.scan_id().into(),
        folder_paths: vec!["web/.vite".into()],
    };
    let sp = cleanup::regenerable_preview(&f.store, &req).unwrap();
    write(f.root(), "web/.vite/new.bin", b"new");
    assert_eq!(f.apply(&sp).unwrap_err().code, ErrorCode::PlanStale);
    assert!(f.exists("web/.vite/new.bin"));
    let node_req = FolderPathsRequest {
        scan_id: f.scan_id().into(),
        folder_paths: vec!["web/node_modules".into()],
    };
    let node_plan = cleanup::regenerable_preview(&f.store, &node_req).unwrap();
    apply::check_ready(&f.store, &node_plan, false).unwrap();
    let open = fs::File::open(f.root().join("web/node_modules/pkg/x.js")).unwrap();
    let done =
        f.run(|env| apply::apply(env, "op-open-folder", &node_plan, &CancellationToken::new()));
    assert_eq!(done.status, OperationStatus::Failed);
    let detail = history::detail(
        &f.store,
        &OperationDetailRequest {
            id: "op-open-folder".into(),
            page: Default::default(),
        },
    )
    .unwrap();
    assert_eq!(detail.items.len(), 1);
    assert_eq!(detail.items[0].outcome, ItemOutcome::Failed);
    drop(open);
    fs::remove_file(f.root().join("web/package.json")).unwrap();
    assert_eq!(f.apply(&node_plan).unwrap_err().code, ErrorCode::PlanStale);
    assert!(f.exists("web/node_modules/pkg/x.js"));
}

#[cfg(unix)]
#[test]
fn regenerable_refuses_git_tracked_build_output() {
    if !has_lsof()
        || std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_err()
    {
        return;
    }
    let tree = vec![
        ("project/package.json", b"{}".to_vec()),
        ("project/build/output.bin", bytes(10, 1)),
    ];
    let mut f = fx(&[&tree]);
    let project = f.root().join("project");
    assert!(std::process::Command::new("git")
        .arg("-C")
        .arg(&project)
        .args(["init", "-q"])
        .status()
        .unwrap()
        .success());
    assert!(std::process::Command::new("git")
        .arg("-C")
        .arg(&project)
        .args(["add", "-f", "build/output.bin"])
        .status()
        .unwrap()
        .success());
    age_tree(f.root());
    f.rescan();
    assert!(cleanup::regenerable_list(&f.store, f.scan_id())
        .unwrap()
        .items
        .is_empty());
}

// ------------------------------------------------- folder duplicates

#[test]
fn folder_duplicates_collapse_nested_and_keep_one_copy() {
    let tree: Vec<(&str, Vec<u8>)> = vec![
        ("proj/src/a.txt", bytes(1_000, 1)),
        ("proj/src/b.txt", bytes(2_000, 2)),
        ("proj/README.md", bytes(300, 3)),
        ("proj copy/src/a.txt", bytes(1_000, 1)),
        ("proj copy/src/b.txt", bytes(2_000, 2)),
        ("proj copy/README.md", bytes(300, 3)),
        // Same names, one byte different: not a duplicate folder.
        ("near/src/a.txt", bytes(1_000, 1)),
        ("near/src/b.txt", bytes(2_000, 7)),
        ("lonely/x.bin", bytes(5_000, 8)),
        ("lonely/y.bin", bytes(6_000, 8)),
    ];
    let f = fx(&[&tree]);
    let req = FolderDuplicatesListRequest {
        scan_id: f.scan_id().into(),
        page: Default::default(),
    };
    let p = cleanup::folder_duplicates_page(&f.store, &req).unwrap();
    assert!(
        !p.checked && p.items.is_empty(),
        "needs the duplicate check"
    );

    f.find(DuplicateScope::Scan, &Default::default());
    let p = cleanup::folder_duplicates_page(&f.store, &req).unwrap();
    assert!(p.checked);
    assert_eq!(
        p.set_count, 1,
        "proj/src inside proj collapses: {:?}",
        p.items
    );
    let set = &p.items[0];
    let rels: Vec<&str> = set.folders.iter().map(|x| x.rel_path.as_str()).collect();
    assert_eq!(rels, ["proj", "proj copy"]);
    assert_eq!(set.suggested_keep_rel_path, "proj");
    assert_eq!((set.size_bytes, set.file_count), (3_300, 3));
    assert_eq!(set.recoverable_bytes, 3_300);

    let preq = |paths: &[&str]| FolderPathsRequest {
        scan_id: f.scan_id().into(),
        folder_paths: paths.iter().map(|p| p.to_string()).collect(),
    };
    let e =
        cleanup::folder_duplicates_preview(&f.store, &preq(&["proj", "proj copy"])).unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidInput);
    assert_eq!(e.details.unwrap()["setId"], set.set_id.as_str());
    let e = cleanup::folder_duplicates_preview(&f.store, &preq(&["proj/src"])).unwrap_err();
    assert_eq!(
        e.code,
        ErrorCode::InvalidInput,
        "nested copies aren't listed"
    );

    let sp = cleanup::folder_duplicates_preview(&f.store, &preq(&["proj copy"])).unwrap();
    assert_eq!(sp.plan.title, "Move 1 duplicate folder to Trash");
    // The kept copy must still be there at apply time.
    fs::rename(f.root().join("proj"), f.root().join("proj-moved")).unwrap();
    assert_eq!(f.apply(&sp).unwrap_err().code, ErrorCode::PlanStale);
    fs::rename(f.root().join("proj-moved"), f.root().join("proj")).unwrap();

    let sp = cleanup::folder_duplicates_preview(&f.store, &preq(&["proj copy"])).unwrap();
    let (op, done) = f.apply(&sp).unwrap();
    assert_eq!(done.detail, "1 folder moved to the Trash.");
    assert!(!f.exists("proj copy") && f.exists("proj/src/a.txt"));
    assert_eq!(
        cleanup::folder_duplicates_page(&f.store, &req)
            .unwrap()
            .set_count,
        0
    );
    f.undo(&op);
    assert!(f.exists("proj copy/src/b.txt"));
    assert_eq!(
        cleanup::folder_duplicates_page(&f.store, &req)
            .unwrap()
            .set_count,
        1
    );
}

// --------------------------------------------------------- cross-folder

#[test]
fn cross_folder_scope_finds_and_removes_safely() {
    let f = fx(&[
        &[("photo.jpg", bytes(70_000, 1)), ("a.bin", bytes(71_000, 2))],
        &[
            ("Saved/photo.jpg", bytes(70_000, 1)),
            ("b.bin", bytes(72_000, 3)),
        ],
    ]);
    f.find(DuplicateScope::Scan, &Default::default());
    assert_eq!(f.page(|_| {}).group_count, 0, "nothing within one folder");
    let all = |r: &mut DuplicatesListRequest| r.scope = Some(DuplicateScope::AllFolders);
    assert!(!f.page(all).checked, "cross-folder check not run yet");

    f.find(DuplicateScope::AllFolders, &Default::default());
    let p = f.page(all);
    assert!(p.checked);
    assert_eq!(p.group_count, 1);
    let g = &p.items[0];
    assert_eq!(g.reason, "Same photo saved twice in 2 different folders");
    let paths: Vec<&str> = g.files.iter().map(|x| x.path.as_str()).collect();
    assert!(
        paths[0].starts_with(&*f.roots[0].to_string_lossy())
            || paths[1].starts_with(&*f.roots[0].to_string_lossy())
    );
    assert!(paths
        .iter()
        .any(|x| x.starts_with(&*f.roots[1].to_string_lossy())));
    // The per-folder view still has none.
    assert_eq!(f.page(|_| {}).group_count, 0);

    let in_b = g
        .files
        .iter()
        .find(|x| x.path.starts_with(&*f.roots[1].to_string_lossy()))
        .unwrap()
        .id
        .clone();
    let req = |ids: Vec<String>, scope| DuplicatesPreviewRequest {
        scan_id: f.scan_id().into(),
        file_ids: ids,
        action: DuplicateAction::Trash,
        scope,
    };
    // In the per-folder scope that file isn't a duplicate.
    assert_eq!(
        duplicates::preview(&f.store, &req(vec![in_b.clone()], None))
            .unwrap_err()
            .code,
        ErrorCode::InvalidInput
    );
    let every: Vec<String> = g.files.iter().map(|x| x.id.clone()).collect();
    assert_eq!(
        duplicates::preview(&f.store, &req(every, Some(DuplicateScope::AllFolders)))
            .unwrap_err()
            .code,
        ErrorCode::InvalidInput,
        "at least one copy stays, across folders too"
    );
    let sp =
        duplicates::preview(&f.store, &req(vec![in_b], Some(DuplicateScope::AllFolders))).unwrap();
    assert_eq!(sp.folder_ids.len(), 2);
    let (op, done) = f.apply(&sp).unwrap();
    assert_eq!(done.succeeded, 1, "{done:?}");
    assert!(!f.roots[1].join("Saved/photo.jpg").exists());
    assert!(f.roots[0].join("photo.jpg").exists());
    assert_eq!(
        f.page(all).group_count,
        0,
        "folder B's records were updated"
    );
    f.undo(&op);
    assert!(f.roots[1].join("Saved/photo.jpg").exists());
    assert_eq!(f.page(all).group_count, 1);
}

// ------------------------------------------------- replace keeps rows right

/// Group membership as sorted path lists, for comparing two builds.
fn group_paths(p: &DuplicatesPage) -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = p
        .items
        .iter()
        .map(|g| {
            let mut v: Vec<String> = g.files.iter().map(|f| f.path.clone()).collect();
            v.sort();
            v
        })
        .collect();
    out.sort();
    out
}

#[test]
fn replace_moves_the_row_and_duplicate_groups_follow() {
    let tree: Vec<(&str, Vec<u8>)> = vec![
        ("photo.jpg", bytes(100_000, 1)),
        ("Images/photo.jpg", bytes(100_000, 2)),
        ("keep/new.bin", bytes(100_000, 1)),
        ("keep/old.bin", bytes(100_000, 2)),
    ];
    let mut f = fx_disk(&[&tree]);
    f.find(DuplicateScope::Scan, &Default::default());
    assert_eq!(f.page(|_| {}).group_count, 2);

    let sp = plan::categorize(
        &f.store,
        &CategorizePreviewRequest {
            scan_id: f.scan_id().into(),
            kinds: Some(vec![FileKind::Image]),
            conflict_policy: Some(ConflictPolicy::Replace),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(sp.plan.needs_replace_confirmation);
    let sp = plan::StoredPlan::load(&f.store, &sp.plan.plan_id).unwrap();
    apply::check_ready(&f.store, &sp, true).unwrap();
    assert!(f.store.plan_take(&sp.plan.plan_id).unwrap());
    let done = f.run(|env| apply::apply(env, "op-r", &sp, &CancellationToken::new()));
    assert_eq!(done.succeeded, 1, "{done:?}");
    assert_eq!(fs::read(f.root().join("Images/photo.jpg")).unwrap()[0], 1);

    let rows = f.store.files_for_scan(f.scan_id()).unwrap();
    let at = |rel: &str| {
        rows.iter()
            .filter(|r| r.rel_path == rel)
            .collect::<Vec<_>>()
    };
    assert!(at("photo.jpg").is_empty(), "no ghost at the old path");
    let dst = at("Images/photo.jpg");
    assert_eq!(dst.len(), 1);
    let new_hash = &at("keep/new.bin")[0].content_hash;
    assert!(new_hash.is_some());
    assert_eq!(dst[0].item.size_bytes, 100_000);
    assert_eq!(&dst[0].content_hash, new_hash, "the moved file's hash");

    // The incrementally rebuilt groups are what a whole rebuild finds.
    let incremental = f.page(|_| {});
    let after = group_paths(&incremental);
    let incremental_bytes = incremental.items[0].recoverable_bytes;
    let want = vec![vec![
        rel_to_path(f.root(), "Images/photo.jpg")
            .to_string_lossy()
            .into_owned(),
        rel_to_path(f.root(), "keep/new.bin")
            .to_string_lossy()
            .into_owned(),
    ]];
    assert_eq!(after, want);
    f.store.dup_sets_mark_stale(f.scan_id()).unwrap();
    let rebuilt = f.page(|_| {});
    assert_eq!(group_paths(&rebuilt), want, "a whole rebuild agrees");
    assert_eq!(rebuilt.items[0].recoverable_bytes, incremental_bytes);
    let undo_store_rows = f.store.files_for_scan(f.scan_id()).unwrap().len();

    // Undo restores the replaced file's row (parked, not lost).
    let u = f.undo("op-r");
    assert_eq!(u.status, OperationStatus::Completed, "{u:?}");
    let rows = f.store.files_for_scan(f.scan_id()).unwrap();
    assert_eq!(rows.len(), undo_store_rows + 1);
    let at = |rel: &str| {
        rows.iter()
            .filter(|r| r.rel_path == rel)
            .collect::<Vec<_>>()
    };
    assert_eq!(at("photo.jpg").len(), 1);
    let back = at("Images/photo.jpg");
    assert_eq!(back.len(), 1);
    assert_eq!(back[0].content_hash, at("keep/old.bin")[0].content_hash);
    assert_eq!(f.page(|_| {}).group_count, 2);

    f.rescan();
    f.find(DuplicateScope::Scan, &Default::default());
    assert_eq!(f.page(|_| {}).group_count, 2);
}
