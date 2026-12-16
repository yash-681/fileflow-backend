//! Duplicates tab under realistic load, on a copy of a real database. Run by
//! hand; the database file is only read (its scans are copied into a fresh
//! database in `FP_BENCH_WORK`):
//!
//! ```text
//! FP_BENCH_DB=/path/fileporter.db FP_BENCH_WORK=/tmp/dupfix \
//!   cargo test -p fileporter --release --lib dupfix_bench -- --ignored --nocapture
//! ```
//!
//! Prints `DUPFIX` lines:
//! - opening the tab when its groups aren't built yet, then built pages;
//! - the next page after a plan trashed 20 duplicates, and after its undo;
//! - page and file-list times while another job writes to the database
//!   (a 200,000-file scan) and while the groups are rebuilt from scratch.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fp_core::dto::{
    CopyContext, DuplicateExclusions, DuplicatesListRequest, FileKind, FileListRequest, PageRequest,
};
use fp_fs::scan::ScannedFile;
use fp_organize::duplicates;
use fp_store::Store;

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

fn page_req(scan: &str, all: bool, cursor: Option<&str>) -> DuplicatesListRequest {
    let mut r = DuplicatesListRequest {
        scan_id: scan.into(),
        page: PageRequest {
            cursor: cursor.map(Into::into),
            limit: Some(50),
        },
        ..Default::default()
    };
    if all {
        r.contexts = Some(vec![
            CopyContext::User,
            CopyContext::Project,
            CopyContext::Dependency,
        ]);
        r.min_size_bytes = Some(0);
    }
    r
}

fn timed<T>(f: impl FnOnce() -> T) -> (T, Duration) {
    let t = Instant::now();
    let v = f();
    (v, t.elapsed())
}

/// Tell the store which files an applied plan changed.
fn mark(store: &Store, scan: &str, rels: &[String]) {
    let paths: Vec<(String, bool)> = rels.iter().map(|r| (r.clone(), false)).collect();
    store.dup_sets_mark_changed(scan, &paths).unwrap();
}

/// Run `probe` every 25 ms while `work` runs on another thread. Returns
/// (work time, probe times).
fn under_load(
    store: &Arc<Store>,
    work: impl FnOnce(&Store) + Send + 'static,
    probe: impl Fn(&Store),
) -> (Duration, Vec<Duration>) {
    let done = Arc::new(AtomicBool::new(false));
    let (s2, d2) = (store.clone(), done.clone());
    let t = Instant::now();
    let h = std::thread::spawn(move || {
        work(&s2);
        d2.store(true, Ordering::SeqCst);
        t.elapsed()
    });
    let mut probes = Vec::new();
    std::thread::sleep(Duration::from_millis(20));
    while !done.load(Ordering::SeqCst) && !h.is_finished() {
        let (_, d) = timed(|| probe(store));
        probes.push(d);
        std::thread::sleep(Duration::from_millis(25));
    }
    (h.join().unwrap(), probes)
}

fn report(label: &str, work: Duration, mut p: Vec<Duration>) {
    p.sort();
    let (med, max) = if p.is_empty() {
        (0.0, 0.0)
    } else {
        (ms(p[p.len() / 2]), ms(p[p.len() - 1]))
    };
    println!(
        "DUPFIX {label:<46} work {:>8.0} ms | probes {:>3} median {:>7.1} ms max {:>7.1} ms",
        ms(work),
        p.len(),
        med,
        max
    );
}

