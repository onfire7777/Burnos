//! Distinguish a failed preparation from an effect whose durability we cannot
//! establish. A new file can be visible before its final flush. After rename,
//! only the new path is ours. Never delete anything at the old temporary name.
use super::*;
use std::fmt;

pub(crate) const REOPEN: &str = "I couldn't verify the saved profile. Reopen BurnOS and check the last action before trying again.";

#[derive(Debug)]
pub(crate) struct UnconfirmedWrite;

impl fmt::Display for UnconfirmedWrite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "I couldn't verify the file write. Check the file before making another change.",
        )
    }
}
impl std::error::Error for UnconfirmedWrite {}

// Exercise the rename boundary in private test directories only. Each
// injection is single-use, bound to the caller's thread and an exact path.
#[cfg(test)]
thread_local! {
    static INTERRUPT: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn interrupt_sync(path: PathBuf) {
    INTERRUPT.with(|next| assert!(next.replace(Some(path)).is_none()));
}

#[cfg(any(windows, test))]
const WINDOWS_RENAME_ATTEMPTS: u64 = 6;
#[cfg(any(windows, test))]
const WINDOWS_ERROR_ACCESS_DENIED: i32 = 5;
#[cfg(any(windows, test))]
const WINDOWS_ERROR_SHARING_VIOLATION: i32 = 32;

#[cfg(any(windows, test))]
fn is_windows_transient_rename_error(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::PermissionDenied
        || matches!(
            err.raw_os_error(),
            Some(WINDOWS_ERROR_ACCESS_DENIED | WINDOWS_ERROR_SHARING_VIOLATION)
        )
}

#[cfg(any(windows, test))]
fn is_windows_dir_flush_access_denied(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::PermissionDenied
        || err.raw_os_error() == Some(WINDOWS_ERROR_ACCESS_DENIED)
}

#[cfg(any(windows, test))]
fn retry_windows_rename<F, S>(mut rename: F, mut sleep: S) -> std::io::Result<()>
where
    F: FnMut() -> std::io::Result<()>,
    S: FnMut(std::time::Duration),
{
    // On Windows, `fs::rename` uses atomic replace semantics on NTFS,
    // but antivirus/indexer scanners can briefly cause transient sharing violations.
    let mut last_err = None;
    for attempt in 0..WINDOWS_RENAME_ATTEMPTS {
        match rename() {
            Ok(()) => return Ok(()),
            Err(err) if is_windows_transient_rename_error(&err) => {
                last_err = Some(err);
                if attempt + 1 < WINDOWS_RENAME_ATTEMPTS {
                    sleep(std::time::Duration::from_millis(10 * (attempt + 1)));
                }
            }
            Err(err) => return Err(err),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Failed to atomically replace file on Windows",
        )
    }))
}

fn rename_replace(tmp: &Path, target: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        retry_windows_rename(|| fs::rename(tmp, target), std::thread::sleep)
    }
    #[cfg(not(windows))]
    {
        fs::rename(tmp, target)
    }
}

#[cfg(windows)]
fn flush_dir_windows(dir: &Path) -> Result<()> {
    use std::{
        os::windows::ffi::OsStrExt,
        ptr::{null, null_mut},
    };
    use windows_sys::Win32::{
        Foundation::{CloseHandle, GENERIC_WRITE, INVALID_HANDLE_VALUE},
        Storage::FileSystem::{
            CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ,
            FILE_SHARE_WRITE, FlushFileBuffers, OPEN_EXISTING,
        },
    };

    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: `wide` is NUL-terminated UTF-16 and all flags are valid Win32 constants.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        let err = std::io::Error::last_os_error();
        if is_windows_dir_flush_access_denied(&err) {
            // Best-effort parity: standard Windows accounts may lack write-flush rights
            // on the parent directory even after the file write and rename succeeded.
            return Ok(());
        }
        return Err(UnconfirmedWrite.into());
    }
    // SAFETY: `handle` is an open directory handle returned by `CreateFileW`.
    let flushed = unsafe { FlushFileBuffers(handle) };
    let flush_err = if flushed == 0 {
        Some(std::io::Error::last_os_error())
    } else {
        None
    };
    // SAFETY: `handle` is closed exactly once before returning.
    unsafe {
        CloseHandle(handle);
    }
    if let Some(err) = flush_err {
        if is_windows_dir_flush_access_denied(&err) {
            return Ok(());
        }
        return Err(UnconfirmedWrite.into());
    }
    Ok(())
}

