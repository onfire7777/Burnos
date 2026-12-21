//! Transfer check between the Rust stager and packager. Only code-signing
//! establishes release identity. This inventory detects missing or extra files.
use burnos::{
    Result, hash_file,
    memory::{REVISION, VERSION},
};
use std::{collections::BTreeMap, fs, path::Path};
pub const MANIFEST: &str = "FILES.json";

fn inventory(root: &Path, dir: &Path, files: &mut BTreeMap<String, String>) -> Result<()> {
    if !fs::symlink_metadata(dir)?.is_dir() {
        return Err("Expected a real memory runtime folder".into());
    }
    for item in fs::read_dir(dir)? {
        let item = item?;
        let path = item.path();
        let ty = item.file_type()?;
        if ty.is_dir() {
            inventory(root, &path, files)?;
        } else if ty.is_file() {
            let name = path
                .strip_prefix(root)?
                .to_str()
                .ok_or("Invalid runtime path")?
                .replace('\\', "/");
            if name == MANIFEST {
                continue;
            }
            if [
                "-wal",
                "-shm",
                ".sqlite",
                ".db",
                ".pyc",
                ".pth",
                "direct_url.json",
                "profile.json",
                "runtime.json",
            ]
            .iter()
            .any(|s| name.ends_with(s))
                || files.insert(name, hash_file(&path)?).is_some()
            {
                return Err("Unexpected state in memory runtime".into());
            }
        } else {
            return Err("Unexpected link in memory runtime".into());
        }
    }
    Ok(())
}

pub fn manifest(dir: &Path, platform: &str) -> Result<Vec<u8>> {
    let mut files = BTreeMap::new();
    inventory(dir, dir, &mut files)?;
    let (lib, interpreter, extension) = match platform {
        "mac" => (
            "lib/python3.14/site-packages",
            "bin/python3.14",
            "mnemosyne_native.abi3.so",
        ),
        "windows" => ("Lib/site-packages", "python.exe", "mnemosyne_native.pyd"),
        _ => return Err("Unsupported memory runtime".into()),
    };
    let version = fs::read_to_string(dir.join("BUILD.txt"))?;
    if version.lines().next() != Some(&format!("Mnemosyne {VERSION}"))
        || version.lines().nth(2) != Some(platform)
        || fs::read_to_string(dir.join(lib).join("mnemosyne/_build_commit.txt"))?.trim() != REVISION
        || ![
            interpreter,
            "MNEMOSYNE-LICENSE.txt",
            "rust-licenses/PACKAGES.txt",
            &format!("{lib}/mnemosyne/mcp_server.py"),
            &format!("{lib}/{extension}"),
        ]
        .iter()
        .all(|p| files.contains_key(*p))
    {
        return Err("Incomplete or wrong Mnemosyne service".into());
    }
    Ok(serde_json::to_vec_pretty(&files)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reject_state_in_package() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("burnos-package-test-{}", std::process::id()));
        fs::create_dir(&dir)?;
        for name in [
            "burnos.db",
            "system.db-wal",
            "owner.sqlite",
            "memory.runtime.json",
            "profile.json",
            "site.pth",
        ] {
            fs::write(dir.join(name), "test")?;
            assert!(inventory(&dir, &dir, &mut BTreeMap::new()).is_err());
            fs::remove_file(dir.join(name))?;
        }
        fs::remove_dir(dir)?;
        Ok(())
    }
}
