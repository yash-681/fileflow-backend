# Frontend integration guide

For Developer 2. What you need to do to connect the FilePorter UI to the Rust backend.

> **Statuses on this page match `docs/contracts/commands.md` for contract 0.6.0.** Every command up to Milestone 7 is implemented: organise (M3), duplicates (M4), rules (M5) and sharing (M6–M7). See the "Organise", "Duplicates", "Rules" and "Sharing" behaviour notes in commands.md. Before you wire a 🧪 command, check its status in [commands.md](../contracts/commands.md) and the [CHANGELOG](../contracts/CHANGELOG.md).

Setup (building, running, data dirs, second instance) is in [BACKEND_SETUP.md](BACKEND_SETUP.md).

The contract is the source of truth: [commands.md](../contracts/commands.md), [events.md](../contracts/events.md), [errors.md](../contracts/errors.md). If this guide and the contract disagree, the contract wins.

## Handoff: what changed for the UI (contract 0.6.0, 2026-12-12)

Read this first if you integrated against 0.5.0. Full detail is in §5, §8 and the [CHANGELOG](../contracts/CHANGELOG.md); a one-page feature map is in [docs/features.html](../features.html).

**You must change (breaking):**

- **`duplicates_list` returns `DuplicatesPage`, not an array.** Show totals from `groupCount`, `fileCount` and `recoverableBytes`, load 50 groups at a time with `nextCursor`, and say "+N more copies, kept" when `files.length < fileCount` (§5, §8.4). A request of `{ scanId }` alone still works.
- **Contract check:** expect `contractVersion` `0.6.0` from `app_ping`.

**You should change (additive, but big folders need it):**

- **Plan previews hold only the first 100 actions.** Page the rest with the new `plan_actions` command while the user scrolls; Apply still applies the whole plan (§5).
- **`operation_detail` is paged** (100 items per page) with `nextCursor`; add "Show more" (§8.6).
- **`history_list`:** for operations over 500 files, `undoable` is a quick answer. Keep handling `E_UNDO_UNAVAILABLE` from `operation_undo`.

**Guard against stale responses.** Paged loads are async, so a slow page can arrive after the user changed screens. A code review of the reference UI found five such bugs; the fixes are the pattern to copy:

- Plan pages: remember the `planId` a load started for; drop the result if the shown plan changed meanwhile.
- Duplicates "show more": a generation counter that a refresh bumps; drop older pages. Block double clicks with a ref, not only a disabled button (state updates land a render later).
- Operation detail "show more": update with a functional `setState` that checks the operation ID is still the one open.
- Clear an old error's "Preview again" when the selection changes, so it never previews a stale selection.

**Reference implementation:** the `fileporter-frontend` working copy has all of this wired against the live backend: `src/backend/api.ts` (typed calls), `src/pages/LivePlan.tsx` (`usePlanPages`, `planComplete`), `LiveDuplicates.tsx`, `LiveCategories.tsx`, `LiveHistory.tsx`. Not yet committed in that repo.

**What to expect from the backend now** (194K-file real Downloads folder, M1 Mac, release build):

| Call | Time | Show |
|---|---|---|
| `scans_latest`, `history_list` | under 1 ms | nothing |
| `files_list`, any sort | under 1 ms | nothing |
| `categories_summary` | ~16 ms | nothing |
| `duplicates_list`, any page | 32–48 ms | nothing |
| `categorize_preview` / `rules_preview` on the whole folder | 3–4 s | a busy state on the Preview button |
| `plan_actions`, next page | ~235 ms | a small spinner on "Load more" |
| `duplicates_find` after a rescan of unchanged files | ~0 s (hashes reused) | the normal progress view still works |

**Nothing changed in events or errors.** Transfers now flush received files to disk in groups (10,000 small files: 49.5 s → 2.7 s on macOS), but `transfer://progress` and `transfer://state` are the same; a file still only appears under its real name once verified. The database migrates itself to schema 7 on first start (a few ms).

**Testing sharing:** run a second instance on the same computer (BACKEND_SETUP §4), or on another laptop on the same network. Large transfers are limited by the network: roughly 10–40 minutes for 70 GB over Wi-Fi, about 11 minutes over gigabit Ethernet. There is no resume yet: Retry starts from the beginning, so tell users to keep both computers awake.

---

## 1. Calling convention

- Every command takes **zero or one argument, always named `req`**.
- Command names are `domain_verb` in snake_case. Event names are `domain://name`.
- JSON fields are **camelCase**. Optional fields are **omitted**, never `null`.
- A command with no response body returns `null` (also `scans_latest` before any scan).
- Enums are camelCase strings (`"keepBoth"`, `"awaitingApproval"`). Tagged unions use a `type` field.
- Byte counts are plain numbers. Timestamps are RFC 3339 UTC strings; you format them.
- IDs are opaque strings with a prefix (`op-…`, `file-…`, `tx-…`). Don't parse them.

### With the npm packages

```bash
npm install @tauri-apps/api@^2
```

```ts
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import type { ScanStarted } from '../bindings/ScanStarted';
import type { PingResponse } from '../bindings/PingResponse';

const ping = await invoke<PingResponse>('app_ping');                 // no req
const started = await invoke<ScanStarted>('files_scan', {
  req: { folderId, includeHidden: false },                           // always wrapped in { req }
});
```

