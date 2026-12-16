//! End-to-end tests through Tauri's IPC layer (mock runtime): the same
//! handler list, argument parsing, serialisation, state and events as the real
//! app, against real folders on disk. Only the native folder picker and the
//! window itself are out of reach; folders are granted through the store.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fp_store::Store;
use serde_json::{json, Value};
use tauri::ipc::{CallbackFn, InvokeBody};
use tauri::test::{get_ipc_response, mock_builder, mock_context, noop_assets, INVOKE_KEY};
use tauri::webview::InvokeRequest;
use tauri::{App, Listener, Manager, WebviewWindow};

use crate::state::AppState;

/// Mock apps share global runtime state; run these tests one at a time.
static SERIAL: Mutex<()> = Mutex::new(());

#[test]
fn space_insights_preview_ipc_rejects_invalid_selection() {
    let _guard = SERIAL.lock().unwrap();
    let h = harness();
    assert!(h.ok("app_ping", None)["commands"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == "space_insights_preview"));
    let error = h.err("space_insights_preview", Some(json!({"ids": []})));
    assert_eq!(error["code"], "E_INVALID_INPUT");
    assert_eq!(error["details"]["field"], "ids");
}

#[test]
fn storage_volumes_ipc_reports_support_and_null_unknowns() {
    let _guard = SERIAL.lock().unwrap();
    let h = harness();
    assert!(h.ok("app_ping", None)["commands"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == "storage_volumes"));
    let response = h.ok("storage_volumes", None);
    assert_eq!(
        response["supported"],
        cfg!(any(target_os = "macos", target_os = "linux", windows))
    );
    let volumes = response["volumes"].as_array().unwrap();
    if cfg!(any(target_os = "macos", target_os = "linux", windows)) {
        if cfg!(target_os = "macos") {
            assert!(volumes.iter().any(|v| v["isStartup"] == true));
        }
        assert!(volumes
            .iter()
            .all(|v| v.get("purgeableBytes") == Some(&Value::Null)
                && v.get("importantUsageAvailableBytes").is_some()
                && v.get("snapshotCount").is_some()
                && v.get("purgeableSnapshotCount").is_some()));
    } else {
        assert!(volumes.is_empty());
    }
}

struct Harness {
    _app: App<tauri::test::MockRuntime>,
    webview: WebviewWindow<tauri::test::MockRuntime>,
    store: Arc<Store>,
    events: Arc<Mutex<Vec<(String, Value)>>>,
}

fn harness() -> Harness {
    harness_with(None)
}

/// With sharing on: a real node with its own identity in `dir`.
fn harness_with(sharing: Option<&Path>) -> Harness {
    let app = mock_builder()
        .invoke_handler(app_handlers!())
        .build(mock_context(noop_assets()))
        .expect("mock app");
    let store = Arc::new(Store::open_in_memory().unwrap());
    let mut state = AppState::with_store(store.clone(), None);
    if let Some(dir) = sharing {
        let cfg = fp_net::NodeConfig {
            data_dir: dir.join("data"),
            key_store: fp_net::KeyStore::File,
            store: store.clone(),
            events: Arc::new(crate::events::TauriSink(app.handle().clone())),
            name: "App Mac".into(),
            os_version: None,
            port: 0,
            downloads_dir: dir.join("Downloads"),
            discovery: false,
            discoverable: true,
            trash: fp_net::Trash::Folder(dir.join("Trash")),
        };
        state.node = Some(tauri::async_runtime::block_on(fp_net::Node::start(cfg)).unwrap());
    }
    app.manage(state);

    let events = Arc::new(Mutex::new(Vec::new()));
    for name in fp_core::events::ALL {
        let sink = events.clone();
        let n = name.to_string();
        app.listen_any(*name, move |e| {
            let v: Value = serde_json::from_str(e.payload()).unwrap_or(Value::Null);
            sink.lock().unwrap().push((n.clone(), v));
        });
    }
    let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
        .build()
        .unwrap();
    Harness {
        _app: app,
        webview,
        store,
        events,
    }
}

impl Harness {
    /// `invoke(cmd, { req })` exactly as the UI does. Ok = response JSON,
    /// Err = the rejected value (an AppError).
    fn call(&self, cmd: &str, req: Option<Value>) -> Result<Value, Value> {
        let body = match req {
            Some(r) => json!({ "req": r }),
            None => json!({}),
        };
        get_ipc_response(
            &self.webview,
            InvokeRequest {
                cmd: cmd.into(),
                callback: CallbackFn(0),
                error: CallbackFn(1),
                // The app's own origin; anything else counts as remote content.
                url: if cfg!(any(windows, target_os = "android")) {
                    "http://tauri.localhost"
                } else {
                    "tauri://localhost"
                }
                .parse()
                .unwrap(),
                body: InvokeBody::Json(body),
                headers: Default::default(),
                invoke_key: INVOKE_KEY.to_string(),
            },
        )
        .map(|b| b.deserialize::<Value>().unwrap())
    }

    fn ok(&self, cmd: &str, req: Option<Value>) -> Value {
        self.call(cmd, req)
            .unwrap_or_else(|e| panic!("{cmd} failed: {e}"))
    }

    fn err(&self, cmd: &str, req: Option<Value>) -> Value {
        match self.call(cmd, req) {
            Err(e) => e,
            Ok(v) => panic!("{cmd} should have failed, got {v}"),
        }
    }

    /// Wait for an event whose payload has this `operationId`.
    fn wait_event(&self, name: &str, op: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some((_, v)) = self
                .events
                .lock()
                .unwrap()
                .iter()
                .find(|(n, v)| n == name && v["operationId"] == op)
            {
                return v.clone();
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {name} on {op}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The most recent event of this name for this `operationId`.
    fn last_event(&self, name: &str, op: &str) -> Option<Value> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(n, v)| n == name && v["operationId"] == op)
            .map(|(_, v)| v.clone())
    }

    /// Final event for a scan: `scan://completed` or `op://completed`.
    fn wait_scan_end(&self, op: &str) -> (String, Value) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(found) = self.events.lock().unwrap().iter().find(|(n, v)| {
                (n == "scan://completed" || n == "op://completed") && v["operationId"] == op
            }) {
                return found.clone();
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for the end of scan {op}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn grant(&self, dir: &Path) -> String {
        let canonical = fp_fs::paths::canonicalize(dir).unwrap();
        self.store.folder_grant(&canonical, "Test").unwrap().id
    }

    fn scan(&self, folder_id: &str) -> (String, Value) {
        let started = self.ok(
            "files_scan",
            Some(json!({ "folderId": folder_id, "includeHidden": false })),
        );
        let op = started["operationId"].as_str().unwrap().to_string();
        self.wait_scan_end(&op)
    }

    fn list_all(&self, scan_id: &str, extra: Value) -> Vec<Value> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let mut req = json!({ "scanId": scan_id, "limit": 500 });
            for (k, v) in extra.as_object().unwrap() {
                req[k] = v.clone();
            }
            if let Some(c) = &cursor {
                req["cursor"] = json!(c);
            }
            let page = self.ok("files_list", Some(req));
            out.extend(page["items"].as_array().unwrap().iter().cloned());
            match page.get("nextCursor").and_then(Value::as_str) {
                Some(c) => cursor = Some(c.to_string()),
                None => return out,
            }
        }
    }
}

fn assert_error(e: &Value, code: &str, retryable: bool) {
    assert_eq!(e["code"], code, "unexpected error: {e}");
    assert_eq!(e["retryable"], retryable, "retryable flag for {code}: {e}");
    let msg = e["message"].as_str().unwrap();
    assert!(!msg.is_empty());
    assert!(
        !msg.contains("/private/") && !msg.contains("/var/folders"),
        "message leaks a path: {msg}"
    );
}

/// A realistic folder: nested, Unicode, hidden, package, symlinks, > 1 batch.
fn make_tree(root: &Path) {
    let w = |rel: &str, bytes: usize| {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, vec![b'x'; bytes]).unwrap();
    };
    w("Work/2026/Q3 Board Deck.pptx", 10_000);
    w("IMG_4021.heic", 3_000);
    w("IMG_4021 (1).heic", 3_000);
    w("Re\u{301}sume\u{301}.pdf", 500);
    w("notes.txt", 20);
    w(".DS_Store", 10);
    w(".hidden/secret.txt", 10);
    w("Tool.app/Contents/Info.plist", 10);
    for i in 0..600 {
        w(&format!("many/f{i:03}.txt"), 5);
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.join("notes.txt"), root.join("notes-link.txt")).unwrap();
}

const VISIBLE_FILES: usize = 1
    + 2
    + 1
    + 1
    + 600
    + if cfg!(unix) { 1 } else { 0 }
    // Tool.app is a package (one opaque item, not scanned) only on macOS.
    + if cfg!(target_os = "macos") { 0 } else { 1 };

#[test]
fn app_commands_ping_capabilities_settings() {
    let _g = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let h = harness();

    let ping = h.ok("app_ping", None);
    assert_eq!(ping["contractVersion"], fp_core::CONTRACT_VERSION);
    assert_eq!(ping["dbReady"], true);

    let caps = h.ok("platform_capabilities", None);
    assert!(caps["trashLabel"].is_string());
    assert_eq!(caps["folderMonitoring"], true);

    let s = h.ok("settings_get", None);
    assert_eq!(s["pathDisplayMode"], "friendly");
    let s = h.ok(
        "settings_set",
        Some(json!({ "pathDisplayMode": "full", "deviceName": "  Test Mac  " })),
    );
    assert_eq!(s["pathDisplayMode"], "full");
    assert_eq!(s["deviceName"], "Test Mac");
    assert_eq!(h.ok("settings_get", None), s, "settings persist");

    assert_error(
        &h.err("settings_set", Some(json!({ "deviceName": "" }))),
        "E_INVALID_INPUT",
        false,
    );
    // Wrong argument shape is rejected by Tauri's own parsing, not silently accepted.
    assert!(h
        .call(
            "settings_set",
            Some(json!({ "pathDisplayMode": "sideways" }))
        )
        .is_err());
}

