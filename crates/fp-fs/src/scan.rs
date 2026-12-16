//! Selected-folder scanner.
//!
//! - Never follows symlinks (they are recorded with `is_symlink`), so link
//!   loops can't hang a scan and links can't lead outside the folder.
//! - Doesn't descend into macOS packages (`.app`, `.photoslibrary`, …).
//! - Reads metadata only: placeholders are flagged, never opened.
//! - Unreadable entries are counted in `skipped` instead of failing the scan.
//! - Cancellation is checked between entries.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use fp_core::dto::FileKind;
use walkdir::WalkDir;

use crate::categorize::kind_for_extension;
use crate::platform;

#[derive(Debug, Clone)]
pub struct ScanOptions {
    pub include_hidden: bool,
    /// Directory depth limit below the root (guards against pathological trees).
    pub max_depth: usize,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            include_hidden: false,
            max_depth: 64,
        }
    }
}

/// One file found by the scanner.
#[derive(Debug, Clone, PartialEq)]
pub struct ScannedFile {
    /// Path relative to the scan root, with `/` separators.
    pub rel_path: String,
    /// Name shown to the user (for iCloud stubs, the real file's name).
    pub name: String,
    pub extension: Option<String>,
    pub size_bytes: u64,
    pub created: Option<SystemTime>,
    pub modified: Option<SystemTime>,
    pub kind: FileKind,
    pub is_hidden: bool,
    pub is_symlink: bool,
    pub is_placeholder: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanStats {
    pub files: u32,
    pub folders: u32,
    pub bytes: u64,
    /// Entries skipped because they couldn't be read or have non-UTF-8 names.
    pub skipped: u32,
}

#[derive(Debug, thiserror::Error)]
pub enum ScanError {
    #[error("scan cancelled")]
    Cancelled,
    #[error("can't read the folder: {0}")]
    Root(#[from] std::io::Error),
}

/// Walk `root`, calling `on_file` for each file and `on_progress` after each
/// entry (throttle in the caller). Returns final stats.
pub fn scan(
    root: &Path,
    opts: &ScanOptions,
    is_cancelled: &dyn Fn() -> bool,
    on_file: &mut dyn FnMut(ScannedFile),
    on_progress: &mut dyn FnMut(&ScanStats),
) -> Result<ScanStats, ScanError> {
    // Fail fast (permission denied / missing) before reporting any progress.
    std::fs::read_dir(root)?;

    let mut stats = ScanStats::default();
    let include_hidden = opts.include_hidden;
    let walker = WalkDir::new(root)
        .follow_links(false)
        .max_depth(opts.max_depth)
        .into_iter()
        .filter_entry(move |e| {
            if e.depth() == 0 {
                return true;
            }
            let name = e.file_name().to_string_lossy();
            if e.file_type().is_dir() && platform::is_package_dir(&name) {
                return false;
            }
            if include_hidden || platform::icloud_stub_name(&name).is_some() {
                return true;
            }
            if name.starts_with('.') {
                return false;
            }
            // Folders are checked here so a hidden one is skipped whole. Files
            // are checked below with the metadata read for them anyway, so
            // each file costs one lstat, not two.
            !e.file_type().is_dir() || !is_hidden(&name, e.metadata().ok().as_ref())
        });

    for entry in walker {
        if is_cancelled() {
            return Err(ScanError::Cancelled);
        }
        let entry = match entry {
            Ok(e) => e,
            Err(err) => {
                tracing::debug!(error = %err.io_error().map(|e| e.kind().to_string()).unwrap_or_default(), "skipped unreadable entry");
                stats.skipped += 1;
                on_progress(&stats);
                continue;
            }
        };
        if entry.depth() == 0 {
            continue;
        }
        let ft = entry.file_type();
        if ft.is_dir() {
            stats.folders += 1;
            on_progress(&stats);
            continue;
        }
        // walkdir doesn't follow links, so this is the entry itself (lstat).
        let Ok(meta) = entry.metadata() else {
            stats.skipped += 1;
            on_progress(&stats);
            continue;
        };
        let name = entry.file_name().to_string_lossy();
        if !include_hidden
            && platform::icloud_stub_name(&name).is_none()
            && is_hidden(&name, Some(&meta))
        {
            continue;
        }
        match file_from_entry(root, entry.path(), ft.is_symlink(), &meta) {
            Some(file) => {
                stats.files += 1;
                stats.bytes += file.size_bytes;
                on_file(file);
            }
            None => stats.skipped += 1,
        }
        on_progress(&stats);
    }
    Ok(stats)
}

fn is_hidden(name: &str, meta: Option<&std::fs::Metadata>) -> bool {
    name.starts_with('.') || meta.is_some_and(|m| platform::attributes(m).hidden)
}

fn file_from_entry(
    root: &Path,
    path: &Path,
    is_symlink: bool,
    meta: &std::fs::Metadata,
) -> Option<ScannedFile> {
    let rel = path.strip_prefix(root).ok()?;
    let rel_path = rel_to_string(rel)?;
    let raw_name = path.file_name()?.to_str()?;
    let attrs = platform::attributes(meta);

    let (name, stub) = match platform::icloud_stub_name(raw_name) {
        Some(real) => (real.to_string(), true),
        None => (raw_name.to_string(), false),
    };
    let extension = Path::new(&name)
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| !e.is_empty())
        .map(|e| e.to_ascii_lowercase());