### Without a bundler (`window.__TAURI__`)

`app.withGlobalTauri` is `true` in `tauri.conf.json`, so the same API is on `window.__TAURI__`:

```ts
const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;
```

If you use the npm packages, you may set `withGlobalTauri` to `false`.

### A small wrapper

Use one wrapper for every call so errors always have the `AppError` shape:

```ts
// src/backend/call.ts
import { invoke } from '@tauri-apps/api/core';
import type { AppError } from '../bindings/AppError';

export function isAppError(e: unknown): e is AppError {
  return typeof e === 'object' && e !== null && 'code' in e && 'message' in e && 'retryable' in e;
}

/** Call a backend command. `req` is omitted for commands that take none. */
export async function call<T>(cmd: string, req?: unknown): Promise<T> {
  try {
    return await invoke<T>(cmd, req === undefined ? {} : { req });
  } catch (e) {
    if (isAppError(e)) throw e;
    // IPC-level failure (e.g. unknown command, bad argument shape).
    const err: AppError = { code: 'E_INTERNAL', message: String(e), retryable: false };
    throw err;
  }
}
```

`folders_grant` and `transfers_list` accept an omitted `req`. Commands marked `—` in the `req` column of commands.md take none.

## 2. Errors (`AppError`)

Every failed command rejects with:

```ts
type AppError = { code: ErrorCode; message: string; retryable: boolean; details?: JsonValue };
```

The same object appears inside events (`OpCompleted.error`, `TransferStateChanged.error`, `PairResult.error`) and per-file results (`OperationItem.error`, `TransferSummary.error`).

Rules:

- `message` is safe to show. It never contains absolute paths or secrets. You may still reword it for the screen.
- Show **Try again** only when `retryable` is `true`. Retrying sends the same request. The user may need to fix something first (close an app, reconnect a drive, allow the folder in OS settings).
- Branch on `code`, never on `message`.
- `details` is for logic and debugging (e.g. `{ changedItems: 3 }`, `{ operationId }`, `{ neededBytes }`). Don't display it raw.
- `E_PATH_NOT_ALLOWED` and `E_INTERNAL` mean a bug. Show a generic error.

The full table, with the suggested UI per code, is in [errors.md](../contracts/errors.md). Examples per command are in `fixtures/commands/*.json` (cases with an `error` field).

```ts
function errorBanner(e: AppError, retry: () => void) {
  return {
    text: e.message,
    action: e.retryable ? { label: 'Try again', onClick: retry } : undefined,
    footnote: e.code, // small, for support
  };
}
```

## 3. The UI never sends paths

- The UI **never** sends a filesystem path to the backend.
- Folders are chosen with `folders_grant`. The backend opens the native folder picker and returns a `GrantedFolder` with an `id`. After that, use the `folderId`.
- Files/folders to send are chosen with `transfer_pick_items`. The backend opens the native picker and returns a `selectionId`.
- Files from a scan are referred to by `fileId` (`FileItem.id`).
- Paths in responses (`path`, `from`, `to`, `defaultDest`) are **display only**. Render them according to `Settings.pathDisplayMode` (`friendly` / `short` / `full`). The backend stores that setting; the UI does the rendering. `FileItem.location` (folder segments relative to the scanned folder) helps with friendly mode.
- Don't use the JS dialog plugin to pick paths. The backend won't accept them anyway.

## 4. Long jobs, events and routing

A command that starts a long job returns at once with an ID. Progress and the result arrive as events carrying that ID.

| Started by | ID | Progress | Final event |
|---|---|---|---|
| `files_scan` | `operationId` (+ `scanId`) | `scan://progress` | `scan://completed` on success; `op://completed` with `cancelled` / `failed` |
| `operation_apply`, `operation_undo`, `duplicates_find`, `dev_simulate_job` | `operationId` | `op://progress` | `op://completed` |
| `pair_request` / `pair://incoming` | `pairingId` | — | `pair://result` |
| `transfer_send`, `transfer_retry` / `transfer://incoming` | `transferId` | `transfer://progress`, `transfer://state` | `transfer://state` with `completed`, `failed`, `cancelled` or `declined` |

- **Throttling.** Progress events arrive at most about 10 per second per job. Final events always arrive. You can still coalesce repaints (live.js repaints transfer progress at most every 150 ms).
- **Route by ID.** Several jobs can run at once. Always match the payload's `operationId` / `transferId` / `pairingId` before updating a view.
- **Cancel** with `operation_cancel { operationId }` (alias for scans: `files_cancel`) or `transfer_cancel { transferId }`. Both are idempotent. Wait for the final event before showing "Cancelled".
- **Unsolicited events.** `pair://incoming`, `transfer://incoming`, `transfer://conflict` and `device://*` can arrive at any time, on any screen. Listen to them app-wide (a global store), not inside one screen.

### The early-event race

A job can finish before its command's promise resolves (a scan of an empty folder, a failing job). If you subscribe after `invoke` returns, or drop events with an unknown ID, you miss the final event and the UI spins forever.

So:

