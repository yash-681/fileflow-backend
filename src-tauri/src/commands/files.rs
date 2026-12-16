//! Folder grants, scanning and the file browser.

use fp_core::dto::{
    CancelRequest, FileDetail, FileItem, FileKind, FileListRequest, GrantFolderRequest,
    GrantFolderResponse, GrantedFolder, IdRequest, Page, ScanRequest, ScanStarted, ScanSummary,
};
use fp_core::{ids, AppError, AppResult, ErrorCode};
use fp_fs::guard::{is_volume_root, GuardError, PathGuard};
use tauri::{AppHandle, Manager, Runtime, State};
use tauri_plugin_dialog::DialogExt;

use super::blocking;
use crate::services::scan::{self as scan_service, root_error, ScanJob};
use crate::state::AppState;

fn folder_not_found() -> AppError {
    AppError::not_found("That folder is no longer in FilePorter.")
}

// -------------------------------------------------------------- folders

/// Open the native folder picker and grant the chosen folder. The UI never
/// supplies a path.
#[tauri::command]
pub async fn folders_grant<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, AppState>,
    req: Option<GrantFolderRequest>,
) -> AppResult<GrantFolderResponse> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let mut picker = app.dialog().file();
    if let Some(title) = req.and_then(|r| r.title) {
        picker = picker.set_title(title);
    }
    picker.pick_folder(move |picked| {
        let _ = tx.send(picked);
    });
    let Some(picked) = rx.await.ok().flatten() else {
        return Ok(GrantFolderResponse { folder: None });
    };
    let path = picked
        .into_path()
        .map_err(|_| AppError::invalid_input("Choose a folder on this computer."))?;

    let store = state.store.clone();
    blocking(move || {
        let canonical = std::fs::canonicalize(&path).map_err(|e| root_error(&e))?;
        if !canonical.is_dir() {
            return Err(AppError::invalid_input("Choose a folder, not a file."));
        }
        if is_volume_root(&canonical) {
            return Err(AppError::invalid_input("Choose a specific folder rather than a whole drive."));
        }
        let display_name = canonical
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| canonical.to_string_lossy().into_owned());
        let rec = store.folder_grant(&canonical, &display_name)?;
        tracing::info!(folder_id = %rec.id, path = %fp_core::redact::path(&canonical), "folder granted");
        Ok(GrantFolderResponse { folder: Some(rec.to_dto()) })
    })
    .await
}

#[tauri::command]
pub async fn folders_list(state: State<'_, AppState>) -> AppResult<Vec<GrantedFolder>> {
    let store = state.store.clone();
    blocking(move || Ok(store.folders_list()?.iter().map(|f| f.to_dto()).collect())).await
}

#[tauri::command]
pub async fn folders_revoke(state: State<'_, AppState>, req: IdRequest) -> AppResult<()> {
    let store = state.store.clone();
    blocking(move || {
        if store.folder_revoke(&req.id)? {
            Ok(())
        } else {
            Err(folder_not_found())
        }
    })
    .await
}

// ----------------------------------------------------------------- scan

/// Start scanning a granted folder. Fails immediately (no events) if the
/// folder is unknown, missing or unreadable.
#[tauri::command]
pub async fn files_scan<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, AppState>,
    req: ScanRequest,
) -> AppResult<ScanStarted> {
    let store = state.store.clone();
    let (folder, scan_id, operation_id) = blocking(move || {
        let folder = store
            .folder_get(&req.folder_id)?
            .ok_or_else(folder_not_found)?;
        std::fs::read_dir(&folder.path).map_err(|e| {
            root_error(&e).with_details(serde_json::json!({ "folderId": folder.id }))
        })?;
        if let Some(running) = store.scan_running_for(&folder.id)? {
            return Err(
                AppError::invalid_input("This folder is already being scanned.")
                    .with_details(serde_json::json!({ "operationId": running })),
            );
        }
        let scan_id = ids::new_id(ids::SCAN);
        let operation_id = ids::new_id(ids::OPERATION);
        store.scan_create(&scan_id, &operation_id, &folder.id, req.include_hidden)?;
        Ok(((folder, req.include_hidden), scan_id, operation_id))
    })
    .await?;

    let token = state.jobs.start(&operation_id);
    let store = state.store.clone();
    let (scan, op) = (scan_id.clone(), operation_id.clone());
    tracing::info!(operation_id = %op, folder_id = %folder.0.id, "scan started");
    tauri::async_runtime::spawn_blocking(move || {
        let job = ScanJob {
            scan_id: &scan,
            operation_id: &op,
            root: &folder.0.path,
            include_hidden: folder.1,
        };
        scan_service::run(&store, &crate::events::TauriSink(app.clone()), job, &token);
        app.state::<AppState>().jobs.finish(&op);
    });

    Ok(ScanStarted {
        scan_id,
        operation_id,
    })
}

