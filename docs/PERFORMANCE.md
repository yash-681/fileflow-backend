# Performance: scanning, duplicates and the database

Measured 12 December 2026 on an Apple M1 with 8 GB RAM and an internal SSD
(APFS), release build. "Before" is the code at the start of this work; it
already had the storage fixes from the previous round (index clean-up and
space reclaim, see STATUS_REPORT.md).

## How to reproduce

```bash
python3 scripts/bench/gen_tree.py /tmp/tree-100k 100000      # sparse files, ~0 disk
python3 scripts/bench/gen_content.py /tmp/content 1500         # 1.4 GB real content
BIN=$(cargo test --release -p fileporter --lib --no-run --message-format=json \
  | python3 -c "import sys,json;[print(j['executable']) for j in map(json.loads,sys.stdin) if j.get('executable')]" | tail -1)
scripts/bench/run.sh label "$BIN" /tmp/tree-100k          # [batch] [rounds]
FP_BENCH_DUPES=1 scripts/bench/run.sh dupes "$BIN" /tmp/content "" 3
```

`scan_bench` (src-tauri/src/services/scan_bench.rs) scans the folder into a
fresh database: round 1 is a first scan, later rounds rescan the unchanged
folder. It times the queries the screens run (median of 7) and prints memory
after each step. `run.sh` adds peak memory and CPU time from `/usr/bin/time -l`.
CI runs it for 50,000 small files on macOS, Windows and Linux (printed in the
log, not a pass/fail check).

The trees are synthetic: about 100 files per folder, 3 levels, realistic
names and extensions, sizes from 0 to 8 MB. The OS file cache is warm (each
tree was just written), so scan times are best case. A cold first scan after a
reboot is slower and bound by the disk.

## Results

### Scans (first scan / repeat scan of the same folder)

| Files | Before: time | After: time | After: files/s | Before: peak RAM | After: peak RAM | Database (after) |
|---|---|---|---|---|---|---|
| 10,000 | 0.15 s / 0.19 s | 0.28 s / 0.20 s | 36K / 49K | 23 MB | 17 MB | 5.4 MB |
| 50,000 | 1.71 s / 1.85 s | 1.13 s / 1.56 s | 44K / 32K | 141 MB | 21 MB | 26.8 MB |
| 100,000 | 4.71 s / 5.76 s | 2.72 s / 3.64 s | 37K / 27K | 267 MB | 22 MB | 53.3 MB |
| 500,000 | 55.0 s / 70.0 s | 23.3 s / 35.0 s | 21K / 14K | 1,085 MB | 33 MB | 269 MB |

Peak RAM is for the whole benchmark run, scans plus queries; the big
"before" numbers came from the queries, see below. At 10K files the run is
too short to compare (under 0.3 s, mostly start-up). At 500K files the same
code varied between 38 s and 55 s from run to run before the changes, so
treat single-run numbers as ±20%.

CPU at 500K files, after: 16.8 s user + 45.4 s system over 58 s of wall
time for both scans. Most of the system time is the OS reading file
metadata and the database's writes. No block I/O was recorded because the
working set fit in the OS cache.

### Queries the screens run

| Query | 100K before | 100K after | 500K before | 500K after |
|---|---|---|---|---|
| List, sorted by name (page 1) | 0.20 ms | 0.20 ms | 0.22 ms | 0.21 ms |
| List, sorted by modified (page 1) | 108 ms | 3.8 ms | 956 ms | 3.9 ms |
| List, page 20 by name | 22 ms | 22 ms | 24 ms | 22 ms |
| Search "invoice" | 3.5 ms | 3.6 ms | 19.6 ms | 18.4 ms |
| Category totals (Overview) | 46 ms | 7.8 ms | 289 ms | 39 ms |
| Duplicate candidates | 388 ms (all rows loaded) | 105 ms (sizes only) | 3,308 ms | 637 ms |
| Memory after the queries | 248 MB | 17 MB | 877 MB | 20 MB |

### Duplicate check (1,500 files, 1.4 GB, 266 duplicate groups)