1. **Subscribe once at app start**, before any command is called.
2. **Buffer events whose ID you don't know yet.** When the command returns its ID, drain the buffer for that ID.

`ui-dev/live.js` does this for scans (`LS.early`, see `onDone` and `API.scanFolder`). A general version:

```ts
// src/backend/events.ts
import { listen, type UnlistenFn } from '@tauri-apps/api/event';

type Keyed = { operationId?: string; transferId?: string; pairingId?: string };
type Handler = (event: string, payload: any) => void;

const JOB_EVENTS = [
  'scan://progress', 'scan://completed',
  'op://progress', 'op://completed',
  'transfer://state', 'transfer://progress', 'transfer://conflict',
  'pair://result',
] as const;

const handlers = new Map<string, Handler>();
const early = new Map<string, { event: string; payload: unknown; at: number }[]>();
const EARLY_TTL_MS = 60_000;

const idOf = (p: Keyed) => p.operationId ?? p.transferId ?? p.pairingId;

/** Call once at startup, before any command. */
export async function startEventRouter(): Promise<UnlistenFn> {
  const offs = await Promise.all(
    JOB_EVENTS.map((name) =>
      listen<Keyed>(name, ({ payload }) => {
        const id = idOf(payload);
        if (!id) return;
        const h = handlers.get(id);
        if (h) h(name, payload);
        else {
          const list = early.get(id) ?? [];
          list.push({ event: name, payload, at: Date.now() });
          early.set(id, list);
        }
      }),
    ),
  );
  const timer = setInterval(() => {
    const cutoff = Date.now() - EARLY_TTL_MS;
    for (const [id, list] of early) if (list[list.length - 1].at < cutoff) early.delete(id);
  }, EARLY_TTL_MS);
  return () => { offs.forEach((off) => off()); clearInterval(timer); };
}

/** Follow one job. Replays anything that arrived before the command returned. */
export function track(id: string, handler: Handler): () => void {
  handlers.set(id, handler);
  const buffered = early.get(id);
  early.delete(id);
  buffered?.forEach((e) => handler(e.event, e.payload));
  return () => handlers.delete(id);
}
```

Usage:

```ts
const { operationId, scanId } = await call<ScanStarted>('files_scan', { folderId, includeHidden: false });
const stop = track(operationId, (event, p) => {
  if (event === 'scan://progress') setProgress(p as ScanProgress);
  if (event === 'scan://completed') { stop(); showResults((p as ScanCompleted).summary); }
  if (event === 'op://completed') { stop(); showEndState(p as OpCompleted); } // cancelled / failed
});
```

Lists (Transfers & Inbox, Nearby Devices) should **also** listen globally to `transfer://state` and `device://*`, because the receiver learns a `transferId` from `transfer://incoming`, not from a command. Keep both: the router for "the job this screen started", global listeners for lists and badges.

## 5. Paging with cursors

`files_list`, `history_list` and `transfers_list` return `Page<T> = { items: T[]; nextCursor?: string }`.

- `limit` defaults to 50, max 500.
- Pass `nextCursor` back as `cursor`. It's absent on the last page.
- When search, filter or sort changes, drop the cursor and start again.
- `files_list`: a bad cursor gives `E_INVALID_INPUT` (restart from page one). `E_NOT_FOUND` means the scan was replaced or doesn't exist: reload `scans_latest`.
- `Page` has no total count. For the scan total, use `ScanSummary.filesScanned`.

```ts
import type { Page } from '../bindings/Page';
import type { FileItem } from '../bindings/FileItem';
import type { FileListRequest } from '../bindings/FileListRequest';

async function loadMore(req: FileListRequest, cursor?: string) {
  const page = await call<Page<FileItem>>('files_list', cursor ? { ...req, cursor } : req);
  return { items: page.items, next: page.nextCursor }; // next undefined => last page
}
```

Use a virtualised list for files. A folder can have hundreds of thousands of files; live.js caps at 5,000 only because the prototype renders every row.

### New in 0.6.0: duplicates, plan actions and operation details are paged

A real 194K-file Downloads folder had 32,618 duplicate groups; sending them all at once froze the window. These three now page with the same `cursor` / `nextCursor` pattern:

- **`duplicates_list { scanId, cursor?, limit? }`** (**breaking**: was an array) → `DuplicatesPage { items, nextCursor?, groupCount, fileCount, recoverableBytes }`. Default 50 groups, max 200, most space to free first. Use the totals for the header ("32,618 groups · 12 GB"), not `items.length`. Each group's `files` holds at most 50 copies (`fileCount` is the real number), with `suggestedKeepId` first. Show "+N more copies, kept" for the rest: copies you don't list and don't send are kept.
- **Plan previews** (`categorize_preview`, `duplicates_preview`, `rules_preview`): `plan.actions` holds the first 100. If `plan.nextActionsCursor` is set, load more with `plan_actions { planId, cursor: plan.nextActionsCursor, limit? }` → `Page<PlannedAction>` (default 100, max 500) as the user scrolls. Show `actionCount` as the total. Apply always applies the whole plan; you don't need to load every page first. `plan_actions` gives `E_NOT_FOUND` when the plan expired (preview again) and `E_INVALID_INPUT` after it was applied or for a bad cursor.
- **`operation_detail { id, cursor?, limit? }`** → `OperationDetail { summary, items, nextCursor? }`. Default 100, max 500. Use `summary` from the first page; later pages only add `items`.

