//! Stage the one non-Rust service in a private, relocatable folder. Only
//! tracked files from the pinned Mnemosyne commit and its locked dependencies
//! are inputs. Neither the developer's Python nor their memory store ships.
#[path = "shared/memory_bundle.rs"]
mod bundle;
use burnos::{
    Result, hash_file,
    memory::{REVISION, VERSION},
};
use serde::Deserialize;
use std::{
    env,
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

const MAC: &str = "cpython-3.14.7-macos-aarch64-none";
const WIN: &str = "cpython-3.14.7-windows-x86_64-none";
const BUILD: &str = "20260901";
const MAC_TARGET: &str = "aarch64-apple-darwin";
const WIN_TARGET: &str = "x86_64-pc-windows-gnullvm";
const SOURCE: &str = "https://github.com/onfire7777/Mnemosyne";
const LOCK: &str = "16c1623510690d29aafc4b2d36a0ba54d260bb8a1a0ed237cb283450d94470e9";
const RUST_LOCK: &str = "e25da8af6df0182c6aa4d4f39429ed4fbc08c62d80fb9b077c5b69d7b01aa933";

fn run(cmd: &mut Command) -> Result<()> {
    let status = cmd.status()?;
    if !status.success() {
        return Err(format!("{:?} failed ({status})", cmd.get_program()).into());
    }
    Ok(())
}

fn check_lock(path: &Path, expected: &str) -> Result<()> {
    if hash_file(path)? != expected {
        return Err("Mnemosyne dependency lock changed".into());
    }
    Ok(())
}

fn stage_source(repo: &Path, base: &Path) -> Result<PathBuf> {
    let source = base.join("source");
    run(Command::new("git")
        .args(["clone", "--local", "--shared", "--no-checkout", "--"])
        .arg(repo.canonicalize()?)
        .arg(&source))?;
    run(Command::new("git").current_dir(&source).args([
        "-c",
        "core.autocrlf=false",
        "checkout",
        REVISION,
        "--",
        "src/mnemosyne",
        "uv.lock",
        "pyproject.toml",
        "rust/mnemosyne-native",
        "README.md",
        "LICENSE",
    ]))?;
    check_lock(&source.join("uv.lock"), LOCK)?;
    check_lock(&source.join("rust/mnemosyne-native/Cargo.lock"), RUST_LOCK)?;
    run(Command::new("uv").current_dir(&source).args([
        "--no-config",
        "export",
        "--frozen",
        "--no-dev",
        "--no-emit-project",
        "--no-header",
        "--quiet",
        "--format",
        "requirements-txt",
        "-o",
        "../runtime.txt",
    ]))?;
    Ok(source)
}

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Package>,
}
#[derive(Deserialize)]
struct Package {
    manifest_path: PathBuf,
    name: String,
    version: String,
    source: Option<String>,
    license: Option<String>,
    links: Option<String>,
    targets: Vec<Target>,
}
#[derive(Deserialize)]
struct Target {
    src_path: PathBuf,
}

