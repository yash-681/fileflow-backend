//! Platform facts and capability flags. Real Windows/macOS adapters grow here
//! (and in `fp-fs`) during Milestone 8.

use fp_core::dto::{
    Capabilities, ComputerAccessStatus, FullDiskAccessStatus, Os, PrivacySettingsPane,
};
#[cfg(target_os = "macos")]
use fp_core::dto::{FolderAccessStatus, ProtectedFolderAccess};
#[cfg(not(target_os = "macos"))]
use fp_core::ErrorCode;
use fp_core::{AppError, AppResult};

pub fn os_version() -> String {
    let info = os_info::get();
    format!("{} {}", info.os_type(), info.version())
}

/// Default device name shown to other computers: the OS host name, without a
/// `.local` suffix.
pub fn device_name() -> String {
    let raw = gethostname::gethostname().to_string_lossy().into_owned();
    let name = raw.trim_end_matches(".local").trim();
    if name.is_empty() {
        "FilePorter device".to_string()
    } else {
        name.to_string()
    }
}

pub fn capabilities() -> Capabilities {
    let os = Os::current();
    Capabilities {
        os,
        trash: true,
        // Only macOS reports where a trashed file landed (NSFileManager, see
        // fp_fs::trash); the Recycle Bin / Linux trash crate path doesn't, so
        // undo there tells the user to restore by hand.
        trash_undo: matches!(os, Os::Macos),
        lan_discovery: true,
        folder_monitoring: true,
        resumable_transfers: true,
        keep_awake: fp_net::awake::supported(),
        long_paths: true,
        trash_label: match os {
            Os::Windows => "Recycle Bin",
            _ => "Trash",
        }
        .to_string(),
        file_manager_label: match os {
            Os::Macos => "Finder",
            Os::Windows => "File Explorer",
            Os::Linux => "Files",
        }
        .to_string(),
    }
}

/// Check common macOS protected folders without reading their contents.
/// Full Disk Access is inferred only from existing locations that are
/// protected by macOS; it remains unknown when none can be probed.
pub fn computer_access_status() -> AppResult<ComputerAccessStatus> {
    #[cfg(not(target_os = "macos"))]
    {
        Ok(ComputerAccessStatus {
            full_disk_access: FullDiskAccessStatus::NotApplicable,
            protected_folders: Vec::new(),
        })
    }
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME")
            .map(std::path::PathBuf::from)
            .ok_or_else(|| {
                AppError::internal("FilePorter couldn't locate the current user's home folder.")
            })?;
        Ok(computer_access_status_for_home(&home))
    }
}

#[cfg(target_os = "macos")]
fn computer_access_status_for_home(home: &std::path::Path) -> ComputerAccessStatus {
    let protected_folders = [
        "Desktop",
        "Documents",
        "Downloads",
        "Pictures",
        "Movies",
        "Music",
    ]
    .into_iter()
    .map(|name| ProtectedFolderAccess {
        path: name.to_string(),
        status: probe_folder(&home.join(name)),
    })
    .collect();

    let probes = [
        "Library/Mail",
        "Library/Messages",
        "Library/Safari",
        "Library/Calendars",
    ]
    .into_iter()
    .map(|path| probe_folder(&home.join(path)))
    .collect::<Vec<_>>();
    let full_disk_access = full_disk_access_status(&probes);

    ComputerAccessStatus {
        full_disk_access,
        protected_folders,
    }
}

#[cfg(target_os = "macos")]
fn full_disk_access_status(probes: &[FolderAccessStatus]) -> FullDiskAccessStatus {
    let existing = probes
        .iter()
        .filter(|status| **status != FolderAccessStatus::Unavailable)
        .collect::<Vec<_>>();
    if existing.is_empty() {
        FullDiskAccessStatus::Unknown
    } else if existing
        .iter()
        .all(|status| **status == FolderAccessStatus::Accessible)
    {
        FullDiskAccessStatus::Granted
    } else if existing
        .iter()
        .any(|status| **status == FolderAccessStatus::Restricted)
    {
        FullDiskAccessStatus::Restricted
    } else {
        FullDiskAccessStatus::Unknown
    }
}

#[cfg(target_os = "macos")]
fn probe_folder(path: &std::path::Path) -> FolderAccessStatus {
    match std::fs::read_dir(path) {
        Ok(mut entries) => match entries.next() {
            Some(Err(error)) => folder_access_error(&error),
            Some(Ok(_)) | None => FolderAccessStatus::Accessible,
        },
        Err(error) => folder_access_error(&error),
    }
}

#[cfg(target_os = "macos")]
fn folder_access_error(error: &std::io::Error) -> FolderAccessStatus {
    match error.kind() {
        std::io::ErrorKind::PermissionDenied => FolderAccessStatus::Restricted,
        std::io::ErrorKind::NotFound => FolderAccessStatus::Unavailable,
        _ => FolderAccessStatus::Error,
    }
}

pub fn open_privacy_settings(pane: PrivacySettingsPane) -> AppResult<()> {
    #[cfg(target_os = "macos")]
    {
        let url = match pane {
            PrivacySettingsPane::FilesAndFolders => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_FilesAndFolders"
            }

            PrivacySettingsPane::FullDiskAccess => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles"
            }
        };
        let status = std::process::Command::new("open")
            .arg(url)
            .status()
            .map_err(|error| AppError::from_io(&error))?;
        if status.success() {
            return Ok(());
        }
        Err(AppError::internal(
            "macOS couldn't open the requested Privacy & Security settings pane.",
        ))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pane;
        Err(AppError::new(
            ErrorCode::InvalidInput,
            "Privacy & Security deep links are only available on macOS.",
        ))
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "macos")]
    use super::*;

    #[test]
    fn trash_undo_only_where_trash_reports_the_location() {
        assert_eq!(super::capabilities().trash_undo, cfg!(target_os = "macos"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn probes_report_accessible_and_unavailable_folders() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join("Desktop")).unwrap();
        std::fs::create_dir_all(home.path().join("Library/Safari")).unwrap();

        let status = computer_access_status_for_home(home.path());
        assert_eq!(
            status
                .protected_folders
                .iter()
                .find(|folder| folder.path == "Desktop")
                .unwrap()
                .status,
            FolderAccessStatus::Accessible
        );
        assert_eq!(
            status
                .protected_folders
                .iter()
                .find(|folder| folder.path == "Documents")
                .unwrap()
                .status,
            FolderAccessStatus::Unavailable
        );
        assert_eq!(status.full_disk_access, FullDiskAccessStatus::Granted);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn unavailable_privacy_probes_leave_full_disk_access_unknown() {
        assert_eq!(
            full_disk_access_status(&[
                FolderAccessStatus::Unavailable,
                FolderAccessStatus::Unavailable,
            ]),
            FullDiskAccessStatus::Unknown
        );
        assert_eq!(
            full_disk_access_status(&[
                FolderAccessStatus::Accessible,
                FolderAccessStatus::Restricted,
            ]),
            FullDiskAccessStatus::Restricted
        );
    }
}