In `history_list`, rows for operations with more than 500 changed files get a quick `undoable` answer; `operation_undo` can still refuse with `E_UNDO_UNAVAILABLE`, so keep handling it.

## 6. TypeScript types

- Location: `bindings/*.ts` at the repo root. One file per type, generated by ts-rs from the Rust DTOs.
- Regenerate: `cargo test -p fp-core` (or `cargo test --workspace`). Never edit them by hand.
- `AppError.details` uses `bindings/serde_json/JsonValue.ts`.
- `Page<T>` is generic: `Page<FileItem>`, `Page<OperationSummary>`, `Page<TransferSummary>`.

Import with `import type` so nothing is bundled. A path alias keeps imports short:

```jsonc
// ui/tsconfig.json (if the UI lives in ui/ next to bindings/)
{
  "compilerOptions": {
    "baseUrl": ".",
    "paths": { "@bindings/*": ["../bindings/*"] }
  }
}
```

```ts
import type { Plan } from '@bindings/Plan';
import type { OpCompleted } from '@bindings/OpCompleted';
```

(With Vite, add the same alias in `vite.config.ts` `resolve.alias`, or use `vite-tsconfig-paths`.)

Optional: a typed command map gives you checked names and payloads. Only list commands you use; keep names exactly as in commands.md:

```ts
import type { PingResponse } from '@bindings/PingResponse';
import type { ScanRequest } from '@bindings/ScanRequest';
import type { ScanStarted } from '@bindings/ScanStarted';
import type { ApplyRequest } from '@bindings/ApplyRequest';
import type { JobStarted } from '@bindings/JobStarted';
import type { Settings } from '@bindings/Settings';
import type { SettingsPatch } from '@bindings/SettingsPatch';

interface Commands {
  app_ping: [void, PingResponse];
  settings_get: [void, Settings];
  settings_set: [SettingsPatch, Settings];
  files_scan: [ScanRequest, ScanStarted];
  operation_apply: [ApplyRequest, JobStarted];
}

export function cmd<K extends keyof Commands>(name: K, ...req: Commands[K][0] extends void ? [] : [Commands[K][0]]) {
  return call<Commands[K][1]>(name, req[0]);
}
```

Fixtures (`fixtures/commands/*.json`, `fixtures/events/*.json`) are good for a mock `invoke` in Storybook or tests: each command file has named cases (`success`, `permission_denied`, …) so you can drive every state.

> Note: `SimulateJobRequest.stepMs` is generated as required, but the backend defaults it (commands.md shows `stepMs?`). Pass it explicitly.

## 7. Capabilities and CSP

### Capabilities

`src-tauri/capabilities/default.json` grants `core:default` to the window labelled `main`. That covers `invoke` and event `listen`. App commands need no extra permission. If you rename the window label or add a second window, update `windows` there. Don't add plugin permissions (e.g. JS dialog, fs) without talking to Developer 1: the backend opens pickers itself and the UI must not touch the filesystem.

### CSP: restore the strict policy when you replace `ui-dev`

The prototype uses inline `onclick` handlers, so `tauri.conf.json` is temporarily relaxed:

```json
"security": {
  "csp": "default-src 'self'; script-src 'self' 'unsafe-inline'; connect-src ipc: http://ipc.localhost; img-src 'self' data:; style-src 'self' 'unsafe-inline'",
  "dangerousDisableAssetCspModification": true
}
```

When your UI replaces `ui-dev`, in the same PR:

1. Remove `'unsafe-inline'` from `script-src` (so `script-src 'self'`).
2. Remove `dangerousDisableAssetCspModification`.
3. Remove `'unsafe-inline'` from `style-src` too if your UI doesn't need inline styles.
4. Don't add remote origins. The app is local-first.

```json
"security": {
  "csp": "default-src 'self'; script-src 'self'; connect-src ipc: http://ipc.localhost; img-src 'self' data:; style-src 'self'"
}
```

No inline `<script>`, no `onclick="…"` attributes, no `eval`. Don't ship a release build with the prototype.

## 8. Screen-by-screen checklist

Legend: ✅ implemented · 🧪 fixtures only (planned; milestone in brackets), as listed in commands.md.

Read `platform_capabilities` once at start and keep it in a store. Hide or explain features whose flag is `false` (`trash`, `trashUndo`, `lanDiscovery`, `longPaths`; `folderMonitoring` and `resumableTransfers` are `false` in the first release). Use `trashLabel` ("Trash" / "Recycle Bin") and `fileManagerLabel` ("Finder" / "File Explorer") in copy.

### 8.1 Overview

| Use | Status |
|---|---|
| `scans_latest` → `ScanSummary` or `null` | ✅ |
| `devices_list` (count `state === 'trusted'`) + `device://found/updated/lost` | ✅ |
| `transfers_list { limit }` (recent transfers) + `transfer://state` | ✅ |
| `history_list { limit }` (recent activity) | ✅ |
| `duplicates_list { scanId, limit: 1 }` (use `groupCount` / `recoverableBytes`; zero until `duplicates_find` ran for the scan) | ✅ |