fn rust_notices(native: &Path, out: &Path) -> Result<()> {
    let output = Command::new("cargo")
        .current_dir(native)
        .args(["metadata", "--locked", "--format-version", "1"])
        .output()?;
    if !output.status.success() {
        return Err("Cannot inspect the Mnemosyne native module".into());
    }
    let meta: Metadata = serde_json::from_slice(&output.stdout)?;
    let mut index = String::new();
    fs::create_dir(out)?;
    for p in meta.packages {
        if p.name == "mnemosyne-native" && p.source.is_none() {
            continue;
        }
        let dir = p.manifest_path.parent().ok_or("Invalid crate directory")?;
        if p.source.as_deref() != Some("registry+https://github.com/rust-lang/crates.io-index")
            || p.targets
                .iter()
                .any(|t| t.src_path.extension() != Some(OsStr::new("rs")))
            || p.links.as_deref().is_some_and(|name| {
                !matches!(
                    (p.name.as_str(), p.version.as_str(), name),
                    ("rayon-core", "1.13.0", "rayon-core")
                        | ("pyo3", "0.29.0", "pyo3-python")
                        | ("pyo3-ffi", "0.29.0", "python")
                )
            })
        {
            return Err(format!("Unreviewed native dependency {}", p.name).into());
        }
        let id = format!("{}-{}", p.name, p.version);
        let dest = out.join(&id);
        fs::create_dir(&dest)?;
        let mut license = false;
        for e in fs::read_dir(dir)? {
            let e = e?;
            let name = e.file_name().to_string_lossy().to_uppercase();
            if (name.starts_with("LICENSE")
                || name.starts_with("NOTICE")
                || name.starts_with("COPYING"))
                && e.file_type()?.is_file()
            {
                license |= !name.starts_with("NOTICE");
                fs::copy(e.path(), dest.join(e.file_name()))?;
            }
        }
        if !license {
            return Err(format!("Missing license for {id}").into());
        }
        index.push_str(&format!(
            "{} {} • {}\n",
            p.name,
            p.version,
            p.license.ok_or("Missing license expression")?
        ));
    }
    fs::write(out.join("PACKAGES.txt"), index)?;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Tree {
    Standard,
    Packages,
    Library,
    Module,
}
fn allowed(name: &str, tree: Tree) -> Result<bool> {
    if name == "__pycache__"
        || name.ends_with(".pyc")
        || name == "direct_url.json"
        || name == "uv_cache.json"
        || name == ".lock"
    {
        return Ok(false);
    }
    if name.ends_with(".pth") || name == "sitecustomize.py" || name == "usercustomize.py" {
        return Err("Unexpected Python startup hook".into());
    }
    match tree {
        Tree::Standard => Ok(!matches!(
            name,
            "site-packages"
                | "test"
                | "tests"
                | "idlelib"
                | "tkinter"
                | "ensurepip"
                | "venv"
                | "turtledemo"
                | "turtle.py"
                | "pydoc_data"
                | "__phello__"
                | "__hello__.py"
                | "libtommath.dll"
                | "itcl4.3.8"
        ) && ![
            "tcl",
            "tk9",
            "_test",
            "_tkinter",
            "_ctypes_test",
            "config-3.",
            "_sysconfigdata__",
            "_sysconfig_vars__",
            "_remote_debugging",
        ]
        .iter()
        .any(|s| name.starts_with(s))),
        Tree::Packages => match name {
            "bin" | "Scripts" => Ok(false),
            "_cffi_backend.cpython-314-darwin.so"
            | "_cffi_backend.cp314-win_amd64.pyd"
            | "cffi"
            | "cffi-2.0.0.dist-info"
            | "cryptography"
            | "cryptography-50.0.0.dist-info"
            | "pycparser"
            | "pycparser-3.0.dist-info"
            | "tzdata"
            | "tzdata-2026.2.dist-info" => Ok(true),
            _ => Err(format!("Unreviewed package {name}").into()),
        },
        Tree::Library => Ok(true),
        Tree::Module => Ok(name.ends_with(".py") || !name.contains('.')),
    }
}
fn copy(src: &Path, out: &Path, tree: Tree) -> Result<()> {
    fs::create_dir_all(out)?;
    for entry in fs::read_dir(src)? {
        let e = entry?;
        let name = e.file_name().into_string().map_err(|_| "Non UTF-8 file")?;
        if !allowed(&name, tree)? {
            continue;
        }
        let dest = out.join(&name);
        let kind = e.file_type()?;
        if kind.is_dir() {
            copy(
                &e.path(),
                &dest,
                if tree == Tree::Packages {
                    Tree::Library
                } else {
                    tree
                },
            )?;
        } else if kind.is_file() {
            fs::copy(e.path(), dest)?;
        } else {
            return Err(format!("Unexpected link in memory service {name}").into());
        }
    }
    Ok(())
}

fn extension(base: &Path, source: &Path, win: bool, site: &Path) -> Result<()> {
    let native = source.join("rust/mnemosyne-native");
    let target = if win { WIN_TARGET } else { MAC_TARGET };
    let out = base.join("native");
    let mut build = Command::new("cargo");
    build
        .current_dir(&native)
        .args([
            "rustc",
            "--locked",
            "--release",
            "--target",
            target,
            "--target-dir",
        ])
        .arg(&out)
        .env(
            "PYO3_PYTHON",
            base.join("py").join(MAC).join("bin/python3.14"),
        )
        .env_remove("PYO3_CONFIG_FILE")
        .env_remove("CARGO_ENCODED_RUSTFLAGS");
    let mut flags = format!("--remap-path-prefix={}=/build", base.display());
    if let Some(home) = env::var_os("HOME") {
        flags.push_str(&format!(
            "\x1f--remap-path-prefix={}=/host",
            Path::new(&home).display()
        ));
    }
    build.env("CARGO_ENCODED_RUSTFLAGS", flags);
    let (name, install) = if win {
        build
            .env("PYO3_CROSS_LIB_DIR", base.join("py").join(WIN).join("libs"))
            .env("PYO3_CROSS", "1")
            .env("PYO3_CROSS_PYTHON_VERSION", "3.14")
            .args(["--", "-Clink-arg=-Wl,--no-insert-timestamp"]);
        ("mnemosyne_native.dll", "mnemosyne_native.pyd")
    } else {
        build.args([
            "--",
            "-Clink-arg=-Wl,-install_name,@rpath/mnemosyne_native.abi3.so",
        ]);
        ("libmnemosyne_native.dylib", "mnemosyne_native.abi3.so")
    };
    run(&mut build)?;
    fs::copy(
        out.join(target).join("release").join(name),
        site.join(install),
    )?;
    Ok(())
}

fn stage_platform(base: &Path, source: &Path, win: bool) -> Result<()> {
    let (target, platform, stdlib, python) = if win {
        ("x86_64-pc-windows-msvc", "windows", "Lib", WIN)
    } else {
        (MAC_TARGET, "mac", "lib/python3.14", MAC)
    };
    let distribution = base.join("py").join(python);
    if fs::read_to_string(distribution.join("BUILD"))?.trim() != BUILD {
        return Err("Unexpected CPython standalone build".into());
    }
    let wheels = base.join(format!("wheels-{platform}"));
    run(Command::new("uv")
        .current_dir(base)
        .args([
            "--no-config",
            "pip",
            "install",
            "--python-version",
            "3.14",
            "--python-platform",
            target,
            "--only-binary",
            ":all:",
            "--link-mode",
            "copy",
            "--require-hashes",
            "-r",
            "runtime.txt",
            "--target",
        ])
        .arg(&wheels))?;
    let dest = base.join(platform).join("mnemosyne");
    fs::create_dir_all(&dest)?;
    if win {
        for file in [
            "python.exe",
            "python3.dll",
            "python314.dll",
            "vcruntime140.dll",
            "vcruntime140_1.dll",
            "LICENSE.txt",
        ] {
            fs::copy(distribution.join(file), dest.join(file))?;
        }
        copy(
            &distribution.join("DLLs"),
            &dest.join("DLLs"),
            Tree::Standard,
        )?;
    } else {
        fs::create_dir(dest.join("bin"))?;
        fs::copy(
            distribution.join("bin/python3.14"),
            dest.join("bin/python3.14"),
        )?;
    }
    copy(
        &distribution.join(stdlib),
        &dest.join(stdlib),
        Tree::Standard,
    )?;
    // uv writes its staging paths into build_time_vars. zoneinfo needs the
    // platform constants even in isolated mode. Omit the developer paths.
    if !win {
        let config = Path::new(stdlib).join("_sysconfigdata__darwin_darwin.py");
        let content = fs::read_to_string(distribution.join(&config))?;
        let absolute = distribution
            .to_str()
            .ok_or("Python directory must be UTF-8")?;
        let metadata = content.replace(absolute, ".");
        if metadata.contains("/Users/") || metadata.contains(base.to_string_lossy().as_ref()) {
            return Err("Personal path in Python metadata".into());
        }
        fs::write(dest.join(&config), metadata)?;
    }
    let site = dest.join(stdlib).join("site-packages");
    copy(&wheels, &site, Tree::Packages)?;
    copy(
        &source.join("src/mnemosyne"),
        &site.join("mnemosyne"),
        Tree::Module,
    )?;
    fs::write(
        site.join("mnemosyne/_build_commit.txt"),
        format!("{REVISION}\n"),
    )?;
    fs::copy(source.join("LICENSE"), dest.join("MNEMOSYNE-LICENSE.txt"))?;
    fs::copy(source.join("uv.lock"), dest.join("uv.lock"))?;
    extension(base, source, win, &site)?;
    rust_notices(
        &source.join("rust/mnemosyne-native"),
        &dest.join("rust-licenses"),
    )?;
    fs::write(
        dest.join("BUILD.txt"),
        format!(
            "Mnemosyne {VERSION}\n{SOURCE}/tree/{REVISION}\n{platform}\n{python} build {BUILD}\nhttps://github.com/astral-sh/python-build-standalone/releases/tag/{BUILD}\n\
        The memory service uses unmodified upstream modules plus its build stamp and the Rust mnemosyne-native module. See MNEMOSYNE-LICENSE.txt and rust-licenses. CPython's license is in LICENSE.txt on Windows or lib/python3.14/LICENSE.txt on Mac. Wheel licenses are under site-packages/*.dist-info/licenses.\n"
        ),
    )?;
    if !win && cfg!(target_os = "macos") {
        use burnos::memory::{Client, Operation, Reply};
        let scratch = base.join("empty-probe");
        let client = Client::start(dest.clone(), scratch.clone());
        let response = client
            .request(Operation::Status)?
            .recv_timeout(std::time::Duration::from_secs(30))??;
        if !matches!(response, Reply::Ready { .. }) {
            return Err("Memory service check failed".into());
        }
        drop(client);
        fs::remove_dir_all(scratch)?;
    }
    fs::write(
        dest.join(bundle::MANIFEST),
        bundle::manifest(&dest, platform)?,
    )?;
    println!("Prepared {}", dest.display());
    Ok(())
}

fn main() -> Result<()> {
    let args = env::args_os().skip(1).collect::<Vec<_>>();
    let [repo, base] = args.as_slice() else {
        return Err("memory_pack MNEMOSYNE_GIT_CHECKOUT NEW_STAGING_DIRECTORY".into());
    };
    fs::create_dir(base)?;
    let base = fs::canonicalize(base)?;
    let source = stage_source(Path::new(repo), &base)?;
    run(Command::new("uv").current_dir(&base).args([
        "--no-config",
        "python",
        "install",
        "--no-bin",
        "--no-registry",
        "--install-dir",
        "py",
        MAC,
        WIN,
    ]))?;
    for win in [false, true] {
        stage_platform(&base, &source, win)?
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exclude_installers_caches_and_other_modules() {
        for name in [
            "pip",
            "httpx",
            "project.egg",
            "extra.pth",
            "sitecustomize.py",
            "another-1.0.dist-info",
        ] {
            assert!(allowed(name, Tree::Packages).is_err())
        }
        for name in [
            "config-3.14-darwin",
            "site-packages",
            "ensurepip",
            "idlelib",
            "tkinter",
            "__pycache__",
            "_tkinter.pyd",
            "_sysconfigdata__darwin_darwin.py",
        ] {
            assert!(!allowed(name, Tree::Standard).unwrap())
        }
        assert!(!allowed("direct_url.json", Tree::Library).unwrap());
        assert!(!allowed("owner.db", Tree::Module).unwrap());
        assert!(allowed("mcp_server.py", Tree::Module).unwrap());
        assert!(allowed("_cffi_backend.cp314-win_amd64.pyd", Tree::Packages).unwrap());
    }
}
