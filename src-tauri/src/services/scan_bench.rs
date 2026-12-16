//! Scan benchmark, run by hand (read-only on the folder):
//!
//! ```text
//! FP_BENCH_DIR=/path/to/tree [FP_BENCH_ROUNDS=2] [FP_BENCH_BATCH=2000] \
//!   cargo test -p fileporter --release --lib scan_bench -- --ignored --nocapture
//! ```
//!
//! Prints one `RESULT` line per round (round 1 = first scan, later rounds =
//! repeat scans of an unchanged folder) and `QUERY` lines with the median time
//! of the queries the screens run. Run it under `/usr/bin/time -l` (macOS) for
//! peak memory, CPU time and block I/O; `bench/run.sh` in the docs does that.

use std::path::Path;
use std::time::{Duration, Instant};

use fp_core::dto::{FileKind, FileListRequest, FileSortKey, PageRequest, SortDirection};
use fp_store::Store;
use tokio_util::sync::CancellationToken;

use super::scan::{run, ScanJob, BATCH};
use crate::events::testing::Recorder;

fn on_disk(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.metadata().map(|m| m.len()).unwrap_or(0))
        .sum()
}

/// Current resident memory of this process, in MB (via `ps`, bench only).
fn rss_mb() -> u64 {
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output();
    out.ok()
        .and_then(|o| {
            String::from_utf8_lossy(&o.stdout)
                .trim()
                .parse::<u64>()
                .ok()
        })
        .unwrap_or(0)
        / 1024
}

fn median(mut f: impl FnMut()) -> Duration {
    let mut t: Vec<Duration> = (0..7)
        .map(|_| {
            let s = Instant::now();
            f();
            s.elapsed()
        })
        .collect();
    t.sort();
    t[3]
}

fn list(
    store: &Store,
    scan: &str,
    sort: FileSortKey,
    kind: Option<FileKind>,
    query: Option<&str>,
    cursor: Option<String>,
) -> Option<String> {
    let req = FileListRequest {
        scan_id: scan.into(),
        kind,
        query: query.map(Into::into),
        sort: Some(sort),
        direction: Some(SortDirection::Asc),
        page: PageRequest {
            cursor,
            limit: Some(100),
        },
    };
    store.files_list(&req).unwrap().unwrap().next_cursor
}

fn queries(store: &Store, scan: &str) {
    let q = |name: &str, d: Duration| {
        println!(
            "QUERY {name:<28} {:>8.2} ms  rss {} MB",
            d.as_secs_f64() * 1e3,
            rss_mb()
        )
    };
    q(
        "list by name (page 1)",
        median(|| {
            list(store, scan, FileSortKey::Name, None, None, None);
        }),
    );
    q(
        "list by size (page 1)",
        median(|| {
            list(store, scan, FileSortKey::Size, None, None, None);
        }),
    );
    q(
        "list by modified (page 1)",
        median(|| {
            list(store, scan, FileSortKey::Modified, None, None, None);
        }),
    );
    q(
        "list by location (page 1)",
        median(|| {
            list(store, scan, FileSortKey::Location, None, None, None);
        }),
    );
    q(
        "filter kind=image (page 1)",
        median(|| {
            list(
                store,
                scan,
                FileSortKey::Name,
                Some(FileKind::Image),
                None,
                None,
            );
        }),
    );
    q(
        "search \"invoice\" (page 1)",
        median(|| {
            list(store, scan, FileSortKey::Name, None, Some("invoice"), None);
        }),
    );
    // Deep paging: follow 20 cursors.
    q(
        "list by name (page 20)",
        median(|| {
            let mut c = None;
            for _ in 0..20 {
                c = list(store, scan, FileSortKey::Name, None, None, c);
            }
        }),
    );
    q(
        "category totals",
        median(|| {
            store.kind_totals(scan).unwrap();
        }),
    );
    q(
        "duplicate sizes",
        median(|| {
            store.dup_sizes(scan).unwrap();
        }),
    );
}

#[test]
#[ignore]
fn scan_bench() {
    let Some(root) = std::env::var_os("FP_BENCH_DIR") else {
        return;
    };
    let root = std::fs::canonicalize(root).unwrap();
    let rounds: u32 = std::env::var("FP_BENCH_ROUNDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2);
    if let Some(b) = std::env::var("FP_BENCH_BATCH")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        BATCH.store(b, std::sync::atomic::Ordering::Relaxed);
    }
    let batch = BATCH.load(std::sync::atomic::Ordering::Relaxed);
    let data = tempfile::tempdir().unwrap();
    // FP_BENCH_KEEP=1 keeps the database for inspection (path printed).
    let data_path = if std::env::var_os("FP_BENCH_KEEP").is_some() {
        data.keep()
    } else {
        data.path().to_path_buf()
    };
    println!("DB {}", data_path.join("bench.db").display());
    let store = Store::open(&data_path.join("bench.db")).unwrap();
    let folder = store.folder_grant(&root, "Bench").unwrap();
    for round in 1..=rounds {
        let id = fp_core::ids::new_id(fp_core::ids::SCAN);
        store
            .scan_create(&id, &format!("op-{round}"), &folder.id, false)
            .unwrap();
        let t = Instant::now();
        run(
            &store,
            &Recorder::default(),
            ScanJob {
                scan_id: &id,
                operation_id: "op",
                root: &root,
                include_hidden: false,
            },
            &CancellationToken::new(),
        );
        let secs = t.elapsed().as_secs_f64();
        let n = store.files_count(&id).unwrap();
        println!(
            "RESULT round={round} kind={} batch={batch} files={n} secs={secs:.2} files_per_sec={:.0} db_mb={:.1}",
            if round == 1 { "first" } else { "repeat" },
            n as f64 / secs,
            on_disk(&data_path) as f64 / 1048576.0
        );
        println!("MEM after round {round} scan: {} MB", rss_mb());
        if std::env::var_os("FP_BENCH_DUPES").is_some() {
            let rec = Recorder::default();
            let t = Instant::now();
            let done = fp_organize::duplicates::find(
                &store,
                &rec,
                "op-dupes",
                &id,
                &CancellationToken::new(),
            );
            let read = rec
                .all("op://progress")
                .last()
                .and_then(|v| v["bytesDone"].as_u64())
                .unwrap_or(0);
            println!(
                "DUPES round={round} secs={:.2} read_mb={:.0} groups={} rss={} MB",
                t.elapsed().as_secs_f64(),
                read as f64 / 1048576.0,
                done.succeeded,
                rss_mb()
            );
        }
        if round == 1 {
            queries(&store, &id);
            println!("MEM after queries: {} MB", rss_mb());
        }
    }
    // Walk only (no database), to see how much of a scan is disk vs database.
    let t = Instant::now();
    let mut n = 0u32;
    fp_fs::scan(
        &root,
        &Default::default(),
        &|| false,
        &mut |_| n += 1,
        &mut |_| {},
    )
    .unwrap();
    println!("WALK files={n} secs={:.2}", t.elapsed().as_secs_f64());
}