States: first run (`scans_latest` is `null`: call to action "Choose a folder"), has scan, loading. Show sample-free empty states for sections whose command isn't ready.

### 8.2 Scan & Organize

| Use | Status |
|---|---|
| `folders_list` → `GrantedFolder[]` (show `available: false` as unavailable) | ✅ |
| `folders_grant { title? }` → `{ folder? }` (absent = picker closed: do nothing) | ✅ |
| `files_scan { folderId, includeHidden }` → `ScanStarted { scanId, operationId }` | ✅ |
| `scan://progress`, `scan://completed`, `op://completed` (cancelled/failed) | ✅ |
| `files_cancel { operationId }` | ✅ |
| `files_list { scanId, kind?, query?, sort?, direction?, cursor?, limit? }` | ✅ |
| `files_get_metadata { id }` → `FileDetail` | ✅ |
| `files_reveal { id }` ("Show in Finder / File Explorer") | ✅ |

States to render:

- **Idle**: no folder or no scan yet.
- **Permission**: `E_PERMISSION_DENIED` (retryable). Explain OS settings, offer Try again.
- **Scanning**: `ScanProgress.total` is usually absent, so show an indeterminate bar with `filesScanned` / `foldersScanned`, and Cancel.
- **Results**: list with search (`query`), filter (`kind`), sort (`name`, `kind`, `size`, `modified`, `location`) and direction.
- **Empty**: `summary.filesScanned === 0`. Hidden files and macOS packages are skipped.
- **Error**: `op://completed` with `failed` and `error`, or the command rejected (`E_NOT_FOUND` folder revoked, `E_PATH_NOT_FOUND`, `E_PERMISSION_DENIED`).
- **Cancelled**: `op://completed` with `cancelled`. Partial results aren't kept; the previous scan of that folder stays.
- **Already scanning**: `files_scan` rejects with `E_INVALID_INPUT` and `details.operationId`. Attach to that operation instead.

Also show `ScanCompleted.skippedEntries` (unreadable entries), and badges for `isPlaceholder` (cloud file, not downloaded) and `isSymlink`. A completed scan replaces that folder's previous results, so old `scanId` / `fileId` values return `E_NOT_FOUND`.

### 8.3 Categories

| Use | Status |
|---|---|
| `categories_summary { scanId }` → `CategorySummary[] { kind, fileCount, totalBytes }` | ✅ |
| `files_list { scanId, kind }` (files of one category) | ✅ |
| `categorize_preview { scanId, destFolderId?, kinds?, conflictPolicy? }` → `Plan` | ✅ |
| `operation_apply { planId, confirmReplace }` → `JobStarted` | ✅ |
| `op://progress`, `op://completed` | ✅ |

States: loading, counts per kind, preview (see the Organise flow, §9), applying, done / partial / failed / cancelled. `destFolderId` must be a granted folder ID; absent means the scanned folder itself. Default `conflictPolicy` from `Settings.defaultConflictPolicy`.

### 8.4 Duplicates

| Use | Status |
|---|---|
| `duplicates_find { scanId }` → `JobStarted`; `op://progress` (phase `hashing`), `op://completed` | ✅ |
| `duplicates_list { scanId, cursor?, limit? }` → `DuplicatesPage` (paged, see §5; empty until `duplicates_find` has run for this scan) | ✅ |
| `duplicates_preview { scanId, fileIds, action }` → `Plan` (first 100 actions; rest via `plan_actions`) | ✅ |
| `operation_apply`, `operation_undo` | ✅ |

States: not checked yet, hashing (progress, cancel), no duplicates, groups (preselect all except `suggestedKeepId`; show `recoverableBytes`), preview, applying, done, **partial** (`E_FILE_IN_USE`, e.g. "2 skipped: file in use"). `duplicates_preview` rejects with `E_INVALID_INPUT` if the selection would remove every copy in a group: prevent that in the UI too (the error has `details.groupId`, so you can highlight the group). `action` is `trash` or `moveToReview`; default from `Settings.defaultDuplicateAction`. `duplicates_find` is not an operation in History: don't offer Undo for it. Run it when the user opens Duplicates for a scan that hasn't been checked (remember the `scanId` you checked; a new scan needs a new check). After an apply or undo, call `duplicates_list` again. On macOS, Undo restores trashed duplicates; elsewhere it explains that they're in the Recycle Bin. `ui-dev/live.js` has a working example.

### 8.5 Folder Rules

| Use | Status |
|---|---|
| `rules_list` → `Rule[]` | ✅ |
| `rules_save` (`Rule` without `id` = create) → `Rule` | ✅ |
| `rules_delete { id }` | ✅ |
| `rules_preview { ruleId, scanId, conflictPolicy? }` → `Plan` (may have 0 actions) | ✅ |
| `operation_apply`, `operation_undo` | ✅ |