| | Before | After |
|---|---|---|
| First check | reads 930 MB | reads 930 MB, 1.4 s |
| Check again after rescanning the unchanged folder | reads 930 MB again (hashes were dropped with the old scan) | **reads 0 bytes, 0.01 s** |
| Memory | every candidate held in memory (877 MB at 500K files) | 2,000 files at a time (16 MB) |
| Groups found | 266 | 266 |

### Build

| | Before | After |
|---|---|---|
| Clean `target/` with tests | 5.0 GB | 1.3 GB |
| Release app binary | — | 13.9 MB |

## What changed, and the evidence for each

1. **Rows per database transaction (chunking): 500 → 5,000.** First scan of
   100K files, 3 runs each:

   | Batch | Time | Peak RAM |
   |---|---|---|
   | 500 | 4.0–4.4 s | 15 MB |
   | 1,000 | 3.2–3.3 s | 16 MB |
   | 2,000 | 2.5 s | 17 MB |
   | 5,000 | 1.9 s | 20 MB |
   | 10,000 | 1.7 s | 25 MB |
   | 20,000 | 1.6 s | 35 MB |

   At 500K files: 2,000 → 32.9 s, 5,000 → 21.2 s, 10,000 → 17.3 s. 5,000
   is where the gains flatten. Each batch also holds the database lock while
   it's written, and shorter holds keep the screens responsive during a scan.
2. **Pipelined scan.** One thread walks the folder; this thread writes the
   batches. The channel holds at most 2 batches, so memory is bounded
   whichever side is slower. A database error stops the walker.
3. **One `lstat` per file.** Hidden-attribute checks reuse the metadata the
   scan reads anyway. This was measured in the previous round, on ~/Downloads.
4. **Time-ordered 64-bit IDs.** The top 48 bits are milliseconds and the low
   16 bits random. IDs never go backwards within a process, so they're unique
   even if the clock steps back. Tested: 200,000 IDs from 4 threads, no
   duplicates, in creation order. New rows go at the end of the primary-key
   index instead of at random pages. Combined with the batch size, a first
   scan of 500K files went from 55 s (2,000-row batches, random IDs) to 21 s.
   Uniqueness and referential integrity are unchanged: IDs are still
   `TEXT PRIMARY KEY`, and foreign keys cascade as before.
5. **Indexes, checked with `EXPLAIN QUERY PLAN` before and after**
   (migration 0006):
   - `files_scan_modified (scan_id, modified_at)`, partial on live rows.
     "Sort by modified" was sorting the whole scan on every page. The query
     now says `NULLS LAST` instead of `modified_at IS NULL, …`, which is the
     same order but lets SQLite use the index.
   - `files_scan_kind` now includes `size_bytes`, so category totals are read
     from the index alone.
   - Cost: the database is about 12% bigger, 269 MB instead of 239 MB at
     500K files. That bought the 30–250× faster sort and 7× faster totals
     above. No index was dropped this round.
6. **Duplicate check in chunks.** The candidate sizes are loaded first (one
   pair per size), then 2,000 files at a time. Hashes are written in one
   transaction per chunk instead of one transaction per file.
7. **Incremental hashing.** When a scan completes, every file whose path,
   size and modified time match the previous scan inherits that scan's
   hashes. That means both the full hash and the first-64-KB hash, which is
   stored as 16 hex digits.

   The check still confirms each file's size and modified time on disk
   before trusting an inherited hash. The stored 64 KB hash only decides
   which files get a full read; duplicates are always decided by the full
   BLAKE3 hash. A cancelled check keeps what it hashed, so the next one
   continues from there. Tests cover this: a new copy is still found, and a
   file edited in place, same size but new content and modified time, is not
   trusted.
8. **Unchanged files aren't re-read by the duplicate check.** Each scan is
   still a fresh snapshot of rows (see "Not done" below), but hashing (the
   expensive part) is now incremental.

## Large results are paged (contract 0.6.0)

On a real 194K-file Downloads scan with 32,618 duplicate groups (125,100
files), `duplicates_list` sent every group in one response and froze the
window. Plan previews and operation details had the same unbounded shape.
Now `duplicates_list` returns 50 groups per page (at most 50 files each)
plus totals, previews carry the first 100 actions (`plan_actions` pages the
rest), and `operation_detail` returns 100 items per page. History rows for
operations over 500 files answer `undoable` from the journal instead of
checking every file on disk. Migration 0007 adds a partial index,
`files_scan_dupes`, for the duplicate group queries: the totals query went
from 170 ms to 17 ms.

