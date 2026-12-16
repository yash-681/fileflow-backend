//! Folder rules: validation, matching against a scan, and plans.

use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use fp_core::dto::{
    ActionKind, ConflictPolicy, PlanKind, Rule, RuleAction, RuleCondition, RulePreviewRequest,
};
use fp_core::{time, AppError, ErrorCode};
use fp_store::files::FileRecord;
use fp_store::Store;

use crate::plan::{completed_scan, dest_folder, key, Builder, StoredPlan};

fn bad(field: &str, msg: &str) -> AppError {
    AppError::invalid_input(msg).with_details(serde_json::json!({ "field": field }))
}

/// A folder or file name segment a rule may create.
fn safe_segment(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty()
        && t != "."
        && t != ".."
        && t.len() <= 255
        && !t.chars().any(|c| {
            matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control()
        })
}

/// Check a rule before saving or previewing; returns it tidied (trimmed
/// name, values and extensions).
pub fn validate(store: &Store, rule: &Rule) -> Result<Rule, AppError> {
    let mut r = rule.clone();
    r.name = r.name.trim().to_string();
    if r.name.is_empty() || r.name.chars().count() > 100 {
        return Err(bad("name", "Give the rule a name (up to 100 characters)."));
    }
    if r.conditions.is_empty() {
        return Err(bad("conditions", "A rule needs at least one condition."));
    }
    for c in &mut r.conditions {
        let values = match c {
            RuleCondition::NameContains { values } | RuleCondition::NameStartsWith { values } => {
                Some(values)
            }
            RuleCondition::Extension { values } => {
                for v in values.iter_mut() {
                    *v = v.trim().trim_start_matches('.').to_lowercase();
                }
                Some(values)
            }
            RuleCondition::OlderThan { days } if *days == 0 => {
                return Err(bad("conditions", "“Older than” needs at least 1 day."))
            }
            RuleCondition::LargerThan { bytes } if *bytes == 0 => {
                return Err(bad("conditions", "“Larger than” needs a size above 0."))
            }
            RuleCondition::Kind { values } if values.is_empty() => {
                return Err(bad("conditions", "Pick at least one file type."))
            }
            _ => None,
        };
        if let Some(values) = values {
            for v in values.iter_mut() {
                *v = v.trim().to_string();
            }
            values.retain(|v| !v.is_empty());
            if values.is_empty() {
                return Err(bad(
                    "conditions",
                    "Each condition needs at least one value.",
                ));
            }
        }
    }
    match &r.action {
        RuleAction::Move {
            dest_folder_id,
            destination,
        }
        | RuleAction::Copy {
            dest_folder_id,
            destination,
        } => {
            store.folder_get(dest_folder_id)?.ok_or_else(|| {
                AppError::new(
                    ErrorCode::PathNotAllowed,
                    "Choose a destination folder you've given FilePorter access to.",
                )
                .with_details(serde_json::json!({ "field": "action" }))
            })?;
            if !destination.iter().all(|s| safe_segment(s)) {
                return Err(bad(
                    "action",
                    "Folder names can't be empty or contain / \\ : * ? \" < > |.",
                ));
            }
        }
        RuleAction::Rename { pattern } => {
            if !safe_segment(pattern) {
                return Err(bad(
                    "action",
                    "The new name can't be empty or contain / \\ : * ? \" < > |.",
                ));
            }
            if !["{name}", "{n}", "{date}"]
                .iter()
                .any(|p| pattern.contains(p))
            {
                return Err(bad(
                    "action",
                    "Include {name}, {n} or {date} in the pattern so files get different names.",
                ));
            }
        }
    }
    Ok(r)
}

fn lower(s: &str) -> String {
    fp_core::text::name_key(s)
}