#[test]
fn scan_list_search_sort_metadata_end_to_end() {
    let _g = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let h = harness();
    let dir = tempfile::tempdir().unwrap();
    make_tree(dir.path());
    let folder = h.grant(dir.path());

    let folders = h.ok("folders_list", None);
    assert_eq!(folders[0]["id"], folder.as_str());
    assert_eq!(folders[0]["available"], true);

    let (name, done) = h.scan(&folder);
    assert_eq!(name, "scan://completed", "scan should succeed: {done}");
    let summary = &done["summary"];
    assert_eq!(summary["filesScanned"], VISIBLE_FILES as u64);
    // Tool.app and Tool.app/Contents are ordinary folders off macOS.
    let folders_scanned = if cfg!(target_os = "macos") { 3 } else { 5 };
    assert_eq!(
        summary["foldersScanned"], folders_scanned,
        "Work, Work/2026, many (hidden folders, and on macOS package folders, not entered)"
    );
    let scan_id = summary["scanId"].as_str().unwrap().to_string();
    let op = done["operationId"].as_str().unwrap();
    let progress = h
        .last_event("scan://progress", op)
        .expect("progress events");
    assert_eq!(
        progress["filesScanned"], VISIBLE_FILES as u64,
        "last progress matches the result"
    );

    assert_eq!(h.ok("scans_latest", None)["scanId"], scan_id.as_str());

    // Paging through everything (two pages of 500).
    let all = h.list_all(&scan_id, json!({}));
    assert_eq!(all.len(), VISIBLE_FILES);
    let names: Vec<&str> = all.iter().map(|f| f["name"].as_str().unwrap()).collect();
    assert!(!names.contains(&".DS_Store") && !names.contains(&"secret.txt"));
    assert_eq!(
        names.contains(&"Info.plist"),
        !cfg!(target_os = "macos"),
        "files inside a package are listed only off macOS"
    );
    let mut sorted = names.clone();
    sorted.sort_by_key(|n| fp_core::text::name_key(n));
    assert_eq!(names, sorted, "default sort is by name, case-insensitive");

    // Filter, Unicode-insensitive search, sort by size.
    assert_eq!(h.list_all(&scan_id, json!({ "kind": "image" })).len(), 2);
    let hits = h.list_all(&scan_id, json!({ "query": "RÉSUMÉ" }));
    assert_eq!(hits.len(), 1, "NFC query matches the NFD file name");
    let by_size = h.ok(
        "files_list",
        Some(json!({ "scanId": scan_id, "sort": "size", "direction": "desc", "limit": 1 })),
    );
    let deck = &by_size["items"][0];
    assert_eq!(deck["name"], "Q3 Board Deck.pptx");
    assert_eq!(deck["location"], json!(["Work", "2026"]));
    assert_eq!(deck["fileKind"], "document");
    assert_eq!(deck["sizeBytes"], 10_000);
    assert!(by_size["nextCursor"].is_string());

    #[cfg(unix)]
    {
        let link = h.list_all(&scan_id, json!({ "query": "notes-link" }));
        assert_eq!(link[0]["isSymlink"], true);
    }

    let meta = h.ok("files_get_metadata", Some(json!({ "id": deck["id"] })));
    assert_eq!(meta["file"]["name"], "Q3 Board Deck.pptx");
    assert_eq!(meta["isReadOnly"], false);

    // Error shapes.
    assert_error(
        &h.err(
            "files_list",
            Some(json!({ "scanId": scan_id, "cursor": "bogus" })),
        ),
        "E_INVALID_INPUT",
        false,
    );
    assert_error(
        &h.err("files_list", Some(json!({ "scanId": "scan-nope" }))),
        "E_NOT_FOUND",
        false,
    );
    assert_error(
        &h.err("files_get_metadata", Some(json!({ "id": "file-nope" }))),
        "E_NOT_FOUND",
        false,
    );

    // Reveal: a file deleted since the scan reports E_PATH_NOT_FOUND (an
    // existing file isn't revealed here because that would open Finder).
    std::fs::remove_file(dir.path().join("notes.txt")).unwrap();
    let notes = h.list_all(&scan_id, json!({ "query": "notes.txt" }));
    assert_error(
        &h.err("files_reveal", Some(json!({ "id": notes[0]["id"] }))),
        "E_PATH_NOT_FOUND",
        false,
    );
}

#[cfg(unix)]
#[test]
fn reveal_refuses_symlinks_that_point_outside_the_folder() {
    let _g = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let h = harness();
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("secret.txt"), b"x").unwrap();
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        dir.path().join("escape.txt"),
    )
    .unwrap();
    let folder = h.grant(dir.path());
    let (_, done) = h.scan(&folder);
    let scan_id = done["summary"]["scanId"].as_str().unwrap();
    let files = h.list_all(scan_id, json!({}));
    assert_eq!(files.len(), 1);
    assert_error(
        &h.err("files_reveal", Some(json!({ "id": files[0]["id"] }))),
        "E_PATH_NOT_ALLOWED",
        false,
    );
}

#[test]
fn thumbnails_are_bounded_and_only_use_granted_local_images() {
    let _g = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let h = harness();
    let dir = tempfile::tempdir().unwrap();
    image::RgbImage::from_pixel(800, 600, image::Rgb([20, 80, 140]))
        .save(dir.path().join("photo.png"))
        .unwrap();
    std::fs::write(dir.path().join("bad.png"), b"\x89PNG\r\n\x1a\nbroken").unwrap();
    std::fs::write(dir.path().join("notes.txt"), b"not an image").unwrap();
    let big = std::fs::File::create(dir.path().join("large.png")).unwrap();
    big.set_len(20 * 1024 * 1024 + 1).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(dir.path().join("photo.png"), dir.path().join("link.png")).unwrap();

    let folder = h.grant(dir.path());
    let (_, done) = h.scan(&folder);
    let scan_id = done["summary"]["scanId"].as_str().unwrap();
    let files = h.list_all(scan_id, json!({}));
    let id = |name: &str| files.iter().find(|f| f["name"] == name).unwrap()["id"].clone();
    let thumbnail = h.ok("files_thumbnail", Some(json!({ "id": id("photo.png") })));
    let data = thumbnail
        .as_str()
        .unwrap()
        .strip_prefix("data:image/png;base64,")
        .unwrap();
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .unwrap();
    let image = image::load_from_memory(&bytes).unwrap();
    assert!(image.width() <= 512 && image.height() <= 512);
    assert!(h
        .ok("files_thumbnail", Some(json!({ "id": id("large.png") })))
        .is_null());
    assert!(h
        .ok("files_thumbnail", Some(json!({ "id": id("notes.txt") })))
        .is_null());
    #[cfg(unix)]
    assert!(h
        .ok("files_thumbnail", Some(json!({ "id": id("link.png") })))
        .is_null());
    assert_error(
        &h.err("files_thumbnail", Some(json!({ "id": id("bad.png") }))),
        "E_INVALID_INPUT",
        false,
    );
    h.ok("folders_revoke", Some(json!({ "id": folder })));
    assert_error(
        &h.err("files_thumbnail", Some(json!({ "id": id("photo.png") }))),
        "E_NOT_FOUND",
        false,
    );
}

#[test]
fn scan_errors_missing_revoked_and_unreadable() {
    let _g = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let h = harness();

    // Missing folder (e.g. drive unplugged).
    let gone = tempfile::tempdir().unwrap();
    let gone_id = h.grant(gone.path());
    let gone_path = gone.path().to_path_buf();
    drop(gone);
    assert!(!gone_path.exists());
    assert_error(
        &h.err(
            "files_scan",
            Some(json!({ "folderId": gone_id, "includeHidden": false })),
        ),
        "E_PATH_NOT_FOUND",
        false,
    );
    assert_eq!(h.ok("folders_list", None)[0]["available"], false);

    // Revoked folder.
    let dir = tempfile::tempdir().unwrap();
    let id = h.grant(dir.path());
    assert_eq!(
        h.ok("folders_revoke", Some(json!({ "id": id }))),
        Value::Null
    );
    assert_error(
        &h.err(
            "files_scan",
            Some(json!({ "folderId": id, "includeHidden": false })),
        ),
        "E_NOT_FOUND",
        false,
    );
    assert_error(
        &h.err("folders_revoke", Some(json!({ "id": id }))),
        "E_NOT_FOUND",
        false,
    );

    // Unreadable folder.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let locked = tempfile::tempdir().unwrap();
        let id = h.grant(locked.path());
        std::fs::set_permissions(locked.path(), std::fs::Permissions::from_mode(0o000)).unwrap();
        let res = h.call(
            "files_scan",
            Some(json!({ "folderId": id, "includeHidden": false })),
        );
        std::fs::set_permissions(locked.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        if let Err(e) = res {
            assert_error(&e, "E_PERMISSION_DENIED", true);
            assert!(
                e["message"].as_str().unwrap().contains("System Settings")
                    || !cfg!(target_os = "macos")
            );
        } // else: running as root, permissions aren't enforced
    }
}

