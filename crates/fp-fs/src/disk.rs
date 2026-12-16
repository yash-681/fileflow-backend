//! Free and total space of the volume that holds a path.

use std::io;
use std::path::Path;

use fp_core::dto::{VolumeStorage, VolumeStorageSummary};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskSpace {
    /// Bytes this user may still write.
    pub free: u64,
    pub total: u64,
}

/// `statvfs`. Block counts are 32-bit on macOS and 64-bit on Linux, hence
/// the casts.
#[cfg(unix)]
#[allow(clippy::unnecessary_cast)]
pub fn space(path: &Path) -> io::Result<DiskSpace> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY: statvfs fills the zeroed struct; `c` is a valid C string.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let unit = if st.f_frsize > 0 {
        st.f_frsize as u64
    } else {
        st.f_bsize as u64
    };
    Ok(DiskSpace {
        free: (st.f_bavail as u64).saturating_mul(unit),
        total: (st.f_blocks as u64).saturating_mul(unit),
    })
}

/// `GetDiskFreeSpaceExW` (works for any folder, including UNC paths).
#[cfg(windows)]
pub fn space(path: &Path) -> io::Result<DiskSpace> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
    // SAFETY: `wide` is NUL-terminated; the out pointers are valid u64s.
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, &mut total, &mut free) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(DiskSpace { free: avail, total })
}

#[cfg(not(any(unix, windows)))]
pub fn space(_path: &Path) -> io::Result<DiskSpace> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

/// Mounted, disk-backed local filesystems. No folder grant or scan is needed.
#[cfg(target_os = "macos")]
pub fn volumes() -> io::Result<VolumeStorageSummary> {
    use std::ffi::CStr;
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;

    // getfsstat writes into our own buffer, unlike getmntinfo's shared buffer.
    let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
    if count < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut capacity = count as usize + 32;
    let mounts = loop {
        let mut mounts: Vec<libc::statfs> = Vec::with_capacity(capacity);
        let size = mounts
            .capacity()
            .checked_mul(std::mem::size_of::<libc::statfs>())
            .and_then(|n| i32::try_from(n).ok())
            .ok_or_else(|| io::Error::other("mount list too large"))?;
        let count = unsafe { libc::getfsstat(mounts.as_mut_ptr(), size, libc::MNT_NOWAIT) };
        if count < 0 {
            return Err(io::Error::last_os_error());
        }
        if count as usize >= mounts.capacity() {
            capacity = mounts
                .capacity()
                .checked_mul(2)
                .ok_or_else(|| io::Error::other("mount list too large"))?;
            continue;
        }
        unsafe { mounts.set_len(count as usize) };
        break mounts;
    };
    let mut volumes = Vec::new();
    let snapshot_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    for mount in mounts {
        let source = unsafe { CStr::from_ptr(mount.f_mntfromname.as_ptr()) }.to_bytes();
        if !is_local_disk(mount.f_flags, source) {
            continue;
        }
        let bytes = unsafe { CStr::from_ptr(mount.f_mntonname.as_ptr()) }.to_bytes();
        let path = PathBuf::from(std::ffi::OsStr::from_bytes(bytes));
        let fs_type = unsafe { CStr::from_ptr(mount.f_fstypename.as_ptr()) }.to_bytes();
        let mount_path = path.to_string_lossy().into_owned();
        let is_startup = path == Path::new("/");
        let display_name = if is_startup {
            "Startup volume".to_string()
        } else {
            path.file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy()
                .into_owned()
        };
        let metrics = mac_volume_metrics(&path).ok();
        let important_usage_available_bytes =
            metrics.and_then(|_| mac_important_usage_available(&path));
        let snapshots = (metrics.is_some() && fs_type == b"apfs")
            .then(|| mac_apfs_snapshot_counts(&path, snapshot_deadline))
            .flatten();
        volumes.push(VolumeStorage {
            mount_path,
            display_name,
            is_startup,
            total_bytes: metrics.map(|m| m.0),
            free_bytes: metrics.map(|m| m.1),
            available_bytes: metrics.map(|m| m.2),
            important_usage_available_bytes,
            purgeable_bytes: None,
            snapshot_count: snapshots.map(|stats| stats.total),
            purgeable_snapshot_count: snapshots.and_then(|stats| stats.purgeable),
        });
    }
    sort_volumes(&mut volumes);
    Ok(VolumeStorageSummary {
        supported: true,
        volumes,
    })
}

