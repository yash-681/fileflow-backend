//! What the user picked to send: top-level items for display, and the flat
//! list of files with their paths inside the transfer.

use std::path::{Path, PathBuf};

use fp_core::dto::TransferItemSummary;
use fp_core::AppError;

use crate::paths::PART_SUFFIX;

#[derive(Debug, Clone)]
pub struct SelFile {
    pub abs: PathBuf,
    /// '/'-separated, starting with the top-level item's name.
    pub rel: String,
    pub size: u64,
}

#[derive(Debug, Clone)]
pub struct Selection {
    pub items: Vec<TransferItemSummary>,
    pub files: Vec<SelFile>,
    pub total_bytes: u64,
    /// What was picked (files and folders), so it can be rebuilt for Retry.
    pub roots: Vec<PathBuf>,
}

/// OS clutter never worth sending.
fn is_junk(name: &str) -> bool {
    matches!(name, ".DS_Store" | "Thumbs.db" | "desktop.ini") || name.ends_with(PART_SUFFIX)
}

impl Selection {
    /// Build from picked files and/or folders. Folders are walked without
    /// following symlinks; symlinks and OS clutter are left out.
    pub fn build(paths: &[PathBuf]) -> Result<Self, AppError> {
        let mut sel = Selection {
            items: Vec::new(),
            files: Vec::new(),
            total_bytes: 0,
            roots: paths.to_vec(),
        };
        for root in paths {
            let meta = std::fs::symlink_metadata(root).map_err(|e| AppError::from_io(&e))?;
            let name = root
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .ok_or_else(|| {
                    AppError::invalid_input("A whole drive can't be sent. Pick a folder instead.")
                })?;
            if meta.is_file() {
                sel.push_item(
                    name.clone(),
                    false,
                    vec![SelFile {
                        abs: root.clone(),
                        rel: name,
                        size: meta.len(),
                    }],
                );
            } else if meta.is_dir() {
                let mut files = Vec::new();
                for entry in walkdir::WalkDir::new(root)
                    .follow_links(false)
                    .sort_by_file_name()
                {
                    let Ok(entry) = entry else { continue };
                    if !entry.file_type().is_file() || is_junk(&entry.file_name().to_string_lossy())
                    {
                        continue;
                    }
                    let Ok(m) = entry.metadata() else { continue };
                    files.push(SelFile {
                        abs: entry.path().to_path_buf(),
                        rel: rel_of(&name, root, entry.path()),
                        size: m.len(),
                    });
                }
                sel.push_item(name, true, files);
            }
            // Symlinks and special files picked directly are ignored.
        }
        if sel.files.is_empty() {
            return Err(AppError::invalid_input(
                "There are no files to send in what you picked.",
            ));
        }
        Ok(sel)
    }

    fn push_item(&mut self, name: String, is_folder: bool, files: Vec<SelFile>) {
        let size: u64 = files.iter().map(|f| f.size).sum();
        self.items.push(TransferItemSummary {
            name,
            is_folder,
            file_count: files.len() as u32,
            size_bytes: size,
        });
        self.total_bytes += size;
        self.files.extend(files);
    }

    /// Human title for history, e.g. "Design assets (folder, 48 files)".
    pub fn title(&self) -> String {
        title_of(&self.items)
    }
}

pub fn title_of(items: &[TransferItemSummary]) -> String {
    let plural = |n: u32, w: &str| format!("{n} {w}{}", if n == 1 { "" } else { "s" });
    match items {
        [] => "Nothing".into(),
        [one] if one.is_folder => {
            format!("{} (folder, {})", one.name, plural(one.file_count, "file"))
        }
        [one] => one.name.clone(),
        [first, rest @ ..] => format!("{} and {} more", first.name, rest.len()),
    }
}

fn rel_of(top: &str, root: &Path, path: &Path) -> String {
    let mut rel = top.to_string();
    if let Ok(inner) = path.strip_prefix(root) {
        for c in inner.components() {
            rel.push('/');
            rel.push_str(&c.as_os_str().to_string_lossy());
        }
    }
    rel
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_and_files_flatten_with_relative_paths() {
        let dir = tempfile::tempdir().unwrap();
        let assets = dir.path().join("Design assets");
        std::fs::create_dir_all(assets.join("icons")).unwrap();
        std::fs::write(assets.join("logo.svg"), b"12345").unwrap();
        std::fs::write(assets.join("icons/a.png"), b"12").unwrap();
        std::fs::write(assets.join(".DS_Store"), b"x").unwrap();
        std::fs::write(assets.join("half.zip.fporter-part"), b"x").unwrap();
        std::fs::write(dir.path().join("notes.txt"), b"1").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/etc/hosts", assets.join("link")).unwrap();

        let sel = Selection::build(&[assets.clone(), dir.path().join("notes.txt")]).unwrap();
        let rels: Vec<&str> = sel.files.iter().map(|f| f.rel.as_str()).collect();
        assert_eq!(
            rels,
            [
                "Design assets/icons/a.png",
                "Design assets/logo.svg",
                "notes.txt"
            ]
        );
        assert_eq!(sel.total_bytes, 8);
        assert_eq!(sel.items[0].file_count, 2);
        assert_eq!(sel.title(), "Design assets and 1 more");
        assert_eq!(title_of(&sel.items[..1]), "Design assets (folder, 2 files)");

        let empty = dir.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        assert_eq!(
            Selection::build(&[empty]).unwrap_err().code,
            fp_core::ErrorCode::InvalidInput
        );
    }
}
