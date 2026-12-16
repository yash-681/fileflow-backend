//! Moving files to the Trash / Recycle Bin.
//!
//! On macOS this calls `NSFileManager trashItemAtURL:resultingItemURL:` and
//! returns where the file landed, so undo can move it back. Elsewhere the
//! `trash` crate is used and the location isn't known (`None`): the user
//! restores from the Recycle Bin / Trash themselves.

use std::path::{Path, PathBuf};

/// Move `path` to the Trash. Returns the file's new location if known.
pub fn move_to_trash(path: &Path) -> Result<Option<PathBuf>, String> {
    imp::trash(path)
}

/// Same contract, but into a plain folder (tests, QA, `FILEPORTER_TRASH_DIR`).
/// Never overwrites: picks "name (n).ext" if the name is taken.
pub fn move_to_folder(dir: &Path, path: &Path) -> Result<Option<PathBuf>, String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let name = path.file_name().ok_or("no file name")?;
    let mut dest = dir.join(name);
    if std::fs::symlink_metadata(&dest).is_ok() {
        dest = crate::ops::unique_name(&dest, 1, &|_| false);
    }
    crate::ops::move_file(path, &dest).map_err(|e| e.to_string())?;
    Ok(Some(dest))
}

#[cfg(target_os = "macos")]
mod imp {
    use std::path::{Path, PathBuf};

    use objc2_foundation::{NSFileManager, NSString, NSURL};

    pub fn trash(path: &Path) -> Result<Option<PathBuf>, String> {
        let s = path.to_str().ok_or("path isn't valid UTF-8")?;
        let url = NSURL::fileURLWithPath(&NSString::from_str(s));
        let mut out = None;
        NSFileManager::defaultManager()
            .trashItemAtURL_resultingItemURL_error(&url, Some(&mut out))
            .map_err(|e| e.localizedDescription().to_string())?;
        Ok(out
            .and_then(|u| u.path())
            .map(|p| PathBuf::from(p.to_string())))
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use std::path::{Path, PathBuf};

    pub fn trash(path: &Path) -> Result<Option<PathBuf>, String> {
        trash::delete(path).map_err(|e| e.to_string())?;
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_trash_never_overwrites() {
        let d = tempfile::tempdir().unwrap();
        let bin = d.path().join("bin");
        for body in [b"one".as_slice(), b"two"] {
            let f = d.path().join("a.txt");
            std::fs::write(&f, body).unwrap();
            move_to_folder(&bin, &f).unwrap();
        }
        assert_eq!(std::fs::read(bin.join("a.txt")).unwrap(), b"one");
        assert_eq!(std::fs::read(bin.join("a (1).txt")).unwrap(), b"two");
    }

    /// Uses the real Trash; run by hand: `cargo test -p fp-fs -- --ignored`.
    #[test]
    #[ignore]
    #[cfg(target_os = "macos")]
    fn system_trash_reports_location() {
        let d = tempfile::tempdir().unwrap();
        let f = d
            .path()
            .join(format!("fileporter-trash-test-{}.txt", std::process::id()));
        std::fs::write(&f, b"x").unwrap();
        let at = move_to_trash(&f).unwrap().expect("location on macOS");
        assert!(at.exists() && !f.exists());
        std::fs::rename(&at, &f).unwrap(); // put it back
    }
}