Conditions (`RuleCondition`, all must match): `nameContains`, `nameStartsWith`, `extension`, `olderThan { days }`, `largerThan { bytes }`, `kind`. Actions (`RuleAction`): `move` / `copy` (`destFolderId` + `destination` segments) or `rename { pattern }`. States: no rules, list, editor with inline `E_INVALID_INPUT` (`details.field`) or `E_PATH_NOT_ALLOWED` (destination not granted), preview with 0 matches, preview with matches, applying. The enable toggle is just `rules_save` with `enabled` flipped. Rename patterns use `{name}`, `{ext}`, `{date}`, `{n}` (see "Rules behaviour" in commands.md). The preview's actions say `move`, `copy` or `rename`: use that for the confirm button ("Copy 12 files").

### 8.6 History & Undo

| Use | Status |
|---|---|
| `history_list { cursor?, limit? }` → `Page<OperationSummary>` (newest first) | ✅ |
| `operation_detail { id, cursor?, limit? }` → `OperationDetail { summary, items, nextCursor? }` (paged, see §5) | ✅ |
| `operation_undo { id }` → `JobStarted` (undo is its own operation); `op://progress` (phase `undoing`), `op://completed` | ✅ |

Render each row from `OperationSummary`: `title`, `detail`, `status` (`running`, `completed`, `partial`, `cancelled`, `failed`, `undone`), counts, times. Show Undo only when `undoable` is `true`; otherwise show `undoUnavailableReason`. `operation_undo` can still reject with `E_UNDO_UNAVAILABLE` (files changed since): show the reason, refresh the row. Detail view: per-file `action`, `name`, `from`, `to`, `outcome` (`pending`, `done`, `skipped`, `failed`, `undone`) and `error`. Hide undo-from-Trash if `capabilities.trashUndo` is `false`.

### 8.7 Nearby Devices

| Use | Status |
|---|---|
| `devices_discover_start` (on mount; idempotent) → `null`, or `E_DISCOVERY_BLOCKED` | ✅ |
| `devices_discover_stop` (keeps advertising; effectively a no-op) | ✅ |
| `devices_list` → `Device[]` | ✅ |
| `device://found`, `device://updated`, `device://lost` | ✅ |
| `devices_add_manual { host, port? }` → `Device` (`E_PEER_DISCONNECTED`, `E_PROTOCOL_MISMATCH`) | ✅ |
| `devices_forget { deviceId }` | ✅ |
| `pair_request { deviceId }` → `PairingStarted { pairingId, deviceId, code, expiresAt }` | ✅ |
| `pair://incoming` → `PairIncoming { pairingId, device, code, expiresAt }` | ✅ |
| `pair_respond { pairingId, accept }` | ✅ |
| `pair_cancel { pairingId }` | ✅ |
| `pair://result` → `PairResult { pairingId, deviceId, outcome, error? }` | ✅ |

Device states: `trusted`, `new`, `pairing`, `unavailable`. `device://lost` is only sent for **new** devices; trusted ones turn `unavailable` via `device://updated`. Upsert by `deviceId`. Show `fingerprint` and `address` in the details panel.

States: searching (no devices yet), list, discovery blocked (banner + Try again + manual add form), pairing modal, waiting for the other side, result toast, forget confirmation.

**Pairing flow (both sides call `pair_respond`):**

1. Initiator: `pair_request` → show `code` (display as "482 913") → user checks it matches the other screen → `pair_respond { pairingId, accept: true }` → "Waiting for the other computer…".
2. Receiver: `pair://incoming` arrives (any screen) → show the same code → `pair_respond { pairingId, accept }`.
3. The device becomes trusted only when **both** accept. Each side gets `pair://result` with **its own** `pairingId`. Outcomes: `approved`, `rejected`, `timedOut`, `failed`.
4. Codes expire after 2 minutes (`expiresAt`). Show a countdown. `pair_respond` after expiry rejects with `E_PAIRING_FAILED` (retryable: start again).
5. Backing out: the receiver who hasn't approved calls `pair_respond { accept: false }`. The initiator, or anyone who already approved, calls `pair_cancel`. (live.js `API.pairNo`.)
6. After `pair://result`, refresh `devices_list`.

### 8.8 Send Files

| Use | Status |
|---|---|
| `transfer_pick_items { mode: 'files' \| 'folder' }` → `PickedItems { selectionId?, items, totalBytes }` | ✅ |
| `transfer_send { deviceId, selectionId }` → `TransferStarted { transferId }` (`E_NOT_PAIRED`, `E_PEER_DISCONNECTED`) | ✅ |
| `transfer://state`, `transfer://progress` | ✅ |
| `transfer_cancel { transferId }` | ✅ |
| `transfer_retry { transferId }` → `TransferStarted` (**new** ID) | ✅ |

Wizard mapping (6 steps): Choose files → Choose device → Receiver approval (`queued`, `connecting`, `awaitingApproval`) → Transfer (`transferring` + progress) → Verify (`verifying`) → Done (`completed`). End states: `failed` (show `error`, Retry), `cancelled`, `declined` (neutral, Send again).

- `selectionId` absent means the picker was closed. Picking again replaces the selection.
- Only `trusted` devices can be chosen. Send others to Nearby Devices to pair.
- Progress: `bytesDone / totalBytes`, `filesDone / fileCount`, `bytesPerSecond?` (time left), `currentItem?`.
- Retry starts from the beginning with a new `transferId` (switch tracking to it). It only works while the app stays open; transfers running when the app quit are marked `failed`.

### 8.9 Transfers & Inbox