/// Every screen's read path against a real database copy, run by hand:
/// `FP_BENCH_DB=/path/copy.db cargo test -p fileporter --release --lib tabs_bench -- --ignored --nocapture`
/// (the copy is migrated in place). Prints time and response size per call:
/// response size is what the window has to parse and draw.
#[test]
#[ignore]
fn tabs_bench() {
    use fp_core::dto::*;
    let Some(db) = std::env::var_os("FP_BENCH_DB") else {
        return;
    };
    let t = Instant::now();
    let store = Store::open(std::path::Path::new(&db)).unwrap();
    println!(
        "TAB open+migrate {:>8.1} ms",
        t.elapsed().as_secs_f64() * 1e3
    );
    let row = |name: &str, f: &mut dyn FnMut() -> serde_json::Value| {
        let t = Instant::now();
        let v = f();
        let ms = t.elapsed().as_secs_f64() * 1e3;
        println!(
            "TAB {name:<34} {ms:>8.1} ms {:>9.1} KB  rss {} MB",
            v.to_string().len() as f64 / 1024.0,
            rss_mb()
        );
        v
    };
    let scan = row("scans_latest (Overview, Scan)", &mut || {
        serde_json::to_value(store.scan_latest().unwrap()).unwrap()
    });
    let scan_id = scan["scanId"]
        .as_str()
        .expect("a completed scan")
        .to_string();
    row("categories_summary (Organise)", &mut || {
        serde_json::to_value(store.kind_totals(&scan_id).unwrap()).unwrap()
    });
    for (label, sort) in [
        ("files_list by name", FileSortKey::Name),
        ("files_list by modified", FileSortKey::Modified),
        ("files_list by size", FileSortKey::Size),
    ] {
        row(label, &mut || {
            let req = FileListRequest {
                scan_id: scan_id.clone(),
                kind: None,
                query: None,
                sort: Some(sort),
                direction: Some(SortDirection::Desc),
                page: PageRequest {
                    cursor: None,
                    limit: Some(50),
                },
            };
            serde_json::to_value(store.files_list(&req).unwrap().unwrap()).unwrap()
        });
    }
    row("history_list (History, Overview)", &mut || {
        serde_json::to_value(
            fp_organize::history::list(
                &store,
                &HistoryListRequest {
                    page: PageRequest {
                        cursor: None,
                        limit: Some(50),
                    },
                },
            )
            .unwrap(),
        )
        .unwrap()
    });
    let dup = |cursor: Option<String>| DuplicatesListRequest {
        scan_id: scan_id.clone(),
        page: PageRequest {
            cursor,
            limit: Some(50),
        },
    };
    let p = row("duplicates_list page 1", &mut || {
        serde_json::to_value(fp_organize::duplicates::page(&store, &dup(None)).unwrap()).unwrap()
    });
    println!("    groups={} files={}", p["groupCount"], p["fileCount"]);
    row("duplicates_list page 300", &mut || {
        serde_json::to_value(
            fp_organize::duplicates::page(&store, &dup(Some("o15000".into()))).unwrap(),
        )
        .unwrap()
    });
    let before = std::env::var_os("FP_BENCH_BEFORE").is_some();
    if before {
        row("BEFORE: duplicates_list, all groups", &mut || {
            serde_json::to_value(fp_organize::duplicates::list(&store, &scan_id).unwrap()).unwrap()
        });
        row("BEFORE: categorize_preview, full plan", &mut || {
            let req = CategorizePreviewRequest {
                scan_id: scan_id.clone(),
                dest_folder_id: None,
                conflict_policy: None,
                kinds: None,
            };
            serde_json::to_value(fp_organize::plan::categorize(&store, &req).unwrap().plan).unwrap()
        });
    }
    let mut plan_id = String::new();
    row("categorize_preview (all files)", &mut || {
        let req = CategorizePreviewRequest {
            scan_id: scan_id.clone(),
            dest_folder_id: None,
            conflict_policy: None,
            kinds: None,
        };
        let p = fp_organize::plan::categorize(&store, &req)
            .unwrap()
            .into_preview();
        plan_id = p.plan_id.clone();
        serde_json::to_value(p).unwrap()
    });
    row("plan_actions page 2", &mut || {
        let req = PlanActionsRequest {
            plan_id: plan_id.clone(),
            page: PageRequest {
                cursor: Some("o100".into()),
                limit: Some(200),
            },
        };
        serde_json::to_value(fp_organize::plan::actions_page(&store, &req).unwrap()).unwrap()
    });
}