### Every screen on a real database (194K files, 32,618 duplicate groups)

`tabs_bench` (FP_BENCH_DB=copy.db; FP_BENCH_BEFORE=1 adds the old calls) times each screen's backend call and the size of what it sends to the window:

| Call (screen) | Time | Sent to window |
|---|---|---|
| scans_latest (Overview, Scan) | 0.2 ms | 0.2 KB |
| categories_summary (Organise) | 16 ms | 0.2 KB |
| files_list, any sort (Scan, Organise) | <1 ms | ~22 KB |
| history_list (History, Overview) | 0.2 ms | small |
| duplicates_list, page 1 / page 300 | 32 ms / 48 ms | 118 KB / 92 KB |
| Before: duplicates_list, every group | 960 ms, 450 MB RAM | **63 MB** (froze the window) |
| categorize_preview, all files | 3.4–4 s, 247 MB RAM | 29 KB |
| Before: categorize_preview | **84 s**, ~980 MB RAM | **71 MB** |
| plan_actions, next page | 235 ms | 64 KB |

The 84 s preview was quadratic name-conflict handling: Downloads has 6,032 files named `index.js` (5,315 `package.json`, 3,000+ each of `LICENSE`, `README.md`), and moving them into one category folder retried "index (2).js", "index (3).js"… from 2 every time, each a disk check. The planner now remembers the next free number per name, and reads the scan 5,000 rows at a time instead of all at once.

### Sharing transfers

`transfer_bench` (`cargo test --release -p fp-net --test two_nodes transfer_bench -- --ignored --nocapture`) pairs two nodes over localhost TLS, so it measures FilePorter's own ceiling, not the network. M1, release:

| Sent | Before | After |
|---|---|---|
| 1 file, 1 GB | 450–550 MB/s | ~500 MB/s (unchanged) |
| 200 × 1 MB | 139 MB/s | 384 MB/s |
| 10,000 × 4 KB | 49.5 s (202 files/s) | **2.7 s (3,750 files/s)** |

Memory stays ~34 MB for both nodes whatever the file size (queues are capped at 32 × 256 KB chunks).

Small files were limited by a full disk flush per file (`F_FULLFSYNC` on macOS, ~5 ms each). Received files are now flushed in groups of up to 256 files or 64 MB: on macOS a plain `fsync` per file and one `F_FULLFSYNC` per group; on Linux one `syncfs` per group; on Windows a flush per file as before. A file still appears under its real name only after its BLAKE3 hash matched and the flush finished, and a stopped transfer keeps the files already verified and leaves no `.fporter-part` behind (test `many_files_land_whole_across_batches_and_on_cancel`).

## Evaluated and not done (yet)

- **Parallel directory walking.** Walking alone (no database) takes 0.37 s
  of a 2.7 s scan at 100K files, so up to 100K files the database is the
  bottleneck, and the pipeline already overlaps the walk with it. At 500K,
  walking takes 10.8 s: the OS's metadata cache stops holding the whole tree.
  More walker threads would compete for the same disk and that cache. Worth
  trying with a cold cache on real folders before adding it.
- **Repeat scans that only write what changed.** A rescan still writes every
  row again and deletes the old scan, so it is about 1.3–1.5× slower than a
  first scan (35 s vs 23 s at 500K). Making rescans touch only changed rows
  needs file IDs that last across scans, which changes how the frontend
  refers to scans and files. That is a design change for its own milestone,
  not a tuning step.
- **Bigger SQLite page cache.** 32 MB of cache sped up a 500K first scan by
  about 13% and cost 38 MB more RAM. That's not worth it while memory is the
  main concern.
- **Cold-cache and Windows numbers.** CI prints the 50K benchmark on
  Windows (NTFS) and Linux. The numbers above are macOS only, with a warm
  cache. Real Windows timings also depend on Defender scanning file access.