#[test]
fn cancel_keeps_previous_results_and_double_scan_is_refused() {
    let _g = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let h = harness();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("first.txt"), b"x").unwrap();
    let folder = h.grant(dir.path());
    let (_, first) = h.scan(&folder);
    let first_scan = first["summary"]["scanId"].as_str().unwrap().to_string();

    // Make the folder big enough that the second scan is still running when cancelled.
    for d in 0..40 {
        let sub = dir.path().join(format!("d{d}"));
        std::fs::create_dir(&sub).unwrap();
        for i in 0..500 {
            std::fs::write(sub.join(format!("f{i}.txt")), b"").unwrap();
        }
    }
    let started = h.ok(
        "files_scan",
        Some(json!({ "folderId": folder, "includeHidden": false })),
    );
    let op = started["operationId"].as_str().unwrap().to_string();

    let dup = h.err(
        "files_scan",
        Some(json!({ "folderId": folder, "includeHidden": false })),
    );
    assert_error(&dup, "E_INVALID_INPUT", false);
    assert_eq!(dup["details"]["operationId"], op.as_str());

    assert_eq!(
        h.ok("files_cancel", Some(json!({ "operationId": op }))),
        Value::Null
    );
    let (name, end) = h.wait_scan_end(&op);
    assert_eq!(
        name, "op://completed",
        "cancelled scan ends with op://completed: {end}"
    );
    assert_eq!(end["status"], "cancelled");

    assert_eq!(
        h.ok("scans_latest", None)["scanId"],
        first_scan.as_str(),
        "previous results kept"
    );
    assert_eq!(h.list_all(&first_scan, json!({})).len(), 1);
    // Cancelling again is a no-op, not an error.
    assert_eq!(
        h.ok("operation_cancel", Some(json!({ "operationId": op }))),
        Value::Null
    );

    // A new scan works and replaces the old results.
    let (name, done) = h.scan(&folder);
    assert_eq!(name, "scan://completed");
    assert_eq!(done["summary"]["filesScanned"], 20_001);
    assert_error(
        &h.err("files_list", Some(json!({ "scanId": first_scan }))),
        "E_NOT_FOUND",
        false,
    );
}

#[test]
fn dev_job_progress_partial_and_cancel() {
    let _g = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let h = harness();

    let started = h.ok(
        "dev_simulate_job",
        Some(json!({ "steps": 5, "stepMs": 1, "failAt": 3 })),
    );
    let op = started["operationId"].as_str().unwrap();
    let done = h.wait_event("op://completed", op);
    assert_eq!(done["status"], "partial");
    assert_eq!(done["succeeded"], 4);
    assert_eq!(done["failed"], 1);
    assert_eq!(done["error"]["code"], "E_FILE_IN_USE");
    assert_eq!(h.last_event("op://progress", op).unwrap()["completed"], 5);

    let started = h.ok(
        "dev_simulate_job",
        Some(json!({ "steps": 1000, "stepMs": 20 })),
    );
    let op = started["operationId"].as_str().unwrap();
    h.ok("operation_cancel", Some(json!({ "operationId": op })));
    assert_eq!(h.wait_event("op://completed", op)["status"], "cancelled");

    assert_error(
        &h.err("dev_simulate_job", Some(json!({ "steps": 0 }))),
        "E_INVALID_INPUT",
        false,
    );
}

/// The other computer, driven through fp-net directly.
struct Other {
    node: fp_net::Node,
    events: Arc<fp_core::events::Recorder>,
    downloads: std::path::PathBuf,
    _dir: tempfile::TempDir,
}

fn other() -> Other {
    let dir = tempfile::tempdir().unwrap();
    let events = Arc::new(fp_core::events::Recorder::default());
    let downloads = dir.path().join("Downloads");
    std::fs::create_dir_all(&downloads).unwrap();
    let node = tauri::async_runtime::block_on(fp_net::Node::start(fp_net::NodeConfig {
        data_dir: dir.path().join("data"),
        key_store: fp_net::KeyStore::File,
        store: Arc::new(Store::open_in_memory().unwrap()),
        events: events.clone(),
        name: "Desk PC".into(),
        os_version: Some("11".into()),
        port: 0,
        downloads_dir: downloads.clone(),
        discovery: false,
        discoverable: true,
        trash: fp_net::Trash::Folder(dir.path().join("Trash")),
    }))
    .unwrap();
    Other {
        node,
        events,
        downloads,
        _dir: dir,
    }
}