| Use | Status |
|---|---|
| `transfer://incoming` → `TransferIncoming { transferId, device, items, fileCount, totalBytes, defaultDest }` | ✅ |
| `transfer_accept { transferId, destFolderId? }` (`E_DISK_FULL`, `E_NOT_FOUND`) | ✅ |
| `transfer_decline { transferId }` | ✅ |
| `transfer://conflict` → `TransferConflict { transferId, itemId, name, incomingSizeBytes, existingSizeBytes, existingModifiedAt? }` | ✅ |
| `transfer_resolve_conflict { transferId, itemId, choice, applyToAll }` | ✅ |
| `transfers_list { cursor?, limit? }` → `Page<TransferSummary>` | ✅ |
| `transfer_cancel`, `transfer_retry` | ✅ |

**Sharing specifics:**

- Incoming requests come only from trusted devices. They expire after 10 minutes.
- "Save to": a granted folder (`destFolderId` from `folders_list`) or nothing (Downloads). `defaultDest` is for display only.
- **All conflicts are settled before any data moves.** After accept, the receiver may get one or more `transfer://conflict` events. Queue them and show one dialog at a time. `choice` is a `ConflictPolicy`: `keepBoth`, `replace`, `skip`. With `applyToAll: true`, drop the queued conflicts for that transfer (as live.js does).
- **Replace moves the existing file to the Trash / Recycle Bin first.** Say so with `trashLabel` and ask for an explicit confirmation. If the move to Trash fails, the backend keeps both, so nothing is lost.
- Remove the incoming card when `transfer://state` moves past `awaitingApproval` for that ID.
- Files are verified with BLAKE3. Show `TransferSummary.verified`. `E_INTEGRITY_FAILED` ends the transfer `failed` (retryable).
- History rows: refresh `transfers_list` on every `transfer://state` (or update the row in place). Offer Retry on `sent` rows that are `failed`, `cancelled` or `declined`.

### 8.10 Settings

| Use | Status |
|---|---|
| `settings_get` → `Settings` | ✅ |
| `settings_set` (`SettingsPatch`, only changed fields) → full `Settings` | ✅ |
| `folders_list`, `folders_grant`, `folders_revoke { id }` | ✅ |
| `platform_capabilities` → `Capabilities` | ✅ |
| `app_ping` → `PingResponse` (version / about panel; `contractVersion`, `dbReady`) | ✅ |

Settings fields: `pathDisplayMode`, `defaultConflictPolicy`, `defaultDuplicateAction`, `deviceName`, `discoverable`. `deviceName` is trimmed and must be 1–63 characters with no control characters, otherwise `E_INVALID_INPUT`. Revoking the folder of the current scan invalidates it: clear the scan view.

## 9. The Organise flow (preview → apply → history)

Every change to files goes through a plan. There is no command that moves files without one.

```ts
import type { Plan } from '@bindings/Plan';
import type { JobStarted } from '@bindings/JobStarted';
import type { OpProgress } from '@bindings/OpProgress';
import type { OpCompleted } from '@bindings/OpCompleted';

// 1. Preview. Nothing is touched.
const plan = await call<Plan>('categorize_preview', {
  scanId,
  conflictPolicy: settings.defaultConflictPolicy,
});

// 2. User reviews plan.actions (from / to / conflict), plan.actionCount,
//    plan.conflictCount, plan.totalBytes. plan.actions is the first 100;
//    load more with plan_actions while plan.nextActionsCursor is set (§5). If plan.actionCount === 0, say
//    "Nothing to change" and don't offer Apply.

// 3. Apply exactly that plan.
const confirmReplace = plan.needsReplaceConfirmation ? userTickedReplaceBox : false;
try {
  const { operationId } = await call<JobStarted>('operation_apply', { planId: plan.planId, confirmReplace });
  const stop = track(operationId, (event, p) => {
    if (event === 'op://progress') setApplyProgress(p as OpProgress);
    if (event === 'op://completed') { stop(); onApplyDone(p as OpCompleted); }
  });
} catch (e) {
  if (!isAppError(e)) throw e;
  switch (e.code) {
    case 'E_PLAN_STALE':   // files changed since the preview; nothing changed
    case 'E_NOT_FOUND':    // plan expired (30 min) or unknown
      return showRePreview(e.message); // "Preview again" re-runs step 1
    case 'E_INVALID_INPUT': // replace not confirmed
      return askReplaceConfirmation();
    default:
      return showError(e);
  }
}
```

Rules:

- **Plan expiry: 30 minutes** after `createdAt` (`expiresAt`). Disable Apply after `expiresAt` and offer "Preview again".
- **`E_PLAN_STALE`**: on apply, the backend checks every file still has the size and modified time from the preview. If any differ, nothing changes. `details.changedItems` may say how many. Re-run the preview.
- **Replace**: if `plan.needsReplaceConfirmation` is `true`, show which actions replace files (`action.conflict.policy === 'replace'`), say the existing files go to the Trash, and require a tick box. Send `confirmReplace: true` only then.
- **Keep both**: `conflict.resolvedName` is the new name. Show it.
- **Progress**: `op://progress` has `phase` (`copying`, `moving`, `renaming`, `trashing`, `verifying`, …), `completed`, `total?`, `bytesDone?`, `bytesTotal?`. Cancel with `operation_cancel { operationId }`.
- **Result**: `op://completed.status`:
  - `completed`: success toast with `detail`.
  - `partial`: some items failed or were skipped. `error` is the first failure. Offer "View details" (`operation_detail`). Typical cause: `E_FILE_IN_USE`.
  - `cancelled`: neutral. Items already done can be undone from History.
  - `failed`: show `error`; offer Try again if `error.retryable` (with a fresh preview).
