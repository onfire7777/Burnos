//! Dependency boundary checks against the manifest, lockfile and source tree.

use burnos::Result;
use std::{
    fs,
    path::{Path, PathBuf},
};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn walk_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let ty = entry.file_type()?;
        if ty.is_dir() {
            let name = entry.file_name();
            if name == ".git" || name == "target" {
                continue;
            }
            walk_files(&path, out)?;
        } else if ty.is_file() {
            out.push(path);
        }
    }
    Ok(())
}

#[test]
fn rust_anything_is_never_a_dependency() -> Result<()> {
    let root = repo_root();
    let cargo_toml = fs::read_to_string(root.join("Cargo.toml"))?;
    let cargo_lock = fs::read_to_string(root.join("Cargo.lock"))?;
    for needle in [
        "rust-anything",
        "rust_anything",
        "erkamyaman",
        "js-compat",
        "js_compat",
    ] {
        assert!(
            !cargo_toml.to_ascii_lowercase().contains(needle),
            "Cargo.toml must not reference {needle}"
        );
        assert!(
            !cargo_lock.to_ascii_lowercase().contains(needle),
            "Cargo.lock must not reference {needle}"
        );
    }

    for sub in ["src", "cpu", "vendor"] {
        let mut files = Vec::new();
        walk_files(&root.join(sub), &mut files)?;
        for file in files {
            let text = fs::read_to_string(&file)?;
            let low = text.to_ascii_lowercase();
            for needle in [
                "rust-anything",
                "rust_anything",
                "erkamyaman",
                "js-compat",
                "js_compat",
            ] {
                assert!(
                    !low.contains(needle),
                    "{} must not depend on or embed {needle}",
                    file.display()
                );
            }
        }
    }
    Ok(())
}

#[test]
fn lockfile_contains_no_foreign_build_bridge_crates_or_git_sources() -> Result<()> {
    let root = repo_root();
    let cargo_lock = fs::read_to_string(root.join("Cargo.lock"))?;
    let forbidden = [
        "name = \"cc\"",
        "name = \"cmake\"",
        "name = \"bindgen\"",
        "name = \"pkg-config\"",
        "name = \"cxx\"",
        "name = \"cxx-build\"",
        "name = \"pyo3\"",
        "name = \"rusty_v8\"",
        "name = \"v8\"",
        "name = \"deno_core\"",
    ];
    for entry in forbidden {
        assert!(
            !cargo_lock.contains(entry),
            "Cargo.lock must not pull in foreign build/runtime bridge crate: {entry}"
        );
    }
    assert!(
        !cargo_lock.contains("source = \"git+"),
        "Cargo.lock must not depend on unreviewed Git sources"
    );
    Ok(())
}
