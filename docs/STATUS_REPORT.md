# FilePorter backend: status report

Date: 12 Dec 2026 · Contract version: 0.6.0 (draft)

Milestones 0–3 and 6–7 are on GitHub (`main`, merged from PR #1). The M4/M5 work and the M6–M7 fixes described here are local on `develop` and not committed yet.

## 1. Summary

The backend now covers every milestone up to and including Milestone 7:

- Foundation (M1)
- Scan (M2)
- File operations: plan → apply → journal → undo (M3)
- **Duplicates (M4, new)**
- **Folder rules with move, copy and rename (M5, new)**
- Sharing: discovery and pairing (M6) and transfers (M7), **with the gaps found earlier now closed**

Status:

- **All 44 commands in the contract are live.** Only hardening (M8) remains.
- **Contract 0.6.0 pages large results** (`duplicates_list`, plan previews via the new `plan_actions`, `operation_detail`), so a 194K-file folder with 32,618 duplicate groups no longer freezes the window.
- **188 automated tests pass.** Two more tests use the real macOS Trash and Keychain, so they only run by hand; both passed.
- Clippy (warnings treated as errors) and formatting are clean.
- The dev UI's Duplicates and Rules screens use the real backend.

## 2. What's built

| Area | Commands | Notes |
|---|---|---|
| App | `app_ping`, `platform_capabilities`, `settings_get/set`, `operation_cancel`, `dev_simulate_job` | Settings stored in SQLite. Device name and "Visible to nearby computers" take effect at once. |
| Folders & scan (M2) | `folders_grant/list/revoke`, `files_scan`, `files_cancel`, `scans_latest`, `files_list`, `files_get_metadata`, `files_reveal` | Native picker, path guard, paged list with search, filters and sorting. |
| Organise (M3) | `categories_summary`, `categorize_preview`, `operation_apply`, `history_list`, `operation_detail`, `operation_undo` | Plan → apply → journal → undo, crash recovery. |
| **Duplicates (M4, new)** | `duplicates_find`, `duplicates_list`, `duplicates_preview` | See below. |
| **Rules (M5, new)** | `rules_list`, `rules_save`, `rules_delete`, `rules_preview` | See below. |
| Devices & pairing (M6) | `devices_discover_start/stop`, `devices_list`, `devices_add_manual`, `devices_forget`, `pair_request/respond/cancel` | mDNS, add by IP, TLS 1.3 with a 6-digit code both people approve. |
| Transfers (M7) | `transfer_pick_items`, `transfer_send/cancel/retry/accept/decline`, `transfer_resolve_conflict`, `transfers_list` | Encrypted streaming, BLAKE3 check per file, conflicts, path sanitising, cancel, retry. |

### Milestone 4: duplicates

- **Finding** (`duplicates_find`):
  - Only files of the same size are compared.
  - Those get a BLAKE3 hash of the first 64 KB, then a full hash if they still match.
  - Empty files, symlinks and cloud placeholders are skipped, and so are files that changed since the scan.
  - Shows progress (phase `hashing`) and can be cancelled. It changes nothing, so it isn't listed in History.
- **Groups** (`duplicates_list`):
  - Largest first.
  - The oldest copy is suggested as the one to keep.
  - Shows how much space removing the other copies would free.
- **Preview** (`duplicates_preview`):
  - Copies go either to the Trash or to a `FilePorter Review` folder.
  - Selecting every copy in a group is refused, with the group ID so the UI can highlight it.
- **Apply** also checks that the copies being kept are still there.
- **Undo:**
  - Moves review-folder files back.
  - On macOS it also restores trashed files from the Trash, because the backend now records where each file went.

### Milestone 5: rules

- **Conditions** (all must match): name contains, name starts with, extension, older than N days, larger than N bytes, file kind.
- **Actions:** move or copy into subfolders of a granted folder, or rename with a pattern (`{name}`, `{ext}`, `{date}`, `{n}`).
- **Validation:** errors name the field that's wrong. A destination folder that isn't granted is refused.
- **Preview** lists every file the rule affects. Files already in place are skipped, as are renames that change nothing.
- **Apply and undo** use the same engine as categorise:
  - copies are undone by moving the copy to the Trash;
  - renames are reversed.

### Milestone 6–7 gaps, now closed

| Gap (from the last report) | Now |
|---|---|
| Device key stored as a file | Release builds on macOS and Windows keep it in the Keychain / Credential Manager. An existing key file is moved there, keeping the same device ID. Debug builds, Linux and extra test instances still use a 0600 file. |
| Undo didn't restore files Replace sent to the Trash | On macOS, Undo now restores them. On Windows and Linux they stay in the Recycle Bin / Trash, and Undo says how many. |
| Retry only worked while the app stayed open | What was picked is saved, so Retry works after a restart. |
| "Visible to nearby computers" had no effect | When off, this computer isn't advertised and refuses pairing from new computers. Trusted computers can still send. A renamed device is re-advertised at once. |
| No tests for malformed network messages | 2,000 random, truncated and oversized frames are rejected without crashing or large memory use. |
| CI failed on Windows (found after the push) | Crash recovery used a Unix-only check for "two names point at the same file". It now uses a cross-platform one. |

## 3. Testing done

| Level | What | Result |
|---|---|---|
| Unit + integration | 188 tests across every crate | ✅ all pass |
| Organise engine | 21 tests against real temp folders (categorise, duplicates, rules). See the list below. | ✅ |
| IPC | Two end-to-end tests through Tauri's real command layer: organise, and duplicates + rules. See the list below. | ✅ |
| Sharing | 8 tests with two nodes, each with real TLS on localhost. See the list below. | ✅ |
| Network messages | Fuzz test with random, truncated and oversized frames | ✅ |
| Real macOS Trash (by hand) | A file sent to the Trash reports where it went, and can be put back | ✅ |
| Real Keychain (by hand) | The key moves from a file into the Keychain, the file is removed, and the same identity loads again | ✅ |
| Real app start | Launched the built app on a new data folder | ✅ All 4 database migrations applied and sharing started. |
| Dev UI (browser + fake backend) | Duplicates and Rules screens. See the list below. | ✅ no console errors |

The organise engine tests cover:
- **Duplicates:**
  - detection and grouping;
  - files changed since the scan are skipped;
  - Trash and undo;
  - a kept copy that disappeared makes the plan stale;
  - review folder and back;
  - undo without a known Trash location gives a clear reason.
- **Rules:**
  - validation and matching;
  - move to another folder, copy, and rename, each followed by undo;
  - a deleted rule;
  - a revoked destination.

The duplicates + rules IPC test covers:
- find, list and preview;
- selecting a whole group is refused;
- review-folder apply;
- rule save (invalid, then valid), edit, list, preview and apply;
- History kinds;
- delete.

The sharing tests also cover:
- Retry after the sender restarts;
- a hidden computer refusing pairing, then allowing it once visible again.

The dev UI test covered:
- the duplicate check runs automatically, and groups show the suggested keep;
- the "keep at least one copy" guard;
- Trash and review-folder previews;
- apply, toast with Undo, and undo;
- creating a rule, including an inline validation error;
- rule preview and apply;
- History entries for both.

**Not tested:**
- Clicking through the real app window. The screens were tested in the browser against a fake backend.
- Two physical computers.
- Windows and Linux locally. CI runs on all three after a push.

### Performance and footprint

Full method, numbers and trade-offs: [PERFORMANCE.md](PERFORMANCE.md). Highlights (Apple M1, release build, synthetic folders):

| | Before | After |
|---|---|---|
| First scan, 100K / 500K files | 4.7 s / 55 s | 2.7 s / 23 s |
| Peak memory, scan and screens' queries, 500K files | 1,085 MB | 33 MB |
| Sort by modified, 500K files | 956 ms | 4 ms |
| Duplicate re-check after rescanning an unchanged folder | re-reads everything | reads nothing |
| Database after rescans (Downloads, 201K files) | grew to 380 MB | stays ~110 MB |
| Clean build output / release binary | 5.0 GB / — | 1.3 GB / 13.9 MB |

How: scan rows written 5,000 per transaction from a separate walker thread; one `lstat` per file; time-ordered 64-bit IDs; indexes for the slow sorts and totals (migrations 0005–0006); duplicate check in chunks of 2,000 files that reuses hashes of unchanged files; freed database space returned after each scan; smaller debug info in builds. Open: rescans still rewrite every row (1.3–1.5× a first scan), and parallel walking was measured but not added. Both are explained in PERFORMANCE.md.

## 4. What's pending

### Backend milestones
| # | Work |
|---|---|
| M8 | Hardening: long Windows paths, removable drives, NFC/NFD edge cases, permission denial, signed builds (notarised macOS, signed Windows) |

### Known gaps
- **Trash restore on Windows and Linux:** files FilePorter sends to the Recycle Bin / Trash can't be restored by Undo there. Undo reports them instead.
- **Resuming partial transfers:** Retry starts from the beginning.
- **Rules run only when you click "Preview & apply".** Running them automatically when files arrive is a future release.
- **Frontend:** the app window now loads the real frontend ([rajbishaw/fileporter-frontend](https://github.com/rajbishaw/fileporter-frontend)) with the strict Content Security Policy. Its Duplicates and Rules screens are wired to the backend (local change in that repo, not pushed).
- **History cost:** each row checks files on disk to decide whether undo is safe; very large operations may need caching.
- **CI:** the first run on GitHub failed on Windows only. That is fixed locally and will be confirmed by the next push.

### Contract questions for the frontend engineer
These are also in the integration guide.
1. No command reports the app's own address and port, which the manual-add fallback needs.
2. `Page<T>` has no total count.
3. It's unclear whether `Plan.actions` is ever capped (it isn't today).
4. `SimulateJobRequest.stepMs` is optional in the backend but required in the generated TypeScript type.
5. Whether a file in use counts as "skipped" or "failed" in `op://completed`.

## 5. How to check it yourself
```bash
cargo test --workspace          # 188 tests
cargo run -p fileporter          # the app, with the dev UI
```
- See [frontend/BACKEND_SETUP.md](frontend/BACKEND_SETUP.md) for a second instance, a separate data folder, and logs.
- Set `FILEPORTER_TRASH_DIR=/some/folder` to send files to a folder instead of the real Trash while testing.
- Set `FILEPORTER_KEYCHAIN=1` to use the Keychain in a debug build.
- Run the two by-hand tests with `cargo test -p fp-fs -- --ignored` and `cargo test -p fp-net keychain -- --ignored`.

## 6. Housekeeping note
Builds were run with `CARGO_INCREMENTAL=0` to keep the build cache small. The disk is at 97% (about 7.7 GB free). Free more space before regular development.
