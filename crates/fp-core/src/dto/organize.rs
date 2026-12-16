//! Categories, duplicates, rules, plans (preview), operations and history.

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use super::common::{PageRequest, Timestamp};
use super::files::{FileItem, FileKind};
use super::settings::DuplicateAction;

// ---------------------------------------------------------------- categories

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct CategorySummary {
    pub kind: FileKind,
    pub file_count: u32,
    #[ts(type = "number")]
    pub total_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ScanRef {
    pub scan_id: String,
}

/// `categorize_preview` request: plan moving every scanned file into a
/// category folder (e.g. `Documents/`) under `destFolderId` (default: the
/// scanned folder itself).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct CategorizePreviewRequest {
    pub scan_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub dest_folder_id: Option<String>,
    /// Limit to these kinds; all kinds when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub kinds: Option<Vec<FileKind>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub conflict_policy: Option<ConflictPolicy>,
}

// ---------------------------------------------------------------- duplicates

/// A set of files with identical content (same size and BLAKE3 hash).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct DuplicateGroup {
    pub group_id: String,
    /// BLAKE3 hex digest shared by every file in the group.
    pub content_hash: String,
    #[ts(type = "number")]
    pub size_bytes: u64,
    /// The suggested copy first, then by path. At most
    /// [`DUPLICATE_GROUP_FILES`] in `duplicates_list`; `fileCount` is the
    /// group's real size.
    pub files: Vec<FileItem>,
    /// Copies in the group (may be more than `files.len()`).
    pub file_count: u32,
    /// The copy suggested to keep (oldest by default). Always one per group,
    /// and always included in `files`.
    pub suggested_keep_id: String,
    /// Space freed by removing every copy except one.
    #[ts(type = "number")]
    pub recoverable_bytes: u64,
}

/// Files listed per group in `duplicates_list`.
pub const DUPLICATE_GROUP_FILES: usize = 50;

/// `duplicates_list` request: one page of groups, most space to free first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct DuplicatesListRequest {
    pub scan_id: String,
    #[serde(flatten)]
    pub page: PageRequest,
}

/// `duplicates_list` response: a page of groups plus totals for all of them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct DuplicatesPage {
    pub items: Vec<DuplicateGroup>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub next_cursor: Option<String>,
    pub group_count: u32,
    pub file_count: u32,
    #[ts(type = "number")]
    pub recoverable_bytes: u64,
}

/// `duplicates_preview` request. The backend refuses a plan that would remove
/// every copy in a group.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct DuplicatesPreviewRequest {
    pub scan_id: String,
    pub file_ids: Vec<String>,
    pub action: DuplicateAction,
}