/// Does `f` match every condition?
pub fn matches(rule: &Rule, f: &FileRecord, now: SystemTime) -> bool {
    let name = lower(&f.item.name);
    rule.conditions.iter().all(|c| match c {
        RuleCondition::NameContains { values } => values.iter().any(|v| name.contains(&lower(v))),
        RuleCondition::NameStartsWith { values } => {
            values.iter().any(|v| name.starts_with(&lower(v)))
        }
        RuleCondition::Extension { values } => {
            let ext = f
                .item
                .extension
                .as_deref()
                .map(str::to_lowercase)
                .unwrap_or_default();
            values.contains(&ext)
        }
        RuleCondition::OlderThan { days } => f
            .item
            .modified_at
            .as_deref()
            .and_then(time::parse)
            .is_some_and(|m| m + Duration::from_secs(u64::from(*days) * 86_400) < now),
        RuleCondition::LargerThan { bytes } => f.item.size_bytes > *bytes,
        RuleCondition::Kind { values } => values.contains(&f.item.file_kind),
    })
}

/// New name from a rename pattern: `{name}` (without extension), `{ext}`,
/// `{date}` (modified, YYYY-MM-DD) and `{n}` (1, 2, …). The extension is
/// kept when the pattern doesn't place `{ext}` itself.
pub fn render_name(pattern: &str, f: &FileRecord, n: u32) -> String {
    // Keep the extension as written ("TXT" stays "TXT").
    let known = f.item.extension.clone().unwrap_or_default();
    let (stem, ext) = match f.item.name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() && !known.is_empty() && e.eq_ignore_ascii_case(&known) => {
            (s.to_string(), e.to_string())
        }
        _ => (f.item.name.clone(), String::new()),
    };
    let date = f
        .item
        .modified_at
        .as_deref()
        .map(|d| d[..d.len().min(10)].to_string())
        .unwrap_or_else(|| "undated".into());
    let mut out = pattern
        .replace("{name}", &stem)
        .replace("{ext}", &ext)
        .replace("{date}", &date)
        .replace("{n}", &n.to_string());
    if !pattern.contains("{ext}") && !ext.is_empty() {
        out = format!("{out}.{ext}");
    }
    out.trim().to_string()
}

pub fn preview(store: &Store, req: &RulePreviewRequest) -> Result<StoredPlan, AppError> {
    let rule = store
        .rule_get(&req.rule_id)?
        .ok_or_else(|| AppError::not_found("That rule no longer exists."))?;
    let rule = validate(store, &rule)?;
    let (scan, root) = completed_scan(store, &req.scan_id)?;
    let mut folder_ids = vec![scan.folder.id.clone()];
    let (kind, dest, verb): (ActionKind, Option<PathBuf>, &str) = match &rule.action {
        RuleAction::Move {
            dest_folder_id,
            destination,
        }
        | RuleAction::Copy {
            dest_folder_id,
            destination,
        } => {
            folder_ids.push(dest_folder_id.clone());
            let base = dest_folder(store, dest_folder_id)?;
            let dir = destination.iter().fold(base, |p, s| p.join(s.trim()));
            if matches!(rule.action, RuleAction::Move { .. }) {
                (ActionKind::Move, Some(dir), "moved")
            } else {
                (ActionKind::Copy, Some(dir), "copied")
            }
        }
        RuleAction::Rename { .. } => (ActionKind::Rename, None, "renamed"),
    };
    let mut b = Builder::new(req.conflict_policy.unwrap_or(ConflictPolicy::KeepBoth));
    let now = SystemTime::now();
    let mut n = 0u32;
    for f in store.files_iter(&req.scan_id) {
        let f = f?;
        if f.item.is_symlink || !matches(&rule, &f, now) {
            continue;
        }
        let src = fp_fs::scan::rel_to_path(&root, &f.rel_path);
        let dst = match (&rule.action, &dest) {
            (RuleAction::Rename { pattern }, _) => {
                n += 1;
                let new = render_name(pattern, &f, n);
                if new == f.item.name || !safe_segment(&new) {
                    continue;
                }
                src.with_file_name(new)
            }
            (_, Some(dir)) => {
                // Already there.
                if src.parent().is_some_and(|p| key(p) == key(dir)) {
                    continue;
                }
                dir.join(&f.item.name)
            }
            _ => continue,
        };
        b.add(&f, kind, src, Some(dst));
    }
    b.finish(
        store,
        PlanKind::Rule,
        rule.name.clone(),
        verb,
        folder_ids,
        &req.scan_id,
        root,
        vec![],
    )
}
