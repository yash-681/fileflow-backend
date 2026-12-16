//! App-level commands: ping, capabilities, settings, cancellation, dev job.

use std::time::Instant;

use fp_core::dto::{
    CancelRequest, Capabilities, JobStarted, OperationStatus, Os, PingResponse, Settings,
    SettingsPatch, SimulateJobRequest,
};
use fp_core::events::{self, OpCompleted, OpPhase, OpProgress};
use fp_core::{ids, AppError, AppResult, ErrorCode};
use tauri::{AppHandle, Emitter, Manager, Runtime, State};

use super::blocking;
use crate::jobs::Throttle;
use crate::platform;
use crate::state::AppState;

// ----------------------------------------------------------------- app

pub fn ping_response(state: &AppState) -> PingResponse {
    PingResponse {
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        contract_version: fp_core::CONTRACT_VERSION.to_string(),
        protocol_version: fp_core::PROTOCOL_VERSION,
        os: Os::current(),
        os_version: platform::os_version(),
        db_ready: state.store.schema_version().is_ok(),
    }
}

#[tauri::command]
pub async fn app_ping(state: State<'_, AppState>) -> AppResult<PingResponse> {
    tracing::debug!("app_ping: UI connected");
    Ok(ping_response(&state))
}

#[tauri::command]
pub async fn platform_capabilities() -> AppResult<Capabilities> {
    Ok(platform::capabilities())
}

// ------------------------------------------------------------ settings

#[tauri::command]
pub async fn settings_get(state: State<'_, AppState>) -> AppResult<Settings> {
    let store = state.store.clone();
    let defaults = state.default_settings.clone();
    blocking(move || Ok(store.settings_get(&defaults)?)).await
}

pub fn validate_settings_patch(patch: &mut SettingsPatch) -> AppResult<()> {
    if let Some(name) = patch.device_name.as_mut() {
        *name = name.trim().to_string();
        if name.is_empty() || name.chars().count() > 63 {
            return Err(AppError::invalid_input(
                "Device name must be 1–63 characters.",
            ));
        }
        if name.chars().any(char::is_control) {
            return Err(AppError::invalid_input(
                "Device name can't contain control characters.",
            ));
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn settings_set(state: State<'_, AppState>, req: SettingsPatch) -> AppResult<Settings> {
    let mut patch = req;
    validate_settings_patch(&mut patch)?;
    let store = state.store.clone();
    let defaults = state.default_settings.clone();
    let saved = blocking(move || Ok(store.settings_update(&defaults, patch)?)).await?;
    if let Some(node) = &state.node {
        node.set_name(&saved.device_name);
        node.set_discoverable(saved.discoverable);
    }
    Ok(saved)
}

// ---------------------------------------------------------- operations

/// Cancel any running job by `operationId`. Idempotent: cancelling a job that
/// already finished succeeds and changes nothing.
#[tauri::command]
pub async fn operation_cancel(state: State<'_, AppState>, req: CancelRequest) -> AppResult<()> {
    let found = state.jobs.cancel(&req.operation_id);
    tracing::debug!(operation_id = %req.operation_id, found, "cancel requested");
    Ok(())
}

// ----------------------------------------------------------------- dev

/// Debug-only fake job for UI integration (progress, cancel, partial failure).
#[tauri::command]
pub async fn dev_simulate_job<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, AppState>,
    req: SimulateJobRequest,
) -> AppResult<JobStarted> {
    if !cfg!(debug_assertions) {
        return Err(AppError::new(
            ErrorCode::NotFound,
            "This command is only available in debug builds.",
        ));
    }
    if req.steps == 0 || req.steps > 1000 || req.step_ms > 5000 {
        return Err(AppError::invalid_input(
            "steps must be 1–1000 and stepMs at most 5000.",
        ));
    }

    let operation_id = ids::new_id(ids::OPERATION);
    let token = state.jobs.start(&operation_id);
    let id = operation_id.clone();

    tauri::async_runtime::spawn(async move {
        let started = Instant::now();
        let mut throttle = Throttle::default();
        let (mut done, mut failed) = (0u32, 0u32);
        let mut status = OperationStatus::Completed;

        for step in 1..=req.steps {
            tokio::select! {
                _ = token.cancelled() => { status = OperationStatus::Cancelled; break; }
                _ = tokio::time::sleep(std::time::Duration::from_millis(req.step_ms.into())) => {}
            }
            if req.fail_at == Some(step) {
                failed += 1;
            } else {
                done += 1;
            }
            if throttle.ready() || step == req.steps {
                let _ = app.emit(
                    events::OP_PROGRESS,
                    OpProgress {
                        operation_id: id.clone(),
                        phase: OpPhase::Moving,
                        completed: step,
                        total: Some(req.steps),
                        bytes_done: None,
                        bytes_total: None,
                    },
                );
            }
        }

        if status == OperationStatus::Completed && failed > 0 {
            status = OperationStatus::Partial;
        }
        let detail = match status {
            OperationStatus::Cancelled => {
                format!("Cancelled after {} of {} steps.", done + failed, req.steps)
            }
            OperationStatus::Partial => {
                format!("{done} done. {failed} skipped: file in use by another app.")
            }
            _ => format!("{done} steps completed."),
        };
        let error = (failed > 0)
            .then(|| AppError::new(ErrorCode::FileInUse, "Another app is using this file."));
        let app_state = app.state::<AppState>();
        app_state.jobs.finish(&id);
        tracing::debug!(operation_id = %id, ?status, elapsed_ms = started.elapsed().as_millis() as u64, "simulated job finished");
        let _ = app.emit(
            events::OP_COMPLETED,
            OpCompleted {
                operation_id: id,
                status,
                succeeded: done,
                failed,
                skipped: 0,
                detail,
                error,
            },
        );
    });

    Ok(JobStarted { operation_id })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn state() -> AppState {
        AppState::with_store(Arc::new(fp_store::Store::open_in_memory().unwrap()), None)
    }

    #[test]
    fn ping_reports_versions_and_db() {
        let p = ping_response(&state());
        assert_eq!(p.contract_version, fp_core::CONTRACT_VERSION);
        assert!(p.db_ready);
        assert_eq!(p.os, Os::current());
    }

    #[test]
    fn device_name_is_validated_and_trimmed() {
        let mut ok = SettingsPatch {
            device_name: Some("  Studio iMac ".into()),
            ..Default::default()
        };
        validate_settings_patch(&mut ok).unwrap();
        assert_eq!(ok.device_name.as_deref(), Some("Studio iMac"));

        let mut empty = SettingsPatch {
            device_name: Some("   ".into()),
            ..Default::default()
        };
        assert_eq!(
            validate_settings_patch(&mut empty).unwrap_err().code,
            ErrorCode::InvalidInput
        );

        let mut long = SettingsPatch {
            device_name: Some("x".repeat(64)),
            ..Default::default()
        };
        assert!(validate_settings_patch(&mut long).is_err());
    }
}
