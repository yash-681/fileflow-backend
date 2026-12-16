//! Planning. A plan holds the exact changes previewed plus what each file
//! looked like then (size, modified time), so apply can refuse if anything
//! changed in between.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use fp_core::dto::{
    ActionKind, CategorizePreviewRequest, ConflictPolicy, FileKind, Page, Plan, PlanActionsRequest,
    PlanKind, PlannedAction, PlannedConflict, PLAN_PREVIEW_ACTIONS,
};
use fp_core::{ids, time, AppError, ErrorCode};
use fp_store::files::FileRecord;
use fp_store::ops::PlanRecord;
use fp_store::scans::ScanRecord;
use fp_store::Store;
use serde::{Deserialize, Serialize};

/// How long a preview stays valid.
pub const PLAN_TTL: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanItem {
    pub action_id: String,
    pub file_id: String,
    pub action: ActionKind,
    pub src: PathBuf,
    pub dst: Option<PathBuf>,
    /// What to do if `dst` exists at apply time.
    pub policy: ConflictPolicy,
    pub size: u64,
    pub mtime: Option<String>,
}

/// The plan as stored: the DTO shown to the user, plus what apply needs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredPlan {
    pub plan: Plan,
    pub items: Vec<PlanItem>,
    /// Granted folders this plan may touch, by id (checked again on apply).
    pub folder_ids: Vec<String>,
    /// Scan whose records follow the moves.
    pub scan_id: Option<String>,
    /// Canonical root of that scan's folder.
    pub scan_root: Option<PathBuf>,
    /// Past-tense summary verb, e.g. "moved into category folders".
    #[serde(default)]
    pub verb: String,
    /// Files that must still exist, unchanged in size, for the plan to be
    /// safe (the copies kept when removing duplicates).
    #[serde(default)]
    pub keepers: Vec<(PathBuf, u64)>,
}

impl StoredPlan {
    /// Restrict a categorization plan to the exact actions approved by the user.
    pub fn select_actions(mut self, action_ids: &[String]) -> Result<Self, AppError> {
        if self.plan.kind != PlanKind::Categorize || action_ids.is_empty() {
            return Err(AppError::invalid_input(
                "Select at least one categorization suggestion.",
            ));
        }
        let selected: HashSet<&str> = action_ids.iter().map(String::as_str).collect();
        let known: HashSet<&str> = self
            .items
            .iter()
            .map(|item| item.action_id.as_str())
            .collect();
        let shown: HashSet<&str> = self
            .plan
            .actions
            .iter()
            .map(|action| action.action_id.as_str())
            .collect();
        if selected.len() != action_ids.len()
            || known.len() != self.items.len()
            || shown.len() != self.plan.actions.len()
            || known != shown
            || !selected.is_subset(&known)
        {
            return Err(AppError::invalid_input(
                "The selected suggestions are invalid. Preview again.",
            ));
        }
        self.items
            .retain(|item| selected.contains(item.action_id.as_str()));
        self.plan
            .actions
            .retain(|action| selected.contains(action.action_id.as_str()));
        if self
            .items
            .iter()
            .all(|item| item.policy == ConflictPolicy::Skip)
        {
            return Err(AppError::invalid_input(
                "Select at least one suggestion that changes a file.",
            ));
        }
        self.plan.action_count = self.items.len() as u32;
        self.plan.conflict_count = self
            .plan
            .actions
            .iter()
            .filter(|action| action.conflict.is_some())
            .count() as u32;
        self.plan.total_bytes = self
            .items
            .iter()
            .filter(|item| item.policy != ConflictPolicy::Skip)
            .map(|item| item.size)
            .sum();
        self.plan.needs_replace_confirmation = self
            .items
            .iter()
            .any(|item| item.policy == ConflictPolicy::Replace);
        Ok(self)
    }

    pub fn save(&self, store: &Store) -> Result<(), AppError> {
        store.plan_insert(&PlanRecord {
            id: self.plan.plan_id.clone(),
            kind: self.plan.kind,
            created_at: self.plan.created_at.clone(),
            expires_at: self.plan.expires_at.clone(),
            status: "open".into(),
            payload: serde_json::to_string(self).map_err(|e| AppError::internal(e.to_string()))?,
        })?;
        Ok(())
    }

    /// The plan as a preview response: only the first
    /// [`PLAN_PREVIEW_ACTIONS`] actions (`actionCount` stays the total).
    pub fn into_preview(self) -> Plan {
        let mut p = self.plan;
        if p.actions.len() > PLAN_PREVIEW_ACTIONS {
            p.actions.truncate(PLAN_PREVIEW_ACTIONS);
            p.next_actions_cursor = Some(format!("o{PLAN_PREVIEW_ACTIONS}"));
        }
        p
    }

