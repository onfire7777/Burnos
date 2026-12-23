//! Audit the exact release dependency set, and optionally inspect built executables.
//! Run from the repository root. See docs/v2/DEPENDENCIES.md for the review process.
#![forbid(unsafe_code)]

use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const CRATES_IO: &str = "registry+https://github.com/rust-lang/crates.io-index";
// Reviewed snapshots. A mismatch is an instruction to inspect the diff, never to
// accept a new manifest automatically. The tool has no update or bypass switch.
const LOCK: &str = "d0b61559f1038618120c8c84201e16114b83fa8be6e359232ce2c57185cfed0c";
const TARGETS: [(&str, &str); 2] = [
    (
        "aarch64-apple-darwin",
        "5a3d684ae64781e98c83447b5cd91565819f8039d237aab6fcdc03ddeeac472c",
    ),
    (
        "x86_64-pc-windows-gnullvm",
        "681c6b4fb2eca994db8e58a67c8b672503d2b9138aeca204024e9a4cdebe0605",
    ),
];

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Package>,
    workspace_root: PathBuf,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    version: String,
    source: Option<String>,
    manifest_path: PathBuf,
    targets: Vec<Target>,
    license: Option<String>,
    repository: Option<String>,
    links: Option<String>,
}

#[derive(Deserialize)]
struct Target {
    kind: Vec<String>,
    src_path: PathBuf,
}

impl Package {
    fn id(&self) -> String {
        format!("{} v{}", self.name, self.version)
    }
    fn dir(&self) -> Result<&Path> {
        self.manifest_path
            .parent()
            .ok_or_else(|| "No manifest directory".into())
    }

    fn check(&self, root: &Path) -> Result<()> {
        let id = self.id();
        if let Some(links) = &self.links
            && !(links == "rayon-core" && id == "rayon-core v1.13.0")
        {
            return Err(format!("{id} declares an unreviewed native link to {links}").into());
        }
        if let Some(license) = &self.license {
            check_spdx_policy(&id, license)?;
        } else {
            return Err(format!("Missing license for {id}").into());
        }
        let local = match self.name.as_str() {
            "burnos" => Some(root.to_owned()),
            "alacritty_terminal" => Some(root.join("vendor/alacritty-terminal")),
            "argus-dom" | "argus-html" => Some(root.join("vendor").join(&self.name)),
            "frink-cuda" => Some(root.join("cpu/cuda")),
            "frink-metal" => Some(root.join("cpu/metal")),
            "frink-vulkan" => Some(root.join("cpu/vulkan")),
            _ => None,
        };
        match (local, self.source.as_deref()) {
            (Some(path), None) if path == self.dir()? => {}
            (None, Some(CRATES_IO)) => {}
            _ => return Err(format!("Unexpected source of {id}").into()),
        }
        for target in &self.targets {
            if target.src_path.extension().is_none_or(|s| s != "rs") {
                return Err(format!("Non-Rust source target declared by {id}").into());
            }
            if self.source.is_none() && target.kind.iter().any(|s| s == "custom-build") {
                return Err(format!("Unexpected build script in {id}").into());
            }
        }
        Ok(())
    }
}