/// Alias of `operation_cancel` for scans, matching the Scan screen's contract.
#[tauri::command]
pub async fn files_cancel(state: State<'_, AppState>, req: CancelRequest) -> AppResult<()> {
    super::app::operation_cancel(state, req).await
}

#[tauri::command]
pub async fn scans_latest(state: State<'_, AppState>) -> AppResult<Option<ScanSummary>> {
    let store = state.store.clone();
    blocking(move || Ok(store.scan_latest()?)).await
}

// --------------------------------------------------------------- browse

#[tauri::command]
pub async fn files_list(
    state: State<'_, AppState>,
    req: FileListRequest,
) -> AppResult<Page<FileItem>> {
    let store = state.store.clone();
    blocking(move || {
        let scan = store.scan_get(&req.scan_id)?.ok_or_else(|| {
            AppError::not_found(
                "Those scan results are no longer available. Scan the folder again.",
            )
        })?;
        if scan.status != "completed" {
            return Err(AppError::not_found("This scan hasn't finished."));
        }
        store.files_list(&req)?
    })
    .await
}

fn file_not_found() -> AppError {
    AppError::not_found("That file is no longer in the scan results.")
}

#[tauri::command]
pub async fn files_get_metadata(
    state: State<'_, AppState>,
    req: IdRequest,
) -> AppResult<FileDetail> {
    let store = state.store.clone();
    blocking(move || {
        let rec = store.file_get(&req.id)?.ok_or_else(file_not_found)?;
        let is_read_only = std::fs::symlink_metadata(rec.abs_path())
            .map(|m| m.permissions().readonly())
            .unwrap_or(false);
        Ok(FileDetail {
            is_hidden: rec.is_hidden,
            is_read_only,
            content_hash: rec.content_hash.clone(),
            file: rec.item,
        })
    })
    .await
}

/// Return a bounded PNG thumbnail for a locally available scanned file.
#[tauri::command]
pub async fn files_thumbnail(
    state: State<'_, AppState>,
    req: IdRequest,
) -> AppResult<Option<String>> {
    let store = state.store.clone();
    blocking(move || {
        let rec = store.file_get(&req.id)?.ok_or_else(file_not_found)?;
        if rec.item.is_placeholder || rec.item.is_symlink {
            return Ok(None);
        }
        if rec.item.file_kind == FileKind::Image {
            if let Some(image) = fp_fs::thumbnail::image(&rec.root, &rec.rel_path)? {
                return Ok(Some(image));
            }
        }
        fp_fs::thumbnail::native(&rec.root, &rec.rel_path)
    })
    .await
}

/// Show the file in Finder / File Explorer.
#[tauri::command]
pub async fn files_reveal(state: State<'_, AppState>, req: IdRequest) -> AppResult<()> {
    let store = state.store.clone();
    blocking(move || {
        let rec = store.file_get(&req.id)?.ok_or_else(file_not_found)?;
        let guard = PathGuard::new(&rec.root).map_err(|e| match e {
            GuardError::Io(io) => root_error(&io),
            other => other.into(),
        })?;
        let path = guard.resolve(&rec.rel_path).map_err(|e| match e {
            GuardError::Io(io) if io.kind() == std::io::ErrorKind::NotFound => AppError::new(
                ErrorCode::PathNotFound,
                "The file or folder no longer exists.",
            ),
            other => other.into(),
        })?;
        fp_fs::reveal::reveal(&path).map_err(|e| AppError::from_io(&e))
    })
    .await
}