    /// Load an open, unexpired plan.
    pub fn load(store: &Store, plan_id: &str) -> Result<Self, AppError> {
        let gone = || AppError::not_found("This preview has expired. Preview the changes again.");
        let rec = store.plan_get(plan_id)?.ok_or_else(gone)?;
        if rec.status != "open" {
            return Err(AppError::invalid_input(
                "These changes were already applied.",
            ));
        }
        let expired = time::parse(&rec.expires_at).is_none_or(|t| t < SystemTime::now());
        if expired {
            return Err(gone());
        }
        serde_json::from_str(&rec.payload).map_err(|e| AppError::internal(e.to_string()))
    }
}

pub const ALL_KINDS: [FileKind; 7] = [
    FileKind::Document,
    FileKind::Image,
    FileKind::Video,
    FileKind::Audio,
    FileKind::Archive,
    FileKind::Code,
    FileKind::Other,
];

/// Folder name each kind is sorted into.
pub fn category_folder(kind: FileKind) -> &'static str {
    match kind {
        FileKind::Document => "Documents",
        FileKind::Image => "Images",
        FileKind::Video => "Videos",
        FileKind::Audio => "Audio",
        FileKind::Archive => "Archives",
        FileKind::Code => "Code",
        FileKind::Other => "Other",
    }
}

pub(crate) fn key(p: &Path) -> String {
    fp_core::text::name_key(&p.to_string_lossy())
}

fn exists(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok()
}

/// A completed, still-granted scan and its folder's canonical root.
pub(crate) fn completed_scan(
    store: &Store,
    scan_id: &str,
) -> Result<(ScanRecord, PathBuf), AppError> {
    let scan = store
        .scan_get(scan_id)?
        .filter(|s| s.status == "completed")
        .ok_or_else(|| {
            AppError::not_found("That scan is no longer available. Scan the folder again.")
        })?;
    let root = std::fs::canonicalize(&scan.folder.path).map_err(|_| {
        AppError::new(
            ErrorCode::PathNotFound,
            format!(
                "“{}” isn't available. Reconnect the drive or grant the folder again.",
                scan.folder.display_name
            ),
        )
    })?;
    Ok((scan, root))
}

/// A granted folder's canonical path, for use as a destination.
pub(crate) fn dest_folder(store: &Store, id: &str) -> Result<PathBuf, AppError> {
    let f = store.folder_get(id)?.ok_or_else(|| {
        AppError::new(
            ErrorCode::PathNotAllowed,
            "Choose a destination folder you've given FilePorter access to.",
        )
    })?;
    std::fs::canonicalize(&f.path).map_err(|_| {
        AppError::new(
            ErrorCode::DestUnavailable,
            "The destination folder isn't available. Reconnect the drive or pick another folder.",
        )
    })
}

/// Builds a plan's actions, resolving name clashes with existing files and
/// with other files in the same plan.
pub(crate) struct Builder {
    policy: ConflictPolicy,
    taken: HashSet<String>,
    /// Next "(n)" to try per destination name. Without it the 6,000th
    /// `index.js` moved into one folder retried names 2..6000 (each a disk
    /// check): an 84 s preview on a real Downloads folder.
    next_n: HashMap<String, u32>,
    actions: Vec<PlannedAction>,
    items: Vec<PlanItem>,
    conflicts: u32,
    total: u64,
    needs_replace: bool,
}

impl Builder {
    pub fn new(policy: ConflictPolicy) -> Self {
        Self {
            policy,
            taken: HashSet::new(),
            next_n: HashMap::new(),
            actions: vec![],
            items: vec![],
            conflicts: 0,
            total: 0,
            needs_replace: false,
        }
    }