pub(crate) fn sync_parent(path: &Path) -> Result<()> {
    #[cfg(test)]
    if INTERRUPT.with(|next| {
        let mut next = next.borrow_mut();
        if next.as_deref() == Some(path) {
            next.take();
            return true;
        }
        false
    }) {
        return Err(UnconfirmedWrite.into());
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    #[cfg(unix)]
    {
        File::open(parent)
            .and_then(|dir| dir.sync_all())
            .map_err(|_| UnconfirmedWrite)?;
    }
    #[cfg(windows)]
    {
        flush_dir_windows(parent)?;
    }
    #[cfg(not(any(unix, windows)))]
    let _ = parent;
    Ok(())
}

pub fn atomic_write(path: &Path, content: &[u8]) -> Result<()> {
    let tmp = path.with_extension(format!("{}.partial", std::process::id()));
    let mut open = OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.mode(0o600);
    }
    let mut f = open.open(&tmp)?;
    let result = (|| -> Result<()> {
        f.write_all(content)?;
        f.sync_all()?;
        drop(f);
        rename_replace(&tmp, path)?;
        Ok(())
    })();
    if let Err(e) = result {
        let _ = fs::remove_file(tmp);
        return Err(e);
    }
    sync_parent(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn after_rename_reopen_before_writing_again() -> Result<()> {
        let root = fixture();
        let mut store = Store::open(&root)?;
        let path = store.dir.join("profile.json");
        store.data.speed = 95;
        store.save()?;
        let tmp = path.with_extension(format!("{}.partial", std::process::id()));
        fs::write(&tmp, "prior")?;
        assert!(store.save().is_err());
        assert_eq!(fs::read_to_string(&tmp)?, "prior");
        assert!(!store.requires_reopen());
        fs::remove_file(tmp)?;
        store.data.speed = 97;
        interrupt_sync(path.clone());
        assert_eq!(store.save().unwrap_err().to_string(), REOPEN);
        assert!(store.requires_reopen());
        let renamed = fs::read(&path)?;
        store.data.speed = 99;
        assert!(store.save().is_err());
        assert_eq!(fs::read(&path)?, renamed);
        drop(store);
        let fresh = Store::open(&root)?;
        assert_eq!(fresh.data.speed, 97);
        assert!(!fresh.requires_reopen());
        fresh.save()?;
        drop(fresh);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn windows_rename_retry_recovers_from_access_denied_and_sharing_violation() {
        let mut attempts = 0usize;
        let mut sleeps = Vec::new();
        retry_windows_rename(
            || {
                attempts += 1;
                match attempts {
                    1 => Err(std::io::Error::from_raw_os_error(WINDOWS_ERROR_ACCESS_DENIED)),
                    2 => Err(std::io::Error::from_raw_os_error(
                        WINDOWS_ERROR_SHARING_VIOLATION,
                    )),
                    3 => Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "locked",
                    )),
                    _ => Ok(()),
                }
            },
            |d| sleeps.push(d),
        )
        .unwrap();
        assert_eq!(attempts, 4);
        assert_eq!(
            sleeps,
            vec![
                Duration::from_millis(10),
                Duration::from_millis(20),
                Duration::from_millis(30),
            ]
        );
    }

    #[test]
    fn windows_rename_retry_bounds_attempts_and_does_not_retry_other_errors() {
        let mut attempts = 0usize;
        let mut sleeps = Vec::new();
        let err = retry_windows_rename(
            || {
                attempts += 1;
                Err(std::io::Error::from_raw_os_error(
                    WINDOWS_ERROR_SHARING_VIOLATION,
                ))
            },
            |d| sleeps.push(d),
        )
        .unwrap_err();
        assert_eq!(attempts, WINDOWS_RENAME_ATTEMPTS as usize);
        assert_eq!(
            sleeps,
            vec![
                Duration::from_millis(10),
                Duration::from_millis(20),
                Duration::from_millis(30),
                Duration::from_millis(40),
                Duration::from_millis(50),
            ]
        );
        assert_eq!(err.raw_os_error(), Some(WINDOWS_ERROR_SHARING_VIOLATION));

        let mut non_transient_attempts = 0usize;
        let mut non_transient_sleeps = Vec::new();
        let err = retry_windows_rename(
            || {
                non_transient_attempts += 1;
                Err(std::io::Error::new(std::io::ErrorKind::NotFound, "missing"))
            },
            |d| non_transient_sleeps.push(d),
        )
        .unwrap_err();
        assert_eq!(non_transient_attempts, 1);
        assert!(non_transient_sleeps.is_empty());
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn windows_dir_flush_ignores_only_access_denied() {
        assert!(is_windows_dir_flush_access_denied(
            &std::io::Error::from_raw_os_error(WINDOWS_ERROR_ACCESS_DENIED)
        ));
        assert!(is_windows_dir_flush_access_denied(&std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "denied"
        )));
        assert!(!is_windows_dir_flush_access_denied(
            &std::io::Error::from_raw_os_error(WINDOWS_ERROR_SHARING_VIOLATION)
        ));
        assert!(!is_windows_dir_flush_access_denied(&std::io::Error::new(
            std::io::ErrorKind::Other,
            "io failure"
        )));
    }
}
