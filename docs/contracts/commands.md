# Commands

Status: ✅ implemented · 🧪 fixtures only (planned; milestone in brackets).
Request and response types are in [`/bindings`](../../bindings), and examples for each command are in `fixtures/commands/<command>.json`.

## App & settings

| Command | `req` | Response | Errors | Status |
|---|---|---|---|---|
| `app_ping` | — | `PingResponse` | — | ✅ |
| `platform_capabilities` | — | `Capabilities` | — | ✅ |
| `settings_get` | — | `Settings` | `E_INTERNAL` | ✅ |
| `settings_set` | `SettingsPatch` (only fields to change) | `Settings` (full, updated) | `E_INVALID_INPUT` | ✅ |
| `operation_cancel` | `CancelRequest { operationId }` | `null` | — (idempotent) | ✅ |
| `dev_simulate_job` | `SimulateJobRequest { steps, stepMs?, failAt? }` | `JobStarted` | `E_INVALID_INPUT`; `E_NOT_FOUND` in release builds | ✅ debug only |

`dev_simulate_job` starts a fake job that emits `op://progress` and `op://completed` (with a `partial` status and `E_FILE_IN_USE` if `failAt` is set). Use it to build progress bars, cancel buttons and partial-failure banners before the real features exist.

## Folders & scanning

| Command | `req` | Response | Errors | Status |
|---|---|---|---|---|
| `folders_grant` | `GrantFolderRequest { title? }` (the whole `req` may be omitted): backend opens the native folder picker | `GrantFolderResponse { folder? }` (absent if the picker was closed). Granting an already-granted folder returns the existing grant | `E_INVALID_INPUT` (a whole drive / volume root), `E_PERMISSION_DENIED` | ✅ |
| `folders_list` | — | `GrantedFolder[]` (oldest first; `available: false` if missing now) | — | ✅ |
| `folders_revoke` | `IdRequest { id }` | `null` | `E_NOT_FOUND` | ✅ |
| `files_scan` | `ScanRequest { folderId, includeHidden }` | `ScanStarted { scanId, operationId }`; then `scan://progress`, `scan://completed` (or `op://completed` with `cancelled` / `failed`) | Before the job starts: `E_NOT_FOUND` (folder revoked), `E_PATH_NOT_FOUND`, `E_PERMISSION_DENIED`, `E_INVALID_INPUT` (that folder is already being scanned; `details.operationId`) | ✅ |
| `files_cancel` | `CancelRequest { operationId }` | `null` | — (alias of `operation_cancel`) | ✅ |
| `files_list` | `FileListRequest { scanId, kind?, query?, sort?, direction?, cursor?, limit? }` | `Page<FileItem>` | `E_NOT_FOUND` (unknown, replaced or unfinished scan), `E_INVALID_INPUT` (bad cursor) | ✅ |
| `files_get_metadata` | `IdRequest { id }` | `FileDetail` | `E_NOT_FOUND` | ✅ |
| `files_thumbnail` | `IdRequest { id }` | PNG data URL or `null` when unsupported | `E_NOT_FOUND`, `E_PATH_NOT_FOUND`, `E_PERMISSION_DENIED`, `E_PATH_NOT_ALLOWED`, `E_INVALID_INPUT` | ✅ |
| `files_reveal` | `IdRequest { id }`: shows the file in Finder / File Explorer | `null` | `E_NOT_FOUND`, `E_PATH_NOT_FOUND` (moved since the scan), `E_PATH_NOT_ALLOWED` | ✅ |
| `scans_latest` | — | `ScanSummary` or `null` | — | ✅ |

### Scan behaviour