// --------------------------------------------------------------------- rules

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", tag = "type")]
#[ts(export)]
pub enum RuleCondition {
    /// Name contains any of the values (case-insensitive).
    NameContains { values: Vec<String> },
    /// Name starts with any of the values (case-insensitive).
    NameStartsWith { values: Vec<String> },
    /// Extension is one of the values (without dot, case-insensitive).
    Extension { values: Vec<String> },
    /// Last modified more than `days` ago.
    OlderThan { days: u32 },
    /// Larger than `bytes`.
    LargerThan {
        #[ts(type = "number")]
        bytes: u64,
    },
    /// File kind is one of the values.
    Kind { values: Vec<FileKind> },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", tag = "type")]
#[ts(export)]
pub enum RuleAction {
    /// Move into `destination` (folder segments under `destFolderId`).
    Move {
        #[serde(rename = "destFolderId")]
        dest_folder_id: String,
        destination: Vec<String>,
    },
    /// Copy into `destination`.
    Copy {
        #[serde(rename = "destFolderId")]
        dest_folder_id: String,
        destination: Vec<String>,
    },
    /// Rename using a pattern: `{name}`, `{ext}`, `{date}` (YYYY-MM-DD of
    /// modified time), `{n}` (counter).
    Rename { pattern: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct Rule {
    /// Absent when creating a new rule via `rules_save`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub id: Option<String>,
    pub name: String,
    pub enabled: bool,
    /// All conditions must match.
    pub conditions: Vec<RuleCondition>,
    pub action: RuleAction,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct RulePreviewRequest {
    pub rule_id: String,
    pub scan_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub conflict_policy: Option<ConflictPolicy>,
}

// --------------------------------------------------------------------- plans

/// What to do when a destination already exists. `replace` moves the existing
/// file to Trash (so it can be undone) and needs `confirmReplace` on apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub enum ConflictPolicy {
    KeepBoth,
    Skip,
    Replace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub enum PlanKind {
    Categorize,
    Duplicates,
    Rule,
    Undo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub enum ActionKind {
    Move,
    Copy,
    Rename,
    Trash,
}

/// One concrete change in a plan, shown in the preview table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct PlannedAction {
    pub action_id: String,
    pub action: ActionKind,
    pub file_id: String,
    pub name: String,
    /// Absolute source path (display only).
    pub from: String,
    /// Absolute destination path (display only). Absent for `trash`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub to: Option<String>,
    #[ts(type = "number")]
    pub size_bytes: u64,
    /// Present when the destination already exists; says how it will be
    /// resolved and, for `keepBoth`, the new name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub conflict: Option<PlannedConflict>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct PlannedConflict {
    pub policy: ConflictPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub resolved_name: Option<String>,
}

/// A previewed set of changes. Nothing has been touched yet. Apply it with
/// `operation_apply({ planId })` before `expiresAt`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct Plan {
    pub plan_id: String,
    pub kind: PlanKind,
    pub title: String,
    /// The first [`PLAN_PREVIEW_ACTIONS`] actions; page through the rest with
    /// `plan_actions`. `actionCount` is the total.
    pub actions: Vec<PlannedAction>,
    /// Cursor for `plan_actions` when `actions` holds only the first part.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub next_actions_cursor: Option<String>,
    pub action_count: u32,
    pub conflict_count: u32,
    #[ts(type = "number")]
    pub total_bytes: u64,
    /// `true` if any action replaces an existing file.
    pub needs_replace_confirmation: bool,
    pub created_at: Timestamp,
    pub expires_at: Timestamp,
}

/// `operation_apply` request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ApplyRequest {
    pub plan_id: String,
    /// Must be `true` if the plan has `needsReplaceConfirmation`.
    #[serde(default)]
    pub confirm_replace: bool,
}

/// Apply only explicitly selected actions from a categorization plan.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ApplySelectedRequest {
    pub plan_id: String,
    pub action_ids: Vec<String>,
    #[serde(default)]
    pub confirm_replace: bool,
}

// ------------------------------------------------------- operations/history

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub enum OperationKind {
    Scan,
    Categorize,
    Duplicates,
    Rule,
    Undo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub enum OperationStatus {
    Running,
    Completed,
    Partial,
    Cancelled,
    Failed,
    Undone,
}

/// One row in History.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct OperationSummary {
    pub operation_id: String,
    pub kind: OperationKind,
    pub title: String,
    pub status: OperationStatus,
    pub item_count: u32,
    pub succeeded: u32,
    pub failed: u32,
    pub skipped: u32,
    pub started_at: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub finished_at: Option<Timestamp>,
    /// `true` if `operation_undo` is currently safe.
    pub undoable: bool,
    /// Why undo is unavailable, user-facing (absent when undoable).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub undo_unavailable_reason: Option<String>,
    /// One-line user-facing summary, e.g. "12 moved to Trash. 2 skipped.".
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub enum ItemOutcome {
    Pending,
    Done,
    Skipped,
    Failed,
    Undone,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct OperationItem {
    pub action: ActionKind,
    pub name: String,
    pub from: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub to: Option<String>,
    pub outcome: ItemOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub error: Option<crate::AppError>,
}

/// `operation_detail` response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct OperationDetail {
    pub summary: OperationSummary,
    /// One page of the operation's files (see `OperationDetailRequest`).
    pub items: Vec<OperationItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub next_cursor: Option<String>,
}

/// `operation_detail` request. Without a cursor, returns the summary and the
/// first page of items.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct OperationDetailRequest {
    pub id: String,
    #[serde(flatten)]
    pub page: PageRequest,
}

/// `plan_actions` request: a page of a plan's actions. Previews carry only
/// the first [`PLAN_PREVIEW_ACTIONS`]; `actionCount` is the total.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct PlanActionsRequest {
    pub plan_id: String,
    #[serde(flatten)]
    pub page: PageRequest,
}

/// Actions included in a preview's `Plan.actions`.
pub const PLAN_PREVIEW_ACTIONS: usize = 100;

/// `history_list` request.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct HistoryListRequest {
    #[serde(flatten)]
    pub page: PageRequest,
}
