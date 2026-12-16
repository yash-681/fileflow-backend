//! File changes that never overwrite: a destination that exists is always
//! reported, never replaced. Callers decide what to do about it.

use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

/// Temp suffix for cross-volume copies before they're put in place.
pub const TMP_SUFFIX: &str = ".fporter-tmp";

/// "name (n).ext" for the first n ≥ `start` that doesn't exist and isn't in
/// `taken` (case-insensitive), next to `path`.
pub fn unique_name(path: &Path, start: u32, taken: &dyn Fn(&Path) -> bool) -> PathBuf {
    unique_name_from(path, start, taken).0
}

/// [`unique_name`], also returning the number used, so a caller naming many
/// files alike can start the next search after it instead of at 2 again.
pub fn unique_name_from(path: &Path, start: u32, taken: &dyn Fn(&Path) -> bool) -> (PathBuf, u32) {
    let stem = path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let ext = path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    let mut n = start;
    loop {
        let candidate = path.with_file_name(format!("{stem} ({n}){ext}"));
        if fs::symlink_metadata(&candidate).is_err() && !taken(&candidate) {
            return (candidate, n);
        }
        n += 1;
    }
}

fn is_cross_device(e: &io::Error) -> bool {
    // EXDEV on Unix, ERROR_NOT_SAME_DEVICE on Windows.
    matches!(e.raw_os_error(), Some(18) if cfg!(unix))
        || matches!(e.raw_os_error(), Some(17) if cfg!(windows))
}

/// Put `src` at `dst` without ever replacing an existing `dst`. Same volume:
/// a hard link then unlink (atomic no-clobber), or a checked rename where
/// links aren't supported. Different volume: copy to a temp file, fsync,
/// verify the size, put in place, then remove the source.
///
/// Returns `AlreadyExists` if `dst` exists.
pub fn move_file(src: &Path, dst: &Path) -> io::Result<()> {
    if fs::symlink_metadata(dst).is_ok() {
        return Err(io::Error::from(ErrorKind::AlreadyExists));
    }
    match fs::hard_link(src, dst) {
        Ok(()) => {
            if let Err(e) = fs::remove_file(src) {
                // Leave things as they were.
                let _ = fs::remove_file(dst);
                return Err(e);
            }
            Ok(())
        }
        Err(e) if e.kind() == ErrorKind::AlreadyExists => Err(e),
        Err(e) if is_cross_device(&e) => {
            copy_file(src, dst)?;
            fs::remove_file(src)
        }
        // Filesystems without hard links (FAT/exFAT, some network shares).
        Err(_) => {
            if fs::symlink_metadata(dst).is_ok() {
                return Err(io::Error::from(ErrorKind::AlreadyExists));
            }
            match fs::rename(src, dst) {
                Err(e) if is_cross_device(&e) => {
                    copy_file(src, dst)?;
                    fs::remove_file(src)
                }
                r => r,
            }
        }
    }
}

/// Copy `src` to `dst` (which must not exist) via a temp file, keeping the
/// modified time. The copy is fsynced and its size checked before it appears
/// under its real name.
pub fn copy_file(src: &Path, dst: &Path) -> io::Result<()> {
    if fs::symlink_metadata(dst).is_ok() {
        return Err(io::Error::from(ErrorKind::AlreadyExists));
    }
    let meta = fs::metadata(src)?;
    let mut tmp_name = dst.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(TMP_SUFFIX);
    let tmp = dst.with_file_name(tmp_name);
    let result = (|| {
        let mut out = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        let mut input = File::open(src)?;
        io::copy(&mut input, &mut out)?;
        if let Ok(m) = meta.modified() {
            let _ = out.set_modified(m);
        }
        out.sync_all()?;
        drop(out);
        if fs::metadata(&tmp)?.len() != meta.len() {
            return Err(io::Error::other("copy size mismatch"));
        }
        // No-clobber placement of the finished copy.
        match fs::hard_link(&tmp, dst) {
            Ok(()) => fs::remove_file(&tmp),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => Err(e),
            Err(_) if fs::symlink_metadata(dst).is_err() => fs::rename(&tmp, dst),
            Err(_) => Err(io::Error::from(ErrorKind::AlreadyExists)),
        }
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn move_never_overwrites_and_keeps_content_and_mtime() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a.txt"), d.path().join("b.txt"));
        fs::write(&a, b"A").unwrap();
        fs::write(&b, b"B").unwrap();
        assert_eq!(
            move_file(&a, &b).unwrap_err().kind(),
            ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(&b).unwrap(), b"B");
        assert!(a.exists());

        let mtime = fs::metadata(&a).unwrap().modified().unwrap();
        let c = d.path().join("sub-c.txt");
        move_file(&a, &c).unwrap();
        assert!(!a.exists());
        assert_eq!(fs::read(&c).unwrap(), b"A");
        assert_eq!(fs::metadata(&c).unwrap().modified().unwrap(), mtime);
    }

    #[test]
    fn copy_is_atomic_and_preserves_mtime() {
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("a.bin");
        fs::write(&a, vec![7u8; 100_000]).unwrap();
        let b = d.path().join("b.bin");
        copy_file(&a, &b).unwrap();
        assert_eq!(fs::read(&b).unwrap().len(), 100_000);
        assert_eq!(
            fs::metadata(&a).unwrap().modified().unwrap(),
            fs::metadata(&b).unwrap().modified().unwrap()
        );
        assert!(!d.path().join("b.bin.fporter-tmp").exists());
        assert_eq!(
            copy_file(&a, &b).unwrap_err().kind(),
            ErrorKind::AlreadyExists
        );
    }

    #[test]
    fn unique_names_skip_existing_and_taken() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("IMG.HEIC");
        fs::write(d.path().join("IMG (2).HEIC"), b"").unwrap();
        let taken = |c: &Path| c.ends_with("IMG (3).HEIC");
        assert_eq!(unique_name(&p, 2, &taken), d.path().join("IMG (4).HEIC"));
        assert_eq!(
            unique_name(&d.path().join("README"), 2, &|_| false),
            d.path().join("README (2)")
        );
    }
}
