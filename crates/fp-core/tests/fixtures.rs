//! Contract tests: every JSON fixture in `/fixtures` must deserialize into the
//! Rust DTO for its command/event and serialize back to exactly the same JSON.
//! A DTO change that isn't reflected in the fixtures (or vice versa) fails
//! here, so the frontend's mocks can't silently drift from the backend.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use fp_core::dto::*;
use fp_core::events::{self, *};
use fp_core::AppError;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;

/// Marker for commands that take no `req` argument.
struct NoArgs;

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures")
}

fn load(path: &Path) -> Value {
    let raw =
        std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
}

fn round_trip<T: DeserializeOwned + Serialize>(what: &str, v: &Value) {
    let typed: T = serde_json::from_value(v.clone()).unwrap_or_else(|e| {
        panic!(
            "{what}: doesn't match {}: {e}\n{v:#}",
            std::any::type_name::<T>()
        )
    });
    let back = serde_json::to_value(&typed).unwrap();
    assert_eq!(
        &back, v,
        "{what}: round trip changed the JSON (unknown, renamed or null field?)"
    );
}

trait Request {
    fn check(what: &str, case: &Value);
}
impl Request for NoArgs {
    fn check(what: &str, case: &Value) {
        assert!(
            case.get("request").is_none(),
            "{what}: command takes no request"
        );
    }
}
impl<T: DeserializeOwned + Serialize> Request for T {
    fn check(what: &str, case: &Value) {
        let req = case
            .get("request")
            .unwrap_or_else(|| panic!("{what}: missing request"));
        round_trip::<T>(&format!("{what} request"), req);
    }
}

fn check_command<Req: Request, Resp: DeserializeOwned + Serialize>(
    name: &str,
    seen: &mut BTreeSet<String>,
) {
    let file = fixtures_dir().join("commands").join(format!("{name}.json"));
    let doc = load(&file);
    assert_eq!(
        doc["command"],
        name,
        "{}: wrong command name",
        file.display()
    );
    let cases = doc["cases"].as_array().expect("cases array");
    assert!(!cases.is_empty(), "{name}: no cases");
    for case in cases {
        let what = format!("{name}/{}", case["name"].as_str().expect("case name"));
        Req::check(&what, case);
        match (case.get("response"), case.get("error")) {
            (Some(resp), None) => round_trip::<Resp>(&format!("{what} response"), resp),
            (None, Some(err)) => {
                round_trip::<AppError>(&format!("{what} error"), err);
                let e: AppError = serde_json::from_value(err.clone()).unwrap();
                assert_eq!(
                    e.retryable,
                    e.code.retryable(),
                    "{what}: retryable must match errors.md for {}",
                    e.code
                );
            }
            _ => panic!("{what}: needs exactly one of response/error"),
        }
    }
    seen.insert(name.to_string());
}

fn check_event<T: DeserializeOwned + Serialize>(event: &str, seen: &mut BTreeSet<String>) {
    let file = fixtures_dir()
        .join("events")
        .join(format!("{}.json", event.replace("://", "_")));
    let doc = load(&file);
    assert_eq!(doc["event"], event, "{}: wrong event name", file.display());
    for (i, ex) in doc["examples"]
        .as_array()
        .expect("examples array")
        .iter()
        .enumerate()
    {
        round_trip::<T>(&format!("{event} example {i}"), ex);
    }
    seen.insert(event.to_string());
}

fn files_in(dir: &str) -> BTreeSet<String> {
    std::fs::read_dir(fixtures_dir().join(dir))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .map(|p| p.file_stem().unwrap().to_string_lossy().into_owned())
        .collect()
}

