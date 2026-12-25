//! Resolve only a location the owner asked to browse. Keep an open native
//! handle through a folder review and for the lifetime of the selected root.
use crate::Result;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Place {
    Home,
    Desktop,
    Documents,
    Downloads,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Folder {
    pub path: PathBuf,
    volume: u64,
    file: [u8; 16],
}

#[derive(Clone, Debug)]
pub(crate) struct OpenFolder {
    pub folder: Folder,
    _handle: Arc<File>,
}

const CHANGED: &str = "That folder changed. Choose the project again.";

impl OpenFolder {
    pub fn open(path: &Path) -> Result<Self> {
        if path.parent().is_none() || !path.is_absolute() || path.to_str().is_none() {
            return Err("Choose a named project folder.".into());
        }
        // Strip trailing separators and `.` before inspecting the final entry;
        // otherwise POSIX lstat follows a symlink ending in `/`.
        let inspected: PathBuf = path.components().collect();
        if inspected.parent().is_none() || !inspected.is_absolute() {
            return Err("Choose a named project folder.".into());
        }
        check_location(&inspected)?;
        let info = fs::symlink_metadata(&inspected)?;
        if !ordinary_dir(&info) {
            return Err("Choose a local folder without links.".into());
        }
        let (handle, volume, file) = identity(&inspected)?;
        if !ordinary_dir(&handle.metadata()?) {
            return Err(CHANGED.into());
        }
        let path = inspected.canonicalize()?;
        if path != inspected {
            check_location(&path)?;
            let (_, canonical_volume, canonical_file) = identity(&path)?;
            if canonical_volume != volume || canonical_file != file {
                return Err(CHANGED.into());
            }
        }
        Ok(Self {
            folder: Folder { path, volume, file },
            _handle: Arc::new(handle),
        })
    }

    /// Anchor execution to the reviewed directory even if it is renamed
    /// during process creation. Both the PTY and ordinary command paths
    /// install this hook before spawning.
    #[cfg(unix)]
    pub(crate) fn anchor(&self, cmd: &mut std::process::Command) {
        use std::os::{fd::AsRawFd, unix::process::CommandExt};
        let folder = self._handle.clone();
        // SAFETY: the closure keeps the directory file alive through fork.
        // fchdir is async-signal-safe and requires no child-side allocation.
        unsafe {
            cmd.pre_exec(move || {
                if libc::fchdir(folder.as_raw_fd()) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    pub fn verify(&self) -> Result<()> {
        self.folder.reopen().map(drop)
    }
}

impl Folder {
    pub fn reopen(&self) -> Result<OpenFolder> {
        let next = OpenFolder::open(&self.path).map_err(|_| CHANGED)?;
        if next.folder != *self {
            return Err(CHANGED.into());
        }
        Ok(next)
    }

    pub fn label(&self) -> String {
        self.path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    }
    pub fn display(&self) -> String {
        let rendered = self.path.display().to_string();
        #[cfg(windows)]
        if let Some(short) = rendered.strip_prefix(r"\\?\") {
            return short.to_string();
        }
        rendered
    }
}

pub(crate) fn ordinary_dir(m: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }
    m.is_dir() && !m.is_symlink()
}

#[cfg(not(windows))]
fn check_location(path: &Path) -> Result<()> {
    if path.is_absolute() {
        Ok(())
    } else {
        Err("Choose a local folder.".into())
    }
}

#[cfg(unix)]
fn identity(path: &Path) -> Result<(File, u64, [u8; 16])> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let handle = File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)?;
    let stat = handle.metadata()?;
    Ok((handle, stat.dev(), u128::from(stat.ino()).to_le_bytes()))
}

#[cfg(target_os = "macos")]
pub(crate) fn known(place: Place) -> Result<PathBuf> {
    use objc2_foundation::{
        NSSearchPathDirectory as Dir, NSSearchPathDomainMask, NSSearchPathForDirectoriesInDomains,
    };
    let dir = match place {
        Place::Home => return std::env::home_dir().ok_or("Home folder unavailable.".into()),
        Place::Desktop => Dir::DesktopDirectory,
        Place::Documents => Dir::DocumentDirectory,
        Place::Downloads => Dir::DownloadsDirectory,
    };
    objc2::rc::autoreleasepool(|_| {
        let paths =
            NSSearchPathForDirectoriesInDomains(dir, NSSearchPathDomainMask::UserDomainMask, true);
        Ok(PathBuf::from(
            paths
                .firstObject()
                .ok_or("Folder unavailable.")?
                .to_string(),
        ))
    })
}

#[cfg(windows)]
fn check_location(path: &Path) -> Result<()> {
    use std::path::{Component, Prefix};
    use windows_sys::Win32::{
        Storage::FileSystem::GetDriveTypeW,
        System::WindowsProgramming::{DRIVE_FIXED, DRIVE_RAMDISK, DRIVE_REMOVABLE},
    };
    let drive = path
        .components()
        .next()
        .and_then(|c| match c {
            Component::Prefix(p) => match p.kind() {
                Prefix::Disk(d) | Prefix::VerbatimDisk(d) => Some(d),
                _ => None,
            },
            _ => None,
        })
        .ok_or("Choose a folder on a local drive.")?;
    let root = [drive as u16, b':' as u16, b'\\' as u16, 0];
    // SAFETY: a drive letter and trailing backslash, NUL terminated.
    if !matches!(
        unsafe { GetDriveTypeW(root.as_ptr()) },
        DRIVE_FIXED | DRIVE_REMOVABLE | DRIVE_RAMDISK
    ) {
        return Err("Choose a folder on a local drive.".into());
    }
    Ok(())
}

#[cfg(windows)]
fn identity(path: &Path) -> Result<(File, u64, [u8; 16])> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO,
        FILE_READ_ATTRIBUTES, FileIdInfo, GetFileInformationByHandleEx,
    };
    let handle = File::options()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let mut id = FILE_ID_INFO::default();
    // SAFETY: the owned handle is open for attributes and id is the Win32
    // output type for FileIdInfo. The call is synchronous.
    if unsafe {
        GetFileInformationByHandleEx(
            handle.as_raw_handle(),
            FileIdInfo,
            std::ptr::from_mut(&mut id).cast(),
            std::mem::size_of_val(&id) as u32,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok((handle, id.VolumeSerialNumber, id.FileId.Identifier))
}

#[cfg(windows)]
pub(crate) fn known(place: Place) -> Result<PathBuf> {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt, ptr::null_mut};
    use windows_sys::Win32::{
        System::Com::CoTaskMemFree,
        UI::Shell::{
            FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Profile,
            KF_FLAG_DONT_VERIFY, SHGetKnownFolderPath,
        },
    };
    let id = match place {
        Place::Home => FOLDERID_Profile,
        Place::Desktop => FOLDERID_Desktop,
        Place::Documents => FOLDERID_Documents,
        Place::Downloads => FOLDERID_Downloads,
    };
    let mut ptr = null_mut();
    // SAFETY: null token indicates the current user. Shell owns the
    // allocation contract and promises a terminated UTF-16 string on success.
    let hr = unsafe { SHGetKnownFolderPath(&id, KF_FLAG_DONT_VERIFY as u32, null_mut(), &mut ptr) };
    if ptr.is_null() {
        return Err("Folder unavailable.".into());
    }
    // SAFETY: the pointer remains live until the owned copy is complete.
    let path = unsafe {
        let value = if hr >= 0 {
            let mut len = 0;
            while *ptr.add(len) != 0 {
                len += 1
            }
            Some(PathBuf::from(OsString::from_wide(
                std::slice::from_raw_parts(ptr, len),
            )))
        } else {
            None
        };
        CoTaskMemFree(ptr.cast());
        value
    };
    path.ok_or("Folder unavailable.".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn resolves_platform_locations_without_listing_their_contents() -> Result<()> {
        for place in [
            Place::Home,
            Place::Desktop,
            Place::Documents,
            Place::Downloads,
        ] {
            let path = known(place)?;
            assert!(path.is_absolute() && path.file_name().is_some());
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn open_folder_rejects_symlink_even_with_trailing_slash() -> Result<()> {
        use std::os::unix::fs::symlink;
        let dir = crate::store::fixture();
        let real = dir.join("real");
        let link = dir.join("link");
        fs::create_dir_all(&real)?;
        symlink(&real, &link)?;

        assert!(OpenFolder::open(&link).is_err());
        let with_slash = PathBuf::from(format!("{}/", link.display()));
        assert!(OpenFolder::open(&with_slash).is_err());
        let with_dot = PathBuf::from(format!("{}/.", link.display()));
        assert!(OpenFolder::open(&with_dot).is_err());

        // Real directory with trailing slash still opens cleanly.
        let real_with_slash = PathBuf::from(format!("{}/", real.display()));
        let opened = OpenFolder::open(&real_with_slash)?;
        assert_eq!(opened.folder.path, real.canonicalize()?);
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