- **What's listed:** regular files and symlinks under the folder. Symlinks are listed with `isSymlink: true` and never followed. Folders count toward `foldersScanned` but aren't listed.
- **Hidden items:** names starting with `.`, and items with the OS hidden flag, are skipped unless `includeHidden` is set. Skipping a hidden folder skips everything inside it.
- **Never entered:** macOS packages (`.app`, `.photoslibrary`, `.fcpbundle`, …), even with `includeHidden`. Reorganising their contents would break them.
- **Cloud placeholders** (iCloud "dataless" files and `.name.icloud` stubs, OneDrive/Dropbox online-only files) are listed with `isPlaceholder: true` and are never opened. Stubs show the real file name and `sizeBytes: 0`.
- **File thumbnails:** `files_thumbnail` reads only non-placeholder, non-symlink files in granted folders. JPEG, PNG, GIF and WebP images up to 20 MiB are decoded with resource limits and reduced to a 512px PNG. On macOS, Quick Look also supplies previews for supported videos, PDFs, Office documents, HEIC and TIFF files up to 2 GiB. Unsupported formats and platforms return `null`.
- **Unreadable entries** and names that aren't valid Unicode are skipped and counted in `ScanCompleted.skippedEntries`; the scan still succeeds.
- **One result set per folder:** when a scan completes, the folder's previous scan results are deleted, so older `scanId`s and `fileId`s return `E_NOT_FOUND`. A cancelled or failed scan keeps nothing and leaves the previous results in place.
- **Search** (`query`) is a case-insensitive substring match on the file name that ignores Unicode composition (a typed "é" matches macOS's decomposed "é"). `%` and `_` are literal.
- **Sorting:** `name` (default), `kind`, `size`, `modified` (files without a time go last), `location`. Ties break by name.
- **Paging:** `limit` defaults to 50, max 500. Pass `nextCursor` back as `cursor`; it's absent on the last page.

## Organise: preview → apply → undo

| Command | `req` | Response | Errors | Status |
|---|---|---|---|---|
| `categories_summary` | `ScanRef { scanId }` | `CategorySummary[]` | `E_NOT_FOUND` | ✅ |
| `categorize_preview` | `CategorizePreviewRequest { scanId, destFolderId?, kinds?, conflictPolicy? }` | `Plan` (first 100 actions; see `plan_actions`) | `E_NOT_FOUND`, `E_PATH_NOT_ALLOWED`, `E_DEST_UNAVAILABLE` | ✅ |
| `duplicates_find` | `ScanRef { scanId }` | `JobStarted`; then `op://progress` (phase `hashing`), `op://completed` | `E_NOT_FOUND` | ✅ |
| `duplicates_list` | `DuplicatesListRequest { scanId, cursor?, limit? }` (default 50 groups, max 200) | `DuplicatesPage { items: DuplicateGroup[], nextCursor?, groupCount, fileCount, recoverableBytes }` (totals cover all groups; empty until `duplicates_find` has run for this scan) | `E_NOT_FOUND`, `E_INVALID_INPUT` (bad cursor) | ✅ |
| `duplicates_preview` | `DuplicatesPreviewRequest { scanId, fileIds, action }` | `Plan` (first 100 actions; see `plan_actions`) | `E_INVALID_INPUT` (would remove every copy in a group: `details.groupId`) | ✅ |
| `rules_list` | — | `Rule[]` | — | ✅ |
| `rules_save` | `Rule` (no `id` = create) | `Rule` (with `id`) | `E_INVALID_INPUT` (`details.field`), `E_PATH_NOT_ALLOWED`, `E_NOT_FOUND` (unknown `id`) | ✅ |
| `rules_delete` | `IdRequest { id }` | `null` | `E_NOT_FOUND` | ✅ |
| `rules_preview` | `RulePreviewRequest { ruleId, scanId, conflictPolicy? }` | `Plan` (may have 0 actions; first 100; see `plan_actions`) | `E_NOT_FOUND`, `E_PATH_NOT_ALLOWED`, `E_DEST_UNAVAILABLE` | ✅ |
| `plan_actions` | `PlanActionsRequest { planId, cursor?, limit? }` (default 100, max 500) | `Page<PlannedAction>` | `E_NOT_FOUND` (plan expired or unknown), `E_INVALID_INPUT` (plan already applied, bad cursor) | ✅ |
| `operation_apply` | `ApplyRequest { planId, confirmReplace }` | `JobStarted`; then `op://progress`, `op://completed` | `E_PLAN_STALE`, `E_INVALID_INPUT` (replace not confirmed), `E_NOT_FOUND` (plan expired or unknown), `E_PATH_NOT_ALLOWED` (folder removed), `E_DEST_UNAVAILABLE` | ✅ |
| `operation_apply_selected` | `ApplySelectedRequest { planId, actionIds, confirmReplace }` | `JobStarted`; then `op://progress`, `op://completed` | Same as `operation_apply`; also `E_INVALID_INPUT` for empty, duplicate or unknown selections | ✅ |
| `history_list` | `HistoryListRequest { cursor?, limit? }` | `Page<OperationSummary>` (newest first; scans not listed); `req` may be omitted | — | ✅ |
| `operation_detail` | `OperationDetailRequest { id, cursor?, limit? }` (default 100, max 500; `{ id }` alone works) | `OperationDetail { summary, items, nextCursor? }` (one page of per-file outcomes) | `E_NOT_FOUND`, `E_INVALID_INPUT` (bad cursor) | ✅ |
| `operation_undo` | `IdRequest { id }` | `JobStarted` (the undo is its own operation) | `E_UNDO_UNAVAILABLE`, `E_NOT_FOUND` | ✅ (moves; built early) |

**Large results are paged (0.6.0).** Previews return the first 100 actions in `Plan.actions`; when there are more, `Plan.nextActionsCursor` is set and `plan_actions` returns the rest. `actionCount` is the total, and `operation_apply` always applies the whole plan. A plan is complete when `actions.length === actionCount` or `nextActionsCursor` is set. `operation_detail`'s first page runs the full undo check; later pages a quick one. In `history_list`, operations with more than 500 changed files get a quick `undoable` from the journal (no per-file disk check); `operation_undo` always runs the full check and can still give `E_UNDO_UNAVAILABLE`.

A plan expires 30 minutes after it's created. Applying checks that every file still has the size and modified time it had in the preview; if any differ, the result is `E_PLAN_STALE` (with `details.changedItems`) and nothing changes.

### Organise behaviour (0.4.0)

- **Categorise** moves each scanned file into `Documents/`, `Images/`, `Videos/`, `Audio/`, `Archives/`, `Code/` or `Other/` under `destFolderId` (default: the scanned folder). Files already in their category folder and symlinks are left out.
- **A plan applies once.** Applying it again gives `E_INVALID_INPUT`. Unknown or expired plans give `E_NOT_FOUND`.
- **Selected suggestions.** `operation_apply_selected` accepts only action IDs in a categorization plan and applies exactly those actions. Replacement confirmation is required only when a selected action replaces a file. The entire plan is consumed after applying a selection; preview again to see remaining suggestions.
- **Conflicts.** `keepBoth` (default) names the file `name (2).ext`, `(3)` and so on, and `resolvedName` in the preview is the name it will get. `skip` leaves the file. `replace` moves the existing file to the Trash, and `operation_apply` needs `confirmReplace: true`. Two files in the same plan with the same name always keep both.
- **Never overwrites.** If a name gets taken between preview and apply, Keep both picks the next free name.
- **Journal.** Every change is recorded before it happens. On startup, operations a crash interrupted are settled from the journal (status `partial` or `failed`, detail ends with "Interrupted").
- **Scan results follow the moves.** `files_list` shows the new locations. Files moved to another granted folder leave this scan's list.
- **Undo** puts moved files back in reverse order, only if every one still has the size and modified time it was left with and nothing sits at its original place. Otherwise `E_UNDO_UNAVAILABLE` (with `details.changedItems`), and `history_list` shows `undoable: false` with `undoUnavailableReason`. Copies are moved to the Trash; renames are reversed. Files FilePorter sent to the Trash (Replace, duplicates) are restored on macOS, where the Trash location is known; elsewhere they stay there and the undo's detail says how many. Empty category and review folders are removed. Undo can't be undone. The original operation's status becomes `undone`.
- **Cancel** with `operation_cancel` stops between files; finished moves stay and can be undone.

### Duplicates behaviour (0.5.0)

- **Finding.** `duplicates_find` compares files of the same size: first a BLAKE3 hash of the first 64 KB, then a full hash of those that still match. Empty files, symlinks and cloud placeholders are skipped, and so are files changed since the scan. It is a job (progress phase `hashing`, cancel with `operation_cancel`) but is not listed in History.
- **Groups.** `duplicates_list` returns pages of groups, most recoverable bytes first. `suggestedKeepId` is the oldest copy (by modified time). `files` lists at most 50 copies (`fileCount` is the real number), suggested keep first and always included; unlisted copies are kept unless their IDs are sent. `recoverableBytes` is size × (copies − 1). `groupId` is stable for the same content.
- **Preview.** `duplicates_preview` with `action: "trash"` plans moves to the Trash / Recycle Bin; `"moveToReview"` moves them to `FilePorter Review/` in the scanned folder (Keep both on name clashes). At least one copy of every group must stay out of `fileIds`, counting unlisted copies. Only the groups of the chosen files are checked.
- **Apply** also checks that the copies you kept still exist with the same size; otherwise `E_PLAN_STALE`, and nothing changes.

### Rules behaviour (0.5.0)

- **Conditions** all have to match: `nameContains`, `nameStartsWith` (case-insensitive), `extension` (without the dot, any case), `olderThan { days }`, `largerThan { bytes }`, `kind`. At least one is required.
- **Actions.** `move` / `copy` into `destination` (subfolders, created when needed) under the granted folder `destFolderId`; `rename` with a pattern using `{name}` (name without extension), `{ext}`, `{date}` (modified date, `yyyy-mm-dd`) and `{n}` (1, 2, 3… in file order). The pattern must use `{name}`, `{n}` or `{date}`; the original extension is kept when `{ext}` is left out. Folder and name segments may not contain `/`, `\`, `..` or control characters.
- **Preview** runs the rule against the scan's files. Moves and copies skip files already in the destination; renames skip names that wouldn't change. A disabled rule can still be previewed. `conflictPolicy` works as for categorise.
- **History.** Applied rules appear as kind `rule` and undo like any other operation.

## Devices & pairing

| Command | `req` | Response | Errors | Status |
|---|---|---|---|---|
| `devices_discover_start` | — | `null`; then `device://found / updated / lost` | `E_DISCOVERY_BLOCKED` | ✅ |
| `devices_discover_stop` | — | `null`. Discovery keeps advertising while the app is open so others can find this computer | — | ✅ |
| `devices_list` | — | `Device[]` | — | ✅ |
| `devices_add_manual` | `ManualDeviceRequest { host, port? }` | `Device` | `E_PEER_DISCONNECTED`, `E_PROTOCOL_MISMATCH` | ✅ |
| `devices_forget` | `DeviceRef { deviceId }` | `null` | `E_NOT_FOUND` | ✅ |
| `pair_request` | `DeviceRef { deviceId }` | `PairingStarted { pairingId, code, expiresAt }`; then `pair://result` | `E_PAIRING_FAILED` | ✅ |
| `pair_respond` | `PairRespondRequest { pairingId, accept }`: used on both sides after comparing codes | `null` | `E_PAIRING_FAILED` (expired) | ✅ |
| `pair_cancel` | `PairingRef { pairingId }` | `null` | — | ✅ |

### Sharing behaviour

- **Identity.** Each install creates a self-signed certificate once. `deviceId` is derived from it (BLAKE3, 16 bytes hex) and `fingerprint` is its first 16 hex digits in groups of four.
- **Discovery.** mDNS service `_fileporter._tcp.local.`, TXT `id`, `name`, `os`, `v` (protocol version). Default port 47800, or any free port if taken. `devices_add_manual` defaults to port 47800.
- **Pairing.** TLS 1.3 with both certificates; the 6-digit code comes from the session's exported keying material, so a man in the middle would make the codes differ. **Both** users call `pair_respond`; the device is trusted only when both accept. Expires after 2 minutes. `pair://result` arrives on both sides with each side's own `pairingId`.
- **Transfers.** Accepted only from trusted devices, and the sender checks the receiver's certificate against the paired `deviceId` before sending anything. The receiver approves (`transfer://incoming`, expires after 10 minutes) and all conflicts are settled before data moves. Item IDs in `transfer://conflict` look like `item-<n>`. Files are written as `<name>.fporter-part` and renamed only after their BLAKE3 hash matches; mismatches end the transfer `failed` with `E_INTEGRITY_FAILED`.
- **Replace** moves the existing file to the Trash / Recycle Bin first. If that fails, the incoming file is kept beside it (Keep both), so nothing is lost.
- **Paths from the sender** are sanitised: `..`, absolute paths and empty components refuse the whole transfer; `\ : * ? " < > |` and control characters become `_`. Nothing is ever written outside the chosen folder.
- **Retry** starts from the beginning. After a restart the selection is rebuilt from the files and folders that were picked, as they are on disk now (`E_NOT_FOUND` if they are gone). Transfers running when the app quit are marked `failed` on the next start.
- **Visibility.** With `discoverable: false` this computer isn't advertised and refuses pairing from new computers (`E_PAIRING_FAILED`, message says it is hidden). Trusted computers can still connect, and this computer still sees others.
- **Device key.** Release builds on macOS and Windows keep the private key in the Keychain / Credential Manager (an existing key file is moved there). Debug builds, Linux, and instances started with `FILEPORTER_DATA_DIR` use a 0600 file in the data folder; set `FILEPORTER_KEYCHAIN=1` or `0` to override.

## Transfers

| Command | `req` | Response | Errors | Status |
|---|---|---|---|---|
| `transfer_pick_items` | `PickItemsRequest { mode: files \| folder }`: backend opens the native picker | `PickedItems { selectionId?, items, totalBytes }` | — | ✅ |
| `transfer_send` | `SendRequest { deviceId, selectionId }` | `TransferStarted`; then `transfer://state`, `transfer://progress` | `E_NOT_PAIRED`, `E_PEER_DISCONNECTED` | ✅ |
| `transfer_cancel` | `TransferRef { transferId }` | `null` | — (idempotent) | ✅ |
| `transfer_retry` | `TransferRef { transferId }` | `TransferStarted` (new ID; starts again from the beginning) | `E_NOT_PAIRED` | ✅ |
| `transfer_accept` | `AcceptTransferRequest { transferId, destFolderId? }` | `null` | `E_DISK_FULL`, `E_NOT_FOUND` | ✅ |
| `transfer_decline` | `TransferRef { transferId }` | `null` | — | ✅ |
| `transfer_resolve_conflict` | `ResolveConflictRequest { transferId, itemId, choice, applyToAll }` | `null` | `E_NOT_FOUND` | ✅ |
| `transfers_list` | `TransfersListRequest { cursor?, limit? }` | `Page<TransferSummary>` | — | ✅ |

## Changes from the plan docx (for review)

- **Naming follows the prototype**, not the docx: `operation_apply` instead of `files_move` / `files_copy`, and `pair_*` / `transfer_*` instead of `sharing_*`. Events use `domain://name` (`scan://progress`) instead of `scan-progress`.
- **No direct `files_move` / `files_copy`.** Every change goes through a plan, so the "preview before any destructive action" rule holds by construction.
- **Added `transfer_pick_items` and `folders_grant`** so the UI never sends paths (security requirement in §9 of the docx).
- **Added `scans_latest`** for the Overview screen.
- **Transfer progress** uses `bytesDone` rather than the docx's `bytesSent`, because the receiver emits it too.
