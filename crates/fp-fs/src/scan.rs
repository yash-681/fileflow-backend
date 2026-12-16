//! Selected-folder scanner.
//!
//! - Never follows symlinks (they are recorded with `is_symlink`), so link
//!   loops can't hang a scan and links can't lead outside the folder.
//! - On macOS, doesn't descend into packages (`.app`, `.photoslibrary`, …).
//!   Elsewhere such names are ordinary folders.
//! - Reads metadata only: placeholders are flagged, never opened.
//! - Prunes cloud-only directories so traversal can't materialize their contents.
//! - Unreadable entries are counted in `skipped` instead of failing the scan.
//! - Cancellation is checked between entries.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use fp_core::dto::{FileKind, ProtectedFolderSkipReason, SkippedProtectedPath};
use walkdir::WalkDir;

use crate::categorize::Classifier;
use crate::platform;

#[derive(Debug, Clone)]
pub struct ScanOptions {
    pub include_hidden: bool,
    /// Directory depth limit below the root (guards against pathological trees).
    pub max_depth: usize,
    /// Extension → kind, with the user's category overrides.
    pub classifier: Classifier,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            include_hidden: false,
            max_depth: 64,
            classifier: Classifier::default(),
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
    /// Logical file length.
    pub size_bytes: u64,
    /// Filesystem-reported allocated bytes. APFS clone-shared extents aren't
    /// distinguished by this metadata and may be counted more than once.
    pub allocated_bytes: Option<u64>,
    /// Bytes not shared with clones or snapshots, where reported by APFS.
    pub private_bytes: Option<u64>,
    /// Identity shared by exact full clones on the same volume.
    pub clone_identity: Option<String>,
    /// Stable per-volume identity for files with multiple hard links.
    pub file_identity: Option<String>,
    /// Number of hard links to the physical file across its volume.
    pub hard_link_count: Option<u64>,
    pub created: Option<SystemTime>,
    pub modified: Option<SystemTime>,
    pub kind: FileKind,
    pub is_hidden: bool,
    pub is_symlink: bool,
    pub is_placeholder: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanStats {
    pub files: u32,
    pub folders: u32,
    pub bytes: u64,
    /// Entries skipped because they couldn't be read or have non-UTF-8 names.
    pub skipped: u32,
    /// Paths skipped because of permissions or because they became unavailable.
    pub skipped_protected: Vec<SkippedProtectedPath>,
    pub skipped_protected_count: u32,
}

const MAX_SKIPPED_PROTECTED_PATHS: usize = 50;

#[derive(Debug, thiserror::Error)]
pub enum ScanError {
    #[error("scan cancelled")]
    Cancelled,
    #[error("can't read the folder: {0}")]
    Root(#[from] std::io::Error),
}

/// macOS packages (`Safari.app`, `Photos Library.photoslibrary`) are opened
/// as one item there; on Windows and Linux a folder named `x.app` or
/// `Report.pages` is an ordinary folder and is scanned.
fn skips_as_package(dir_name: &str) -> bool {
    cfg!(target_os = "macos") && platform::is_package_dir(dir_name)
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
    let cloud_roots = platform_cloud_roots(root);
    scan_with_cloud_roots(root, opts, is_cancelled, on_file, on_progress, &cloud_roots)
}

fn scan_with_cloud_roots(
    root: &Path,
    opts: &ScanOptions,
    is_cancelled: &dyn Fn() -> bool,
    on_file: &mut dyn FnMut(ScannedFile),
    on_progress: &mut dyn FnMut(&ScanStats),
    cloud_roots: &[PathBuf],
) -> Result<ScanStats, ScanError> {
    // Fail fast (permission denied / missing) before reporting any progress.
    std::fs::read_dir(root)?;

    let mut stats = ScanStats::default();
    let cloud_roots: Vec<_> = cloud_roots
        .iter()
        .filter(|path| path.starts_with(root) && path.as_path() != root)
        .cloned()
        .collect();
    let include_hidden = opts.include_hidden;
    let skipped_cloud_paths = RefCell::new(Vec::new());
    let walker = WalkDir::new(root)
        .follow_links(false)
        .max_depth(opts.max_depth)
        .into_iter()
        .filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            let is_dir = e.file_type().is_dir();
            if is_dir && cloud_roots.iter().any(|path| e.path() == path.as_path()) {
                skipped_cloud_paths
                    .borrow_mut()
                    .push(e.path().to_path_buf());
                return false;
            }
            let name = e.file_name().to_string_lossy();
            if is_dir && skips_as_package(&name) {
                return false;
            }
            if is_dir {
                if !include_hidden && name.starts_with('.') {
                    return false;
                }
                let metadata = e.metadata().ok();
                if metadata
                    .as_ref()
                    .is_some_and(|meta| platform::attributes(meta).placeholder)
                {
                    skipped_cloud_paths
                        .borrow_mut()
                        .push(e.path().to_path_buf());
                    return false;
                }
                if !include_hidden
                    && platform::icloud_stub_name(&name).is_none()
                    && is_hidden(&name, metadata.as_ref())
                {
                    return false;
                }
                return true;
            }
            if include_hidden || platform::icloud_stub_name(&name).is_some() {
                return true;
            }
            if name.starts_with('.') {
                return false;
            }
            !is_hidden(&name, e.metadata().ok().as_ref())
        });

