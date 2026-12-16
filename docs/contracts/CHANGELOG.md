# Contract changelog

## 0.6.0 — 2026-12-12

Paging for large results. **BREAKING:** `duplicates_list` now returns an object instead of an array. Everything else is additive; events are unchanged.

- **BREAKING:** `duplicates_list` takes `DuplicatesListRequest { scanId, cursor?, limit? }` (`{ scanId }` alone still works; default 50 groups, max 200) and returns `DuplicatesPage { items, nextCursor?, groupCount, fileCount, recoverableBytes }`. The totals cover all groups, not just the page. Groups come most recoverable bytes first.
- `DuplicateGroup` gained `fileCount`. `files` lists at most 50 copies, with `suggestedKeepId` always first and always included. Unlisted copies are kept unless their IDs are passed to `duplicates_preview`, which still refuses removing every copy of a group (listed or not) and now checks only the groups of the chosen files.
- `categorize_preview`, `duplicates_preview` and `rules_preview` return only the first 100 actions in `Plan.actions`. New optional `Plan.nextActionsCursor` is set when there are more; `actionCount` is still the total. The plan applies in full either way.
- New command `plan_actions(PlanActionsRequest { planId, cursor?, limit? })` → `Page<PlannedAction>` (default 100, max 500). `E_NOT_FOUND` for an expired or unknown plan; `E_INVALID_INPUT` for a plan already applied or a bad cursor.
- `operation_detail` takes `OperationDetailRequest { id, cursor?, limit? }` (`{ id }` alone still works; default 100, max 500). `OperationDetail.items` is one page; new optional `nextCursor`.
- `history_list`: for operations with more than 500 changed files, `undoable` is a quick answer from the journal (no per-file disk check). `operation_undo` always runs the full check and can still refuse with `E_UNDO_UNAVAILABLE`.
- Why: on a real 194K-file Downloads folder with 32,618 duplicate groups (125,100 files), `duplicates_list` sent every group in one response and froze the window. Plan previews and operation details had the same unbounded shape. A new partial index (migration 0007) brings the duplicate totals query from 170 ms to 17 ms.

## 0.5.0 — 2026-12-12

Additive only; no breaking changes. Types and events are unchanged.

- Implemented (M4): `duplicates_find`, `duplicates_list`, `duplicates_preview`. `duplicates_preview` refusing a whole group gives `E_INVALID_INPUT` with `details.groupId`; empty or unknown `fileIds` give `details.field: "fileIds"` / `details.fileId`.
- Implemented (M5): `rules_list`, `rules_save`, `rules_delete`, `rules_preview`. `rules_save` validation errors carry `details.field` (`name`, `conditions`, `action`); a destination folder that isn't granted gives `E_PATH_NOT_ALLOWED`.
- `operation_apply` / `operation_undo` now handle plans of kind `duplicates` and `rule` (actions `move`, `copy`, `rename`, `trash`).
- **Behaviour change:** Undo now restores files FilePorter put in the Trash (Replace, duplicates) on macOS, where the Trash location is known. Elsewhere those files stay in the Recycle Bin / Trash and the undo's detail (or `undoUnavailableReason`) says so.
- Settings: `discoverable: false` now stops advertising this computer and refuses pairing requests from new computers (trusted computers can still send). A device-name change is re-advertised at once.
- `transfer_retry` works after the app restarts: it rebuilds the selection from what was picked (as it is now on disk).
- New "Duplicates behaviour" and "Rules behaviour" notes in commands.md.
- New IDs are shorter (`file-` + 16 hex digits instead of 32) and grow over time. IDs are opaque strings; don't parse them, sort by them or assume a length. Existing IDs keep working.
- `files_get_metadata` may now return `contentHash` for any file a duplicate check fully hashed, not only files in a duplicate group. It is still null for files that haven't been hashed.

## 0.4.0 — 2026-12-12

Additive only; no breaking changes. Types and events are unchanged.

- Implemented: `categories_summary`, `categorize_preview`, `operation_apply`, `history_list`, `operation_detail`, `operation_undo` (moved forward from M5), and `op://progress` / `op://completed` for applies and undos.
- `E_PLAN_STALE` and `E_UNDO_UNAVAILABLE` carry `details.changedItems`.
- `history_list`: `req` may be omitted; scans are not listed.
- New "Organise behaviour" notes in commands.md.

## 0.3.0 — 2026-12-12

Additive only; no breaking changes. Types and events are unchanged.

- Implemented: all device, pairing and transfer commands (`devices_*`, `pair_*`, `transfer_*`, `transfers_list`) and their events.
- New "Sharing behaviour" notes in commands.md: identity, discovery, pairing with approval on both sides, Replace moves to the Trash, path sanitising, retry.
- `devices_discover_stop` keeps the app discoverable (no-op).
- `transfers_list`: `req` may be omitted.

## 0.2.0 — 2026-12-12

Additive only; no breaking changes.

- Implemented: `folders_grant`, `folders_list`, `folders_revoke`, `files_scan`, `files_cancel`, `files_list`, `files_get_metadata`, `files_reveal`, `scans_latest`.
- `folders_grant`: `req` may be omitted. Refuses whole drives with `E_INVALID_INPUT`.
- `files_scan`: new error case `E_INVALID_INPUT` with `details.operationId` when the folder is already being scanned.
- `files_list`: `E_INVALID_INPUT` for a bad cursor.
- New "Scan behaviour" notes in commands.md (hidden items, packages, placeholders, one result set per folder).

## 0.1.0 (draft) — 2026-12-12

First proposal, for review with Developer 2.

- All P0 commands, events and error codes defined, with fixtures for each.
- Implemented: `app_ping`, `platform_capabilities`, `settings_get`, `settings_set`, `operation_cancel`, `files_cancel`, `dev_simulate_job` (debug only).
- Naming follows the prototype (`domain_verb` commands, `domain://name` events). See "Changes from the plan docx" in commands.md.
