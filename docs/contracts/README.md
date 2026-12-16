# FilePorter backend contract

**Contract version: 0.6.0 (draft, not yet approved by Developer 2)**

This folder is the agreement between the Rust backend (Developer 1) and the UI (Developer 2). Neither side renames a command, event or field, or changes a payload's shape, without updating this folder, the fixtures and the generated types in one PR that both developers approve.

| File | What it defines |
|---|---|
| [commands.md](commands.md) | Every Tauri command: request, response, errors, status |
| [events.md](events.md) | Every backend → UI event and its payload |
| [errors.md](errors.md) | Error object, every error code, and which ones are retryable |
| [CHANGELOG.md](CHANGELOG.md) | Contract version history |
| [`/fixtures`](../../fixtures) | Sample success and failure JSON for every command and event, for UI mocks |
| [`/bindings`](../../bindings) | TypeScript types generated from the Rust DTOs (`cargo test` regenerates them) |

## Conventions

- **Calling a command.** Every command takes zero or one argument, always named `req`:
  ```ts
  import { invoke } from '@tauri-apps/api/core';
  const started = await invoke<ScanStarted>('files_scan', { req: { folderId, includeHidden: false } });
  const ping = await invoke<PingResponse>('app_ping');
  ```
- **Command names** are `domain_verb` in snake_case: `files_scan`, `operation_apply`, `pair_request`.
- **Event names** are `domain://name`: `scan://progress`, `transfer://state`.
- **JSON fields** are camelCase. Optional fields are **omitted**, never `null`. The one exception: a command whose whole response is "nothing" returns `null` (e.g. `scans_latest` before any scan, or commands with no response body).
- **Enums** are camelCase strings (`"keepBoth"`, `"awaitingApproval"`). Tagged unions use a `type` field (`{ "type": "olderThan", "days": 30 }`).
- **Byte counts** are plain numbers. **Timestamps** are RFC 3339 UTC strings (`2026-12-12T09:41:00Z`). The UI formats them for display.
- **IDs** are opaque strings with a readable prefix (`op-…`, `file-…`, `tx-…`). Don't parse them.
- **Paths.** The UI never sends a filesystem path to the backend. Folders and files are chosen in native pickers that the backend opens (`folders_grant`, `transfer_pick_items`), and everything after that uses IDs. Paths in responses (`path`, `from`, `to`) are for display only, according to the user's *path display mode* setting.
- **Errors.** A failed command rejects the `invoke` promise with an `AppError` (`{ code, message, retryable, details? }`). See [errors.md](errors.md).
- **Long jobs.** A command that starts a long job returns at once with an `operationId` (or `transferId` / `pairingId`). Progress and the result arrive as events carrying that ID. Cancel with `operation_cancel` / `transfer_cancel`. Progress events arrive at most about 10 times per second per job.
- **Changes before anything is touched.** Anything that moves, renames, copies or deletes files is a two-step flow: a `*_preview` command returns a `Plan` that the UI shows, then `operation_apply({ planId })` runs exactly that plan. There is no command that mutates files without a plan.

## Versioning

`CONTRACT_VERSION` in `fp-core` and `app_ping().contractVersion` report the version.

- **Additive change** (new optional field, new command, new event, new error code): minor bump.
- **Breaking change** (rename, remove, type change, new required request field): needs both developers' agreement, updated fixtures and bindings, and a major bump (while we're at 0.x, a minor bump plus a **BREAKING** note).

The fixture test (`crates/fp-core/tests/fixtures.rs`) fails CI if a fixture and its DTO disagree.

## Using the fixtures in the UI

Each `fixtures/commands/<command>.json` file has named cases:

```json
{ "command": "files_scan",
  "cases": [
    { "name": "success", "request": { … }, "response": { … } },
    { "name": "permission_denied", "request": { … }, "error": { "code": "E_PERMISSION_DENIED", … } }
  ] }
```

A mock `invoke` can pick a case by name to drive each UI state (loading, empty, permission denied, conflict, cancelled, partial failure, success). Event fixtures (`fixtures/events/<name>.json`) list example payloads to replay.
