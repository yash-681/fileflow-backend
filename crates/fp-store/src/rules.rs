//! Folder rules (conditions + action), stored as JSON.

use fp_core::dto::Rule;
use fp_core::{ids, time, AppError};
use rusqlite::{params, OptionalExtension, Row};

use crate::{Store, StoreResult};

fn rule_from_row(r: &Row<'_>) -> rusqlite::Result<Option<Rule>> {
    let (id, name, enabled, cond, action): (String, String, bool, String, String) =
        (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?);
    let (Ok(conditions), Ok(action)) = (serde_json::from_str(&cond), serde_json::from_str(&action))
    else {
        tracing::warn!(rule = %id, "skipping a rule that can't be read");
        return Ok(None);
    };
    Ok(Some(Rule {
        id: Some(id),
        name,
        enabled,
        conditions,
        action,
    }))
}

const COLS: &str = "id, name, enabled, conditions, action";

impl Store {
    /// Rules in the order they were created.
    pub fn rules_list(&self) -> StoreResult<Vec<Rule>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {COLS} FROM rules ORDER BY position, created_at, id"
        ))?;
        let rows = stmt
            .query_map([], rule_from_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows.into_iter().flatten().collect())
    }

    pub fn rule_get(&self, id: &str) -> StoreResult<Option<Rule>> {
        Ok(self
            .conn()
            .query_row(
                &format!("SELECT {COLS} FROM rules WHERE id = ?1"),
                params![id],
                rule_from_row,
            )
            .optional()?
            .flatten())
    }

    /// Create (no id) or update a rule. `Ok(Err)` if an update names an
    /// unknown rule.
    pub fn rule_save(&self, rule: &Rule) -> StoreResult<Result<Rule, AppError>> {
        let cond = serde_json::to_string(&rule.conditions).unwrap_or_else(|_| "[]".into());
        let action = serde_json::to_string(&rule.action).unwrap_or_else(|_| "{}".into());
        let now = time::now();
        let conn = self.conn();
        let id = match &rule.id {
            Some(id) => {
                let n = conn.execute(
                    "UPDATE rules SET name = ?2, enabled = ?3, conditions = ?4, action = ?5, updated_at = ?6 WHERE id = ?1",
                    params![id, rule.name, rule.enabled, cond, action, now],
                )?;
                if n == 0 {
                    return Ok(Err(AppError::not_found("That rule no longer exists.")));
                }
                id.clone()
            }
            None => {
                let id = ids::new_id(ids::RULE);
                conn.execute(
                    "INSERT INTO rules(id, name, enabled, position, conditions, action, created_at, updated_at)
                     VALUES (?1, ?2, ?3, (SELECT COALESCE(MAX(position), 0) + 1 FROM rules), ?4, ?5, ?6, ?6)",
                    params![id, rule.name, rule.enabled, cond, action, now],
                )?;
                id
            }
        };
        Ok(Ok(Rule {
            id: Some(id),
            ..rule.clone()
        }))
    }

    pub fn rule_delete(&self, id: &str) -> StoreResult<bool> {
        Ok(self
            .conn()
            .execute("DELETE FROM rules WHERE id = ?1", params![id])?
            == 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fp_core::dto::{RuleAction, RuleCondition};

    #[test]
    fn create_update_list_delete() {
        let s = Store::open_in_memory().unwrap();
        let r = Rule {
            id: None,
            name: "Screenshots".into(),
            enabled: true,
            conditions: vec![RuleCondition::NameStartsWith {
                values: vec!["Screenshot".into()],
            }],
            action: RuleAction::Rename {
                pattern: "{date} {name}".into(),
            },
        };
        let saved = s.rule_save(&r).unwrap().unwrap();
        let id = saved.id.clone().unwrap();
        let second = s
            .rule_save(&Rule {
                name: "B".into(),
                ..r.clone()
            })
            .unwrap()
            .unwrap();
        assert_eq!(s.rules_list().unwrap().len(), 2);
        s.rule_save(&Rule {
            enabled: false,
            ..saved.clone()
        })
        .unwrap()
        .unwrap();
        assert!(!s.rule_get(&id).unwrap().unwrap().enabled);
        assert_eq!(
            s.rules_list().unwrap()[0].id,
            saved.id,
            "kept in creation order"
        );
        assert!(s
            .rule_save(&Rule {
                id: Some("rule-x".into()),
                ..r
            })
            .unwrap()
            .is_err());
        assert!(s.rule_delete(second.id.as_deref().unwrap()).unwrap());
        assert!(!s.rule_delete("rule-x").unwrap());
        assert_eq!(s.rules_list().unwrap().len(), 1);
    }
}