    Some(ScannedFile {
        rel_path,
        kind: kind_for_extension(extension.as_deref()),
        extension,
        // An iCloud stub's own size is a few hundred bytes of plist; the real
        // size is unknown without reading it, so report 0.
        size_bytes: if stub { 0 } else { meta.len() },
        created: meta.created().ok(),
        modified: meta.modified().ok(),
        is_hidden: !stub && is_hidden(&name, Some(meta)),
        is_symlink,
        is_placeholder: stub || attrs.placeholder,
        name,
    })
}

/// Relative path with `/` separators; `None` for non-UTF-8 names (skipped and
/// counted, since they can't be stored or displayed reliably).
fn rel_to_string(rel: &Path) -> Option<String> {
    let mut parts = Vec::new();
    for c in rel.components() {
        parts.push(c.as_os_str().to_str()?);
    }
    Some(parts.join("/"))
}

/// Rebuild an OS path from a root and a stored `/`-separated relative path.
pub fn rel_to_path(root: &Path, rel: &str) -> PathBuf {
    rel.split('/')
        .fold(root.to_path_buf(), |p, part| p.join(part))
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::fs;

    use super::*;

    fn run(root: &Path, opts: &ScanOptions) -> (Vec<ScannedFile>, ScanStats) {
        let mut files = Vec::new();
        let stats = scan(root, opts, &|| false, &mut |f| files.push(f), &mut |_| {}).unwrap();
        files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
        (files, stats)
    }

    fn tree() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        fs::create_dir_all(r.join("Work/2026")).unwrap();
        fs::write(r.join("Work/2026/Q3 Board Deck.PPTX"), vec![0u8; 1000]).unwrap();
        fs::write(r.join("IMG_4021.heic"), vec![0u8; 300]).unwrap();
        fs::write(r.join("Résumé.pdf"), b"pdf").unwrap();
        fs::write(r.join("README"), b"no extension").unwrap();
        fs::write(r.join(".DS_Store"), b"junk").unwrap();
        fs::create_dir(r.join(".git")).unwrap();
        fs::write(r.join(".git/config"), b"x").unwrap();
        fs::create_dir_all(r.join("Tool.app/Contents")).unwrap();
        fs::write(r.join("Tool.app/Contents/Info.plist"), b"x").unwrap();
        fs::write(r.join(".Report.pdf.icloud"), b"plist").unwrap();
        d
    }

    #[test]
    fn scans_metadata_and_categories() {
        let d = tree();
        let (files, stats) = run(d.path(), &ScanOptions::default());
        let names: Vec<_> = files.iter().map(|f| f.rel_path.as_str()).collect();
        assert_eq!(
            names,
            vec![
                ".Report.pdf.icloud",
                "IMG_4021.heic",
                "README",
                "Résumé.pdf",
                "Work/2026/Q3 Board Deck.PPTX"
            ]
        );
        assert_eq!(stats.files, 5);
        assert_eq!(
            stats.folders, 2,
            "Work and Work/2026; hidden .git and package Tool.app not entered"
        );
        assert_eq!(stats.bytes, 300 + 3 + 12 + 1000);

        let deck = files
            .iter()
            .find(|f| f.name == "Q3 Board Deck.PPTX")
            .unwrap();
        assert_eq!(deck.extension.as_deref(), Some("pptx"));
        assert_eq!(deck.kind, FileKind::Document);
        assert_eq!(deck.size_bytes, 1000);
        assert!(deck.modified.is_some());

        let readme = files.iter().find(|f| f.name == "README").unwrap();
        assert_eq!(readme.extension, None);
        assert_eq!(readme.kind, FileKind::Other);
    }