impl Other {
    fn wait(&self, name: &str, pred: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(v) = self.events.all(name).into_iter().find(|v| pred(v)) {
                return v;
            }
            assert!(
                Instant::now() < deadline,
                "other side: timed out waiting for {name}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Harness {
    fn wait_where(&self, name: &str, pred: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some((_, v)) = self
                .events
                .lock()
                .unwrap()
                .iter()
                .find(|(n, v)| n == name && pred(v))
            {
                return v.clone();
            }
            assert!(Instant::now() < deadline, "timed out waiting for {name}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[test]
fn sharing_commands_pair_send_and_receive() {
    let _g = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let h = harness_with(Some(dir.path()));
    let pc = other();

    // Manual add, then pair: the code shown in the app matches the PC's.
    let dev = h.ok(
        "devices_add_manual",
        Some(json!({ "host": "127.0.0.1", "port": pc.node.port() })),
    );
    assert_eq!(dev["name"], "Desk PC");
    assert_eq!(dev["state"], "new");
    let dev_id = dev["deviceId"].as_str().unwrap().to_string();
    assert_eq!(h.ok("devices_list", None).as_array().unwrap().len(), 1);

    let started = h.ok("pair_request", Some(json!({ "deviceId": dev_id })));
    let incoming = pc.wait(fp_core::events::PAIR_INCOMING, |_| true);
    assert_eq!(incoming["code"], started["code"]);
    h.ok(
        "pair_respond",
        Some(json!({ "pairingId": started["pairingId"], "accept": true })),
    );
    pc.node
        .pair_respond(incoming["pairingId"].as_str().unwrap(), true)
        .unwrap();
    let result = h.wait_where("pair://result", |v| v["pairingId"] == started["pairingId"]);
    assert_eq!(result["outcome"], "approved");
    assert_eq!(h.ok("devices_list", None)[0]["state"], "trusted");

    // App -> PC. (The native picker can't run here; select via the node.)
    let src = tempfile::tempdir().unwrap();
    std::fs::write(src.path().join("report.pdf"), vec![5u8; 300_000]).unwrap();
    let node = h.webview.state::<AppState>().node.clone().unwrap();
    let picked =
        node.add_selection(fp_net::Selection::build(&[src.path().join("report.pdf")]).unwrap());
    let tx = h.ok(
        "transfer_send",
        Some(json!({ "deviceId": dev_id, "selectionId": picked.selection_id })),
    );
    let tid = tx["transferId"].as_str().unwrap().to_string();
    pc.wait(fp_core::events::TRANSFER_INCOMING, |v| {
        v["transferId"] == tid.as_str()
    });
    pc.node.transfer_accept(&tid, pc.downloads.clone()).unwrap();
    h.wait_where("transfer://state", |v| {
        v["transferId"] == tid.as_str() && v["state"] == "completed"
    });
    assert_eq!(
        std::fs::read(pc.downloads.join("report.pdf"))
            .unwrap()
            .len(),
        300_000
    );

    // PC -> app, accepted into a granted folder via the command.
    let inbox = tempfile::tempdir().unwrap();
    let folder = h.grant(inbox.path());
    std::fs::write(src.path().join("photo.heic"), b"heic").unwrap();
    let sel = pc
        .node
        .add_selection(fp_net::Selection::build(&[src.path().join("photo.heic")]).unwrap());
    let back = tauri::async_runtime::block_on(
        pc.node
            .send(node.device_id(), sel.selection_id.as_deref().unwrap()),
    )
    .unwrap();
    let inc = h.wait_where("transfer://incoming", |v| {
        v["transferId"] == back.transfer_id.as_str()
    });
    assert_eq!(inc["device"]["name"], "Desk PC");
    assert_eq!(inc["fileCount"], 1);
    assert_error(
        &h.err(
            "transfer_accept",
            Some(json!({ "transferId": back.transfer_id, "destFolderId": "fld-nope" })),
        ),
        "E_NOT_FOUND",
        false,
    );
    h.ok(
        "transfer_accept",
        Some(json!({ "transferId": back.transfer_id, "destFolderId": folder })),
    );
    h.wait_where("transfer://state", |v| {
        v["transferId"] == back.transfer_id.as_str() && v["state"] == "completed"
    });
    assert_eq!(
        std::fs::read(inbox.path().join("photo.heic")).unwrap(),
        b"heic"
    );

    // History, newest first, both directions.
    let page = h.ok("transfers_list", Some(json!({ "limit": 10 })));
    let items = page["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["direction"], "received");
    assert_eq!(items[1]["direction"], "sent");
    assert!(items
        .iter()
        .all(|t| t["verified"] == true && t["state"] == "completed"));

    // With a default receive folder set, accepting without a folder uses it.
    h.ok(
        "settings_set",
        Some(json!({ "defaultReceiveFolderId": folder })),
    );
    std::fs::write(src.path().join("second.txt"), b"two").unwrap();
    let sel = pc
        .node
        .add_selection(fp_net::Selection::build(&[src.path().join("second.txt")]).unwrap());
    let third = tauri::async_runtime::block_on(
        pc.node
            .send(node.device_id(), sel.selection_id.as_deref().unwrap()),
    )
    .unwrap();
    let inc = h.wait_where("transfer://incoming", |v| {
        v["transferId"] == third.transfer_id.as_str()
    });
    assert_eq!(
        fp_fs::paths::canonicalize(inc["defaultDest"].as_str().unwrap()).unwrap(),
        fp_fs::paths::canonicalize(inbox.path()).unwrap(),
        "the card shows the default folder"
    );
    h.ok(
        "transfer_accept",
        Some(json!({ "transferId": third.transfer_id })),
    );
    h.wait_where("transfer://state", |v| {
        v["transferId"] == third.transfer_id.as_str() && v["state"] == "completed"
    });
    assert_eq!(
        std::fs::read(inbox.path().join("second.txt")).unwrap(),
        b"two"
    );

    // Errors keep the contract shape.
    assert_error(
        &h.err(
            "transfer_send",
            Some(json!({ "deviceId": dev_id, "selectionId": "sel-nope" })),
        ),
        "E_NOT_FOUND",
        false,
    );
    assert_error(
        &h.err(
            "pair_respond",
            Some(json!({ "pairingId": "pair-nope", "accept": true })),
        ),
        "E_PAIRING_FAILED",
        true,
    );
    assert_eq!(
        h.ok("transfer_cancel", Some(json!({ "transferId": "tx-nope" }))),
        Value::Null
    );
    h.ok("devices_forget", Some(json!({ "deviceId": dev_id })));
    assert_error(
        &h.err("devices_forget", Some(json!({ "deviceId": dev_id }))),
        "E_NOT_FOUND",
        false,
    );
    assert_error(
        &h.err(
            "transfer_send",
            Some(json!({ "deviceId": dev_id, "selectionId": picked.selection_id })),
        ),
        "E_NOT_PAIRED",
        false,
    );
}

#[test]
fn transfer_settings_device_self_and_resume() {
    let _g = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let h = harness_with(Some(dir.path()));

    let caps = h.ok("platform_capabilities", None);
    assert_eq!(caps["resumableTransfers"], true);
    assert!(caps["keepAwake"].is_boolean());

    let s = h.ok("settings_get", None);
    assert_eq!(s["keepAwakeDuringTransfers"], true);
    assert_eq!(s["bandwidthLimitKbps"], 0);
    assert!(s.get("defaultReceiveFolderId").is_none());

    assert_error(
        &h.err(
            "settings_set",
            Some(json!({ "defaultReceiveFolderId": "fld-nope" })),
        ),
        "E_NOT_FOUND",
        false,
    );
    let inbox = tempfile::tempdir().unwrap();
    let folder = h.grant(inbox.path());
    let s = h.ok(
        "settings_set",
        Some(json!({
            "keepAwakeDuringTransfers": false,
            "bandwidthLimitKbps": 8000,
            "defaultReceiveFolderId": folder
        })),
    );
    assert_eq!(s["keepAwakeDuringTransfers"], false);
    assert_eq!(s["bandwidthLimitKbps"], 8000);
    assert_eq!(s["defaultReceiveFolderId"], folder.as_str());
    let s = h.ok(
        "settings_set",
        Some(json!({ "defaultReceiveFolderId": "" })),
    );
    assert!(
        s.get("defaultReceiveFolderId").is_none(),
        "back to Downloads"
    );
    assert_eq!(s["bandwidthLimitKbps"], 8000);

    let me = h.ok("device_self", None);
    let node = h.webview.state::<AppState>().node.clone().unwrap();
    assert_eq!(me["deviceId"], node.device_id());
    assert_eq!(me["port"], node.port());
    assert_eq!(me["name"], s["deviceName"], "the name others see");
    assert!(me["addresses"].is_array());

    assert_error(
        &h.err("transfer_resume", Some(json!({ "transferId": "tx-nope" }))),
        "E_NOT_FOUND",
        false,
    );
}

#[test]
fn sharing_commands_report_when_sharing_is_off() {
    let _g = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let h = harness();
    assert_error(&h.err("devices_list", None), "E_INTERNAL", false);
    assert_error(&h.err("device_self", None), "E_INTERNAL", false);
    // History still works without the node.
    assert_eq!(h.ok("transfers_list", None)["items"], json!([]));
}

#[test]
fn organise_preview_apply_history_undo() {
    let _g = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let h = harness();
    let dir = tempfile::tempdir().unwrap();
    let root = fp_fs::paths::canonicalize(dir.path()).unwrap();
    let w = |rel: &str, body: &[u8]| {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };
    w("Work/Deck.pptx", b"deck");
    w("IMG.heic", b"new");
    w("Images/IMG.heic", b"old");
    w("song.mp3", b"mp3");
    let folder = h.grant(&root);
    let (_, done) = h.scan(&folder);
    let scan_id = done["summary"]["scanId"].as_str().unwrap().to_string();

    // Categories.
    let cats = h.ok("categories_summary", Some(json!({ "scanId": scan_id })));
    let kinds: Vec<&str> = cats
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["document", "image", "audio"]);
    assert_eq!(cats[1]["fileCount"], 2);
    assert_error(
        &h.err("categories_summary", Some(json!({ "scanId": "scan-x" }))),
        "E_NOT_FOUND",
        false,
    );

    // Preview: nothing changes yet.
    let plan = h.ok(
        "categorize_preview",
        Some(json!({ "scanId": scan_id, "conflictPolicy": "keepBoth" })),
    );
    assert_eq!(plan["kind"], "categorize");
    assert_eq!(plan["actionCount"], 3);
    assert_eq!(plan["conflictCount"], 1);
    // The rest of a plan's actions come in pages.
    let p1 = h.ok(
        "plan_actions",
        Some(json!({ "planId": plan["planId"], "limit": 2 })),
    );
    assert_eq!(p1["items"].as_array().unwrap().len(), 2);
    assert_eq!(p1["items"][0], plan["actions"][0]);
    let p2 = h.ok(
        "plan_actions",
        Some(json!({ "planId": plan["planId"], "cursor": p1["nextCursor"] })),
    );
    assert_eq!(p2["items"].as_array().unwrap().len(), 1);
    assert!(p2.get("nextCursor").is_none());
    let conflict = plan["actions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a.get("conflict").is_some())
        .unwrap();
    assert_eq!(conflict["conflict"]["resolvedName"], "IMG (2).heic");
    assert!(root.join("IMG.heic").exists());
    let plan_id = plan["planId"].as_str().unwrap().to_string();

    // Stale preview: a file changed → refused, nothing moved.
    let stale_plan = h.ok("categorize_preview", Some(json!({ "scanId": scan_id })));
    std::thread::sleep(Duration::from_millis(1100));
    w("song.mp3", b"edited mp3");
    let e = h.err(
        "operation_apply",
        Some(json!({ "planId": stale_plan["planId"] })),
    );
    assert_error(&e, "E_PLAN_STALE", false);
    assert_eq!(e["details"]["changedItems"], 1);
    assert!(root.join("Work/Deck.pptx").exists());
    assert_error(
        &h.err("operation_apply", Some(json!({ "planId": "plan-nope" }))),
        "E_NOT_FOUND",
        false,
    );

    // Rescan and apply for real.
    let (_, done) = h.scan(&folder);
    let scan_id = done["summary"]["scanId"].as_str().unwrap().to_string();
    let plan = h.ok("categorize_preview", Some(json!({ "scanId": scan_id })));
    let plan_id2 = plan["planId"].as_str().unwrap().to_string();
    let _ = plan_id;
    let started = h.ok(
        "operation_apply",
        Some(json!({ "planId": plan_id2, "confirmReplace": false })),
    );
    let op = started["operationId"].as_str().unwrap().to_string();
    let end = h.wait_event("op://completed", &op);
    assert_eq!(end["status"], "completed", "{end}");
    assert_eq!(end["succeeded"], 3);
    assert!(h.last_event("op://progress", &op).is_some());
    assert!(root.join("Documents/Deck.pptx").exists());
    assert!(root.join("Images/IMG (2).heic").exists());
    assert_eq!(std::fs::read(root.join("Images/IMG.heic")).unwrap(), b"old");
    assert_error(
        &h.err("operation_apply", Some(json!({ "planId": plan_id2 }))),
        "E_INVALID_INPUT",
        false,
    );

    // The file list follows the moves.
    let names: Vec<Value> = h
        .list_all(&scan_id, json!({ "kind": "audio" }))
        .iter()
        .map(|f| f["location"].clone())
        .collect();
    assert_eq!(names, [json!(["Audio"])]);

    // History and detail.
    let hist = h.ok("history_list", Some(json!({ "limit": 10 })));
    let row = &hist["items"][0];
    assert_eq!(row["operationId"], op.as_str());
    assert_eq!(row["kind"], "categorize");
    assert_eq!(row["undoable"], true);
    assert_eq!(row["itemCount"], 3);
    assert_eq!(
        h.ok("history_list", None)["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let det = h.ok("operation_detail", Some(json!({ "id": op })));
    assert_eq!(det["items"].as_array().unwrap().len(), 3);
    assert_eq!(det["items"][0]["outcome"], "done");
    // Paged detail.
    let d1 = h.ok("operation_detail", Some(json!({ "id": op, "limit": 2 })));
    assert_eq!(d1["items"].as_array().unwrap().len(), 2);
    let d2 = h.ok(
        "operation_detail",
        Some(json!({ "id": op, "cursor": d1["nextCursor"] })),
    );
    assert_eq!(d2["items"].as_array().unwrap().len(), 1);
    assert_eq!(d2["items"][0], det["items"][2]);
    assert_eq!(d2["summary"]["itemCount"], 3);

    // Undo.
    let started = h.ok("operation_undo", Some(json!({ "id": op })));
    let undo_op = started["operationId"].as_str().unwrap().to_string();
    let end = h.wait_event("op://completed", &undo_op);
    assert_eq!(end["status"], "completed", "{end}");
    assert!(root.join("Work/Deck.pptx").exists() && root.join("IMG.heic").exists());
    assert!(!root.join("Documents").exists() && !root.join("Audio").exists());
    let hist = h.ok("history_list", None);
    assert_eq!(hist["items"][0]["kind"], "undo");
    assert_eq!(hist["items"][1]["status"], "undone");
    let e = h.err("operation_undo", Some(json!({ "id": op })));
    assert_error(&e, "E_UNDO_UNAVAILABLE", false);
    assert_error(
        &h.err("operation_detail", Some(json!({ "id": "op-nope" }))),
        "E_NOT_FOUND",
        false,
    );
}

#[test]
fn duplicates_and_rules_through_ipc() {
    let _g = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    std::env::set_var(
        "FILEPORTER_TRASH_DIR",
        std::env::temp_dir().join("fp-ipc-trash"),
    );
    let h = harness();
    let dir = tempfile::tempdir().unwrap();
    let root = fp_fs::paths::canonicalize(dir.path()).unwrap();
    let w = |rel: &str, body: &[u8]| {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };
    w("photo.jpg", &[9u8; 70_000]);
    w("old/photo copy.jpg", &[9u8; 70_000]);
    w("Screenshot 1.png", b"shot");
    w("notes.txt", b"n");
    let folder = h.grant(&root);
    let (_, done) = h.scan(&folder);
    let scan_id = done["summary"]["scanId"].as_str().unwrap().to_string();

    // Duplicates.
    let empty = h.ok("duplicates_list", Some(json!({ "scanId": scan_id })));
    for (k, v) in [
        ("items", json!([])),
        ("groupCount", json!(0)),
        ("fileCount", json!(0)),
        ("recoverableBytes", json!(0)),
        ("checked", json!(false)),
    ] {
        assert_eq!(empty[k], v, "{k}");
    }
    let op = h.ok("duplicates_find", Some(json!({ "scanId": scan_id })))["operationId"]
        .as_str()
        .unwrap()
        .to_string();
    let end = h.wait_event("op://completed", &op);
    assert_eq!(end["status"], "completed", "{end}");
    assert_eq!(
        h.last_event("op://progress", &op).unwrap()["phase"],
        "hashing"
    );
    let page = h.ok("duplicates_list", Some(json!({ "scanId": scan_id })));
    assert_eq!(page["checked"], true, "kept once the check finished");
    assert_eq!(page["groupCount"], 1);
    assert_eq!(page["fileCount"], 2);
    let files = h.store.files_for_scan(&scan_id).unwrap();
    let photo = files
        .iter()
        .find(|file| file.rel_path == "photo.jpg")
        .unwrap();
    let copy = files
        .iter()
        .find(|file| file.rel_path == "old/photo copy.jpg")
        .unwrap();
    assert!(photo.hard_link_count.is_none_or(|count| count == 1));
    assert!(copy.hard_link_count.is_none_or(|count| count == 1));
    if let (Some(photo_id), Some(copy_id)) = (&photo.file_identity, &copy.file_identity) {
        assert_ne!(photo_id, copy_id, "fixture files are separate copies");
    }
    let expected_recoverable_bytes = photo
        .item
        .allocated_bytes
        .unwrap_or(photo.item.size_bytes)
        .min(copy.item.allocated_bytes.unwrap_or(copy.item.size_bytes));
    assert_eq!(page["recoverableBytes"], expected_recoverable_bytes);
    let overview = h.ok("overview_summary", None);
    assert_eq!(
        overview["duplicates"]["groupCount"], page["groupCount"],
        "Overview and duplicates_list use the same filtered groups"
    );
    assert_eq!(overview["duplicates"]["fileCount"], page["fileCount"]);
    assert_eq!(
        overview["duplicates"]["recoverableBytes"],
        page["recoverableBytes"]
    );
    let groups = &page["items"];
    assert_eq!(groups.as_array().unwrap().len(), 1);
    let g = &groups[0];
    assert_eq!(g["recoverableBytes"], expected_recoverable_bytes);
    assert_eq!(g["fileCount"], 2);
    assert_eq!(
        g["files"][0]["id"], g["suggestedKeepId"],
        "suggested copy listed first"
    );
    let all: Vec<Value> = g["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["id"].clone())
        .collect();
    let e = h.err(
        "duplicates_preview",
        Some(json!({ "scanId": scan_id, "fileIds": all, "action": "trash" })),
    );
    assert_error(&e, "E_INVALID_INPUT", false);
    assert_eq!(e["details"]["groupId"], g["groupId"]);
    let extra: Vec<Value> = all
        .iter()
        .filter(|id| **id != g["suggestedKeepId"])
        .cloned()
        .collect();
    let plan = h.ok(
        "duplicates_preview",
        Some(json!({ "scanId": scan_id, "fileIds": extra, "action": "moveToReview" })),
    );
    assert_eq!(plan["kind"], "duplicates");
    let op = h.ok("operation_apply", Some(json!({ "planId": plan["planId"] })))["operationId"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        h.wait_event("op://completed", &op)["detail"],
        "1 file moved to the review folder."
    );
    assert!(root.join("FilePorter Review").exists());

    // Rules: save (invalid, then valid), list, preview, apply, delete.
    let bad = h.err("rules_save", Some(json!({ "name": "Shots", "enabled": true, "conditions": [], "action": { "type": "rename", "pattern": "{n}" } })));
    assert_error(&bad, "E_INVALID_INPUT", false);
    assert_eq!(bad["details"]["field"], "conditions");
    let rule = h.ok(
        "rules_save",
        Some(json!({
            "name": "Screenshots to folder", "enabled": true,
            "conditions": [{ "type": "nameStartsWith", "values": ["Screenshot"] }],
            "action": { "type": "move", "destFolderId": folder, "destination": ["Screenshots"] }
        })),
    );
    let rule_id = rule["id"].as_str().unwrap().to_string();
    let renamed = h.ok(
        "rules_save",
        Some(json!({ "id": rule_id, "name": "Shots", "enabled": false,
        "conditions": rule["conditions"], "action": rule["action"] })),
    );
    assert_eq!(renamed["name"], "Shots");
    let list = h.ok("rules_list", None);
    assert_eq!(
        (list[0]["id"].clone(), list[0]["enabled"].clone()),
        (json!(rule_id), json!(false))
    );
    let plan = h.ok(
        "rules_preview",
        Some(json!({ "ruleId": rule_id, "scanId": scan_id })),
    );
    assert_eq!(
        (plan["kind"].clone(), plan["actionCount"].clone()),
        (json!("rule"), json!(1))
    );
    let op = h.ok("operation_apply", Some(json!({ "planId": plan["planId"] })))["operationId"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(h.wait_event("op://completed", &op)["status"], "completed");
    assert!(root.join("Screenshots/Screenshot 1.png").exists());
    let hist = h.ok("history_list", None);
    assert_eq!(hist["items"][0]["kind"], "rule");
    assert_eq!(hist["items"][1]["kind"], "duplicates");
    h.ok("rules_delete", Some(json!({ "id": rule_id })));
    assert_error(
        &h.err("rules_delete", Some(json!({ "id": rule_id }))),
        "E_NOT_FOUND",
        false,
    );
    assert_error(
        &h.err(
            "rules_preview",
            Some(json!({ "ruleId": rule_id, "scanId": scan_id })),
        ),
        "E_NOT_FOUND",
        false,
    );
    std::env::remove_var("FILEPORTER_TRASH_DIR");
}

#[test]
fn project_aware_duplicates_and_folder_cleanups_through_ipc() {
    let _g = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let trash = tempfile::tempdir().unwrap();
    std::env::set_var("FILEPORTER_TRASH_DIR", trash.path());
    let h = harness();
    let dir = tempfile::tempdir().unwrap();
    let root = fp_fs::paths::canonicalize(dir.path()).unwrap();
    let w = |rel: &str, body: &[u8]| {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };
    w("photo.jpg", &[1u8; 70_000]);
    w("Saved/photo (1).jpg", &[1u8; 70_000]);
    w("web/package.json", b"{}");
    w("web/node_modules/a/LICENSE", &[2u8; 900]);
    w("web/node_modules/b/LICENSE", &[2u8; 900]);
    w("site/a.txt", &[3u8; 400]);
    w("site/b.txt", &[4u8; 500]);
    w("site copy/a.txt", &[3u8; 400]);
    w("site copy/b.txt", &[4u8; 500]);
    #[cfg(unix)]
    {
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(8 * 86_400);
        for path in [
            "web/node_modules",
            "web/node_modules/a",
            "web/node_modules/b",
            "web/node_modules/a/LICENSE",
            "web/node_modules/b/LICENSE",
        ] {
            std::fs::File::open(root.join(path))
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
    }
    let folder = h.grant(&root);
    let (_, done) = h.scan(&folder);
    let scan_id = done["summary"]["scanId"].as_str().unwrap().to_string();
    let op = h.ok(
        "duplicates_find",
        Some(json!({ "scanId": scan_id, "scope": "scan" })),
    )["operationId"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(h.wait_event("op://completed", &op)["status"], "completed");

    // Default view: only the user photo group.
    let page = h.ok("duplicates_list", Some(json!({ "scanId": scan_id })));
    assert_eq!(page["groupCount"], 1, "{page}");
    let g = &page["items"][0];
    assert_eq!(g["context"], "user");
    assert_eq!(g["confidence"], "safe");
    assert_eq!(g["preselect"], true);
    assert_eq!(g["reason"], "“photo (1).jpg” is a copy of “photo.jpg”");
    assert_eq!(page["contextCounts"][2]["context"], "dependency");
    assert_eq!(page["contextCounts"][2]["groupCount"], 1);
    let dep = h.ok(
        "duplicates_list",
        Some(json!({ "scanId": scan_id, "contexts": ["dependency"], "minSizeBytes": 0, "keepPolicy": "newest" })),
    );
    assert_eq!(dep["items"][0]["confidence"], "keep");

    // Keep and unkeep.
    let gid = g["groupId"].clone();
    assert_eq!(
        h.ok(
            "duplicates_keep_group",
            Some(json!({ "scanId": scan_id, "groupId": gid }))
        ),
        Value::Null
    );
    let page = h.ok("duplicates_list", Some(json!({ "scanId": scan_id })));
    assert_eq!(
        (page["groupCount"].clone(), page["keptGroupCount"].clone()),
        (json!(0), json!(1))
    );
    h.ok(
        "duplicates_unkeep_group",
        Some(json!({ "scanId": scan_id, "groupId": gid })),
    );
    assert_error(
        &h.err(
            "duplicates_keep_group",
            Some(json!({ "scanId": scan_id, "groupId": "dup-x" })),
        ),
        "E_NOT_FOUND",
        false,
    );

    // Exclusions from Settings apply to the list.
    let outside = tempfile::tempdir().unwrap();
    assert_error(
        &h.err(
            "settings_set",
            Some(json!({ "duplicateExclusions": { "folders": [outside.path()], "patterns": [] } })),
        ),
        "E_PATH_NOT_ALLOWED",
        false,
    );
    let s = h.ok(
        "settings_set",
        Some(json!({ "duplicateExclusions": { "folders": ["Saved"], "patterns": [" "] } })),
    );
    assert_eq!(
        s["duplicateExclusions"],
        json!({ "folders": ["Saved"], "patterns": [] })
    );
    let page = h.ok("duplicates_list", Some(json!({ "scanId": scan_id })));
    assert_eq!(page["groupCount"], 0, "the copy in Saved is excluded");
    h.ok(
        "settings_set",
        Some(json!({ "duplicateExclusions": { "folders": [], "patterns": [] } })),
    );
    assert!(h
        .ok("settings_get", None)
        .get("duplicateExclusions")
        .is_none());

    // Whole-folder duplicates.
    let fd = h.ok("folder_duplicates_list", Some(json!({ "scanId": scan_id })));
    assert_eq!(fd["setCount"], 1, "{fd}");
    assert_eq!(fd["items"][0]["suggestedKeepRelPath"], "site");
    assert_error(
        &h.err(
            "folder_duplicates_preview",
            Some(json!({ "scanId": scan_id, "folderPaths": ["site", "site copy"] })),
        ),
        "E_INVALID_INPUT",
        false,
    );
    let plan = h.ok(
        "folder_duplicates_preview",
        Some(json!({ "scanId": scan_id, "folderPaths": ["site copy"] })),
    );
    assert_eq!(plan["actions"][0]["action"], "trashFolder");
    let op = h.ok("operation_apply", Some(json!({ "planId": plan["planId"] })))["operationId"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        h.wait_event("op://completed", &op)["detail"],
        "1 folder moved to the Trash."
    );
    assert!(!root.join("site copy").exists());

    // The open-file check uses lsof; exercise successful cleanup on Unix.
    #[cfg(unix)]
    {
        let r = h.ok(
            "regenerable_folders_list",
            Some(json!({ "scanId": scan_id })),
        );
        assert_eq!(r["items"][0]["relPath"], "web/node_modules", "{r}");
        assert_eq!(r["items"][0]["restoreHint"], "npm install");
        let plan = h.ok(
            "regenerable_folders_preview",
            Some(json!({ "scanId": scan_id, "folderPaths": ["web/node_modules"] })),
        );
        assert_eq!(plan["title"], "Move 1 dependency folder to Trash");
        let op = h.ok("operation_apply", Some(json!({ "planId": plan["planId"] })))["operationId"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(h.wait_event("op://completed", &op)["status"], "completed");
        assert!(!root.join("web/node_modules").exists());
        let u = h.ok("operation_undo", Some(json!({ "id": op })))["operationId"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(h.wait_event("op://completed", &u)["status"], "completed");
        assert!(root.join("web/node_modules/a/LICENSE").exists());
        assert_error(
            &h.err(
                "regenerable_folders_preview",
                Some(json!({ "scanId": scan_id, "folderPaths": ["web"] })),
            ),
            "E_INVALID_INPUT",
            false,
        );
    }
    std::env::remove_var("FILEPORTER_TRASH_DIR");
}

/// Contract 0.7.0: Overview, Scan filters and totals, category overrides,
/// Organise by date with exclusions, partial undo, History filters and
/// clean-up, rule order and suggestions.
#[test]
fn tabs_commands_through_ipc() {
    let _g = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let h = harness();
    let dir = tempfile::tempdir().unwrap();
    let root = fp_fs::paths::canonicalize(dir.path()).unwrap();
    let w = |rel: &str, bytes: usize| {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, vec![b'x'; bytes]).unwrap();
    };
    w("big.mp4", 5_000);
    w("report.pdf", 300);
    w("server.log", 200);
    w("photo.jpg", 100);
    w("Clients/contract.pdf", 50);
    w("site/package.json", 10);
    w("site/index.js", 10);

    // Overview before any scan.
    let ov = h.ok("overview_summary", None);
    assert!(ov.get("latestScan").is_none());
    assert_eq!(ov["categories"], json!([]));
    assert_eq!(ov["devices"], json!({ "paired": 0, "online": 0 }));
    assert_eq!(ov["lifetime"]["filesOrganised"], 0);

    // Category overrides apply to the next scan.
    let e = h.err(
        "settings_set",
        Some(json!({ "categoryExtensions": { "code": ["log"], "document": [".LOG"] } })),
    );
    assert_error(&e, "E_INVALID_INPUT", false);
    assert_eq!(e["details"]["extension"], "log");
    let s = h.ok(
        "settings_set",
        Some(json!({ "categoryExtensions": { "code": [" .LOG"] }, "historyRetentionDays": 30 })),
    );
    assert_eq!(s["categoryExtensions"], json!({ "code": ["log"] }));
    assert_eq!(s["historyRetentionDays"], 30);
    assert_eq!(s["watchFolders"], true);
    assert_error(
        &h.err(
            "settings_set",
            Some(json!({ "historyRetentionDays": 99999 })),
        ),
        "E_INVALID_INPUT",
        false,
    );

    let folder = h.grant(&root);
    let (_, done) = h.scan(&folder);
    // The test harness does not start the folder watcher.
    assert_eq!(done["summary"]["stale"], true);
    assert_eq!(done["summary"]["changedSinceScan"], 0);
    assert_eq!(h.ok("scans_latest", None)["stale"], true);
    let scan_id = done["summary"]["scanId"].as_str().unwrap().to_string();
    let logs = h.list_all(&scan_id, json!({ "kind": "code" }));
    assert!(logs.iter().any(|f| f["name"] == "server.log"), "{logs:?}");

    // Totals, largest first, size and date filters.
    let page = h.ok("files_list", Some(json!({ "scanId": scan_id, "limit": 2 })));
    assert_eq!(page["total"], 7);
    assert_eq!(page["items"].as_array().unwrap().len(), 2);
    let next = h.ok(
        "files_list",
        Some(json!({ "scanId": scan_id, "limit": 2, "cursor": page["nextCursor"] })),
    );
    assert!(next.get("total").is_none(), "total on the first page only");
    let big = h.ok(
        "files_list",
        Some(json!({ "scanId": scan_id, "sort": "largest", "limit": 1 })),
    );
    assert_eq!(big["items"][0]["name"], "big.mp4");
    let mid = h.ok(
        "files_list",
        Some(json!({ "scanId": scan_id, "minSize": 100, "maxSize": 300 })),
    );
    assert_eq!(mid["total"], 3);
    let future = h.ok(
        "files_list",
        Some(json!({ "scanId": scan_id, "modifiedAfter": "2999-01-01T00:00:00Z" })),
    );
    assert_eq!(future["total"], 0);
    assert_error(
        &h.err(
            "files_list",
            Some(json!({ "scanId": scan_id, "modifiedBefore": "soon" })),
        ),
        "E_INVALID_INPUT",
        false,
    );

    // Overview after the scan.
    let ov = h.ok("overview_summary", None);
    assert_eq!(ov["latestScan"]["scanId"], scan_id.as_str());
    assert!(!ov["categories"].as_array().unwrap().is_empty());
    assert_eq!(ov["folders"][0]["available"], true);
    assert!(ov["folders"][0]["freeBytes"].as_u64().unwrap() > 0);
    assert!(ov.get("duplicates").is_none(), "no duplicate check yet");

    // Organise by date, leaving out Clients/ and the site project.
    let plan = h.ok(
        "categorize_preview",
        Some(json!({ "scanId": scan_id, "layout": "date", "excludePaths": ["Clients"] })),
    );
    assert_eq!(plan["actionCount"], 4, "{plan}");
    assert_eq!(plan["skippedProjects"], 1);
    assert!(plan["title"].as_str().unwrap().ends_with("by date"));
    assert_error(
        &h.err(
            "categorize_preview",
            Some(json!({ "scanId": scan_id, "excludePaths": ["../x"] })),
        ),
        "E_INVALID_INPUT",
        false,
    );
    let started = h.ok("operation_apply", Some(json!({ "planId": plan["planId"] })));
    let op = started["operationId"].as_str().unwrap().to_string();
    assert_eq!(h.wait_event("op://completed", &op)["status"], "completed");
    assert!(!root.join("big.mp4").exists());

    // Undo only big.mp4.
    let det = h.ok("operation_detail", Some(json!({ "id": op })));
    let item = det["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["name"] == "big.mp4")
        .unwrap()
        .clone();
    assert_error(
        &h.err("operation_undo", Some(json!({ "id": op, "itemIds": [] }))),
        "E_INVALID_INPUT",
        false,
    );
    let started = h.ok(
        "operation_undo",
        Some(json!({ "id": op, "itemIds": [item["itemId"]] })),
    );
    let u = started["operationId"].as_str().unwrap().to_string();
    let end = h.wait_event("op://completed", &u);
    assert_eq!(
        (end["status"].clone(), end["succeeded"].clone()),
        (json!("completed"), json!(1))
    );
    assert!(root.join("big.mp4").exists() && !root.join("report.pdf").exists());

    // History: filters see the partly undone operation.
    let hist = h.ok(
        "history_list",
        Some(json!({ "status": "partiallyUndone", "query": "BY DATE" })),
    );
    assert_eq!(hist["items"].as_array().unwrap().len(), 1, "{hist}");
    assert_eq!(hist["items"][0]["undoable"], true);
    let undos = h.ok("history_list", Some(json!({ "kind": "undo" })));
    assert_eq!(undos["items"].as_array().unwrap().len(), 1);
    assert_error(
        &h.err("history_list", Some(json!({ "from": "last week" }))),
        "E_INVALID_INPUT",
        false,
    );
    let ov = h.ok("overview_summary", None);
    assert_eq!(
        ov["lifetime"]["filesOrganised"], 3,
        "undone files don't count"
    );
    assert_eq!(ov["recentHistory"].as_array().unwrap().len(), 2);

    // History clean-up: recent operations stay; nothing older than a day.
    assert_error(
        &h.err("history_prune", Some(json!({ "olderThanDays": 0 }))),
        "E_INVALID_INPUT",
        false,
    );
    assert_eq!(
        h.ok("history_prune", Some(json!({ "olderThanDays": 1 })))["pruned"],
        0
    );

    // Rules: order and suggestions.
    let mk = |name: &str| {
        h.ok(
            "rules_save",
            Some(json!({
                "name": name, "enabled": true, "match": "any",
                "conditions": [{ "type": "extension", "values": ["pdf"] }],
                "action": { "type": "rename", "pattern": "{n} {name}" },
                "trigger": { "type": "onChange" }
            })),
        )
    };
    let a = mk("A");
    let b = mk("B");
    assert_eq!(
        (a["order"].clone(), b["order"].clone()),
        (json!(1), json!(2))
    );
    assert_eq!(a["match"], "any");
    assert_eq!(a["trigger"]["type"], "onChange");
    let re = h.ok("rules_reorder", Some(json!({ "ids": [b["id"], a["id"]] })));
    assert_eq!(re[0]["id"], b["id"]);
    assert_eq!(re[0]["order"], 1);
    assert_eq!(h.ok("rules_list", None)[1]["id"], a["id"]);
    assert_error(
        &h.err("rules_reorder", Some(json!({ "ids": [a["id"]] }))),
        "E_INVALID_INPUT",
        false,
    );
    assert_eq!(h.ok("rules_suggestions", None), json!([]));
}

/// Regression: a trash-only operation (duplicates to the Trash) used to show
/// `itemCount 0, succeeded 0` in History because trash rows were never
/// counted as items.
#[test]
fn duplicates_trash_counts_in_history_and_undo() {
    let _g = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let trash = tempfile::tempdir().unwrap();
    std::env::set_var("FILEPORTER_TRASH_DIR", trash.path());
    let h = harness();
    let dir = tempfile::tempdir().unwrap();
    let root = fp_fs::paths::canonicalize(dir.path()).unwrap();
    for rel in ["a.bin", "b/a copy.bin", "c/a (2).bin"] {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, [7u8; 40_000]).unwrap();
    }
    let folder = h.grant(&root);
    let (_, done) = h.scan(&folder);
    let scan_id = done["summary"]["scanId"].as_str().unwrap().to_string();
    let op = h.ok("duplicates_find", Some(json!({ "scanId": scan_id })))["operationId"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(h.wait_event("op://completed", &op)["status"], "completed");
    let g = h.ok(
        "duplicates_list",
        Some(json!({ "scanId": scan_id, "minSizeBytes": 0 })),
    )["items"][0]
        .clone();
    let extra: Vec<Value> = g["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["id"].clone())
        .filter(|id| *id != g["suggestedKeepId"])
        .collect();
    assert_eq!(extra.len(), 2);
    let plan = h.ok(
        "duplicates_preview",
        Some(json!({ "scanId": scan_id, "fileIds": extra, "action": "trash" })),
    );
    let op = h.ok("operation_apply", Some(json!({ "planId": plan["planId"] })))["operationId"]
        .as_str()
        .unwrap()
        .to_string();
    let end = h.wait_event("op://completed", &op);
    assert_eq!(end["status"], "completed", "{end}");

    let row = h.ok("history_list", None)["items"][0].clone();
    assert_eq!(row["operationId"], op.as_str());
    assert_eq!(row["kind"], "duplicates");
    assert_eq!(
        (row["itemCount"].clone(), row["succeeded"].clone()),
        (json!(2), json!(2)),
        "{row}"
    );
    assert_eq!(row["failed"], 0);
    assert_eq!(row["undoable"], true, "{row}");
    let det = h.ok("operation_detail", Some(json!({ "id": op })));
    assert_eq!(det["summary"]["itemCount"], 2);
    assert_eq!(det["summary"]["succeeded"], 2);
    let items = det["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert!(items
        .iter()
        .all(|i| i["action"] == "trash" && i["outcome"] == "done"));

    // Undo puts both copies back; the History row then reads as undone.
    let undo = h.ok("operation_undo", Some(json!({ "id": op })))["operationId"]
        .as_str()
        .unwrap()
        .to_string();
    let end = h.wait_event("op://completed", &undo);
    assert_eq!(end["status"], "completed", "{end}");
    assert!(root.join("b/a copy.bin").exists() && root.join("c/a (2).bin").exists());
    let hist = h.ok("history_list", None);
    assert_eq!(hist["items"][0]["kind"], "undo");
    assert_eq!(hist["items"][0]["itemCount"], 2, "{}", hist["items"][0]);
    assert_eq!(hist["items"][1]["status"], "undone");
    assert_eq!(hist["items"][1]["succeeded"], 2);
    std::env::remove_var("FILEPORTER_TRASH_DIR");
}

#[test]
fn ping_lists_every_command_and_each_has_a_fixture() {
    let _g = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let h = harness();
    let ping = h.ok("app_ping", None);
    let listed: Vec<String> = serde_json::from_value(ping["commands"].clone()).unwrap();
    assert_eq!(listed, crate::COMMANDS);
    let mut names: Vec<String> = listed.clone();
    names.sort();
    names.dedup();
    assert_eq!(names.len(), listed.len(), "no duplicates");
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/commands");
    let mut fixtures: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .map(|p| p.file_stem().unwrap().to_string_lossy().into_owned())
        .collect();
    fixtures.sort();
    assert_eq!(
        names, fixtures,
        "every registered command needs a fixture, and vice versa"
    );
}

fn png(path: &Path) {
    image::RgbImage::from_pixel(64, 48, image::Rgb([200, 40, 40]))
        .save(path)
        .unwrap();
}

fn is_png_url(v: &Value) -> bool {
    v.as_str()
        .is_some_and(|s| s.starts_with("data:image/png;base64,"))
}

#[test]
fn assistant_suggestions_cleanup_archive_and_history_previews() {
    let _g = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let trash = tempfile::tempdir().unwrap();
    std::env::set_var("FILEPORTER_TRASH_DIR", trash.path());
    let h = harness();
    let dir = tempfile::tempdir().unwrap();
    let root = fp_fs::paths::canonicalize(dir.path()).unwrap();
    std::fs::write(root.join("movie.mov"), vec![0u8; 1_500_000]).unwrap();
    std::fs::write(root.join("setup.crdownload"), b"partial").unwrap();
    std::fs::create_dir(root.join("pics")).unwrap();
    png(&root.join("pics/red.png"));
    let folder = h.grant(&root);
    let (_, done) = h.scan(&folder);
    let scan_id = done["summary"]["scanId"].as_str().unwrap().to_string();

    // Suggestions.
    let req = json!({ "scanId": scan_id, "largeFileBytes": 1_000_000 });
    let page = h.ok("suggestions_list", Some(req.clone()));
    assert_eq!(page["duplicatesChecked"], false);
    assert_eq!(
        page["totals"][0],
        json!({ "kind": "large", "count": 1, "bytes": 1_500_000 })
    );
    assert_eq!(page["totals"][1]["count"], 1);
    let items = page["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["name"], "movie.mov");
    assert_eq!(items[1]["reason"], "Temporary or incomplete download");
    let sid = items[0]["suggestionId"].clone();
    assert_eq!(
        h.ok(
            "suggestions_dismiss",
            Some(json!({ "suggestionIds": [sid] }))
        ),
        json!({ "changed": 1, "dismissedTotal": 1 })
    );
    assert_eq!(
        h.ok("suggestions_list", Some(req.clone()))["totals"][0]["count"],
        0
    );
    assert_eq!(
        h.ok("suggestions_restore", Some(json!({ "all": true }))),
        json!({ "changed": 1, "dismissedTotal": 0 })
    );
    assert_error(
        &h.err(
            "suggestions_list",
            Some(json!({ "scanId": scan_id, "olderThanDays": 1 })),
        ),
        "E_INVALID_INPUT",
        false,
    );

    // Archive both suggestions through the normal plan → apply flow.
    let ids: Vec<Value> = items.iter().map(|i| i["fileId"].clone()).collect();
    let plan = h.ok(
        "cleanup_preview",
        Some(json!({ "scanId": scan_id, "fileIds": ids, "action": "archive", "archiveName": "Cleanup" })),
    );
    assert_eq!(plan["kind"], "cleanup");
    assert_eq!(plan["actions"][0]["action"], "archive");
    let op = h.ok("operation_apply", Some(json!({ "planId": plan["planId"] })))["operationId"]
        .as_str()
        .unwrap()
        .to_string();
    let end = h.wait_event("op://completed", &op);
    assert_eq!(end["status"], "completed", "{end}");
    assert_eq!(end["detail"], "2 files archived into “Cleanup.zip”.");
    assert!(root.join("Cleanup.zip").exists() && !root.join("movie.mov").exists());
    let row = h.ok("history_list", None)["items"][0].clone();
    assert_eq!(
        (row["kind"].clone(), row["itemCount"].clone()),
        (json!("cleanup"), json!(2))
    );
    let det = h.ok("operation_detail", Some(json!({ "id": op })));
    assert_eq!(det["items"][0]["itemId"], "i0");
    assert_eq!(det["items"][0]["action"], "archive");
    assert_eq!(
        h.ok(
            "history_item_thumbnail",
            Some(json!({ "operationId": op, "itemId": "i0" }))
        ),
        Value::Null
    );

    // Move the image to the review folder; its History item previews from
    // where it is now.
    let pid = h
        .list_all(&scan_id, json!({}))
        .into_iter()
        .find(|f| f["name"] == "red.png")
        .unwrap()["id"]
        .clone();
    let plan = h.ok(
        "cleanup_preview",
        Some(json!({ "scanId": scan_id, "fileIds": [pid], "action": "moveToFolder" })),
    );
    let op2 = h.ok("operation_apply", Some(json!({ "planId": plan["planId"] })))["operationId"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(h.wait_event("op://completed", &op2)["status"], "completed");
    assert!(root.join("FilePorter Review/red.png").exists());
    let item = h.ok("operation_detail", Some(json!({ "id": op2 })))["items"][0]["itemId"].clone();
    let thumb = h.ok(
        "history_item_thumbnail",
        Some(json!({ "operationId": op2, "itemId": item })),
    );
    assert!(is_png_url(&thumb), "{thumb}");
    assert_error(
        &h.err(
            "history_item_thumbnail",
            Some(json!({ "operationId": "op-nope", "itemId": "i0" })),
        ),
        "E_NOT_FOUND",
        false,
    );

    // Undo the archive: originals back, zip to the Trash.
    let u = h.ok("operation_undo", Some(json!({ "id": op })))["operationId"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(h.wait_event("op://completed", &u)["status"], "completed");
    assert!(root.join("movie.mov").exists() && !root.join("Cleanup.zip").exists());
    std::env::remove_var("FILEPORTER_TRASH_DIR");
}

#[test]
fn transfer_items_and_previews() {
    let _g = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let h = harness();
    let dir = tempfile::tempdir().unwrap();
    let root = fp_fs::paths::canonicalize(dir.path()).unwrap();
    png(&root.join("sent.png"));
    std::fs::create_dir(root.join("Album")).unwrap();
    let t = |id: &str, direction| fp_core::dto::TransferSummary {
        transfer_id: id.into(),
        direction,
        device_id: "dev-1".into(),
        device_name: "Desk PC".into(),
        title: "2 items".into(),
        file_count: 2,
        total_bytes: 10,
        state: fp_core::dto::TransferState::Completed,
        verified: true,
        started_at: "2026-12-13T09:00:00Z".into(),
        finished_at: None,
        error: None,
        reason: None,
    };
    // A sent transfer with no per-file rows lists what was chosen to send.
    h.store
        .transfer_insert(&t("xfer-s", fp_core::dto::TransferDirection::Sent))
        .unwrap();
    h.store
        .transfer_set_source("xfer-s", &[root.join("sent.png"), root.join("Album")])
        .unwrap();
    let page = h.ok("transfer_items", Some(json!({ "transferId": "xfer-s" })));
    let items = page["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["itemId"], "src-0");
    assert_eq!(items[1]["name"], "Album");
    let thumb = h.ok(
        "transfer_item_thumbnail",
        Some(json!({ "transferId": "xfer-s", "itemId": "src-0" })),
    );
    assert!(is_png_url(&thumb), "{thumb}");
    assert_eq!(
        h.ok(
            "transfer_item_thumbnail",
            Some(json!({ "transferId": "xfer-s", "itemId": "src-1" }))
        ),
        Value::Null,
        "a folder has no preview"
    );

    // A received transfer with recorded rows (what sharing records after
    // commit): paged, numeric order; only recorded paths are previewed.
    h.store
        .transfer_insert(&t("xfer-r", fp_core::dto::TransferDirection::Received))
        .unwrap();
    for n in 0..3u32 {
        let local = (n == 0).then(|| root.join("sent.png"));
        h.store
            .transfer_item_record(
                "xfer-r",
                &fp_store::transfers::TransferItemRow {
                    item_id: format!("item-{n}"),
                    seq: n,
                    rel_path: format!("Album/{n}.png"),
                    size: 10,
                    local_path: local,
                    base_dir: Some(root.clone()),
                },
                "done",
            )
            .unwrap();
    }
    let p1 = h.ok(
        "transfer_items",
        Some(json!({ "transferId": "xfer-r", "limit": 2 })),
    );
    assert_eq!(p1["items"][1]["relPath"], "Album/1.png");
    assert_eq!(p1["items"][1]["name"], "1.png");
    let p2 = h.ok(
        "transfer_items",
        Some(json!({ "transferId": "xfer-r", "cursor": p1["nextCursor"] })),
    );
    assert_eq!(p2["items"].as_array().unwrap().len(), 1);
    assert!(is_png_url(&h.ok(
        "transfer_item_thumbnail",
        Some(json!({ "transferId": "xfer-r", "itemId": "item-0" }))
    )));
    assert_eq!(
        h.ok(
            "transfer_item_thumbnail",
            Some(json!({ "transferId": "xfer-r", "itemId": "item-1" }))
        ),
        Value::Null
    );
    assert_error(
        &h.err(
            "transfer_item_thumbnail",
            Some(json!({ "transferId": "xfer-r", "itemId": "item-9" })),
        ),
        "E_NOT_FOUND",
        false,
    );
    assert_error(
        &h.err("transfer_items", Some(json!({ "transferId": "xfer-nope" }))),
        "E_NOT_FOUND",
        false,
    );
    // A received transfer with nothing recorded: an empty list, not an error.
    h.store
        .transfer_insert(&t("xfer-old", fp_core::dto::TransferDirection::Received))
        .unwrap();
    assert_eq!(
        h.ok("transfer_items", Some(json!({ "transferId": "xfer-old" })))["items"],
        json!([])
    );
}

/// Leaving the Duplicates screen mid-check and coming back must follow the
/// running check, not start a second one.
#[test]
fn duplicate_check_is_joined_while_running_and_reported_by_status() {
    let _g = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let h = harness();
    let dir = tempfile::tempdir().unwrap();
    let root = fp_fs::paths::canonicalize(dir.path()).unwrap();
    std::fs::write(root.join("a.bin"), [5u8; 70_000]).unwrap();
    std::fs::write(root.join("b.bin"), [5u8; 70_000]).unwrap();
    let folder = h.grant(&root);
    let (_, done) = h.scan(&folder);
    let scan_id = done["summary"]["scanId"].as_str().unwrap().to_string();
    let req = json!({ "scanId": scan_id });
    assert_eq!(
        h.ok("duplicates_check_status", Some(req.clone())),
        Value::Null
    );

    // A check in progress (held in the registry, so it can't finish under us).
    let jobs = h._app.state::<AppState>().jobs.clone();
    let (held, fresh) = jobs
        .dup_checks
        .claim(&scan_id, fp_core::dto::DuplicateScope::Scan, || {
            "op-held".to_string()
        });
    assert!(fresh);
    let st = h.ok("duplicates_check_status", Some(req.clone()));
    assert_eq!(st, json!({ "operationId": held }), "no progress yet");
    jobs.dup_checks.record(fp_core::events::OpProgress {
        operation_id: held.clone(),
        phase: fp_core::events::OpPhase::Hashing,
        completed: 3,
        total: Some(9),
        bytes_done: None,
        bytes_total: None,
    });
    let st = h.ok("duplicates_check_status", Some(req.clone()));
    assert_eq!(st["operationId"], held.as_str());
    assert_eq!(st["progress"]["completed"], 3);
    assert_eq!(st["progress"]["total"], 9);
    for _ in 0..2 {
        let again = h.ok("duplicates_find", Some(req.clone()));
        assert_eq!(
            again["operationId"],
            held.as_str(),
            "same check, not a second one"
        );
    }
    // Another scope is a different check.
    assert_eq!(
        h.ok(
            "duplicates_check_status",
            Some(json!({ "scanId": scan_id, "scope": "allFolders" }))
        ),
        Value::Null
    );
    jobs.dup_checks.finish(&held);

    // A real check: registered while running, gone once it has finished.
    let op = h.ok("duplicates_find", Some(req.clone()))["operationId"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(op, held);
    let end = h.wait_event("op://completed", &op);
    assert_eq!(end["status"], "completed", "{end}");
    assert_eq!(
        h.ok("duplicates_check_status", Some(req.clone())),
        Value::Null,
        "cleared before op://completed is sent"
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while jobs.is_running(&op) {
        assert!(Instant::now() < deadline, "job not finished");
        std::thread::sleep(Duration::from_millis(10));
    }
    let next = h.ok("duplicates_find", Some(req.clone()))["operationId"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(next, op, "a finished check isn't joined");
    h.wait_event("op://completed", &next);
}
