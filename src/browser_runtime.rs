//! Pinned files from the standard, render-enabled Obscura 0.2.9 releases.
//! Shared by the Rust packager and launcher. Do not search PATH, accept
//! a URL as an executable, or inherit other DLLs from this directory.
use crate::{Result, hash_file};
use std::fs;
use std::path::{Path, PathBuf};
pub const VERSION: &str = "0.2.9";
pub const FOLDER: &str = "obscura";
const UNAVAILABLE: &str =
    "Live browsing isn't installed in this build. Say read website to use the text reader.";
const CHANGED: &str = "The live browser files didn't match this build. I didn't start them.";

pub fn files(platform: &str) -> Result<&'static [(&'static str, &'static str)]> {
    match platform {
        "mac" => Ok(&[(
            "obscura",
            "16a5ab8e7147841eba6645bb0fc47374c9e9184edb0b54f8bfd0efbd343a0b83",
        )]),
        "windows" => Ok(&[
            (
                "obscura.exe",
                "7e15549349aa4915c0c0cb630a55fa016866ac7fb74c7bc195dd4ee97574c186",
            ),
            (
                "vcruntime140.dll",
                "eb1ee979bf02324712346e5bdbfc59c785388bc50d18cc2688aae4b0734915a0",
            ),
            (
                "vcruntime140_1.dll",
                "a14b4a42a2c6df04d6d53a8340816023d953406f7f3d94996c7cab30c414ff63",
            ),
        ]),
        _ => Err(UNAVAILABLE.into()),
    }
}
pub fn verify(dir: &Path, platform: &str) -> Result<PathBuf> {
    let expected = files(platform)?;
    if !dir.is_dir() {
        return Err(UNAVAILABLE.into());
    }
    if dir.is_symlink() {
        return Err(CHANGED.into());
    }
    let dir = dir.canonicalize()?;
    let mut count = 0;
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let Some((_, hash)) = expected.iter().find(|(name, _)| entry.file_name() == *name) else {
            return Err(CHANGED.into());
        };
        if !entry.file_type()?.is_file() || hash_file(&entry.path())? != *hash {
            return Err(CHANGED.into());
        }
        count += 1;
    }
    if count != expected.len() {
        return Err(CHANGED.into());
    }
    Ok(dir.join(expected[0].0))
}
pub(crate) fn executable() -> Result<PathBuf> {
    let models = crate::app::resources()?;
    let dir = models.parent().ok_or(UNAVAILABLE)?.join(FOLDER);
    verify(&dir, if cfg!(windows) { "windows" } else { "mac" })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn never_execute_a_substitute_or_neighbor() -> Result<()> {
        let root = crate::store::fixture();
        let dir = root.join("runtime");
        fs::create_dir_all(&dir)?;
        assert!(verify(&dir, "mac").is_err());
        fs::write(dir.join("obscura"), b"untrusted")?;
        assert!(verify(&dir, "mac").is_err());
        fs::write(dir.join("another.dll"), b"untrusted")?;
        assert!(verify(&dir, "windows").is_err());
        assert!(files("linux").is_err());
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