- **History**: after the final event, refresh `history_list`. The row's `operationId` is the same as the apply's. Open `operation_detail { id: operationId }` for per-file outcomes.
- The same flow applies to `duplicates_preview` and `rules_preview`.

Build the progress, cancel and partial-failure UI now with `dev_simulate_job { steps, stepMs, failAt? }` (debug builds only). It emits `op://progress` and `op://completed` (`partial` with `E_FILE_IN_USE` when `failAt` is set).

## 10. Definition of done for integration

- [ ] `app_ping` called at start; `contractVersion` logged/shown in About; mismatch with the version you built against is visible to you.
- [ ] All calls go through one wrapper using `{ req }`; every rejection is handled as `AppError`.
- [ ] Event router started before the first command; early events buffered and replayed; listeners cleaned up (`unlisten`) on unmount.
- [ ] Every job view matches events by `operationId` / `transferId` / `pairingId`.
- [ ] `pair://incoming`, `transfer://incoming`, `transfer://conflict` handled app-wide, on any screen.
- [ ] No filesystem path is ever sent to the backend. No JS dialog/fs plugin used for paths.
- [ ] Paths displayed according to `Settings.pathDisplayMode`.
- [ ] Every screen in §8 renders its loading, empty, error (with Try again only if `retryable`), cancelled and success states. Partial results shown for `partial`.
- [ ] Features hidden or explained when a `platform_capabilities` flag is `false`; `trashLabel` / `fileManagerLabel` used in copy.
- [ ] Organise: preview shown before any apply; replace needs explicit confirmation; `E_PLAN_STALE` and expiry lead to "Preview again".
- [ ] Sharing tested with two instances (BACKEND_SETUP §4): pair (both approve), send, accept, conflicts (keep both / replace / skip, apply to all), cancel, decline, retry, discovery blocked → manual add.
- [ ] Lists use cursor paging and a virtualised view.
- [ ] Duplicates, plan previews and operation details page (0.6.0); totals come from the page objects, not `items.length`.
- [ ] Every async page load drops its result if the screen, plan or operation changed meanwhile, and double clicks can't load the same page twice.
- [ ] 🧪 screens use fixtures and are switched to the real command when commands.md marks it ✅.
- [ ] `frontendDist` / `devUrl` point at the new UI; `ui-dev` no longer loaded.
- [ ] CSP restored to strict (`script-src 'self'`, no `'unsafe-inline'` scripts, no `dangerousDisableAssetCspModification`).
- [ ] Tested on macOS and Windows.

## 11. Open questions for Developer 2

From commands.md "Changes from the plan docx" (please confirm):

1. **Naming follows the prototype**, not the docx: `operation_apply` instead of `files_move` / `files_copy`; `pair_*` / `transfer_*` instead of `sharing_*`; events `domain://name` instead of `scan-progress`. OK?
2. **No direct `files_move` / `files_copy`.** Every change goes through a plan. OK for the UI flows?
3. **`transfer_pick_items` and `folders_grant`** open native pickers in the backend so the UI never sends paths. OK?
4. **`scans_latest`** added for Overview. Enough for that screen?
5. **Transfer progress uses `bytesDone`**, not the docx's `bytesSent`, because the receiver emits it too. OK?
6. The contract is **0.6.0, draft, not yet approved by Developer 2**. Please review and sign off.

From docs/IMPLEMENTATION_PLAN.md §11:

7. **Repo:** monorepo with `ui/`, or a separate frontend repo? (Decides `frontendDist` / `devUrl` and how you import `bindings/`.)
8. **Default duplicate action:** Trash or "move to review folder"?
9. **Distribution:** direct download (not sandboxed) or Mac App Store (sandboxed, needs security-scoped bookmarks)?
10. **Path display mode default:** friendly, short or full?
11. **Undo window:** undo available indefinitely while files are untouched, or expire after N days?

Gaps noticed while writing this guide (raise with Developer 1):

12. `Page<T>` has no total count. Filtered views ("312 images") need `categories_summary` or a count field.
13. No command returns this computer's own IP/port, so the UI can't show "your address" for the manual-add fallback (and the port changes if 47800 is taken).
14. (Settled in 0.5.0: `Settings.discoverable` works. Off = not advertised and new pairing requests refused; trusted computers can still send.)
15. (Settled in 0.6.0: `Plan.actions` is capped at 100; page the rest with `plan_actions` using `nextActionsCursor`. `actionCount` is the total.)
16. `OperationKind` includes `scan`. Do scans appear in `history_list`?
17. (Settled in 0.4.0: `categories_summary`, `categorize_preview` and `operation_undo` shipped with M3. Settled in 0.5.0: duplicates and rules shipped; Undo restores trashed files on macOS.)
