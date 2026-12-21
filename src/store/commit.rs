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
    #[cfg(unix)]
    {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        File::open(parent)
            .and_then(|dir| dir.sync_all())
            .map_err(|_| UnconfirmedWrite)?;
    }
    #[cfg(not(any(test, unix)))]
    let _ = path;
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
        fs::rename(&tmp, path)?;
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
}
