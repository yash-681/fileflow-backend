use std::path::Path;
use std::sync::Arc;

use fp_core::dto::Settings;
use fp_store::Store;
use tracing_appender::non_blocking::WorkerGuard;

use crate::jobs::JobRegistry;
use crate::platform;

pub const DB_FILE: &str = "fileporter.db";

/// Shared state handed to every command via `tauri::State<AppState>`.
pub struct AppState {
    pub store: Arc<Store>,
    pub jobs: JobRegistry,
    /// Defaults for settings never saved (device name comes from the OS).
    pub default_settings: Settings,
    /// Sharing (devices, pairing, transfers). `None` if it failed to start,
    /// or in tests that don't need it.
    pub node: Option<fp_net::Node>,
    /// Where Replace sends existing files: the OS Trash, or a folder set by
    /// `FILEPORTER_TRASH_DIR` (tests, manual QA).
    pub trash: Arc<fp_organize::apply::TrashFn<'static>>,
    /// Keeps the non-blocking log writer alive for the app's lifetime.
    _log_guard: Option<WorkerGuard>,
}

impl AppState {
    pub fn open(
        data_dir: &Path,
        log_guard: Option<WorkerGuard>,
    ) -> Result<Self, fp_store::StoreError> {
        let store = Store::open(&data_dir.join(DB_FILE))?;
        tracing::info!(schema = store.schema_version()?, "database ready");
        let interrupted = store.scans_reconcile_interrupted()?;
        if interrupted > 0 {
            tracing::warn!(
                interrupted,
                "marked scans interrupted by a previous exit as failed"
            );
        }
        let interrupted = store.transfers_reconcile_interrupted()?;
        if interrupted > 0 {
            tracing::warn!(
                interrupted,
                "marked transfers interrupted by a previous exit as failed"
            );
        }
        let settled = fp_organize::recover::recover(&store);
        if settled > 0 {
            tracing::warn!(
                settled,
                "settled file operations interrupted by a previous exit"
            );
        }
        Ok(Self::with_store(Arc::new(store), log_guard))
    }

    pub fn with_store(store: Arc<Store>, log_guard: Option<WorkerGuard>) -> Self {
        Self {
            store,
            jobs: JobRegistry::default(),
            default_settings: Settings::defaults(platform::device_name()),
            node: None,
            trash: default_trash(),
            _log_guard: log_guard,
        }
    }
}

fn default_trash() -> Arc<fp_organize::apply::TrashFn<'static>> {
    match std::env::var_os("FILEPORTER_TRASH_DIR") {
        Some(dir) => {
            let dir = std::path::PathBuf::from(dir);
            Arc::new(move |p: &Path| fp_fs::trash::move_to_folder(&dir, p))
        }
        None => Arc::new(fp_fs::trash::move_to_trash),
    }
}
