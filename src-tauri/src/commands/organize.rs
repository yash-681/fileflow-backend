//! Categories, plan → apply, History and undo.

use fp_core::dto::{
    ApplyRequest, ApplySelectedRequest, CategorizePreviewRequest, CategorySummary, DuplicatesListRequest, DuplicatesPage,
    DuplicatesPreviewRequest, HistoryListRequest, IdRequest, JobStarted, OperationDetail,
    OperationDetailRequest, OperationSummary, Page, Plan, PlanActionsRequest, PlannedAction, Rule,
    RulePreviewRequest, ScanRef,
};
use fp_core::{ids, AppError, AppResult};
use fp_organize::apply::{self, Env};
use fp_organize::{duplicates, history, plan, rules, undo};
use tauri::{AppHandle, Manager, Runtime, State};

use super::blocking;
use crate::events::TauriSink;
use crate::state::AppState;

#[tauri::command]
pub async fn categories_summary(
    state: State<'_, AppState>,
    req: ScanRef,
) -> AppResult<Vec<CategorySummary>> {
    let store = state.store.clone();
    blocking(move || {
        store
            .scan_get(&req.scan_id)?
            .filter(|s| s.status == "completed")
            .ok_or_else(|| {
                AppError::not_found(
                    "Those scan results are no longer available. Scan the folder again.",
                )
            })?;
        let mut out: Vec<CategorySummary> = store
            .kind_totals(&req.scan_id)?
            .into_iter()
            .map(|(kind, file_count, total_bytes)| CategorySummary {
                kind,
                file_count,
                total_bytes,
            })
            .collect();
        out.sort_by_key(|c| plan::ALL_KINDS.iter().position(|k| *k == c.kind));
        Ok(out)
    })
    .await
}

#[tauri::command]
pub async fn categorize_preview(
    state: State<'_, AppState>,
    req: CategorizePreviewRequest,
) -> AppResult<Plan> {
    let store = state.store.clone();
    blocking(move || {
        let _ = store.plans_prune(&fp_core::time::now());
        Ok(plan::categorize(&store, &req)?.into_preview())
    })
    .await
}

#[tauri::command]
pub async fn operation_apply<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, AppState>,
    req: ApplyRequest,
) -> AppResult<JobStarted> {
    let store = state.store.clone();
    let sp = blocking(move || {
        let sp = plan::StoredPlan::load(&store, &req.plan_id)?;
        apply::check_ready(&store, &sp, req.confirm_replace)?;
        if !store.plan_take(&req.plan_id)? {
            return Err(AppError::invalid_input(
                "These changes were already applied.",
            ));
        }
        Ok(sp)
    })
    .await?;
    start_apply(app, state, sp)
}

#[tauri::command]
pub async fn operation_apply_selected<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, AppState>,
    req: ApplySelectedRequest,
) -> AppResult<JobStarted> {
    let store = state.store.clone();
    let sp = blocking(move || {
        let sp = plan::StoredPlan::load(&store, &req.plan_id)?.select_actions(&req.action_ids)?;
        apply::check_ready(&store, &sp, req.confirm_replace)?;
        if !store.plan_take(&req.plan_id)? {
            return Err(AppError::invalid_input(
                "These changes were already applied.",
            ));
        }
        Ok(sp)
    })
    .await?;
    start_apply(app, state, sp)
}

fn start_apply<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, AppState>,
    sp: plan::StoredPlan,
) -> AppResult<JobStarted> {
    let op = ids::new_id(ids::OPERATION);
    let token = state.jobs.start(&op);
    let (store, trash, op2) = (state.store.clone(), state.trash.clone(), op.clone());
    tracing::info!(operation_id = %op, actions = sp.plan.action_count, "apply started");
    tauri::async_runtime::spawn_blocking(move || {
        let sink = TauriSink(app.clone());
        let env = Env {
            store: &store,
            sink: &sink,
            trash: &*trash,
        };
        apply::apply(&env, &op2, &sp, &token);
        app.state::<AppState>().jobs.finish(&op2);
    });
    Ok(JobStarted { operation_id: op })
}

#[tauri::command]
pub async fn history_list(
    state: State<'_, AppState>,
    req: Option<HistoryListRequest>,
) -> AppResult<Page<OperationSummary>> {
    let store = state.store.clone();
    blocking(move || history::list(&store, &req.unwrap_or_default())).await
}

