//! One-time, offline migration from a stopped, device-local BurnOS SQLite
//! store. Never opens the old databases with the new engine. An upgrade of
//! the copy can therefore be abandoned without touching the original.
use burnos::{Result, hash_file, memory, store::private_dir};
use std::{
    collections::BTreeMap,
    env, fs,
    io::Read,
    path::{Path, PathBuf},
};

type Files = BTreeMap<PathBuf, String>;
fn manifest(parent: &Path) -> Result<Files> {
    let mut out = Files::new();
    let root = parent.join("memory");
    if !fs::symlink_metadata(&root)?.is_dir() {
        return Err("Expected an offline BurnOS memory directory".into());
    }
    for entry in fs::read_dir(&root)? {
        let item = entry?;
        let name = item
            .file_name()
            .into_string()
            .map_err(|_| "Invalid database path")?;
        if !item.file_type()?.is_file() {
            return Err("Unexpected directory or link in memory".into());
        }
        let base = name
            .strip_suffix("-wal")
            .or_else(|| name.strip_suffix("-shm"))
            .unwrap_or(&name);
        if !matches!(
            base,
            "burnos.db" | "system.db" | "skills.sqlite" | "t-4e24554aacc90086b7da75b409cfebc4.db"
        ) {
            return Err("Unexpected database or active journal. Use Mnemosyne to inspect this store before migrating.".into());
        }
        if !root.join(base).is_file() {
            return Err("Orphaned SQLite sidecar".into());
        }
        if name.ends_with("-shm") {
            continue;
        }
        if base == name {
            let mut magic = [0; 16];
            fs::File::open(item.path())?.read_exact(&mut magic)?;
            if &magic != b"SQLite format 3\0" {
                return Err("Expected a SQLite store".into());
            }
        }
        out.insert(Path::new("memory").join(name), hash_file(&item.path())?);
    }
    if !out.contains_key(Path::new("memory/burnos.db")) {
        return Err("Missing the original BurnOS database".into());
    }
    let runtime = parent.join("memory.runtime.json");
    match fs::symlink_metadata(&runtime) {
        Ok(s) if s.is_file() => {
            out.insert("memory.runtime.json".into(), hash_file(&runtime)?);
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        _ => return Err("Unexpected runtime metadata".into()),
    }
    if parent.join("objects").try_exists()? || parent.join("backups").try_exists()? {
        return Err("This store has additional object or backup state. Use the full Mnemosyne backup migration.".into());
    }
    Ok(out)
}

fn stage(source: &Path, dest: &Path, runtime: &Path) -> Result<(u64, usize)> {
    if dest.try_exists()? || dest.is_symlink() {
        return Err("Choose a new staging directory. Never replace a live memory store.".into());
    }
    let before = manifest(source)?;
    let parent = dest
        .parent()
        .ok_or("Choose a staging directory below the private profile")?;
    private_dir(parent)?;
    let build = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut build = build;
        build.mode(0o700).create(dest)?;
    }
    #[cfg(not(unix))]
    build.create(dest)?;
    // Leave a unique, unactivated staging directory on failure for review.
    private_dir(&dest.join("memory"))?;
    for name in before.keys() {
        let file = source.join(name);
        if !fs::symlink_metadata(&file)?.is_file() {
            return Err("Source changed".into());
        }
        let mut input = fs::File::open(file)?;
        let mut open = fs::OpenOptions::new();
        open.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            open.mode(0o600);
        }
        let mut output = open.open(dest.join(name))?;
        std::io::copy(&mut input, &mut output)?;
        output.sync_all()?;
    }
    if before != manifest(dest)? || before != manifest(source)? {
        return Err(
            "Memory changed while copying. Stop the legacy app and use a fresh staging path."
                .into(),
        );
    }
    let path = dest.join("memory");
    let result = memory::probe(runtime, &path)?;
    if result != memory::probe(runtime, &path)? || before != manifest(source)? {
        return Err(
            "Migration did not survive reopening. The original has not been changed.".into(),
        );
    }
    Ok(result)
}
fn main() -> Result<()> {
    let args = env::args_os().skip(1).collect::<Vec<_>>();
    let [source, dest, runtime] = args.as_slice() else {
        return Err(
            "memory_import STOPPED_LEGACY_PROFILE NEW_PRIVATE_STAGE PACKAGED_RUNTIME".into(),
        );
    };
    let (n, preferences) = stage(Path::new(source), Path::new(dest), Path::new(runtime))?;
    println!(
        "Verified a staged BurnOS memory store across two starts. {n} records, {preferences} authoritative profile entries. No contents printed. Activation is separate."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn refuses_unknown_tenants_live_journal_links_and_overwrite() -> Result<()> {
        let parent = std::env::temp_dir().join(format!("burnos-old-layout-{}", std::process::id()));
        let root = parent.join("memory");
        fs::create_dir_all(&root)?;
        fs::write(root.join("burnos.db"), b"SQLite format 3\0")?;
        assert_eq!(manifest(&parent)?.len(), 1);
        for name in ["unrelated.db", "burnos.db-journal", "system.db-wal"] {
            fs::write(root.join(name), b"sample")?;
            assert!(manifest(&parent).is_err());
            fs::remove_file(root.join(name))?;
        }
        assert!(stage(&parent, &root, &parent).is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("burnos.db"), root.join("system.db"))?;
            assert!(manifest(&parent).is_err())
        }
        fs::remove_dir_all(parent)?;
        Ok(())
    }
}
