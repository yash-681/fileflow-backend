//! Filesystem layer for FilePorter: path guard, scanner, metadata,
//! categoriser, no-clobber file operations, trash and platform adapters.
//!
//! No Tauri and no database here: callers pass callbacks for progress,
//! results and cancellation, so everything is testable against a temp dir.

pub mod categorize;
pub mod guard;
pub mod hash;
pub mod ops;
pub mod platform;
pub mod reveal;
pub mod scan;
pub mod thumbnail;

pub use categorize::kind_for_extension;
pub use guard::{GuardError, PathGuard};
pub use scan::{scan, ScanError, ScanOptions, ScanStats, ScannedFile};
pub mod trash;
