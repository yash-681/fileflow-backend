# Running the FilePorter backend locally

For Developer 2 (frontend). This gets the Rust backend and the Tauri shell running on your machine from zero, so you can build the UI against the real thing.

Source of truth for the API is [`docs/contracts`](../contracts). This page only covers setup. For how to call the backend from your UI, see [INTEGRATION_GUIDE.md](INTEGRATION_GUIDE.md).

---

## 1. Prerequisites

| | macOS | Windows |
|---|---|---|
| Rust | [rustup](https://rustup.rs) | [rustup](https://rustup.rs) (`rustup-init.exe`) |
| Toolchain | Picked automatically from `rust-toolchain.toml` (`stable` + `rustfmt`, `clippy`) | Same |
| Minimum Rust | 1.83 (`rust-version` in `Cargo.toml`) | Same |
| C toolchain | Xcode Command Line Tools: `xcode-select --install` | Microsoft C++ Build Tools ("Desktop development with C++" workload, MSVC + Windows SDK) |
| Webview | Built in (WKWebView) | WebView2 (preinstalled on Windows 11; install the Evergreen runtime on Windows 10) |
| Tauri CLI | Optional. Needed only for `cargo tauri dev` / `beforeDevCommand`: `cargo install tauri-cli --version "^2" --locked` | Same |
| Node.js | Only if your UI needs it (Vite, npm packages such as `@tauri-apps/api`). The backend does not. | Same |

You don't need to run `rustup toolchain install` yourself. The first `cargo` command in the repo reads `rust-toolchain.toml` and installs the right toolchain and components.

Check it worked:

```bash
rustc --version     # 1.83 or newer
cargo --version
```

On Windows, use the MSVC toolchain (the rustup default), not GNU. Run commands from PowerShell or the "Developer PowerShell for VS".

## 2. Build and run

The app window loads the real frontend ([rajbishaw/fileporter-frontend](https://github.com/rajbishaw/fileporter-frontend)), which must sit next to this checkout as `fileporter-frontend`:

```bash
git clone https://github.com/rajbishaw/fileporter-frontend.git fileporter-frontend
git clone -b develop https://github.com/yash-681/fileflow-backend.git fileporter-backend

# Terminal 1: the frontend dev server (port 1420)
cd fileporter-frontend && npm install && npm run dev

# Terminal 2: the backend app window
cd fileporter-backend && cargo run -p fileporter
```

The first build takes a few minutes. Debug builds load `http://localhost:1420`, so start the frontend first (otherwise the window is blank; reload it with Cmd/Ctrl+R once Vite is up). Release builds bundle `../fileporter-frontend/dist` (run `npm run build` there first).

`ui-dev/` (the older clickable prototype) is no longer loaded by the app. It still works in a browser for reference.

Other ways to run:

```bash
cargo tauri dev          # same, via the Tauri CLI; also runs build.beforeDevCommand if set
./target/debug/fileporter            # macOS: run the already-built binary
.\target\debug\fileporter.exe        # Windows
```

`cargo run -p fileporter` builds a debug build. Debug builds also enable the `dev_simulate_job` command and log to stdout.

### Repo layout (short)

| Path | What |
|---|---|
| `crates/fp-core` | DTOs, `AppError`, error codes, event names. Source of the TS bindings. |
| `crates/fp-store` | SQLite database and migrations |
| `crates/fp-fs` | Scanning, metadata, file ops |
| `crates/fp-organize` | Plans, executor, journal, undo, rules |
| `crates/fp-net` | Discovery, pairing, transfers |
| `src-tauri` | Tauri app: command registration (`src/lib.rs`), events, logging, `tauri.conf.json`, capabilities |
| `ui-dev` | Temporary UI. Your UI replaces it. |
| `bindings` | Generated TypeScript types |
| `fixtures` | Example request/response/event JSON for every command and event |

## 3. Where data and logs live

The app identifier is `com.fileporter.desktop`.

| | macOS | Windows |
|---|---|---|
| Data dir (Tauri app data dir) | `~/Library/Application Support/com.fileporter.desktop/` | `%APPDATA%\com.fileporter.desktop\` |
| Logs (Tauri app log dir) | `~/Library/Logs/com.fileporter.desktop/` | `%LOCALAPPDATA%\com.fileporter.desktop\logs\` |

What's in the data dir:

| File | What |
|---|---|
| `fileporter.db` | SQLite database: settings, granted folders, scans, devices, transfers, history |
| `identity-cert.der`, `identity-key.der` | This install's sharing identity. `deviceId` is derived from it. |

Logs are written to `fileporter.log.<date>` (rotated daily). Debug builds also print to the terminal.

### Environment variables

| Variable | Effect | Default |
|---|---|---|
| `FILEPORTER_DATA_DIR` | Use this folder for data instead of the app data dir. Logs then go to `<dir>/logs`. Gives a fully separate instance (own database, identity and logs). | Tauri app data dir |
| `FILEPORTER_PORT` | Preferred TCP port for sharing. If it's taken, the app picks any free port. | `47800` |
| `FILEPORTER_LOG` | Log filter (`tracing` `EnvFilter` syntax): `error`, `warn`, `info`, `debug`, `trace`, or per-crate like `info,fp_net=debug`. | Debug builds: `info,fileporter_lib=debug,fp_store=debug`. Release: `info`. |
| `FILEPORTER_TRASH_DIR` | Send files to this folder instead of the real Trash / Recycle Bin (Replace, duplicates, undoing a copy). Handy while testing. | The system Trash |
| `FILEPORTER_KEYCHAIN` | `1` keeps the device key in the macOS Keychain / Windows Credential Manager, `0` in a 0600 file in the data folder. | Release builds: `1` (macOS, Windows), unless `FILEPORTER_DATA_DIR` is set. Debug builds: `0`. |

Examples:

```bash
# macOS
FILEPORTER_LOG=debug cargo run -p fileporter
```

```powershell
# Windows (PowerShell)
$env:FILEPORTER_LOG = "debug"; cargo run -p fileporter
```

## 4. Running a second instance (testing sharing on one computer)

Sharing needs two computers, or two independent instances on one. Start the normal one, then a second with its own data dir and port:

```bash
# Terminal 1
cargo run -p fileporter

# Terminal 2 (macOS)
FILEPORTER_DATA_DIR=/tmp/fileporter-2 FILEPORTER_PORT=47801 ./target/debug/fileporter
```

```powershell
# Terminal 2 (Windows)
$env:FILEPORTER_DATA_DIR = "$env:TEMP\fileporter-2"; $env:FILEPORTER_PORT = "47801"; .\target\debug\fileporter.exe
```

Then:

1. Rename the second one in Settings (device name) so you can tell them apart.
2. Each shows the other in Nearby Devices within a few seconds.
3. Pair. Approve the code in **both** windows.
4. Send from Send Files. Accept in the other window's Transfers & Inbox.
5. Received files go to Downloads unless you pick a granted folder.

Between two real computers, the same steps work on the same network. If discovery is blocked, use "Add a computer by address" with the other computer's IP (port defaults to 47800).

## 5. Running tests

```bash
cargo test --workspace                                  # unit, contract and IPC tests
cargo clippy --workspace --all-targets -- -D warnings  # lint, as CI does
cargo fmt --all -- --check                              # format check, as CI does
```

CI (`.github/workflows/ci.yml`) runs these on macOS, Windows and Ubuntu, and fails if the generated bindings differ from what's committed.

The fixture test (`crates/fp-core/tests/fixtures.rs`) checks every file in `fixtures/` against the Rust types. If a fixture and a type disagree, CI fails.

## 6. Regenerating the TypeScript bindings

The types in `bindings/*.ts` are generated from the Rust DTOs by [ts-rs](https://github.com/Aleph-Alpha/ts-rs). `.cargo/config.toml` sets `TS_RS_EXPORT_DIR` to `bindings/` at the repo root.

```bash
cargo test -p fp-core       # regenerates bindings/*.ts (cargo test --workspace does too)
```

Don't edit files in `bindings/` by hand. They are overwritten. If a type looks wrong, raise it with Developer 1 so the Rust DTO and the contract docs change together.

## 7. The Backend harness page

`ui-dev/harness.html` is a raw developer tool. Open it from the top bar of the prototype ("Backend harness"). It lets you:

- call `app_ping`, `platform_capabilities`, `settings_get`, and cycle `pathDisplayMode` with `settings_set`
- run `dev_simulate_job` (steps, stepMs, failAt) and cancel it with `operation_cancel`, with a progress bar
- grant a folder (`folders_grant`), scan it (`files_scan`), cancel (`files_cancel`), and page through `files_list` with search, kind, sort and direction
- see the last response (or `AppError`) and a live event log

Use it to see real payloads and errors before wiring a screen. `ui-dev/harness.js` is a short, readable example of the calling convention. `ui-dev/live.js` is the fuller reference adapter (scan flow, pairing, transfers).

## 8. Pointing Tauri at your own frontend

The Tauri config is `src-tauri/tauri.conf.json`. Paths in it are relative to `src-tauri/`.

Today (the frontend repo checked out next to this one):

```json
"build": {
  "devUrl": "http://localhost:1420",
  "frontendDist": "../../fileporter-frontend/dist"
}
```

For a Vite (or similar) app in `ui/` at the repo root instead, it would look like:

```json
"build": {
  "frontendDist": "../ui/dist",
  "devUrl": "http://localhost:5173",
  "beforeDevCommand": { "script": "npm run dev", "cwd": "../ui" },
  "beforeBuildCommand": { "script": "npm run build", "cwd": "../ui" }
}
```

| Key | Used when |
|---|---|
| `frontendDist` | Release builds (`cargo tauri build`), and any build without `devUrl`. A folder of static files. |
| `devUrl` | Debug/dev builds load this URL instead, so you get hot reload. |
| `beforeDevCommand` | Run by `cargo tauri dev` before starting the app. **Not** run by plain `cargo run -p fileporter`: start your dev server yourself in that case. |
| `beforeBuildCommand` | Run by `cargo tauri build`. |

Notes:

- `app.withGlobalTauri` is `true`, so `window.__TAURI__` exists. If you use the npm packages (`@tauri-apps/api`), you can set it to `false`.
- The window label is `main`. The capabilities file (`src-tauri/capabilities/default.json`) grants `core:default` to that window. That is enough for `invoke` and event `listen`. App commands don't need extra permissions.
- The strict CSP is back (no `'unsafe-inline'`, no `dangerousDisableAssetCspModification`), now that the real frontend replaced `ui-dev`.
- If your UI lives in a separate repo, point `frontendDist` / `devUrl` at it, or copy its build output in. Which layout we use is still an open question (see the integration guide).

## 9. Resetting state

Quit the app, then delete the data dir. That removes the database (settings, granted folders, scans, devices, history) **and** the sharing identity, so this install gets a new `deviceId` and paired computers must forget and re-pair it.

```bash
# macOS
rm -rf ~/Library/Application\ Support/com.fileporter.desktop
rm -rf /tmp/fileporter-2                    # second instance, if used
```

```powershell
# Windows
Remove-Item -Recurse -Force "$env:APPDATA\com.fileporter.desktop"
Remove-Item -Recurse -Force "$env:TEMP\fileporter-2"
```

Logs are separate. Delete the log dir too if you want a clean log.

Granting folders on macOS is remembered by the OS (Files & Folders privacy settings), not by FilePorter. Reset those in System Settings if needed.

## 10. Troubleshooting

| Problem | What to do |
|---|---|
| **Port 47800 already in use** (another FilePorter, or something else) | The app falls back to a free port by itself, so sharing still starts. But "Add a computer by address" defaults to 47800, so a manual add from another computer must use the real port. Find it in the log: the line `sharing node listening` has `port=`. Or start with `FILEPORTER_PORT=<free port>`. |
| **macOS asks "Do you want FilePorter to accept incoming network connections?"** | Click Allow. Without it, the other computer can't connect. If you clicked Deny, fix it in System Settings → Network → Firewall → Options. Debug builds are unsigned and rebuilt often, so the prompt can come back after a rebuild. |
| **Windows Defender Firewall prompt** | Allow on Private networks. |
| **Devices don't show up** (mDNS blocked: guest Wi-Fi, VPN, corporate network, firewall) | `devices_discover_start` may fail with `E_DISCOVERY_BLOCKED`, or nothing appears. Use "Add a computer by address" (`devices_add_manual`) with the other computer's IP and port. Both must be on a network that allows direct TCP between them. |
| **Scanning a folder gives `E_PERMISSION_DENIED` on macOS** | macOS protects Desktop, Documents, Downloads, removable and network volumes. Allow FilePorter (or your terminal, when running from `cargo run`) in System Settings → Privacy & Security → Files and Folders, or Full Disk Access. Then try again. The error is retryable. |
| **`E_INVALID_INPUT` when granting a folder** | Whole drives / volume roots are refused on purpose. Pick a folder. |
| **Sharing commands fail with "Sharing couldn't start on this computer"** (`E_INTERNAL`) | The sharing node failed at startup. Check the log for `sharing not started`. Usually a broken identity file or a network error. Restart; reset the data dir as a last resort. |
| **Window is blank / scripts blocked** | Check the webview devtools console (right-click → Inspect in debug builds). If it's a CSP error, your page uses something the CSP blocks. Fix the page, don't loosen the CSP. |
| **Build fails on Windows with linker errors** | The MSVC build tools or Windows SDK are missing. Re-run the Visual Studio Installer and add "Desktop development with C++". |
| **Bindings diff in CI** | Run `cargo test -p fp-core` and commit the changed `bindings/*.ts` (Developer 1's job when a DTO changes). |