#[tauri::command]
pub async fn operation_detail(
    state: State<'_, AppState>,
    req: OperationDetailRequest,
) -> AppResult<OperationDetail> {
    let store = state.store.clone();
    blocking(move || history::detail(&store, &req)).await
}

/// A page of a previewed plan's actions (previews include only the first 100).
#[tauri::command]
pub async fn plan_actions(
    state: State<'_, AppState>,
    req: PlanActionsRequest,
) -> AppResult<Page<PlannedAction>> {
    let store = state.store.clone();
    blocking(move || plan::actions_page(&store, &req)).await
}

#[tauri::command]
pub async fn operation_undo<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, AppState>,
    req: IdRequest,
) -> AppResult<JobStarted> {
    if state.jobs.is_running(&req.id) {
        return Err(AppError::new(
            fp_core::ErrorCode::UndoUnavailable,
            "This operation is still running.",
        ));
    }
    let store = state.store.clone();
    let chk = blocking(move || undo::check(&store, &req.id)).await?;
    let op = ids::new_id(ids::OPERATION);
    let token = state.jobs.start(&op);
    let (store, trash, op2) = (state.store.clone(), state.trash.clone(), op.clone());
    tracing::info!(operation_id = %op, undo_of = %chk.op.id, "undo started");
    tauri::async_runtime::spawn_blocking(move || {
        let sink = TauriSink(app.clone());
        let env = Env {
            store: &store,
            sink: &sink,
            trash: &*trash,
        };
        undo::undo(&env, &op2, &chk, &token);
        app.state::<AppState>().jobs.finish(&op2);
    });
    Ok(JobStarted { operation_id: op })
}

// ------------------------------------------------------------ duplicates

#[tauri::command]
pub async fn duplicates_find<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, AppState>,
    req: ScanRef,
) -> AppResult<JobStarted> {
    let store = state.store.clone();
    let scan_id = req.scan_id.clone();
    blocking(move || {
        store
            .scan_get(&scan_id)?
            .filter(|s| s.status == "completed")
            .ok_or_else(|| {
                AppError::not_found(
                    "Those scan results are no longer available. Scan the folder again.",
                )
            })?;
        Ok(())
    })
    .await?;
    let op = ids::new_id(ids::OPERATION);
    let token = state.jobs.start(&op);
    let (store, op2) = (state.store.clone(), op.clone());
    tracing::info!(operation_id = %op, "duplicate check started");
    tauri::async_runtime::spawn_blocking(move || {
        duplicates::find(&store, &TauriSink(app.clone()), &op2, &req.scan_id, &token);
        app.state::<AppState>().jobs.finish(&op2);
    });
    Ok(JobStarted { operation_id: op })
}

#[tauri::command]
pub async fn duplicates_list(
    state: State<'_, AppState>,
    req: DuplicatesListRequest,
) -> AppResult<DuplicatesPage> {
    let store = state.store.clone();
    blocking(move || duplicates::page(&store, &req)).await
}

#[tauri::command]
pub async fn duplicates_preview(
    state: State<'_, AppState>,
    req: DuplicatesPreviewRequest,
) -> AppResult<Plan> {
    let store = state.store.clone();
    blocking(move || {
        let _ = store.plans_prune(&fp_core::time::now());
        Ok(duplicates::preview(&store, &req)?.into_preview())
    })
    .await
}

// ----------------------------------------------------------------- rules

#[tauri::command]
pub async fn rules_list(state: State<'_, AppState>) -> AppResult<Vec<Rule>> {
    let store = state.store.clone();
    blocking(move || Ok(store.rules_list()?)).await
}

#[tauri::command]
pub async fn rules_save(state: State<'_, AppState>, req: Rule) -> AppResult<Rule> {
    let store = state.store.clone();
    blocking(move || {
        let rule = rules::validate(&store, &req)?;
        store.rule_save(&rule)?
    })
    .await
}

#[tauri::command]
pub async fn rules_delete(state: State<'_, AppState>, req: IdRequest) -> AppResult<()> {
    let store = state.store.clone();
    blocking(move || {
        if store.rule_delete(&req.id)? {
            Ok(())
        } else {
            Err(AppError::not_found("That rule no longer exists."))
        }
    })
    .await
}

#[tauri::command]
pub async fn rules_preview(state: State<'_, AppState>, req: RulePreviewRequest) -> AppResult<Plan> {
    let store = state.store.clone();
    blocking(move || {
        let _ = store.plans_prune(&fp_core::time::now());
        Ok(rules::preview(&store, &req)?.into_preview())
    })
    .await
}