    for entry in walker {
        if is_cancelled() {
            return Err(ScanError::Cancelled);
        }
        let entry = match entry {
            Ok(e) => e,
            Err(err) => {
                if let (Some(path), Some(error)) = (err.path(), err.io_error()) {
                    record_protected_skip(root, path, error, &mut stats);
                }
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
        let meta = match entry.metadata() {
            Ok(meta) => meta,
            Err(error) => {
                if let Some(io_error) = error.io_error() {
                    record_protected_skip(root, entry.path(), io_error, &mut stats);
                }
                stats.skipped += 1;
                on_progress(&stats);
                continue;
            }
        };
        let name = entry.file_name().to_string_lossy();
        if !include_hidden
            && platform::icloud_stub_name(&name).is_none()
            && is_hidden(&name, Some(&meta))
        {
            continue;
        }
        match file_from_entry(root, entry.path(), ft.is_symlink(), &meta, &opts.classifier) {
            Some(file) => {
                stats.files += 1;
                stats.bytes += file.size_bytes;
                on_file(file);
            }
            None => stats.skipped += 1,
        }
        on_progress(&stats);
    }
    for path in skipped_cloud_paths.into_inner() {
        record_skipped_path(root, &path, ProtectedFolderSkipReason::Cloud, &mut stats);
    }
    Ok(stats)
}

#[cfg(target_os = "macos")]
fn platform_cloud_roots(root: &Path) -> Vec<PathBuf> {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return Vec::new();
    };
    cloud_roots_to_skip(root, &home)
}

#[cfg(not(target_os = "macos"))]
fn platform_cloud_roots(_root: &Path) -> Vec<PathBuf> {
    Vec::new()
}

#[cfg(any(target_os = "macos", test))]
fn cloud_roots_to_skip(root: &Path, home: &Path) -> Vec<PathBuf> {
    [
        home.join("Library/CloudStorage"),
        home.join("Library/Mobile Documents"),
    ]
    .into_iter()
    .filter(|path| path.starts_with(root) && path.as_path() != root)
    .collect()
}

fn record_protected_skip(root: &Path, path: &Path, error: &std::io::Error, stats: &mut ScanStats) {
    let Some(reason) = protected_skip_reason(error) else {
        return;
    };
    record_skipped_path(root, path, reason, stats);
}

fn record_skipped_path(
    root: &Path,
    path: &Path,
    reason: ProtectedFolderSkipReason,
    stats: &mut ScanStats,
) {
    let Ok(relative) = path.strip_prefix(root) else {
        return;
    };
    if relative.as_os_str().is_empty() {
        return;
    }

    stats.skipped_protected_count = stats.skipped_protected_count.saturating_add(1);
    if stats.skipped_protected.len() < MAX_SKIPPED_PROTECTED_PATHS {
        stats.skipped_protected.push(SkippedProtectedPath {
            path: relative.to_string_lossy().replace('\\', "/"),
            reason,
        });
    }
}

fn protected_skip_reason(error: &std::io::Error) -> Option<ProtectedFolderSkipReason> {
    match error.kind() {
        std::io::ErrorKind::PermissionDenied => {
            #[cfg(target_os = "macos")]
            if error.raw_os_error() == Some(libc::EPERM) {
                return Some(ProtectedFolderSkipReason::Tcc);
            }
            Some(ProtectedFolderSkipReason::Permission)
        }
        std::io::ErrorKind::NotFound => Some(ProtectedFolderSkipReason::Unavailable),
        _ => None,
    }
}

fn is_hidden(name: &str, meta: Option<&std::fs::Metadata>) -> bool {
    name.starts_with('.') || meta.is_some_and(|m| platform::attributes(m).hidden)
}

fn file_from_entry(
    root: &Path,
    path: &Path,
    is_symlink: bool,
    meta: &std::fs::Metadata,
    classifier: &Classifier,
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
    let (allocated_bytes, file_identity, hard_link_count) = allocation_info(meta)
        .map(|(bytes, identity, links)| (Some(bytes), identity, Some(links)))
        .unwrap_or((None, None, None));
    let allocation_details = platform::allocation_details(path, meta);

    Some(ScannedFile {
        rel_path,
        kind: classifier.kind(extension.as_deref()),
        extension,
        // An iCloud stub's own size is a few hundred bytes of plist; the real
        // size is unknown without reading it, so report 0.
        size_bytes: if stub { 0 } else { meta.len() },
        allocated_bytes,
        private_bytes: allocation_details.private_bytes,
        clone_identity: allocation_details.clone_identity,
        file_identity,
        hard_link_count,
        created: meta.created().ok(),
        modified: meta.modified().ok(),
        is_hidden: !stub && is_hidden(&name, Some(meta)),
        is_symlink,
        is_placeholder: stub || attrs.placeholder,
        name,
    })
}

#[cfg(unix)]
fn allocation_info(meta: &std::fs::Metadata) -> Option<(u64, Option<String>, u64)> {
    use std::os::unix::fs::MetadataExt;

    let links = meta.nlink();
    Some((
        meta.blocks().saturating_mul(512),
        (links > 1).then(|| format!("{}:{}", meta.dev(), meta.ino())),
        links,
    ))
}

#[cfg(not(unix))]
fn allocation_info(_meta: &std::fs::Metadata) -> Option<(u64, Option<String>, u64)> {
    None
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

    fn run_with_cloud_roots(
        root: &Path,
        opts: &ScanOptions,
        cloud_roots: &[PathBuf],
    ) -> (Vec<ScannedFile>, ScanStats) {
        let mut files = Vec::new();
        let stats = scan_with_cloud_roots(
            root,
            opts,
            &|| false,
            &mut |f| files.push(f),
            &mut |_| {},
            cloud_roots,
        )
        .unwrap();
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
        let (package, names): (Vec<_>, Vec<_>) = files
            .iter()
            .map(|f| f.rel_path.as_str())
            .partition(|n| n.starts_with("Tool.app/"));
        assert_eq!(package.is_empty(), cfg!(target_os = "macos"));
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
        assert_eq!(stats.files as usize, 5 + package.len());
        assert_eq!(
            stats.folders,
            if cfg!(target_os = "macos") { 2 } else { 4 },
            "Work and Work/2026; hidden .git not entered; package Tool.app only skipped on macOS"
        );
        assert_eq!(stats.bytes, 300 + 3 + 12 + 1000 + package.len() as u64);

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
    fn category_overrides_change_the_kind() {
        let d = tree();
        let mut m = fp_core::dto::CategoryExtensions::new();
        m.insert(FileKind::Archive, vec!["heic".into()]);
        let opts = ScanOptions {
            classifier: Classifier::new(&m),
            ..Default::default()
        };
        let (files, _) = run(d.path(), &opts);
        let img = files.iter().find(|f| f.name == "IMG_4021.heic").unwrap();
        assert_eq!(img.kind, FileKind::Archive);
        let deck = files.iter().find(|f| f.name.ends_with(".PPTX")).unwrap();
        assert_eq!(
            deck.kind,
            FileKind::Document,
            "others keep the built-in kind"
        );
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

    #[cfg(unix)]
    #[test]
    fn reports_allocated_bytes_and_shared_identity_for_hard_links() {
        let d = tempfile::tempdir().unwrap();
        let first = d.path().join("first.bin");
        let second = d.path().join("second.bin");
        fs::write(&first, vec![1u8; 1000]).unwrap();
        fs::hard_link(&first, &second).unwrap();

        let (files, stats) = run(d.path(), &ScanOptions::default());
        assert_eq!(files.len(), 2);
        assert_eq!(stats.bytes, 2000);
        assert!(files.iter().all(|f| f.allocated_bytes.is_some()));
        assert_eq!(files[0].file_identity, files[1].file_identity);
        assert_eq!(files[0].hard_link_count, Some(2));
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
        assert_eq!(
            names.iter().any(|n| n.starts_with("Tool.app")),
            !cfg!(target_os = "macos"),
            "packages are only opaque on macOS"
        );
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

    #[test]
    fn protected_skip_details_are_relative_and_bounded() {
        let root = Path::new("/scan");
        let mut stats = ScanStats::default();
        let denied = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");

        for i in 0..=MAX_SKIPPED_PROTECTED_PATHS {
            let path = root.join(format!("folder-{i}"));
            record_protected_skip(root, &path, &denied, &mut stats);
        }

        assert_eq!(
            stats.skipped_protected_count,
            (MAX_SKIPPED_PROTECTED_PATHS + 1) as u32
        );
        assert_eq!(stats.skipped_protected.len(), MAX_SKIPPED_PROTECTED_PATHS);
        assert_eq!(stats.skipped_protected[0].path, "folder-0");
        assert_eq!(
            stats.skipped_protected[0].reason,
            ProtectedFolderSkipReason::Permission
        );
    }

    #[test]
    fn cloud_provider_roots_are_skipped_but_other_home_files_are_scanned() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        let cloud_storage = home.join("Library/CloudStorage");
        let mobile_documents = home.join("Library/Mobile Documents");
        fs::create_dir_all(cloud_storage.join("Provider/online-only")).unwrap();
        fs::create_dir_all(mobile_documents.join("com~apple~CloudDocs")).unwrap();
        fs::write(
            cloud_storage.join("Provider/online-only/large.mov"),
            b"cloud",
        )
        .unwrap();
        fs::write(
            mobile_documents.join("com~apple~CloudDocs/notes.txt"),
            b"cloud",
        )
        .unwrap();
        fs::write(home.join("local.txt"), b"local").unwrap();
        let roots = vec![cloud_storage.clone(), mobile_documents.clone()];

        let opts = ScanOptions {
            include_hidden: true,
            ..Default::default()
        };
        let (files, stats) = run_with_cloud_roots(&home, &opts, &roots);

        assert_eq!(
            files
                .iter()
                .map(|file| file.rel_path.as_str())
                .collect::<Vec<_>>(),
            vec!["local.txt"]
        );
        assert_eq!(stats.skipped_protected_count, 2);
        let mut skipped: Vec<_> = stats
            .skipped_protected
            .iter()
            .map(|path| (path.path.as_str(), path.reason))
            .collect();
        skipped.sort_unstable_by_key(|(path, _)| *path);
        assert_eq!(
            skipped,
            vec![
                ("Library/CloudStorage", ProtectedFolderSkipReason::Cloud),
                ("Library/Mobile Documents", ProtectedFolderSkipReason::Cloud),
            ]
        );
    }

    #[test]
    fn explicitly_scanning_a_cloud_root_does_not_prune_that_root() {
        let d = tempfile::tempdir().unwrap();
        let cloud_root = d.path().join("Library/CloudStorage");
        fs::create_dir_all(cloud_root.join("Provider")).unwrap();
        fs::write(cloud_root.join("Provider/local-file.txt"), b"available").unwrap();

        let (files, stats) = run_with_cloud_roots(
            &cloud_root,
            &ScanOptions::default(),
            std::slice::from_ref(&cloud_root),
        );

        assert_eq!(files.len(), 1);
        assert_eq!(files[0].rel_path, "Provider/local-file.txt");
        assert_eq!(stats.skipped_protected_count, 0);
    }

    #[test]
    fn cloud_root_detection_only_prunes_descendants_of_the_scan_root() {
        let home = Path::new("/Users/person");
        assert_eq!(
            cloud_roots_to_skip(home, home),
            vec![
                home.join("Library/CloudStorage"),
                home.join("Library/Mobile Documents")
            ]
        );
        assert!(cloud_roots_to_skip(&home.join("Library/CloudStorage"), home).is_empty());
        assert!(cloud_roots_to_skip(&home.join("Documents"), home).is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_tcc_error_is_distinguished_from_file_permissions() {
        let tcc = std::io::Error::from_raw_os_error(libc::EPERM);
        let permission = std::io::Error::from_raw_os_error(libc::EACCES);

        assert_eq!(
            protected_skip_reason(&tcc),
            Some(ProtectedFolderSkipReason::Tcc)
        );
        assert_eq!(
            protected_skip_reason(&permission),
            Some(ProtectedFolderSkipReason::Permission)
        );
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