fn cargo(args: &[&str]) -> Result<Vec<u8>> {
    let out = Command::new(env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
        .args(args)
        .args(["--locked", "--offline", "--color", "never"])
        .output()?;
    if !out.status.success() {
        return Err(format!(
            "cargo {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    Ok(out.stdout)
}

// tree selects actual normal and build edges. Metadata alone can include
// platform- or feature-inactive optional packages.
fn release_tree(target: &str) -> Result<BTreeMap<String, BTreeSet<String>>> {
    let output = cargo(&[
        "tree",
        "-p",
        "burnos",
        "--target",
        target,
        "-e",
        "normal,build",
        "--prefix",
        "none",
        "--no-dedupe",
        "--format",
        "{p}|{f}",
    ])?;
    let mut tree: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
    for row in std::str::from_utf8(&output)?.lines() {
        let (label, features) = row.rsplit_once('|').ok_or("Unexpected cargo tree output")?;
        // Drop display-only path and proc-macro labels. Source identity and
        // crate type come from metadata, and duplicate name/version IDs fail.
        let (id, _) = label.split_once(" (").unwrap_or((label, ""));
        let features = features
            .split(',')
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
            .join(",");
        tree.entry(id.to_owned()).or_default().insert(features);
    }
    Ok(tree)
}

fn hash_part(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

fn digest_files(root: &Path, path: &Path, hash: &mut Sha256, local: bool) -> Result<()> {
    if path.is_symlink() {
        return Err(format!("Unexpected dependency link at {}", path.display()).into());
    }
    if path.is_dir() {
        let mut entries = fs::read_dir(path)?
            .map(|r| r.map(|entry| entry.path()))
            .collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(|p| p.to_string_lossy().replace('\\', "/"));
        for child in entries {
            // Cargo's own cache marker is generated after unpacking.
            if path == root && !local && child.file_name().is_some_and(|s| s == ".cargo-ok") {
                continue;
            }
            digest_files(root, &child, hash, local)?;
        }
    } else if path.is_file() {
        let relative = path
            .strip_prefix(root)?
            .to_str()
            .ok_or("Non-Unicode dependency path")?
            .replace('\\', "/");
        hash_part(hash, relative.as_bytes());
        let bytes = if local {
            // Local source checkouts may be CRLF on Windows.
            fs::read_to_string(path)?.replace("\r\n", "\n").into_bytes()
        } else {
            fs::read(path)?
        };
        hash_part(hash, &bytes);
    } else {
        return Err(format!("Irregular dependency file at {}", path.display()).into());
    }
    Ok(())
}

#[derive(Default)]
struct Audit {
    packages: BTreeMap<String, (Package, String)>,
}

impl Audit {
    fn graph(&mut self, target: &str, list: bool) -> Result<String> {
        let metadata: Metadata = serde_json::from_slice(&cargo(&[
            "metadata",
            "--filter-platform",
            target,
            "--format-version",
            "1",
        ])?)?;
        let tree = release_tree(target)?;
        let mut packages = BTreeMap::new();
        for package in metadata.packages {
            let id = package.id();
            if tree.contains_key(&id) && packages.insert(id.clone(), package).is_some() {
                return Err(format!("Duplicate source for {id}").into());
            }
        }
        let mut scripts = 0;
        let mut macros = 0;
        let mut graph = Sha256::new();
        for (id, features) in &tree {
            let p = packages
                .remove(id)
                .ok_or_else(|| format!("{id} missing in Cargo metadata"))?;
            p.check(&metadata.workspace_root)?;
            if p.name == "burnos" {
                continue;
            }
            for target in &p.targets {
                scripts += usize::from(target.kind.iter().any(|k| k == "custom-build"));
                macros += usize::from(target.kind.iter().any(|k| k == "proc-macro"));
            }
            let (known, digest) = match self.packages.entry(id.clone()) {
                std::collections::btree_map::Entry::Occupied(e) => {
                    if e.get().0.manifest_path != p.manifest_path {
                        return Err(format!("Different source across targets for {id}").into());
                    }
                    e.into_mut()
                }
                std::collections::btree_map::Entry::Vacant(e) => {
                    let mut h = Sha256::new();
                    digest_files(p.dir()?, p.dir()?, &mut h, p.source.is_none())?;
                    e.insert((p, hex(&h.finalize())))
                }
            };
            let line = format!("{id} {digest} {features:?}");
            if list {
                println!(
                    "{target} {line} {}",
                    known.repository.as_deref().unwrap_or("local")
                );
            }
            hash_part(&mut graph, line.as_bytes());
        }
        let digest = hex(&graph.finalize());
        println!(
            "{target} • {} dependencies • {scripts} build scripts • {macros} macro crates • {digest}",
            tree.len() - 1
        );
        Ok(digest)
    }
}

fn main() -> Result<()> {
    let mut list = false;
    let mut output = None;
    let mut binaries = Vec::new();
    let mut args = env::args_os().skip(1);
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--list") => list = true,
            Some("--notices") if output.is_none() => {
                output = Some(PathBuf::from(
                    args.next().ok_or("Name a new notices folder")?,
                ))
            }
            Some("--binary") => binaries.push(PathBuf::from(
                args.next().ok_or("Name the executable to check")?,
            )),
            _ => return Err("Use audit [--list] [--notices NEW_DIR] [--binary FILE]...".into()),
        }
    }
    let mut audit = Audit::default();
    let lock = fs::read_to_string("Cargo.lock")?.replace("\r\n", "\n");
    let lock = hex(&Sha256::digest(lock.as_bytes()));
    let mut verified = lock == LOCK;
    println!("Cargo.lock • {lock}");
    for (target, expected) in TARGETS {
        verified &= audit.graph(target, list)? == expected;
    }
    if !verified {
        return Err("Unreviewed lockfile, features, or source changes".into());
    }
    for path in binaries {
        audit_binary(&path)?;
    }
    if let Some(dir) = output {
        notices(&audit, &dir)?;
    }
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

// Read load commands and import directories directly, without external tools.
// Only the two executable formats we produce are supported.
fn word(data: &[u8], offset: usize) -> Result<usize> {
    let bytes = data.get(offset..offset + 4).ok_or("Truncated executable")?;
    Ok(u32::from_le_bytes(bytes.try_into()?) as usize)
}

fn c_string(data: &[u8], offset: usize) -> Result<&str> {
    let rest = data.get(offset..).ok_or("Bad import offset")?;
    let end = rest
        .iter()
        .position(|&b| b == 0)
        .ok_or("Unterminated import name")?;
    Ok(std::str::from_utf8(&rest[..end])?)
}

fn mach_imports(data: &[u8]) -> Result<Vec<&str>> {
    if word(data, 0)? != 0xfeedfacf
        || !matches!(word(data, 4)?, 0x0100000c | 0x01000007)
        || word(data, 12)? != 2
    {
        return Err("Expected a thin Apple Silicon or Intel Mach-O executable".into());
    }
    let mut commands = data
        .get(32..32 + word(data, 20)?)
        .ok_or("Truncated load commands")?;
    let mut imports = Vec::new();
    for _ in 0..word(data, 16)? {
        let opcode = word(commands, 0)? & 0x7fffffff;
        let len = word(commands, 4)?;
        if len < 8 || len > commands.len() {
            return Err("Invalid load command length".into());
        }
        let (cmd, rest) = commands.split_at(len);
        match opcode {
            0x0c | 0x18 | 0x1f | 0x20 | 0x23 => imports.push(c_string(cmd, word(cmd, 8)?)?),
            0x3a => return Err("Unreviewed lazy dylib information".into()),
            _ => {}
        }
        commands = rest;
    }
    if !commands.is_empty() {
        return Err("Inconsistent Mach-O header".into());
    }
    Ok(imports)
}

fn pe_imports(data: &[u8]) -> Result<Vec<&str>> {
    let pe = word(data, 0x3c)?;
    let file = pe + 4;
    let opt = file + 20;
    let short = |i| word(data, i).map(|n| n & 0xffff);
    if word(data, pe)? != 0x4550 || short(file)? != 0x8664 || short(opt)? != 0x20b {
        return Err("Expected a Windows x64 PE32+ executable".into());
    }
    let n_sections = short(file + 2)?;
    let opt_len = short(file + 16)?;
    if opt_len < 224 || word(data, opt + 108)? < 14 || word(data, opt + 216)? != 0 {
        return Err("Unsupported optional header or delayed DLL imports".into());
    }
    // Map a virtual address to a raw, file-backed region of its section.
    let sections = opt + opt_len;
    let resolve = |rva: usize| -> Result<&[u8]> {
        for n in 0..n_sections {
            let section = sections + 40 * n;
            let start = word(data, section + 12)?;
            let size = word(data, section + 16)?;
            if rva >= start && rva - start < size {
                let file_at = word(data, section + 20)?;
                return data
                    .get(file_at + (rva - start)..file_at + size)
                    .ok_or_else(|| "Bad executable section".into());
            }
        }
        Err("Missing PE import address".into())
    };
    let dir = resolve(word(data, opt + 120)?)?;
    let len = word(data, opt + 124)?;
    let mut imports = Vec::new();
    for desc in dir
        .get(..len)
        .ok_or("Truncated PE imports")?
        .as_chunks::<20>()
        .0
    {
        if desc.iter().all(|&v| v == 0) {
            return Ok(imports);
        }
        imports.push(c_string(resolve(word(desc, 12)?)?, 0)?);
    }
    Err("No import terminator".into())
}

fn os_import(name: &str) -> bool {
    if let Some(fw) = name.strip_prefix("/System/Library/Frameworks/") {
        let Some((framework, rest)) = fw.split_once(".framework/Versions/") else {
            return false;
        };
        return matches!(
            framework,
            "Accelerate"
                | "ApplicationServices"
                | "AppKit"
                | "AudioToolbox"
                | "CoreAudio"
                | "CoreFoundation"
                | "CoreGraphics"
                | "Foundation"
                | "Security"
                | "AVFoundation"
                | "AVFAudio"
                | "QuartzCore"
                | "Carbon"
        ) && rest
            .split_once('/')
            .is_some_and(|(rev, n)| matches!(rev, "A" | "B" | "C" | "Current") && n == framework);
    }
    matches!(
        name,
        "/usr/lib/libSystem.B.dylib" | "/usr/lib/libiconv.2.dylib" | "/usr/lib/libobjc.A.dylib"
    ) || matches!(
        name.to_ascii_lowercase().as_str(),
        "bcryptprimitives.dll"
            | "kernel32.dll"
            | "ntdll.dll"
            | "ole32.dll"
            | "oleaut32.dll"
            | "propsys.dll"
            | "oleacc.dll"
            | "uiautomationcore.dll"
            | "combase.dll"
            | "credui.dll"
            | "user32.dll"
            | "userenv.dll"
            | "gdi32.dll"
            | "winmm.dll"
            | "advapi32.dll"
            | "winhttp.dll"
            | "dwmapi.dll"
            | "shcore.dll"
            | "shell32.dll"
            | "comctl32.dll"
            | "ws2_32.dll"
            | "api-ms-win-core-synch-l1-2-0.dll"
            | "api-ms-win-crt-stdio-l1-1-0.dll"
            | "api-ms-win-crt-locale-l1-1-0.dll"
            | "api-ms-win-crt-runtime-l1-1-0.dll"
            | "api-ms-win-crt-math-l1-1-0.dll"
            | "api-ms-win-crt-heap-l1-1-0.dll"
            | "api-ms-win-crt-private-l1-1-0.dll"
            | "api-ms-win-crt-string-l1-1-0.dll"
            | "api-ms-win-crt-environment-l1-1-0.dll"
            | "api-ms-win-crt-filesystem-l1-1-0.dll"
            | "api-ms-win-crt-convert-l1-1-0.dll"
    )
}

fn check_code(data: &[u8]) -> Result<()> {
    // Match a complete SPIR-V version field as well as the magic. One random
    // 32-bit word alone can occur in voice data.
    for i in 0..data.len() {
        let at = &data[i..];
        let marker = match data[i] {
            3 if at.len() >= 20 && at[..4] == [3, 2, 35, 7] && at[4] == 0 && at[6..8] == [1, 0] => {
                "SPIR-V"
            }
            b'_' if at.starts_with(b"__global__ void ") || at.starts_with(b"__device__ ") => "CUDA",
            b'#' if at.starts_with(b"#include <metal_stdlib>") => "Metal",
            _ => continue,
        };
        return Err(format!("Unexpected {marker} payload at file offset {i}").into());
    }
    Ok(())
}

fn audit_binary(path: &Path) -> Result<()> {
    let data = fs::read(path)?;
    let windows = data.starts_with(b"MZ");
    let imports = if windows {
        pe_imports(&data)?
    } else {
        mach_imports(&data)?
    };
    if imports.is_empty() {
        return Err("Expected OS imports".into());
    }
    for name in &imports {
        if windows == name.starts_with('/') || !os_import(name) {
            return Err(format!("Unreviewed native dependency {name}").into());
        }
    }
    check_code(&data)?;
    println!(
        "{} • {} OS imports • {}",
        path.display(),
        imports.len(),
        hex(&Sha256::digest(&data))
    );
    for name in imports {
        println!("    {name}");
    }
    Ok(())
}

const DATA_NOTICES: &str = r#"Voice and model data

Local speech uses hexgrad Kokoro v0.19 English model parameters and the
original 11 voice styles from the export distributed by sherpa-onnx.
https://huggingface.co/hexgrad/kLegacy/tree/d0acca3b0748cae52e0a14a28ad03515002ff22f/v0.19
https://github.com/k2-fsa/sherpa-onnx/releases/download/tts-models/kokoro-en-v0_19.tar.bz2
Apache License 2.0. See Apache-2.0.txt. Only model.onnx and voices.bin are used.
The fixed prompt clips are rendered by the Rust app at package time.

The English pronunciation dictionary, tagger, tokenizer rules and neural
fallback come from loqui-g2p 0.4.0. See its NOTICE and data license.
https://github.com/Awakened-Labs/loqui/tree/717691aadf67408c85d87dc33e5d1d77b2ea4b4d/crates/loqui-g2p
Other components of the upstream loqui application are outside this build.

Local speech detection uses Silero VAD v6.2.0, MIT, Silero Team.
https://github.com/snakers4/silero-vad
https://huggingface.co/ggml-org/whisper-vad/tree/9ffd54a1e1ee413ddf265af9913beaf518d1639b
The GGML conversion supplies weights only. See Silero-MIT.txt.

For comparison and test recordings BurnOS embeds the US English dictionary, language data, kal, kal16 and slt
voices supplied by flite-rs 0.3.0. See flite-rs-0.3.0/NOTICE and
flite-rs-0.3.0/THIRD-PARTY-LICENSES.md for attribution, data conversions
and the Carnegie Mellon University and University of Edinburgh terms.

For the local speech pack, NVIDIA Parakeet-TDT-0.6B-v3 is licensed under
Creative Commons Attribution 4.0 International.
https://creativecommons.org/licenses/by/4.0/
https://huggingface.co/nvidia/parakeet-tdt-0.6b-v3/tree/541d1f99c6b0c3cd0b11a95167540bb8edefd82b
BurnOS uses Telmo to convert NVIDIA's Q8_0 GGUF and tokenizer to a local
inference pack. The weights are repackaged, with no new training.
See telmo-0.5.2/NOTICE for further details.

English speech intent uses sentence-transformers/all-MiniLM-L6-v2.
GGUF Q8_0 conversion by Second State. See Apache-2.0.txt.
https://huggingface.co/sentence-transformers/all-MiniLM-L6-v2
https://huggingface.co/second-state/All-MiniLM-L6-v2-Embedding-GGUF/tree/544f204f2eaa2d71361ffc74d6df7170285b286a
BurnOS fits separate intent and span weights on synthetic examples.

For local Qwen3-0.6B or Qwen3-1.7B data, the Qwen team's model license is
Apache License 2.0. See Apache-2.0.txt. The GGUF files are external data assets.
https://huggingface.co/Qwen/Qwen3-0.6B
https://huggingface.co/Qwen/Qwen3-1.7B
https://ollama.com/library/qwen3:0.6b
https://ollama.com/library/qwen3:1.7b
Only GGUF data is used. No Ollama executable or service is included.
User-supplied model files carry their own terms.
"#;

const PERMISSIVE: [&str; 8] = [
    "0BSD",
    "Apache-2.0",
    "BSD-2-Clause",
    "BSD-3-Clause",
    "MIT",
    "Unicode-3.0",
    "Unlicense",
    "Zlib",
];

// SPDX precedence: parentheses, then WITH, then AND, then OR. A license that is
// not listed above fails until someone reviews it. Two older crates still use
// Cargo's legacy slash, which means OR.
fn check_spdx_policy(id: &str, expr: &str) -> Result<()> {
    fn any(t: &mut &[&str]) -> Option<bool> {
        let mut ok = all(t)?;
        while let Some(("OR", rest)) = t.split_first().map(|(a, b)| (*a, b)) {
            *t = rest;
            ok |= all(t)?;
        }
        Some(ok)
    }
    fn all(t: &mut &[&str]) -> Option<bool> {
        let mut ok = one(t)?;
        while let Some(("AND", rest)) = t.split_first().map(|(a, b)| (*a, b)) {
            *t = rest;
            ok &= one(t)?;
        }
        Some(ok)
    }
    fn one(t: &mut &[&str]) -> Option<bool> {
        let (name, rest) = t.split_first()?;
        *t = rest;
        if *name == "(" {
            let ok = any(t)?;
            let (")", rest) = t.split_first().map(|(a, b)| (*a, b))? else {
                return None;
            };
            *t = rest;
            return Some(ok);
        }
        if matches!(*name, ")" | "OR" | "AND" | "WITH") {
            return None;
        }
        let mut ok = PERMISSIVE.contains(name);
        if let Some(("WITH", rest)) = t.split_first().map(|(a, b)| (*a, b)) {
            let (exception, rest) = rest.split_first()?;
            ok &= *exception == "LLVM-exception";
            *t = rest;
        }
        Some(ok)
    }
    let spaced = expr
        .replace('/', " OR ")
        .replace('(', " ( ")
        .replace(')', " ) ");
    let words = spaced.split_whitespace().collect::<Vec<_>>();
    let mut rest = words.as_slice();
    match any(&mut rest) {
        Some(true) if rest.is_empty() => Ok(()),
        Some(false) if rest.is_empty() => {
            Err(format!("{id} has no reviewed permissive license option in {expr}").into())
        }
        _ => Err(format!("Unreadable license expression for {id}: {expr}").into()),
    }
}

fn collect_license_files(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let mut entries = fs::read_dir(dir)?
        .map(|r| r.map(|e| e.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort();
    for path in entries {
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            // Skip test/benchmark/example trees that are never compiled into release targets.
            if matches!(
                name.as_str(),
                "tests" | "benches" | "examples" | "testing-tools" | "tools"
            ) {
                continue;
            }
            collect_license_files(root, &path, out)?;
        } else if meta.is_file() {
            let Some(label) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let upper = label.to_ascii_uppercase();
            if upper.starts_with("LICENSE")
                || upper.starts_with("NOTICE")
                || matches!(
                    upper.as_str(),
                    "UNLICENSE" | "COPYING" | "THIRD-PARTY-LICENSES.MD"
                )
            {
                let rel = path.strip_prefix(root)?.to_path_buf();
                if !out.contains(&rel) {
                    out.push(rel);
                }
            }
        }
    }
    Ok(())
}

#[derive(Deserialize)]
struct VcsInfo {
    git: Option<VcsGit>,
    path_in_vcs: Option<String>,
}

#[derive(Deserialize)]
struct VcsGit {
    sha1: String,
}

fn read_vcs_origin(dir: &Path) -> Result<Option<String>> {
    let path = dir.join(".cargo_vcs_info.json");
    if !path.is_file() {
        return Ok(None);
    }
    let info: VcsInfo = serde_json::from_slice(&fs::read(path)?)?;
    let Some(git) = info.git else {
        return Ok(None);
    };
    let path_in_vcs = info.path_in_vcs.unwrap_or_default();
    if path_in_vcs.is_empty() {
        Ok(Some(git.sha1))
    } else {
        Ok(Some(format!("{} (path: {path_in_vcs})", git.sha1)))
    }
}

fn extract_source_notice(content: &str) -> Option<(Option<String>, String)> {
    let normalized = content.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed.is_empty() || trimmed.starts_with("#![") || trimmed.starts_with("use ") {
            i += 1;
        } else {
            break;
        }
    }

    let mut in_block = false;
    let mut is_inner_doc = false;
    let mut has_copyright = false;
    let mut origin = None;
    let mut raw = Vec::new();

    while i < lines.len() {
        let trimmed = lines[i].trim();
        if !in_block && trimmed.is_empty() {
            if has_copyright {
                let mut next = i + 1;
                while next < lines.len() && lines[next].trim().is_empty() {
                    next += 1;
                }
                if next >= lines.len() {
                    break;
                }
                let next_trimmed = lines[next].trim();
                let next_is_comment =
                    next_trimmed.starts_with("//") || next_trimmed.starts_with("/*");
                let next_is_inner_doc =
                    next_trimmed.starts_with("//!") || next_trimmed.starts_with("/*!");
                if !next_is_comment || (!is_inner_doc && next_is_inner_doc) {
                    break;
                }
            }
            raw.push(String::new());
            i += 1;
            continue;
        }

        let clean = if in_block {
            let body = if let Some((before, _)) = trimmed.split_once("*/") {
                in_block = false;
                before.trim()
            } else {
                trimmed
            };
            let body = body.strip_prefix('*').unwrap_or(body);
            body.strip_prefix(' ').unwrap_or(body).trim_end().to_owned()
        } else if let Some(rest) = trimmed.strip_prefix("/*") {
            let body = if let Some((before, _)) = rest.split_once("*/") {
                before.trim()
            } else {
                in_block = true;
                rest.trim()
            };
            body.strip_prefix(' ').unwrap_or(body).trim_end().to_owned()
        } else if trimmed.starts_with("//") {
            if raw.is_empty() && trimmed.starts_with("//!") {
                is_inner_doc = true;
            }
            let body = trimmed
                .strip_prefix("//!")
                .or_else(|| trimmed.strip_prefix("//-"))
                .or_else(|| trimmed.strip_prefix("//"))
                .unwrap_or(trimmed);
            let body = body.strip_suffix("*/").unwrap_or(body);
            body.strip_prefix(' ').unwrap_or(body).trim_end().to_owned()
        } else {
            break;
        };

        let clean_lower = clean.to_ascii_lowercase();
        if origin.is_none() && clean_lower.starts_with("origin:") {
            origin = Some(clean.clone());
        } else {
            if clean_lower.contains("copyright") {
                has_copyright = true;
            }
            let is_sun_end = has_copyright && clean.len() >= 10 && clean.bytes().all(|b| b == b'=');
            raw.push(clean);
            if is_sun_end {
                i += 1;
                if in_block {
                    while i < lines.len() && in_block {
                        if lines[i].contains("*/") {
                            in_block = false;
                        }
                        i += 1;
                    }
                } else {
                    // Capture trailing attribution lines immediately following a `//` Sun box
                    // (for example, `Optimized by Bruce D. Evans.` in libm's `rem_pio2.rs`).
                    let mut j = i;
                    while j < lines.len() {
                        let t = lines[j].trim();
                        if !t.starts_with("//") {
                            break;
                        }
                        let tail = t.strip_prefix("//").unwrap_or(t);
                        let tail = tail.strip_suffix("*/").unwrap_or(tail).trim();
                        if tail.is_empty() {
                            j += 1;
                            continue;
                        }
                        if tail.contains("Bruce D. Evans") {
                            raw.push(String::new());
                            raw.push(tail.to_owned());
                            j += 1;
                            continue;
                        }
                        break;
                    }
                }
                break;
            }
        }
        i += 1;
    }

    if !has_copyright {
        return None;
    }

    let mut out = Vec::new();
    for line in raw {
        if line.is_empty() {
            if !out.is_empty() && !out.last().is_some_and(String::is_empty) {
                out.push(line);
            }
        } else {
            out.push(line);
        }
    }
    while out.last().is_some_and(String::is_empty) {
        out.pop();
    }
    Some((origin, out.join("\n")))
}

fn collect_rust_sources(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let mut entries = fs::read_dir(dir)?
        .map(|r| r.map(|e| e.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort();
    for path in entries {
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            collect_rust_sources(root, &path, out)?;
        } else if meta.is_file() && path.extension().is_some_and(|e| e == "rs") {
            out.push(path.strip_prefix(root)?.to_path_buf());
        }
    }
    Ok(())
}

fn collect_source_notices(
    id: &str,
    repo: &str,
    crate_dir: &Path,
    paths: Option<&[&str]>,
) -> Result<Option<String>> {
    let files = match paths {
        Some(list) => list.iter().map(PathBuf::from).collect::<Vec<_>>(),
        None => {
            let src = crate_dir.join("src");
            if !src.is_dir() {
                return Ok(None);
            }
            let mut found = Vec::new();
            collect_rust_sources(crate_dir, &src, &mut found)?;
            found.sort();
            found
        }
    };

    let mut grouped: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for rel in files {
        let full = crate_dir.join(&rel);
        let content = fs::read_to_string(&full)?;
        let Some((origin, body)) = extract_source_notice(&content) else {
            continue;
        };
        let rel_display = rel.to_string_lossy().replace('\\', "/");
        let entry = match origin {
            Some(orig) => format!("{rel_display} ({orig})"),
            None => rel_display,
        };
        grouped.entry(body).or_default().push(entry);
    }

    if grouped.is_empty() {
        return Ok(None);
    }

    let mut sections: Vec<(Vec<String>, String)> = grouped
        .into_iter()
        .map(|(body, mut sources)| {
            sources.sort();
            (sources, body)
        })
        .collect();
    sections.sort_by(|a, b| a.0.cmp(&b.0));

    let mut doc = format!("Source notices extracted from {id}\nRepository: {repo}\n");
    if let Some(vcs) = read_vcs_origin(crate_dir)? {
        doc.push_str(&format!("Pinned revision: {vcs}\n"));
    }
    for (sources, body) in sections {
        doc.push_str(
            "\n------------------------------------------------------------------------\n",
        );
        doc.push_str("Files:\n");
        for source in sources {
            doc.push_str(&format!("- {source}\n"));
        }
        doc.push('\n');
        doc.push_str(&body);
        doc.push('\n');
    }
    Ok(Some(doc))
}

fn verify_required_notices(out: &Path) -> Result<()> {
    let required: [(&str, &[&str]); 8] = [
        (
            "regex-syntax-0.8.12/src/unicode_tables/LICENSE-UNICODE",
            &["UNICODE"],
        ),
        (
            "minijinja-2.24.0/src/vendor/self_cell/LICENSE",
            &["Apache License"],
        ),
        (
            "libm-0.2.16/SOURCE-NOTICES.txt",
            &[
                "dfd2203a4d6110820ad7bb65cafe1bf331a03a3d",
                "src/math/erf.rs",
                "src/math/exp2.rs",
                "src/math/exp2f.rs",
                "Copyright (c) 2005 David Schultz <das@FreeBSD.ORG>",
                "Redistribution and use in source and binary forms",
                "SUCH DAMAGE.",
                "Copyright (C) 1993 by Sun Microsystems, Inc. All rights reserved.",
                "Developed at SunPro, a Sun Microsystems, Inc. business.",
                "Developed at SunSoft, a Sun Microsystems, Inc. business.",
                "Copyright (C) 2004 by Sun Microsystems, Inc. All rights reserved.",
                "Copyright 2004 Sun Microsystems, Inc.  All Rights Reserved.",
                "Conversion to float by Ian Lance Taylor, Cygnus Support, ian@cygnus.com.",
                "Bruce D. Evans.",
                "Copyright (c) 2021-2022 Alexei Sibidanov.",
            ],
        ),
        (
            "fontdue-0.9.5/SOURCE-NOTICES.txt",
            &[
                "1a84e6d31ad8f91be74a2d446a8e966e2bf4ba88",
                "src/platform/float/atan.rs",
                "src/platform/float/atan2.rs",
                "origin: FreeBSD /usr/src/lib/msun/src/s_atanf.c",
                "Conversion to float by Ian Lance Taylor, Cygnus Support, ian@cygnus.com.",
                "Copyright (C) 1993 by Sun Microsystems, Inc. All rights reserved.",
                "Developed at SunPro, a Sun Microsystems, Inc. business.",
                "Copyright 2015 The Rust Project Developers.",
                "Copyright 2016 The xi-editor Authors.",
            ],
        ),
        (
            "frink-core-0.80.0/SOURCE-NOTICES.txt",
            &[
                "0efa9a530661eb4b53c597ea07726e970e254987",
                "src/erf.rs",
                "Copyright (C) 1993 by Sun Microsystems, Inc. All rights reserved.",
                "Developed at SunPro, a Sun Microsystems, Inc. business.",
                "Conversion to float by Ian Lance Taylor, Cygnus Support.",
            ],
        ),
        (
            "fancy-regex-0.14.0/SOURCE-NOTICES.txt",
            &[
                "810a8f3c1662ea33f8dbfb1864d31aa0d2da6c3c",
                "src/lib.rs",
                "Copyright 2016 The Fancy Regex Authors.",
                "Permission is hereby granted, free of charge",
            ],
        ),
        (
            "fancy-regex-0.18.0/SOURCE-NOTICES.txt",
            &[
                "895301dadc30cbf466ba845c063a4158619a09b5",
                "src/lib.rs",
                "src/optimize.rs",
                "src/vm.rs",
                "Copyright 2016 The Fancy Regex Authors.",
                "Copyright 2025 The Fancy Regex Authors.",
                "Copyright 2026 The Fancy Regex Authors.",
                "Permission is hereby granted, free of charge",
            ],
        ),
        (
            "PACKAGES.txt",
            &[
                "frink-core v0.80.0 • Apache-2.0 • Apache-2.0.txt, frink-core-0.80.0/SOURCE-NOTICES.txt",
            ],
        ),
    ];

    for (rel, needles) in required {
        let path = out.join(rel);
        let text = fs::read_to_string(&path)
            .map_err(|err| format!("Missing required exported notice {rel}: {err}"))?;
        for needle in needles {
            if !text.contains(needle) {
                return Err(
                    format!("Exported notice {rel} is missing expected text: {needle}").into(),
                );
            }
        }
    }
    Ok(())
}

fn notices(audit: &Audit, out: &Path) -> Result<()> {
    fs::create_dir(out)?;
    let mut index = String::from(
        "BurnOS 2 • Dependencies for macOS and Windows\nIncludes build tools and platform-specific packages.\n\n",
    );
    let mit = fs::read_to_string("LICENSE")?;
    fs::write(out.join("BurnOS-LICENSE.txt"), &mit)?;
    fs::write(out.join("MODEL-NOTICES.txt"), DATA_NOTICES)?;
    for license in ["Silero-MIT.txt", "Parakeet-CC-BY-4.0.txt"] {
        fs::copy(
            Path::new("packaging/model-licenses").join(license),
            out.join(license),
        )?;
    }
    // These four crates carry their common license at the repository root.
    const SONORA: &str = "Sonora-BSD-3-Clause.txt";
    fs::copy(Path::new("packaging").join(SONORA), out.join(SONORA))?;
    let apache = audit
        .packages
        .get("telmo v0.5.2")
        .ok_or("Missing Telmo license")?
        .0
        .dir()?
        .join("LICENSE-APACHE");
    fs::copy(apache, out.join("Apache-2.0.txt"))?;
    // These objc2 packages permit MIT in their manifests but keep
    // licensing notes in the upstream repository, outside the archives.
    let (_, terms) = mit
        .split_once("Permission is hereby granted")
        .ok_or("Missing MIT grant")?;
    fs::write(
        out.join("objc2-MIT.txt"),
        format!(
            "MIT License\n\nobjc2, block2, objc2-encode, objc2-foundation and objc2-core-foundation\nMads Marquart and the objc2 contributors\nhttps://github.com/madsmtm/objc2/blob/d7d2fa23ceaa5e6096c923b081040e5d81b3b9df/LICENSE.md\n\nPermission is hereby granted{terms}"
        ),
    )?;
    for (id, (p, _)) in &audit.packages {
        let key = format!("{}-{}", p.name, p.version);
        let license = p.license.as_ref().ok_or("No license")?;
        let repo = p.repository.as_deref().unwrap_or("local BurnOS source");
        let mut files = Vec::new();
        let dir = p.dir()?;
        collect_license_files(dir, dir, &mut files)?;
        if p.name == "loqui-g2p" {
            let extra = PathBuf::from("data/LICENSE-misaki-Apache-2.0");
            if !files.contains(&extra) {
                files.push(extra);
            }
        }
        if p.name == "fontdue" {
            for extra in ["licenses/rust-lang/libm", "licenses/xi-editor/xi-unicode"] {
                let extra = PathBuf::from(extra);
                if !files.contains(&extra) {
                    files.push(extra);
                }
            }
        }
        files.sort();
        let source_notice = match p.name.as_str() {
            "libm" | "fontdue" | "fancy-regex" => collect_source_notices(id, repo, dir, None)?,
            "frink-core" => collect_source_notices(id, repo, dir, Some(&["src/erf.rs"]))?,
            _ => None,
        };
        if let Some(doc) = &source_notice {
            let dest = out.join(&key).join("SOURCE-NOTICES.txt");
            fs::create_dir_all(dest.parent().ok_or("Missing notice folder")?)?;
            fs::write(dest, doc)?;
        }
        // Note: frink-quant 0.80.0 (ggml tables in src/iq_tables.rs), frink-models 0.80.0
        // (llama.cpp grammar port and verbatim grammars in src/grammar/), and frink-core 0.80.0
        // (FreeToken/flashlib ports) also refer to `docs/THIRD_PARTY_NOTICES.md` in upstream
        // `antonellof/frink` at 0efa9a530661eb4b53c597ea07726e970e254987, which is not packaged
        // inside the crates.io archives and remains open pending offline acquisition.
        let location = if files.is_empty() {
            let base = if p.source.is_none() && license == "MIT" {
                "BurnOS-LICENSE.txt"
            } else if matches!(
                p.name.as_str(),
                "objc2" | "block2" | "objc2-encode" | "objc2-foundation" | "objc2-core-foundation"
            ) && license.split(" OR ").any(|choice| choice == "MIT")
            {
                "objc2-MIT.txt"
            } else if matches!(
                p.name.as_str(),
                "sonora-aec3" | "sonora-common-audio" | "sonora-simd" | "sonora-fft"
            ) && license == "BSD-3-Clause"
                && p.version == "0.3.0"
            {
                SONORA
            } else if p.name.starts_with("frink-") && license == "Apache-2.0" {
                "Apache-2.0.txt"
            } else {
                return Err(format!("Missing notice for {id}").into());
            };
            if source_notice.is_some() {
                format!("{base}, {key}/SOURCE-NOTICES.txt")
            } else {
                base.to_owned()
            }
        } else {
            for file in files {
                let to = out.join(&key).join(&file);
                fs::create_dir_all(to.parent().ok_or("Missing notice folder")?)?;
                fs::copy(dir.join(file), to)?;
            }
            key.clone()
        };
        index.push_str(&format!("{id} • {license} • {location}\n{repo}\n\n"));
    }
    fs::write(out.join("PACKAGES.txt"), index)?;
    verify_required_notices(out)?;
    println!("Notices • {}", out.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(bytes: &mut [u8], offset: usize, value: u32) {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    #[test]
    fn reject_unreviewed_native_code() {
        assert!(os_import("KERNEL32.dll"));
        assert!(os_import("USERENV.dll"));
        assert!(os_import(
            "/System/Library/Frameworks/AppKit.framework/Versions/C/AppKit"
        ));
        for name in [
            "Qt6Core.dll",
            "libcrypto.dll",
            "C:\\untrusted\\KERNEL32.dll",
            "@rpath/libSystem.B.dylib",
            "/System/Library/Frameworks/AppKit.framework/Versions/C/Other",
        ] {
            assert!(!os_import(name));
        }
        for payload in [
            b"// __global__ void fn()".as_slice(),
            b"__device__ inline float weight()",
            b"#include <metal_stdlib>",
            &[3, 2, 35, 7, 0, 0, 1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0],
        ] {
            assert!(check_code(payload).is_err());
        }
        assert!(check_code(b"voice data \x03\x02\x23\x07 is not a shader").is_ok());
    }

    #[test]
    fn mach_load_command_bounds() {
        let mut file = [0u8; 96];
        field(&mut file, 0, 0xfeedfacf);
        field(&mut file, 4, 0x0100000c);
        field(&mut file, 12, 2);
        field(&mut file, 16, 1);
        field(&mut file, 20, 64);
        field(&mut file, 32, 0x0c);
        field(&mut file, 36, 64);
        field(&mut file, 40, 24);
        let path = "/usr/lib/libSystem.B.dylib";
        file[56..56 + path.len()].copy_from_slice(path.as_bytes());
        assert_eq!(mach_imports(&file).unwrap(), [path]);
        for n in 0..file.len() {
            assert!(mach_imports(&file[..n]).is_err());
        }
        field(&mut file, 40, 0xffff_ffff);
        assert!(mach_imports(&file).is_err());
    }

    #[test]
    fn pe_import_address_and_delay_guard() {
        let mut file = [0u8; 1024];
        file[..2].copy_from_slice(b"MZ");
        field(&mut file, 0x3c, 64);
        field(&mut file, 64, 0x4550);
        field(&mut file, 68, 0x00018664);
        field(&mut file, 84, 240);
        let opt = 88;
        field(&mut file, opt, 0x20b);
        field(&mut file, opt + 108, 16);
        field(&mut file, opt + 120, 0x1000);
        field(&mut file, opt + 124, 40);
        field(&mut file, opt + 240 + 12, 0x1000);
        field(&mut file, opt + 240 + 16, 512);
        field(&mut file, opt + 240 + 20, 512);
        field(&mut file, 512 + 12, 0x1040);
        file[576..588].copy_from_slice(b"KERNEL32.dll");
        assert_eq!(pe_imports(&file).unwrap(), ["KERNEL32.dll"]);
        for n in 0..file.len() {
            assert!(pe_imports(&file[..n]).is_err());
        }
        field(&mut file, opt + 216, 0x1010);
        assert!(pe_imports(&file).is_err());
        field(&mut file, opt + 216, 0);
        field(&mut file, 512 + 12, 0x1200);
        assert!(pe_imports(&file).is_err());
    }

    #[test]
    fn only_reviewed_sources_and_link_tokens() {
        let mut p = Package {
            name: "frink-vulkan".to_string(),
            version: "0.80.0".to_string(),
            source: Some(CRATES_IO.into()),
            manifest_path: "burnos/cpu/vulkan/Cargo.toml".into(),
            targets: vec![],
            license: Some("MIT".into()),
            repository: None,
            links: None,
        };
        let root = Path::new("burnos");
        assert!(
            p.check(root).is_err(),
            "GPU crates must come from local CPU adapters"
        );
        p.source = None;
        assert!(p.check(root).is_ok());
        p.links = Some("native".into());
        assert!(p.check(root).is_err());
        p.name = "rayon-core".into();
        p.version = "1.13.0".into();
        p.source = Some(CRATES_IO.into());
        p.links = Some("rayon-core".into());
        assert!(p.check(root).is_ok());
        p.version = "2.0.0".into();
        assert!(p.check(root).is_err());
        let mut alacritty = Package {
            name: "alacritty_terminal".into(),
            version: "0.26.0".into(),
            source: Some(CRATES_IO.into()),
            manifest_path: "burnos/vendor/alacritty-terminal/Cargo.toml".into(),
            targets: vec![],
            license: Some("Apache-2.0".into()),
            repository: Some("https://github.com/alacritty/alacritty".into()),
            links: None,
        };
        assert!(
            alacritty.check(root).is_err(),
            "alacritty_terminal must come from the local vendored path"
        );
        alacritty.source = None;
        assert!(alacritty.check(root).is_ok());
        alacritty.manifest_path = "burnos/vendor/other/Cargo.toml".into();
        assert!(alacritty.check(root).is_err());
    }

    #[test]
    fn license_expressions_follow_spdx_precedence() {
        for good in [
            "MIT OR Apache-2.0",
            "MIT/Apache-2.0",
            "(MIT OR Apache-2.0) AND Unicode-3.0",
            "Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT",
            "MIT OR Apache-2.0 OR LGPL-2.1-or-later",
            "MIT OR Apache-2.0 AND GPL-3.0-only",
        ] {
            assert!(check_spdx_policy("sample v1", good).is_ok(), "{good}");
        }
        for bad in [
            "GPL-3.0-only",
            "MIT AND GPL-2.0-only",
            "(MIT OR Apache-2.0) AND GPL-3.0-only",
            "GPL-2.0-only WITH LLVM-exception",
            "SSPL-1.0",
            "",
            "MIT OR",
            "MIT Apache-2.0",
            "(MIT OR Apache-2.0",
            "MIT)",
        ] {
            assert!(check_spdx_policy("sample v1", bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn nested_license_discovery_captures_unicode_tables_and_vendored_licenses() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("burnos-audit-lic-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src/unicode_tables"))?;
        fs::create_dir_all(dir.join("src/vendor/self_cell"))?;
        fs::create_dir_all(dir.join("tests/fixtures"))?;
        fs::write(dir.join("LICENSE-MIT"), b"MIT")?;
        fs::write(dir.join("src/unicode_tables/LICENSE-UNICODE"), b"Unicode")?;
        fs::write(dir.join("src/vendor/self_cell/LICENSE"), b"Apache-2.0")?;
        fs::write(dir.join("tests/fixtures/LICENSE-TEST"), b"Ignored")?;

        let mut files = Vec::new();
        collect_license_files(&dir, &dir, &mut files)?;
        files.sort();
        assert!(files.contains(&PathBuf::from("LICENSE-MIT")));
        assert!(files.contains(&PathBuf::from("src/unicode_tables/LICENSE-UNICODE")));
        assert!(files.contains(&PathBuf::from("src/vendor/self_cell/LICENSE")));
        assert!(!files.contains(&PathBuf::from("tests/fixtures/LICENSE-TEST")));

        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn source_notice_extraction_captures_origin_and_stops_before_docs() {
        let sun_after_use = "use super::exp;\n\
/* origin: FreeBSD /usr/src/lib/msun/src/s_erf.c */\n\
/*\n\
 * ====================================================\n\
 * Copyright (C) 1993 by Sun Microsystems, Inc. All rights reserved.\n\
 *\n\
 * Developed at SunPro, a Sun Microsystems, Inc. business.\n\
 * Permission to use, copy, modify, and distribute this\n\
 * software is freely granted, provided that this notice\n\
 * is preserved.\n\
 * ====================================================\n\
 */\n\
/* double erf(double x)\n\
 * Algorithm details should not be copied.\n\
 */\n\
pub fn erf(x: f64) -> f64 { x }\n";
        let (origin, body) = extract_source_notice(sun_after_use).expect("Sun notice");
        assert_eq!(
            origin.as_deref(),
            Some("origin: FreeBSD /usr/src/lib/msun/src/s_erf.c")
        );
        assert!(body.contains("Copyright (C) 1993 by Sun Microsystems, Inc."));
        assert!(!body.contains("Algorithm details"));

        let mit_before_block_doc = "// Copyright 2016 The Fancy Regex Authors.\n\
//\n\
// Permission is hereby granted, free of charge.\n\
\n\
/*!\n\
Crate docs should not be copied.\n\
*/\n";
        let (origin, body) = extract_source_notice(mit_before_block_doc).expect("MIT notice");
        assert!(origin.is_none());
        assert!(body.contains("Copyright 2016 The Fancy Regex Authors."));
        assert!(!body.contains("Crate docs"));

        let inner_doc = "//! Header explanation.\n\
//!\n\
//! Copyright (C) 1993 by Sun Microsystems, Inc. All rights reserved.\n\
\n\
#![allow(clippy::excessive_precision)]\n";
        let (_, body) = extract_source_notice(inner_doc).expect("inner doc notice");
        assert!(body.contains("Copyright (C) 1993 by Sun Microsystems, Inc."));

        assert!(extract_source_notice("// Just a regular comment\npub fn x() {}\n").is_none());
    }

    #[test]
    fn exported_notices_include_required_third_party_texts_and_fail_if_missing() -> Result<()> {
        struct TempDir(PathBuf);
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        let dir = TempDir(
            std::env::temp_dir().join(format!("burnos-audit-notices-{}", std::process::id())),
        );
        let _ = fs::remove_dir_all(&dir.0);

        let mut audit = Audit::default();
        for (target, expected) in TARGETS {
            assert_eq!(audit.graph(target, false)?, expected);
        }
        notices(&audit, &dir.0)?;
        verify_required_notices(&dir.0)?;

        // Ensure crate documentation did not leak into fancy-regex 0.14.0's extracted notices.
        let fancy_14 = fs::read_to_string(dir.0.join("fancy-regex-0.14.0/SOURCE-NOTICES.txt"))?;
        assert!(!fancy_14.contains("# Usage"));

        // Verify that removing any required notice file causes verification to fail.
        for rel in [
            "regex-syntax-0.8.12/src/unicode_tables/LICENSE-UNICODE",
            "minijinja-2.24.0/src/vendor/self_cell/LICENSE",
            "libm-0.2.16/SOURCE-NOTICES.txt",
            "fontdue-0.9.5/SOURCE-NOTICES.txt",
            "frink-core-0.80.0/SOURCE-NOTICES.txt",
            "fancy-regex-0.14.0/SOURCE-NOTICES.txt",
            "fancy-regex-0.18.0/SOURCE-NOTICES.txt",
        ] {
            let path = dir.0.join(rel);
            let backup = fs::read(&path)?;
            fs::remove_file(&path)?;
            assert!(
                verify_required_notices(&dir.0).is_err(),
                "removing {rel} must fail verification"
            );
            fs::write(&path, backup)?;
            verify_required_notices(&dir.0)?;
        }

        // Verify that dropping any individual required notice clause causes verification to fail.
        for (rel, clause) in [
            (
                "libm-0.2.16/SOURCE-NOTICES.txt",
                "Copyright (c) 2005 David Schultz <das@FreeBSD.ORG>",
            ),
            (
                "libm-0.2.16/SOURCE-NOTICES.txt",
                "Developed at SunPro, a Sun Microsystems, Inc. business.",
            ),
            (
                "libm-0.2.16/SOURCE-NOTICES.txt",
                "Developed at SunSoft, a Sun Microsystems, Inc. business.",
            ),
            (
                "libm-0.2.16/SOURCE-NOTICES.txt",
                "Copyright (C) 2004 by Sun Microsystems, Inc. All rights reserved.",
            ),
            (
                "libm-0.2.16/SOURCE-NOTICES.txt",
                "Copyright 2004 Sun Microsystems, Inc.  All Rights Reserved.",
            ),
            ("libm-0.2.16/SOURCE-NOTICES.txt", "src/math/erf.rs"),
            (
                "fontdue-0.9.5/SOURCE-NOTICES.txt",
                "src/platform/float/atan.rs",
            ),
            (
                "fontdue-0.9.5/SOURCE-NOTICES.txt",
                "src/platform/float/atan2.rs",
            ),
            (
                "fontdue-0.9.5/SOURCE-NOTICES.txt",
                "Conversion to float by Ian Lance Taylor, Cygnus Support, ian@cygnus.com.",
            ),
            (
                "frink-core-0.80.0/SOURCE-NOTICES.txt",
                "Copyright (C) 1993 by Sun Microsystems, Inc. All rights reserved.",
            ),
            (
                "fancy-regex-0.14.0/SOURCE-NOTICES.txt",
                "Copyright 2016 The Fancy Regex Authors.",
            ),
            (
                "fancy-regex-0.18.0/SOURCE-NOTICES.txt",
                "Copyright 2025 The Fancy Regex Authors.",
            ),
            (
                "fancy-regex-0.18.0/SOURCE-NOTICES.txt",
                "Copyright 2026 The Fancy Regex Authors.",
            ),
            (
                "PACKAGES.txt",
                "frink-core v0.80.0 • Apache-2.0 • Apache-2.0.txt, frink-core-0.80.0/SOURCE-NOTICES.txt",
            ),
        ] {
            let path = dir.0.join(rel);
            let backup = fs::read_to_string(&path)?;
            let tampered = backup.replace(clause, "");
            assert_ne!(tampered, backup, "expected {clause} in {rel}");
            fs::write(&path, tampered)?;
            assert!(
                verify_required_notices(&dir.0).is_err(),
                "removing `{clause}` from {rel} must fail verification"
            );
            fs::write(&path, backup)?;
            verify_required_notices(&dir.0)?;
        }

        Ok(())
    }
}