#[test]
fn command_fixtures_match_dtos() {
    let mut s = BTreeSet::new();
    // app & settings
    check_command::<NoArgs, PingResponse>("app_ping", &mut s);
    check_command::<NoArgs, Capabilities>("platform_capabilities", &mut s);
    check_command::<NoArgs, Settings>("settings_get", &mut s);
    check_command::<SettingsPatch, Settings>("settings_set", &mut s);
    check_command::<CancelRequest, ()>("operation_cancel", &mut s);
    check_command::<CancelRequest, ()>("files_cancel", &mut s);
    check_command::<SimulateJobRequest, JobStarted>("dev_simulate_job", &mut s);
    // folders & files
    check_command::<GrantFolderRequest, GrantFolderResponse>("folders_grant", &mut s);
    check_command::<NoArgs, Vec<GrantedFolder>>("folders_list", &mut s);
    check_command::<IdRequest, ()>("folders_revoke", &mut s);
    check_command::<ScanRequest, ScanStarted>("files_scan", &mut s);
    check_command::<FileListRequest, Page<FileItem>>("files_list", &mut s);
    check_command::<IdRequest, FileDetail>("files_get_metadata", &mut s);
    check_command::<IdRequest, ()>("files_reveal", &mut s);
    check_command::<NoArgs, Option<ScanSummary>>("scans_latest", &mut s);
    // organize
    check_command::<ScanRef, Vec<CategorySummary>>("categories_summary", &mut s);
    check_command::<CategorizePreviewRequest, Plan>("categorize_preview", &mut s);
    check_command::<ScanRef, JobStarted>("duplicates_find", &mut s);
    check_command::<DuplicatesListRequest, DuplicatesPage>("duplicates_list", &mut s);
    check_command::<DuplicatesPreviewRequest, Plan>("duplicates_preview", &mut s);
    check_command::<NoArgs, Vec<Rule>>("rules_list", &mut s);
    check_command::<Rule, Rule>("rules_save", &mut s);
    check_command::<IdRequest, ()>("rules_delete", &mut s);
    check_command::<RulePreviewRequest, Plan>("rules_preview", &mut s);
    check_command::<ApplyRequest, JobStarted>("operation_apply", &mut s);
    check_command::<ApplySelectedRequest, JobStarted>("operation_apply_selected", &mut s);
    check_command::<HistoryListRequest, Page<OperationSummary>>("history_list", &mut s);
    check_command::<OperationDetailRequest, OperationDetail>("operation_detail", &mut s);
    check_command::<PlanActionsRequest, Page<PlannedAction>>("plan_actions", &mut s);
    check_command::<IdRequest, JobStarted>("operation_undo", &mut s);
    // devices & pairing
    check_command::<NoArgs, ()>("devices_discover_start", &mut s);
    check_command::<NoArgs, ()>("devices_discover_stop", &mut s);
    check_command::<NoArgs, Vec<Device>>("devices_list", &mut s);
    check_command::<ManualDeviceRequest, Device>("devices_add_manual", &mut s);
    check_command::<DeviceRef, ()>("devices_forget", &mut s);
    check_command::<DeviceRef, PairingStarted>("pair_request", &mut s);
    check_command::<PairRespondRequest, ()>("pair_respond", &mut s);
    check_command::<PairingRef, ()>("pair_cancel", &mut s);
    // transfer
    check_command::<PickItemsRequest, PickedItems>("transfer_pick_items", &mut s);
    check_command::<SendRequest, TransferStarted>("transfer_send", &mut s);
    check_command::<TransferRef, ()>("transfer_cancel", &mut s);
    check_command::<TransferRef, TransferStarted>("transfer_retry", &mut s);
    check_command::<AcceptTransferRequest, ()>("transfer_accept", &mut s);
    check_command::<TransferRef, ()>("transfer_decline", &mut s);
    check_command::<ResolveConflictRequest, ()>("transfer_resolve_conflict", &mut s);
    check_command::<TransfersListRequest, Page<TransferSummary>>("transfers_list", &mut s);

    assert_eq!(
        s,
        files_in("commands"),
        "every command fixture must be checked here, and vice versa"
    );
}

#[test]
fn event_fixtures_match_payloads() {
    let mut s = BTreeSet::new();
    check_event::<ScanProgress>(events::SCAN_PROGRESS, &mut s);
    check_event::<ScanCompleted>(events::SCAN_COMPLETED, &mut s);
    check_event::<OpProgress>(events::OP_PROGRESS, &mut s);
    check_event::<OpCompleted>(events::OP_COMPLETED, &mut s);
    check_event::<DeviceEvent>(events::DEVICE_FOUND, &mut s);
    check_event::<DeviceEvent>(events::DEVICE_UPDATED, &mut s);
    check_event::<DeviceLost>(events::DEVICE_LOST, &mut s);
    check_event::<PairIncoming>(events::PAIR_INCOMING, &mut s);
    check_event::<PairResult>(events::PAIR_RESULT, &mut s);
    check_event::<TransferIncoming>(events::TRANSFER_INCOMING, &mut s);
    check_event::<TransferStateChanged>(events::TRANSFER_STATE, &mut s);
    check_event::<TransferProgress>(events::TRANSFER_PROGRESS, &mut s);
    check_event::<TransferConflict>(events::TRANSFER_CONFLICT, &mut s);

    let all: BTreeSet<String> = events::ALL.iter().map(|e| e.to_string()).collect();
    assert_eq!(s, all, "every event in events::ALL needs a fixture check");
    let files: BTreeSet<String> = all.iter().map(|e| e.replace("://", "_")).collect();
    assert_eq!(
        files,
        files_in("events"),
        "unexpected or missing event fixture files"
    );
}