#[test]
#[ignore]
fn dupfix_bench() {
    let (Some(db), Some(work)) = (
        std::env::var_os("FP_BENCH_DB"),
        std::env::var_os("FP_BENCH_WORK"),
    ) else {
        return;
    };
    let work = std::path::PathBuf::from(work);
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).unwrap();
    let store = Arc::new(Store::open(&work.join("bench.db")).unwrap());
    store
        .import_scans_read_only(std::path::Path::new(&db))
        .unwrap();
    let scan = store
        .scans_completed_ids()
        .unwrap()
        .into_iter()
        .max_by_key(|s| store.files_count(s).unwrap())
        .unwrap();
    let folder_id = store.scan_get(&scan).unwrap().unwrap().folder.id;
    println!(
        "DUPFIX scan {scan}: {} files",
        store.files_count(&scan).unwrap()
    );
    let page = |s: &Store, all: bool, cursor: Option<&str>| {
        duplicates::page(s, &page_req(&scan, all, cursor)).unwrap()
    };
    let line = |label: &str, d: Duration| println!("DUPFIX {label:<46} {:>8.1} ms", ms(d));

    // 1. Opening the tab.
    let (p, d) = timed(|| page(&store, false, None));
    line("open tab, groups not built (build + page 1)", d);
    println!("DUPFIX    groups={} files={}", p.group_count, p.file_count);
    let med = |f: &dyn Fn()| {
        let mut v: Vec<Duration> = (0..7).map(|_| timed(f).1).collect();
        v.sort();
        v[3]
    };
    line(
        "page 1 (built)",
        med(&|| {
            page(&store, false, None);
        }),
    );
    line(
        "page 300, all contexts and sizes",
        med(&|| {
            page(&store, true, Some("o15000"));
        }),
    );

    // 2. A plan trashed 20 duplicates (never the first copy), then undo.
    let first = page(&store, true, None);
    let rels: Vec<String> = first
        .items
        .iter()
        .take(20)
        .filter_map(|g| g.files.get(1))
        .map(|f| {
            let root = store.scan_get(&scan).unwrap().unwrap().folder.path;
            std::path::Path::new(&f.path)
                .strip_prefix(&root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect();
    for r in &rels {
        store.file_set_removed(&scan, r, true).unwrap();
    }
    mark(&store, &scan, &rels);
    let (p2, d) = timed(|| page(&store, true, None));
    line("next page after a plan trashed 20 duplicates", d);
    println!(
        "DUPFIX    groups {} -> {}",
        first.group_count, p2.group_count
    );
    for r in &rels {
        store.file_set_removed(&scan, r, false).unwrap();
    }
    mark(&store, &scan, &rels);
    let (p3, d) = timed(|| page(&store, true, None));
    line("next page after undo", d);
    assert_eq!(
        p3.group_count, first.group_count,
        "undo restores the groups"
    );
    assert_eq!(
        serde_json::to_string(&p3.items).unwrap(),
        serde_json::to_string(&first.items).unwrap(),
        "same groups and files as before"
    );

    // 3. Screens while another job writes: a 200,000-file scan.
    let probe_page = |s: &Store| {
        page(s, false, None);
    };
    let probe_files = |s: &Store| {
        s.files_list(&FileListRequest {
            scan_id: scan.clone(),
            page: PageRequest {
                cursor: None,
                limit: Some(100),
            },
            ..Default::default()
        })
        .unwrap()
        .unwrap();
    };
    let insert_scan = |id: &'static str| {
        let folder_id = folder_id.clone();
        move |s: &Store| {
            s.scan_create(id, "op-bench", &folder_id, false).unwrap();
            let batch: Vec<ScannedFile> = (0..5000)
                .map(|i| ScannedFile {
                    rel_path: format!("load/{i:06}.bin"),
                    name: format!("{i:06}.bin"),
                    extension: Some("bin".into()),
                    size_bytes: i as u64,
                    allocated_bytes: None,
                    private_bytes: None,
                    clone_identity: None,
                    file_identity: None,
                    hard_link_count: None,
                    created: None,
                    modified: None,
                    kind: FileKind::Other,
                    is_hidden: false,
                    is_symlink: false,
                    is_placeholder: false,
                })
                .collect();
            for k in 0..40 {
                let b: Vec<ScannedFile> = batch
                    .iter()
                    .map(|f| ScannedFile {
                        rel_path: format!("load{k}/{}", f.name),
                        ..f.clone()
                    })
                    .collect();
                s.files_insert(id, &b).unwrap();
            }
        }
    };
    let (w, p) = under_load(&store, insert_scan("scan-bench-load-1"), probe_page);
    report("Duplicates page 1 during a 200K-file scan", w, p);
    store
        .scan_abort("scan-bench-load-1", fp_store::scans::ScanStatus::Cancelled)
        .unwrap();
    let (w, p) = under_load(&store, insert_scan("scan-bench-load-2"), probe_files);
    report("Files list page 1 during a 200K-file scan", w, p);
    store
        .scan_abort("scan-bench-load-2", fp_store::scans::ScanStatus::Cancelled)
        .unwrap();

    // 4. Other screens while every group is rebuilt (new exclusions).
    let scan2 = scan.clone();
    let rebuild = move |s: &Store| {
        let ex = DuplicateExclusions {
            folders: vec![],
            patterns: vec!["*.bench-exclusion".into()],
        };
        duplicates::page_with(s, &page_req(&scan2, false, None), &ex).unwrap();
    };
    let (w, p) = under_load(&store, rebuild, probe_files);
    report("Files list page 1 during a full group rebuild", w, p);
}