    /// Add one change for `f` (at `src`). `dst` is required except for Trash.
    pub fn add(&mut self, f: &FileRecord, action: ActionKind, src: PathBuf, dst: Option<PathBuf>) {
        let mut conflict = None;
        let mut dst = dst;
        if let Some(d) = dst.as_mut() {
            let clash = exists(d) || self.taken.contains(&key(d));
            // Renaming to a name that differs only in case is the same file
            // on case-insensitive disks: not a clash.
            let same_file = key(d) == key(&src);
            if clash && !same_file {
                self.conflicts += 1;
                let effective = match self.policy {
                    // Two files in this plan can't replace each other.
                    ConflictPolicy::Replace
                        if self.taken.contains(&key(d))
                            || std::fs::metadata(&*d).is_ok_and(|m| m.is_dir()) =>
                    {
                        ConflictPolicy::KeepBoth
                    }
                    p => p,
                };
                match effective {
                    ConflictPolicy::KeepBoth => {
                        let taken = &self.taken;
                        let name_key = key(d);
                        let start = self.next_n.get(&name_key).copied().unwrap_or(2);
                        let (free, n) =
                            fp_fs::ops::unique_name_from(d, start, &|c| taken.contains(&key(c)));
                        self.next_n.insert(name_key, n + 1);
                        *d = free;
                        conflict = Some(PlannedConflict {
                            policy: ConflictPolicy::KeepBoth,
                            resolved_name: d.file_name().map(|n| n.to_string_lossy().into_owned()),
                        });
                    }
                    ConflictPolicy::Skip => {
                        conflict = Some(PlannedConflict {
                            policy: ConflictPolicy::Skip,
                            resolved_name: None,
                        })
                    }
                    ConflictPolicy::Replace => {
                        self.needs_replace = true;
                        conflict = Some(PlannedConflict {
                            policy: ConflictPolicy::Replace,
                            resolved_name: None,
                        });
                    }
                }
            }
        }
        let policy = conflict
            .as_ref()
            .map(|c| c.policy)
            .unwrap_or(ConflictPolicy::KeepBoth);
        if policy != ConflictPolicy::Skip {
            if let Some(d) = &dst {
                self.taken.insert(key(d));
            }
            self.total += f.item.size_bytes;
        }
        let action_id = format!("a{}", self.items.len() + 1);
        self.actions.push(PlannedAction {
            action_id: action_id.clone(),
            action,
            file_id: f.item.id.clone(),
            name: f.item.name.clone(),
            from: src.to_string_lossy().into_owned(),
            to: dst.as_ref().map(|d| d.to_string_lossy().into_owned()),
            size_bytes: f.item.size_bytes,
            conflict,
        });
        self.items.push(PlanItem {
            action_id,
            file_id: f.item.id.clone(),
            action,
            src,
            dst,
            policy,
            size: f.item.size_bytes,
            mtime: f.item.modified_at.clone(),
        });
    }

    /// Store and return the plan.
    #[allow(clippy::too_many_arguments)]
    pub fn finish(
        self,
        store: &Store,
        kind: PlanKind,
        title: String,
        verb: &str,
        folder_ids: Vec<String>,
        scan_id: &str,
        root: PathBuf,
        keepers: Vec<(PathBuf, u64)>,
    ) -> Result<StoredPlan, AppError> {
        let now = SystemTime::now();
        let plan = Plan {
            plan_id: ids::new_id(ids::PLAN),
            kind,
            title,
            action_count: self.actions.len() as u32,
            actions: self.actions,
            next_actions_cursor: None,
            conflict_count: self.conflicts,
            total_bytes: self.total,
            needs_replace_confirmation: self.needs_replace,
            created_at: time::to_rfc3339(now),
            expires_at: time::to_rfc3339(now + PLAN_TTL),
        };
        let stored = StoredPlan {
            plan,
            items: self.items,
            folder_ids,
            scan_id: Some(scan_id.to_string()),
            scan_root: Some(root),
            verb: verb.to_string(),
            keepers,
        };
        stored.save(store)?;
        Ok(stored)
    }
}

/// Plan moving every scanned file into a category folder.
pub fn categorize(store: &Store, req: &CategorizePreviewRequest) -> Result<StoredPlan, AppError> {
    let (scan, root) = completed_scan(store, &req.scan_id)?;
    let mut folder_ids = vec![scan.folder.id.clone()];
    let dest_root = match &req.dest_folder_id {
        Some(id) if *id != scan.folder.id => {
            folder_ids.push(id.clone());
            dest_folder(store, id)?
        }
        _ => root.clone(),
    };
    let mut b = Builder::new(req.conflict_policy.unwrap_or(ConflictPolicy::KeepBoth));
    for f in store.files_iter(&req.scan_id) {
        let f = f?;
        let kind = f.item.file_kind;
        if f.item.is_symlink || req.kinds.as_ref().is_some_and(|k| !k.contains(&kind)) {
            continue;
        }
        let src = fp_fs::scan::rel_to_path(&root, &f.rel_path);
        let folder = dest_root.join(category_folder(kind));
        // Already sorted.
        if src.parent().is_some_and(|p| key(p) == key(&folder)) {
            continue;
        }
        let dst = folder.join(&f.item.name);
        b.add(&f, ActionKind::Move, src, Some(dst));
    }
    let title = format!("Organize {} by type", scan.folder.display_name);
    b.finish(
        store,
        PlanKind::Categorize,
        title,
        "moved into category folders",
        folder_ids,
        &req.scan_id,
        root,
        vec![],
    )
}

/// A page of an open plan's actions, for previews too big to send at once.
pub fn actions_page(
    store: &Store,
    req: &PlanActionsRequest,
) -> Result<Page<PlannedAction>, AppError> {
    let offset = fp_store::files::parse_cursor(req.page.cursor.as_deref())? as usize;
    let limit = req.page.limit.unwrap_or(100).clamp(1, 500) as usize;
    let sp = StoredPlan::load(store, &req.plan_id)?;
    let total = sp.plan.actions.len();
    let items = sp
        .plan
        .actions
        .into_iter()
        .skip(offset)
        .take(limit)
        .collect();
    let next_cursor = (offset + limit < total).then(|| format!("o{}", offset + limit));
    Ok(Page { items, next_cursor })
}
