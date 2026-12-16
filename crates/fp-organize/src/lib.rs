//! Organisation: plan → apply → undo, with a journal.
//!
//! - `plan`: turns a request (categorise, duplicates, rules) into a
//!   concrete list of changes, stored so apply runs exactly what was shown.
//! - `apply`: checks the plan is still accurate, then makes each change,
//!   journalling it first. Never overwrites: Replace sends the existing file
//!   to the Trash.
//! - `undo`: reverses an operation if every file is still where it was left.
//! - `history`: summaries for the History screen.
//! - `recover`: settles operations a crash interrupted.

pub mod apply;
pub mod duplicates;
pub mod history;
pub mod plan;
pub mod recover;
pub mod rules;
pub mod undo;

pub use plan::StoredPlan;