    #[test]
    fn icloud_stub_is_a_placeholder_with_real_name() {
        let d = tree();
        let (files, _) = run(d.path(), &ScanOptions::default());
        let stub = files
            .iter()
            .find(|f| f.rel_path == ".Report.pdf.icloud")
            .unwrap();
        assert_eq!(stub.name, "Report.pdf");
        assert_eq!(stub.kind, FileKind::Document);
        assert!(stub.is_placeholder);
        assert!(!stub.is_hidden);
        assert_eq!(stub.size_bytes, 0);
    }

    #[test]
    fn include_hidden_adds_dotfiles_but_not_packages() {
        let d = tree();
        let (files, _) = run(
            d.path(),
            &ScanOptions {
                include_hidden: true,
                ..Default::default()
            },
        );
        let names: Vec<_> = files.iter().map(|f| f.rel_path.as_str()).collect();
        assert!(names.contains(&".DS_Store"));
        assert!(names.contains(&".git/config"));
        assert!(!names.iter().any(|n| n.starts_with("Tool.app")));
        assert!(
            files
                .iter()
                .find(|f| f.rel_path == ".DS_Store")
                .unwrap()
                .is_hidden
        );
    }

    #[test]
    fn cancellation_stops_the_walk() {
        let d = tree();
        let seen = Cell::new(0);
        let res = scan(
            d.path(),
            &ScanOptions::default(),
            &|| seen.get() >= 2,
            &mut |_| {},
            &mut |_| seen.set(seen.get() + 1),
        );
        assert!(matches!(res, Err(ScanError::Cancelled)));
    }

    #[test]
    fn missing_root_fails_fast() {
        let d = tempfile::tempdir().unwrap();
        let res = scan(
            &d.path().join("nope"),
            &ScanOptions::default(),
            &|| false,
            &mut |_| {},
            &mut |_| {},
        );
        match res {
            Err(ScanError::Root(e)) => assert_eq!(e.kind(), std::io::ErrorKind::NotFound),
            other => panic!("expected root error, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_recorded_not_followed_and_loops_terminate() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        fs::create_dir(r.join("a")).unwrap();
        fs::write(r.join("a/file.txt"), b"x").unwrap();
        std::os::unix::fs::symlink(r, r.join("a/loop")).unwrap();
        std::os::unix::fs::symlink(r.join("a/file.txt"), r.join("link.txt")).unwrap();
        let (files, stats) = run(r, &ScanOptions::default());
        let names: Vec<_> = files
            .iter()
            .map(|f| (f.rel_path.as_str(), f.is_symlink))
            .collect();
        assert_eq!(
            names,
            vec![("a/file.txt", false), ("a/loop", true), ("link.txt", true)]
        );
        assert_eq!(stats.folders, 1);
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_subfolder_is_skipped_not_fatal() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        fs::create_dir(r.join("locked")).unwrap();
        fs::write(r.join("locked/secret.txt"), b"x").unwrap();
        fs::write(r.join("ok.txt"), b"x").unwrap();
        fs::set_permissions(r.join("locked"), fs::Permissions::from_mode(0o000)).unwrap();
        let (files, stats) = run(r, &ScanOptions::default());
        fs::set_permissions(r.join("locked"), fs::Permissions::from_mode(0o755)).unwrap();
        if stats.skipped == 0 {
            return; // running as root: permissions aren't enforced
        }
        assert_eq!(files.len(), 1);
        assert_eq!(stats.skipped, 1);
    }

    #[test]
    fn rel_paths_round_trip() {
        let root = Path::new("/r");
        assert_eq!(
            rel_to_path(root, "Work/2026/a.txt"),
            Path::new("/r/Work/2026/a.txt")
        );
    }
}