#[cfg(target_os = "macos")]
fn is_local_disk(flags: u32, source: &[u8]) -> bool {
    flags & libc::MNT_LOCAL as u32 != 0
        && flags & libc::MNT_DONTBROWSE as u32 == 0
        && source.starts_with(b"/dev/")
}

#[cfg(target_os = "macos")]
#[allow(clippy::unnecessary_cast)]
fn mac_volume_metrics(path: &Path) -> io::Result<(u64, u64, u64)> {
    use std::ffi::CStr;
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(path.as_ptr(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // A disconnected mount may now resolve to its parent filesystem.
    if unsafe { CStr::from_ptr(st.f_mntonname.as_ptr()) } != path.as_c_str() {
        return Err(io::Error::from(io::ErrorKind::NotFound));
    }
    let unit = st.f_bsize as u64;
    Ok((
        (st.f_blocks as u64).saturating_mul(unit),
        (st.f_bfree as u64).saturating_mul(unit),
        (st.f_bavail as u64).saturating_mul(unit),
    ))
}

#[cfg(target_os = "macos")]
fn mac_important_usage_available(path: &Path) -> Option<u64> {
    use objc2_foundation::{
        NSArray, NSNumber, NSString, NSURLVolumeAvailableCapacityForImportantUsageKey, NSURL,
    };

    let path = NSString::from_str(path.to_str()?);
    let url = NSURL::fileURLWithPath(&path);
    let key = unsafe { NSURLVolumeAvailableCapacityForImportantUsageKey };
    let keys = NSArray::arrayWithObject(key);
    let values = url.resourceValuesForKeys_error(&keys).ok()?;
    let value = values.objectForKey(key)?;
    let number = value.downcast::<NSNumber>().ok()?;
    u64::try_from(number.as_i64()).ok()
}

#[cfg(target_os = "macos")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ApfsSnapshotCounts {
    total: u32,
    purgeable: Option<u32>,
}

#[cfg(target_os = "macos")]
fn mac_apfs_snapshot_counts(
    path: &Path,
    deadline: std::time::Instant,
) -> Option<ApfsSnapshotCounts> {
    let mut command = std::process::Command::new("/usr/sbin/diskutil");
    command.args(["apfs", "listSnapshots", "-plist"]).arg(path);
    parse_apfs_snapshot_counts(&bounded_command_output(&mut command, deadline)?)
}

#[cfg(target_os = "macos")]
fn bounded_command_output(
    command: &mut std::process::Command,
    deadline: std::time::Instant,
) -> Option<Vec<u8>> {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    const MAX_OUTPUT: usize = 8 * 1024 * 1024;
    if Instant::now() >= deadline {
        return None;
    }
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let fd = stdout.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }
    let mut output = Vec::new();
    let mut buffer = [0u8; 8192];
    let mut status = None;
    let mut eof = false;
    loop {
        let mut read_data = false;
        match stdout.read(&mut buffer) {
            Ok(0) => eof = true,
            Ok(n) if output.len() + n <= MAX_OUTPUT => {
                output.extend_from_slice(&buffer[..n]);
                read_data = true;
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            _ => break,
        }
        if status.is_none() {
            match child.try_wait() {
                Ok(result) => status = result,
                Err(_) => break,
            }
        }
        if eof {
            if let Some(status) = status {
                return status.success().then_some(output);
            }
        }
        if Instant::now() >= deadline {
            break;
        }
        if !read_data {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    if status.is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    None
}

#[cfg(target_os = "macos")]
fn parse_apfs_snapshot_counts(plist_bytes: &[u8]) -> Option<ApfsSnapshotCounts> {
    let value = plist::Value::from_reader(std::io::Cursor::new(plist_bytes)).ok()?;
    let snapshots = value.as_dictionary()?.get("Snapshots")?.as_array()?;
    if snapshots
        .iter()
        .any(|snapshot| snapshot.as_dictionary().is_none())
    {
        return None;
    }
    let total = u32::try_from(snapshots.len()).ok()?;
    let purgeable = snapshots
        .iter()
        .map(|snapshot| snapshot.as_dictionary()?.get("Purgeable")?.as_boolean())
        .collect::<Option<Vec<_>>>()
        .map(|values| {
            values
                .into_iter()
                .filter(|is_purgeable| *is_purgeable)
                .count()
        })
        .and_then(|count| u32::try_from(count).ok());
    Some(ApfsSnapshotCounts { total, purgeable })
}

#[cfg(target_os = "linux")]
pub fn volumes() -> io::Result<VolumeStorageSummary> {
    use std::path::PathBuf;

    let mountinfo = std::fs::read("/proc/self/mountinfo")?;
    let mut volumes = Vec::new();
    for mount in parse_linux_mountinfo(&mountinfo) {
        if !is_local_writable_linux_mount(&mount) {
            continue;
        }
        let mount_path = mount.mount_path;
        let path = PathBuf::from(&mount_path);
        let is_startup = path == Path::new("/");
        let display_name = if is_startup {
            "Startup volume".to_string()
        } else {
            path.file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy()
                .into_owned()
        };
        let metrics = linux_volume_metrics(&path).ok();
        volumes.push(VolumeStorage {
            mount_path: mount_path.to_string_lossy().into_owned(),
            display_name,
            is_startup,
            total_bytes: metrics.map(|m| m.0),
            free_bytes: metrics.map(|m| m.1),
            available_bytes: metrics.map(|m| m.2),
            important_usage_available_bytes: None,
            purgeable_bytes: None,
            snapshot_count: None,
            purgeable_snapshot_count: None,
        });
    }
    sort_volumes(&mut volumes);
    Ok(VolumeStorageSummary {
        supported: true,
        volumes,
    })
}

#[cfg(any(target_os = "linux", all(test, unix)))]
#[derive(Debug)]
struct LinuxMount {
    mount_path: std::ffi::OsString,
    source: Vec<u8>,
    fs_type: String,
    read_only: bool,
}

#[cfg(any(target_os = "linux", all(test, unix)))]
fn parse_linux_mountinfo(contents: &[u8]) -> Vec<LinuxMount> {
    use std::os::unix::ffi::OsStringExt;

    contents
        .split(|byte| *byte == b'\n')
        .filter_map(|line| {
            let separator = line.windows(3).position(|window| window == b" - ")?;
            let left: Vec<_> = line[..separator].split(|byte| *byte == b' ').collect();
            let right: Vec<_> = line[separator + 3..].split(|byte| *byte == b' ').collect();
            if left.len() < 6 || right.len() < 2 {
                return None;
            }
            let mount_path = decode_mountinfo_field(left[4]);
            let read_only = left[5]
                .split(|byte| *byte == b',')
                .any(|option| option == b"ro");
            Some(LinuxMount {
                mount_path: OsStringExt::from_vec(mount_path),
                source: decode_mountinfo_field(right[1]),
                fs_type: String::from_utf8_lossy(right[0]).into_owned(),
                read_only,
            })
        })
        .collect()
}

#[cfg(any(target_os = "linux", all(test, unix)))]
fn decode_mountinfo_field(field: &[u8]) -> Vec<u8> {
    let mut decoded = Vec::with_capacity(field.len());
    let mut index = 0;
    while index < field.len() {
        if field[index] == b'\\' && index + 3 < field.len() {
            let escape = &field[index + 1..index + 4];
            let byte = match escape {
                b"040" => Some(b' '),
                b"011" => Some(b'\t'),
                b"012" => Some(b'\n'),
                b"134" => Some(b'\\'),
                _ => None,
            };
            if let Some(byte) = byte {
                decoded.push(byte);
                index += 4;
                continue;
            }
        }
        decoded.push(field[index]);
        index += 1;
    }
    decoded
}

#[cfg(any(target_os = "linux", all(test, unix)))]
fn is_local_writable_linux_mount(mount: &LinuxMount) -> bool {
    const NON_LOCAL_FILESYSTEMS: &[&str] = &[
        "9p",
        "autofs",
        "bpf",
        "ceph",
        "cifs",
        "cgroup",
        "cgroup2",
        "devpts",
        "devtmpfs",
        "fuse.sshfs",
        "glusterfs",
        "mqueue",
        "nfs",
        "nfs4",
        "overlay",
        "proc",
        "ramfs",
        "securityfs",
        "smb3",
        "sysfs",
        "tmpfs",
        "tracefs",
    ];
    !mount.read_only
        && !NON_LOCAL_FILESYSTEMS.contains(&mount.fs_type.as_str())
        && (mount.source.starts_with(b"/dev/") || mount.fs_type == "zfs")
}

#[cfg(target_os = "linux")]
#[allow(clippy::unnecessary_cast)]
fn linux_volume_metrics(path: &Path) -> io::Result<(u64, u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let unit = if st.f_frsize > 0 {
        st.f_frsize as u64
    } else {
        st.f_bsize as u64
    };
    Ok((
        (st.f_blocks as u64).saturating_mul(unit),
        (st.f_bfree as u64).saturating_mul(unit),
        (st.f_bavail as u64).saturating_mul(unit),
    ))
}

#[cfg(windows)]
pub fn volumes() -> io::Result<VolumeStorageSummary> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Storage::FileSystem::{
        GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDriveStringsW,
    };
    use windows_sys::Win32::System::WindowsProgramming::{DRIVE_FIXED, DRIVE_REMOVABLE};

    let required = unsafe { GetLogicalDriveStringsW(0, std::ptr::null_mut()) };
    if required == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut buffer = vec![0u16; required as usize + 1];
    let copied = unsafe { GetLogicalDriveStringsW(buffer.len() as u32, buffer.as_mut_ptr()) };
    if copied == 0 {
        return Err(io::Error::last_os_error());
    }
    if copied >= buffer.len() as u32 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "logical drive list changed while enumerating",
        ));
    }

    let system_drive = std::env::var("SystemDrive").ok();
    let mut volumes = Vec::new();
    let mut start = 0;
    for end in 0..copied as usize {
        if buffer[end] != 0 {
            continue;
        }
        if end == start {
            break;
        }
        let root = &buffer[start..end];
        let root_with_nul = &buffer[start..=end];
        start = end + 1;
        if !matches!(
            unsafe { GetDriveTypeW(root_with_nul.as_ptr()) },
            DRIVE_FIXED | DRIVE_REMOVABLE
        ) {
            continue;
        }
        let mut available = 0u64;
        let mut total = 0u64;
        let mut free = 0u64;
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                root_with_nul.as_ptr(),
                &mut available,
                &mut total,
                &mut free,
            )
        };
        let metrics = (ok != 0).then_some((total, free, available));
        let path = std::path::PathBuf::from(std::ffi::OsString::from_wide(root));
        let mount_path = path.to_string_lossy().into_owned();
        let drive = mount_path.trim_end_matches(['\\', '/']);
        let is_startup = system_drive
            .as_deref()
            .is_some_and(|system| drive.eq_ignore_ascii_case(system));
        volumes.push(VolumeStorage {
            display_name: if is_startup {
                "Startup volume".to_string()
            } else {
                drive.to_string()
            },
            mount_path,
            is_startup,
            total_bytes: metrics.map(|m| m.0),
            free_bytes: metrics.map(|m| m.1),
            available_bytes: metrics.map(|m| m.2),
            important_usage_available_bytes: None,
            purgeable_bytes: None,
            snapshot_count: None,
            purgeable_snapshot_count: None,
        });
    }
    sort_volumes(&mut volumes);
    Ok(VolumeStorageSummary {
        supported: true,
        volumes,
    })
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn sort_volumes(volumes: &mut [VolumeStorage]) {
    volumes.sort_by(|a, b| {
        b.is_startup
            .cmp(&a.is_startup)
            .then(a.mount_path.cmp(&b.mount_path))
    });
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub fn volumes() -> io::Result<VolumeStorageSummary> {
    Ok(VolumeStorageSummary {
        supported: false,
        volumes: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "macos")]
    #[test]
    fn only_visible_disk_backed_mounts_are_included() {
        assert!(super::is_local_disk(
            libc::MNT_LOCAL as u32,
            b"/dev/disk4s1"
        ));
        assert!(!super::is_local_disk(0, b"/dev/disk4s1"));
        assert!(!super::is_local_disk(
            (libc::MNT_LOCAL | libc::MNT_DONTBROWSE) as u32,
            b"/dev/disk4s1"
        ));
        assert!(super::is_local_disk(
            (libc::MNT_LOCAL | libc::MNT_RDONLY) as u32,
            b"/dev/disk4s1"
        ));
        assert!(!super::is_local_disk(libc::MNT_LOCAL as u32, b"devfs"));
        assert!(!super::is_local_disk(0, b"server:/share"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn metrics_reject_paths_that_are_not_mount_points() {
        assert!(super::mac_volume_metrics(std::path::Path::new("/")).is_ok());
        let dir = tempfile::tempdir().unwrap();
        assert!(super::mac_volume_metrics(dir.path()).is_err());
    }

    #[cfg(all(test, unix))]
    #[test]
    fn parses_linux_mountinfo_escapes_and_filters_nonlocal_mounts() {
        let mounts = super::parse_linux_mountinfo(
            b"36 25 8:1 / /mnt/Backup\\040Disk rw,relatime - ext4 /dev/sda1 rw\n\
              37 25 0:20 / /tmp rw,nosuid - tmpfs tmpfs rw\n\
              38 25 8:2 / /mnt/ro ro,relatime - xfs /dev/sda2 ro\n\
              39 25 0:42 / /zpool rw,relatime - zfs pool/root rw\n\
              40 25 0:43 / /remote rw,relatime - nfs server:/share rw\n",
        );
        assert_eq!(
            mounts[0].mount_path,
            std::ffi::OsString::from("/mnt/Backup Disk")
        );
        assert!(super::is_local_writable_linux_mount(&mounts[0]));
        assert!(!super::is_local_writable_linux_mount(&mounts[1]));
        assert!(!super::is_local_writable_linux_mount(&mounts[2]));
        assert!(super::is_local_writable_linux_mount(&mounts[3]));
        assert!(!super::is_local_writable_linux_mount(&mounts[4]));
    }

    #[test]
    fn reports_space_for_a_real_folder() {
        let d = tempfile::tempdir().unwrap();
        let s = super::space(d.path()).unwrap();
        assert!(s.total > 0 && s.free <= s.total, "{s:?}");
        assert!(super::space(&d.path().join("missing")).is_err());
    }

    #[test]
    fn volume_enumeration_is_explicit_about_support() {
        let summary = super::volumes().unwrap();
        if cfg!(any(target_os = "macos", target_os = "linux", windows)) {
            assert!(summary.supported);
            if cfg!(target_os = "macos") {
                assert!(summary.volumes.iter().any(|v| v.is_startup));
            }
            for volume in summary.volumes {
                assert!(volume.purgeable_bytes.is_none());
                if !cfg!(target_os = "macos") {
                    assert!(volume.snapshot_count.is_none());
                    assert!(volume.purgeable_snapshot_count.is_none());
                } else if let (Some(snapshots), Some(purgeable)) =
                    (volume.snapshot_count, volume.purgeable_snapshot_count)
                {
                    assert!(purgeable <= snapshots);
                }
                if let (Some(total), Some(free), Some(available)) = (
                    volume.total_bytes,
                    volume.free_bytes,
                    volume.available_bytes,
                ) {
                    assert!(available <= free && free <= total);
                }
            }
        } else {
            assert!(!summary.supported);
            assert!(summary.volumes.is_empty());
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn parses_apfs_snapshot_plists_and_purgeable_flags() {
        let populated = br#"<?xml version="1.0" encoding="UTF-8"?>
            <plist version="1.0"><dict><key>Snapshots</key><array>
              <dict><key>Purgeable</key><true/></dict>
              <dict><key>Purgeable</key><false/></dict>
            </array></dict></plist>"#;
        assert_eq!(
            super::parse_apfs_snapshot_counts(populated),
            Some(super::ApfsSnapshotCounts {
                total: 2,
                purgeable: Some(1)
            })
        );

        let empty = br#"<?xml version="1.0" encoding="UTF-8"?>
            <plist version="1.0"><dict><key>Snapshots</key><array/>
            </dict></plist>"#;
        assert_eq!(
            super::parse_apfs_snapshot_counts(empty),
            Some(super::ApfsSnapshotCounts {
                total: 0,
                purgeable: Some(0)
            })
        );
        let missing_purgeable_flag = br#"<?xml version="1.0" encoding="UTF-8"?>
            <plist version="1.0"><dict><key>Snapshots</key><array>
              <dict><key>SnapshotUUID</key><string>snapshot-id</string></dict>
            </array></dict></plist>"#;
        assert_eq!(
            super::parse_apfs_snapshot_counts(missing_purgeable_flag),
            Some(super::ApfsSnapshotCounts {
                total: 1,
                purgeable: None
            })
        );
        assert!(super::parse_apfs_snapshot_counts(b"not a plist").is_none());
        let invalid_entry = br#"<?xml version="1.0" encoding="UTF-8"?>
            <plist version="1.0"><dict><key>Snapshots</key><array>
              <string>not a snapshot</string>
            </array></dict></plist>"#;
        assert!(super::parse_apfs_snapshot_counts(invalid_entry).is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn snapshot_command_has_a_deadline() {
        let start = std::time::Instant::now();
        let mut command = std::process::Command::new("/bin/sleep");
        command.arg("10");
        assert!(super::bounded_command_output(
            &mut command,
            start + std::time::Duration::from_millis(100)
        )
        .is_none());
        assert!(start.elapsed() < std::time::Duration::from_secs(3));
    }
}
