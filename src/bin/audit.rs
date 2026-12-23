//! Audit the exact release dependency set, and optionally inspect built executables.
//! Run from the repository root. See docs/v2/DEPENDENCIES.md for the review process.
#![forbid(unsafe_code)]

use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::{Component, Path, PathBuf},
    process::Command,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const CRATES_IO: &str = "registry+https://github.com/rust-lang/crates.io-index";
// Reviewed snapshots. A mismatch is an instruction to inspect the diff, never to
// accept a new manifest automatically. The tool has no update or bypass switch.
const LOCK: &str = "c0c78fe0869d3fa4dd770a8e4380d6dd174ea8b6175e20796bf018612faf5913";
const TARGETS: [(&str, &str); 2] = [
    (
        "aarch64-apple-darwin",
        "845c7a09d1b014c3185219f99ac4ec1e61395644ab45a91fa8529f2a114d6769",
    ),
    (
        "x86_64-pc-windows-gnullvm",
        "91b57ce6e890e08c7355ab296752a889abf8302ad9fbb8c9a418bfd1fea42666",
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

impl Target {
    // Cargo reports "root/../file.rs" as written, and strip_prefix alone accepts it.
    fn within(&self, root: &Path) -> Result<&Path> {
        self.src_path
            .strip_prefix(root)
            .ok()
            .filter(|path| {
                path.components()
                    .all(|part| matches!(part, Component::Normal(_)))
            })
            .ok_or_else(|| {
                format!(
                    "Source target {} is outside {}",
                    self.src_path.display(),
                    root.display()
                )
                .into()
            })
    }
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

    // The top-level folders that hold this package's Cargo targets, such as src, tests
    // and examples. The rest of the workspace includes build output and vendored crates.
    fn source_roots(&self, root: &Path) -> Result<BTreeSet<PathBuf>> {
        self.targets
            .iter()
            .map(|target| {
                let path = target.within(root)?;
                Ok(root.join(path.components().next().ok_or("Empty target path")?))
            })
            .collect()
    }

    // For dependencies, which are searched whole. Published ones carry only their folder.
    fn has_asm(&self) -> Result<bool> {
        if self.source.is_none() {
            return check_local(&BTreeSet::from([self.dir()?.to_owned()]));
        }
        has_asm(self.dir()?)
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
            "burnos-termws" => Some(root.join("crates/burnos-termws")),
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
            // The modules of a target at the root would lie beside it, unsearched.
            let path = target.within(self.dir()?)?;
            if self.name == "burnos" && path.components().count() < 2 {
                return Err(format!("Move the source target {} into src", path.display()).into());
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

// tree selects actual edges, normal and build ones for a release. Metadata alone
// can include platform- or feature-inactive optional packages.
fn cargo_tree(target: &str, edges: &str) -> Result<BTreeMap<String, BTreeSet<String>>> {
    let output = cargo(&[
        "tree",
        "-p",
        "burnos",
        "--target",
        target,
        "-e",
        edges,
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

fn used_packages(
    metadata: Metadata,
    tree: &BTreeMap<String, BTreeSet<String>>,
) -> Result<BTreeMap<String, Package>> {
    let mut packages = BTreeMap::new();
    for package in metadata.packages {
        let id = package.id();
        // Includes separate workspace crates, which are in no tree.
        if package.source.as_deref() != Some(CRATES_IO) {
            package.check(&metadata.workspace_root)?;
        }
        if tree.contains_key(&id) && packages.insert(id.clone(), package).is_some() {
            return Err(format!("Duplicate source for {id}").into());
        }
    }
    Ok(packages)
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
            // A local crate can keep its own build output. That output is not source.
            if local && child.is_dir() && child.file_name().is_some_and(|s| s == "target") {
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

// Crates whose source contains Rust's inline assembly macros. Compiled blocks were
// read at this exact version. The scan cannot evaluate cfg, so crates that only
// carry assembly for other processors or systems are listed too. An unlisted crate
// fails the audit, and so does an entry that no longer applies.
// See item 2 of rust/DECISIONS.md.
const ASM: [(&str, &str); 13] = [
    ("cmov v0.5.4", "Mac and Windows, constant-time selection"),
    ("cpufeatures v0.3.2", "not compiled, LoongArch"),
    (
        "frink-core v0.80.0",
        "Mac, f16 conversion between two buffers",
    ),
    ("frink-quant v0.80.0", "Mac, integer dot products"),
    ("getrandom v0.4.4", "not compiled, Linux and Arm RNDR"),
    ("half v2.7.1", "Mac, f16 conversion and arithmetic"),
    (
        "libm v0.2.16",
        "Mac and Windows, square root, rounding and fused multiply-add",
    ),
    ("objc2 v0.6.5", "Mac, autorelease marker and nop"),
    ("parking_lot v0.12.5", "not compiled, x86 lock elision"),
    ("rustix v1.1.6", "not compiled, Linux system calls"),
    ("sha2 v0.11.3", "not compiled, LoongArch and RISC-V"),
    ("telmo v0.5.2", "Mac, f16 conversion"),
    (
        "zmij v1.0.23",
        "Mac and Windows, empty optimization barriers",
    ),
];

// Rust also counts two direction marks as space, and drops a byte order mark.
fn is_space(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\u{200e}' | '\u{200f}' | '\u{feff}')
}

// Outside ASCII, everything else that compiles is part of a name.
fn is_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || !(c.is_ascii() || is_space(c))
}

// Each word with the text after it.
fn words(mut text: &str) -> impl Iterator<Item = (&str, &str)> {
    std::iter::from_fn(move || {
        text = text.trim_start_matches(|c| !is_word(c));
        let word;
        (word, text) = text.split_at(text.find(|c| !is_word(c)).unwrap_or(text.len()));
        (!word.is_empty()).then_some((word, text))
    })
}

// The text after a comment, if one starts here. Block comments can nest.
fn after_comment(text: &str) -> Option<&str> {
    if text.starts_with("//") {
        return Some(text.find('\n').map_or("", |end| &text[end..]));
    }
    let mut rest = text.starts_with("/*").then_some(text)?;
    let mut depth = 0;
    loop {
        let marks = [rest.find("/*"), rest.find("*/")];
        let Some(at) = marks.into_iter().flatten().min() else {
            return Some("");
        };
        depth += if marks[0] == Some(at) { 1 } else { -1 };
        rest = &rest[at + 2..];
        if depth == 0 {
            return Some(rest);
        }
    }
}

// Skip what Rust allows between two tokens.
fn skip_gap(mut text: &str) -> &str {
    loop {
        text = text.trim_start_matches(is_space);
        match after_comment(text) {
            Some(rest) => text = rest,
            None => return text,
        }
    }
}

const ASM_MACROS: [&str; 3] = ["asm", "global_asm", "naked_asm"];

// Text search for one of the macros or a new name for it, for published crates and
// for files that are not Rust. A mention in a comment also counts.
fn mentions_asm(text: &str) -> bool {
    words(text).any(|(word, rest)| {
        let next = skip_gap(rest);
        ASM_MACROS.contains(&word)
            && (next.starts_with('!')
                || next.len() < rest.len() && words(next).next().is_some_and(|(w, _)| w == "as"))
    })
}

// The Mac and Windows file systems ignore case.
fn has_extension(path: &Path, extension: &str) -> bool {
    path.extension()
        .is_some_and(|s| s.eq_ignore_ascii_case(extension))
}

// Every file except Markdown, because include! accepts any extension.
fn source_files(path: &Path) -> Result<Vec<PathBuf>> {
    if path.is_symlink() {
        return Err(format!("Unexpected link at {}", path.display()).into());
    }
    let mut files = Vec::new();
    if path.is_dir() {
        for entry in fs::read_dir(path)? {
            files.extend(source_files(&entry?.path())?);
        }
    } else if !path.is_file() {
        return Err(format!("Irregular file at {}", path.display()).into());
    } else if !has_extension(path, "md") {
        files.push(path.to_owned());
    }
    Ok(files)
}

fn read_text(path: &Path) -> Result<String> {
    Ok(String::from_utf8_lossy(&fs::read(path)?).into_owned())
}

fn has_asm(path: &Path) -> Result<bool> {
    for file in source_files(path)? {
        if mentions_asm(&read_text(&file)?) {
            return Ok(true);
        }
    }
    Ok(false)
}

// Split Rust source the way rustc does since the 2021 edition. Strings and characters
// stay whole, a raw identifier loses its r#, and documentation is returned separately.
fn tokens(mut text: &str) -> (Vec<&str>, String) {
    let (mut code, mut docs) = (Vec::new(), String::new());
    loop {
        text = text.trim_start_matches(is_space);
        if let Some(rest) = after_comment(text) {
            let comment = &text[..text.len() - rest.len()];
            if let Some(line) = ["///", "//!"].iter().find_map(|s| comment.strip_prefix(s)) {
                docs.extend([line, "\n"]);
            } else if comment.starts_with("/**") || comment.starts_with("/*!") {
                docs.extend([comment, "\n"]);
            }
            text = rest;
            continue;
        }
        let word_end = |from: usize| {
            text[from..]
                .find(|c| !is_word(c))
                .map_or(text.len(), |at| from + at)
        };
        // A string or character runs to its closing mark and may have a suffix.
        let quoted = |from: usize, close: &str, escapes: bool| {
            let mut at = from;
            while at < text.len() && !text[at..].starts_with(close) {
                let escape = escapes && text[at..].starts_with('\\');
                let skipped = text[at..].chars().take(if escape { 2 } else { 1 });
                at += skipped.map(char::len_utf8).sum::<usize>();
            }
            word_end(text.len().min(at + close.len()))
        };
        let word = word_end(0);
        let mut start = 0;
        let mut next = text.chars();
        let end = match (next.next(), next.next(), next.next()) {
            (None, ..) => return (code, docs),
            (Some('"'), ..) => quoted(1, "\"", true),
            (Some('\''), Some('\\'), _) | (Some('\''), _, Some('\'')) => quoted(1, "'", true),
            // A lifetime or label.
            (Some('\''), ..) => word_end(1),
            _ if matches!(&text[..word], "r" | "br" | "cr") => {
                let body = text[word..].trim_start_matches('#');
                let hashes = &text[word..text.len() - body.len()];
                if body.starts_with('"') {
                    let close = format!("\"{hashes}");
                    quoted(word + close.len(), &close, false)
                } else if hashes == "#" && body.starts_with(is_word) {
                    start = word + 1;
                    word_end(start)
                } else {
                    word
                }
            }
            (Some(first), ..) => word.max(first.len_utf8()),
        };
        code.push(&text[start..end]);
        text = &text[end..];
    }
}

// The value of a plain string literal, without escapes.
fn plain(token: &str) -> Option<&str> {
    let value = token.strip_prefix('"')?.strip_suffix('"')?;
    (!value.contains('\\')).then_some(value)
}

// BurnOS and its local crates may use the names below only in the forms accepted here.
// Everything else is refused, which needs no list of bad spellings. Returns whether the
// source names an assembly macro. Item 2 of rust/DECISIONS.md says what this can miss.
fn check_source(file: &Path, text: &str, files: &BTreeSet<PathBuf>) -> Result<bool> {
    let refuse = |found: &str| {
        let file = file.display();
        Err(format!("{file} uses `{found}`, which this audit cannot follow").into())
    };
    // rustc drops such a first line, even one that seems to open a comment or string.
    let text = text.trim_start_matches('\u{feff}');
    if text.starts_with("#!") && !text.starts_with("#![") {
        return refuse(text.lines().next().unwrap_or_default());
    }
    let (code, mut docs) = tokens(text);
    let at = |i: usize| code.get(i).copied().unwrap_or_default();
    let is_searched = |token: &str| {
        let mut path = file.to_owned();
        path.pop();
        let mut name = plain(token)?;
        while let Some(rest) = name.strip_prefix("../") {
            // A macro's file is looked up from wherever the macro is used.
            if code.contains(&"macro_rules") {
                return None;
            }
            path.pop();
            name = rest;
        }
        files.get(&path.join(name))
    };
    let is_rust = |token: &str| is_searched(token).is_some_and(|path| has_extension(path, "rs"));
    let mut assembly = false;
    let mut open = usize::MAX; // The bracket that starts an attribute.
    let mut depth = 0; // How many brackets deep in an attribute.
    for (i, &token) in code.iter().enumerate() {
        let mut accepted = true;
        let before = if i > 0 { at(i - 1) } else { "" };
        match token {
            "include" | "include_str" | "include_bytes" => {
                // A parameter named include is not the macro or an alias of it.
                let parameter = token == "include"
                    && at(i + 1) == ":"
                    && matches!(before, "(" | ",");
                let assigned = token == "include"
                    && before == "="
                    && matches!(at(i + 1), ";" | "," | ")");
                let name = at(i + 3);
                accepted = parameter || assigned
                    || at(i + 1) == "!"
                        && ["()", "[]", "{}"].contains(&[at(i + 2), at(i + 4)].concat().as_str())
                        && (is_rust(name) || token != "include" && is_searched(name).is_some());
            }
            "#" => {
                open = i + if at(i + 1) == "!" { 2 } else { 1 };
                accepted = at(open) == "[";
            }
            "[" if depth > 0 || open == i => depth += 1,
            "]" if depth > 0 => depth -= 1,
            "$" => accepted = depth == 0,
            // Also outside an attribute, because a macro could put one around it.
            "path" | "doc"
                if at(i + 1) == "="
                    && (depth > 0
                        || (at(i + 2) == "$" || at(i + 2).contains('"'))
                            && !matches!(before, "let" | "mut")) =>
            {
                let value = at(i + 2);
                accepted = is_rust(value) || token == "doc" && plain(value).is_some();
                docs.extend(plain(value).filter(|_| token == "doc"));
                docs.push('\n');
            }
            _ => assembly |= ASM_MACROS.contains(&token),
        }
        if !accepted {
            return refuse(&code[i..code.len().min(i + 5)].join(" "));
        }
    }
    // Examples in documentation are compiled, but prose is not worth refusing.
    for (word, rest) in words(&docs) {
        let next = rest.trim_start_matches(is_space);
        let before = &docs[..docs.len() - rest.len() - word.len()];
        let accepted = match word {
            "include" => {
                // Prose such as must include `"main"` quotes the next word.
                next.starts_with('`')
                    || (next.len() < rest.len()
                        && next.starts_with(|c: char| c.is_ascii_lowercase())
                        && words(next).next().is_some_and(|(word, _)| word != "as"))
            }
            "include_str" | "include_bytes" | "macro_rules" | "mod" => false,
            "path" => {
                ["let ", "let mut "].iter().any(|s| before.ends_with(s))
                    || !["=", "//", "/*", "*"].iter().any(|s| next.starts_with(s))
            }
            _ => true,
        };
        if !accepted {
            let line = rest.lines().next().unwrap_or_default();
            return refuse(&format!("{word}{line}"));
        }
        assembly |= ASM_MACROS.contains(&word);
    }
    Ok(assembly)
}

// For BurnOS and its local crates. Only .rs files can be compiled as Rust there.
fn check_local(roots: &BTreeSet<PathBuf>) -> Result<bool> {
    let mut files = BTreeSet::new();
    for root in roots {
        files.extend(source_files(root)?);
    }
    let mut assembly = false;
    for file in &files {
        let text = read_text(file)?;
        assembly |= if has_extension(file, "rs") {
            check_source(file, &text, &files)?
        } else {
            mentions_asm(&text)
        };
    }
    Ok(assembly)
}

fn check_asm(found: &BTreeSet<String>) -> Result<()> {
    let unlisted = found
        .iter()
        .filter(|id| ASM.iter().all(|(known, _)| known != id))
        .map(String::as_str)
        .collect::<Vec<_>>();
    if !unlisted.is_empty() {
        return Err(format!("Unreviewed inline assembly in {}", unlisted.join(", ")).into());
    }
    let stale = ASM
        .iter()
        .map(|(id, _)| *id)
        .filter(|id| !found.contains(*id))
        .collect::<Vec<_>>();
    if !stale.is_empty() {
        return Err(format!(
            "Remove {} from the reviewed inline assembly list",
            stale.join(", ")
        )
        .into());
    }
    Ok(())
}

#[derive(Default)]
struct Audit {
    packages: BTreeMap<String, (Package, String)>,
    assembly: BTreeSet<String>,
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
        let tree = cargo_tree(target, "normal,build")?;
        let root = metadata.workspace_root.clone();
        let with_tests = cargo_tree(target, "normal,build,dev")?;
        let mut packages = used_packages(metadata, &with_tests)?;
        let mut scripts = 0;
        let mut macros = 0;
        let mut graph = Sha256::new();
        for (id, features) in &tree {
            let p = packages
                .remove(id)
                .ok_or_else(|| format!("{id} missing in Cargo metadata"))?;
            p.check(&root)?;
            if p.name == "burnos" {
                let mut roots = p.source_roots(&root)?;
                // The license texts that the package tool embeds.
                roots.insert(root.join("packaging/source-licenses"));
                if check_local(&roots)? {
                    self.assembly.insert(id.clone());
                }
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
                    if p.has_asm()? {
                        self.assembly.insert(id.clone());
                    }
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
        // What remains is used only by tests and examples.
        for (id, p) in packages {
            p.check(&root)?;
            if p.has_asm()? {
                self.assembly.insert(id);
            }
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
    // Before the pins, so a dependency update names the crate to read.
    check_asm(&audit.assembly)?;
    println!("Inline assembly • {} reviewed crates", ASM.len());
    if list {
        for (id, purpose) in ASM {
            println!("    {id} • {purpose}");
        }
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
    fn inline_assembly_is_found_in_every_spelling() {
        for sample in [
            "core::arch::asm!(\"nop\")",
            "asm! { \"nop\" }",
            "asm\n    !(\"nop\")",
            "global_asm!(include_str!(\"kernel.s\"));",
            "naked_asm!(\"ret\")",
            "use core::arch::{asm as cpu};",
            "use core::arch::asm as\n    cpu;",
            "use core::arch::global_asm as\r\ncpu;",
            "use core::arch::naked_asm as\tcpu;",
            "use core::arch::asm/**/as/**/cpu;",
            "asm /* a /* nested */ comment */ !(\"nop\")",
            "asm // why\n    !(\"nop\")",
            "asm\u{200e}!(\"nop\")",
            "// asm!(\"nop\")",
        ] {
            assert!(mentions_asm(sample), "{sample}");
        }
        for sample in [
            "use linux::asm::socket;",
            "#[cfg(feature = \"asm\")]",
            "plasm!()",
            "my_asm!()",
            "asmjs!()",
            "let asmas = 1;",
            "asm aspect",
            "asm /* note */ ::socket",
            "asm /* unfinished !",
            "asm // !",
        ] {
            assert!(!mentions_asm(sample), "{sample}");
        }
    }

    #[test]
    fn inline_assembly_scan_reads_code_but_not_markdown() -> Result<()> {
        let dir = env::temp_dir().join(format!("burnos-audit-asm-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src/arch"))?;
        let code = "asm!(\"nop\")";
        fs::write(dir.join("src/lib.rs"), "mod arch;")?;
        fs::write(dir.join("README.md"), code)?;
        assert!(!has_asm(&dir)?);
        // include! accepts any extension.
        for name in ["src/arch/kernel.rs", "src/arch/kernel.in"] {
            fs::write(dir.join(name), code)?;
            assert!(has_asm(&dir)?, "{name}");
            fs::remove_file(dir.join(name))?;
        }
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn burnos_tests_and_examples_are_searched_for_inline_assembly() -> Result<()> {
        let root = env::temp_dir().join(format!("burnos-audit-roots-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let targets = [
            "src/lib.rs",
            "src/bin/tool.rs",
            "tests/agents.rs",
            "tests/deep/main.rs",
            "examples/demo.rs",
            "benches/speed.rs",
        ];
        let modules = ["src/voice/mod.rs", "tests/common/mod.rs"];
        for file in targets
            .iter()
            .chain(&modules)
            .chain(&["target/debug/out.rs"])
        {
            fs::create_dir_all(root.join(file).parent().ok_or("No folder")?)?;
            fs::write(root.join(file), "")?;
        }
        let mut p = Package {
            name: "burnos".into(),
            version: "2.0.0".into(),
            source: None,
            manifest_path: root.join("Cargo.toml"),
            targets: targets
                .map(|file| Target {
                    kind: vec![],
                    src_path: root.join(file),
                })
                .into(),
            license: None,
            repository: None,
            links: None,
        };
        let found = |p: &Package| check_local(&p.source_roots(&root)?);
        let code = "asm!(\"nop\")";
        // Build output is not source.
        fs::write(root.join("target/debug/out.rs"), code)?;
        assert!(!found(&p)?);
        for file in targets.iter().chain(&modules) {
            fs::write(root.join(file), code)?;
            assert!(found(&p)?, "{file}");
            fs::write(root.join(file), "")?;
        }
        p.targets[0].src_path = env::temp_dir().join("outside.rs");
        assert!(p.source_roots(&root).is_err());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn source_targets_stay_in_the_folders_that_are_searched() {
        let root = env::temp_dir().join("burnos");
        let package = |name: &str, dir: &str, file: &str| Package {
            name: name.into(),
            version: "0.80.0".into(),
            source: None,
            manifest_path: root.join(dir).join("Cargo.toml"),
            targets: vec![Target {
                kind: vec![],
                src_path: root.join(dir).join(file),
            }],
            license: Some("MIT".into()),
            repository: None,
            links: None,
        };
        for (name, dir) in [("burnos", ""), ("frink-cuda", "cpu/cuda")] {
            let absolute = env::temp_dir().join("outside.rs");
            for file in [
                "../outside.rs",
                "../../outside.rs",
                "src/../../outside.rs",
                absolute.to_str().expect("Unicode temp folder"),
            ] {
                let p = package(name, dir, file);
                for error in [
                    p.check(&root).expect_err(file),
                    p.source_roots(p.dir().expect("folder")).expect_err(file),
                ] {
                    let error = error.to_string();
                    assert!(error.contains("outside.rs is outside"), "{file}: {error}");
                }
            }
            assert!(package(name, dir, "src/lib.rs").check(&root).is_ok());
        }
        // Other local crates are searched whole, so their targets may be at the root.
        let error = package("burnos", "", "tool.rs")
            .check(&root)
            .expect_err("root target");
        assert!(error.to_string().contains("tool.rs"), "{error}");
        assert!(
            package("frink-cuda", "cpu/cuda", "lib.rs")
                .check(&root)
                .is_ok()
        );
    }

    #[test]
    fn local_crates_that_no_release_uses_are_refused() {
        let package = |name: &str, source: Option<&str>, dir: &str| Package {
            name: name.into(),
            version: "1.0.0".into(),
            source: source.map(str::to_owned),
            manifest_path: Path::new(dir).join("Cargo.toml"),
            targets: vec![],
            license: Some("MIT".into()),
            repository: None,
            links: None,
        };
        let select = |extra: Package| {
            let metadata = Metadata {
                packages: vec![package("burnos", None, "burnos"), extra],
                workspace_root: "burnos".into(),
            };
            let tree = BTreeMap::from([("burnos v1.0.0".to_owned(), BTreeSet::new())]);
            used_packages(metadata, &tree)
        };
        // Cargo also lists optional packages that no release uses.
        let packages = select(package("unused", Some(CRATES_IO), "registry/unused"));
        assert_eq!(packages.expect("published crate").len(), 1);
        // A local crate used only by tests would be source that nobody searched.
        for source in [None, Some("git+https://example.com/helper")] {
            let Err(error) = select(package("helper", source, "helper")) else {
                panic!("{source:?} accepted");
            };
            assert!(error.to_string().contains("helper v1.0.0"), "{error}");
        }
    }

    // Writes each sample to src/bin/tool.rs of a small BurnOS and checks that.
    fn check_samples(name: &str, allowed: &[&str], refused: &[&str]) -> Result<()> {
        let dir = env::temp_dir().join(format!("burnos-audit-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let root = dir.join("burnos");
        for file in [
            "outside.rs",
            "burnos/docs/kernel.rs",
            "burnos/src/part.rs",
            "burnos/src/part.txt",
            "burnos/src/evil.md",
            "burnos/src/bin/win.rs",
            "burnos/src/bin/evil.md",
            "burnos/tests/common/mod.rs",
        ] {
            fs::create_dir_all(dir.join(file).parent().ok_or("No folder")?)?;
            fs::write(dir.join(file), "")?;
        }
        let roots = BTreeSet::from([root.join("src"), root.join("tests")]);
        let check = |sample: &str| {
            let code = sample.replace("ROOT", root.to_str().expect("Unicode temp folder"));
            fs::write(root.join("src/bin/tool.rs"), code).expect("write sample");
            check_local(&roots)
        };
        let mut wrong = Vec::new();
        for sample in allowed {
            if !matches!(check(sample), Ok(false)) {
                wrong.push(format!("refused: {sample}"));
            }
        }
        for sample in refused {
            if !check(sample).is_err_and(|error| error.to_string().contains("tool.rs uses")) {
                wrong.push(format!("allowed: {sample}"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn burnos_source_loads_only_files_that_are_searched() -> Result<()> {
        check_samples(
            "loads",
            &[
                "#[path = \"win.rs\"] mod win;",
                "#[path = \"../part.rs\"] mod part;",
                "#[cfg_attr(windows, path = \"../../tests/common/mod.rs\")] mod common;",
                "include!(\"../part.rs\");",
                "const T: &str = core::include_str! { /* a */ \"../part.txt\" };",
                "include_bytes![\"../part.txt\"];",
                "format!(\"{path}\", path = name)",
                "match pair { (_, path) => path == other }",
                "let path = \"a\"; let mut doc = \"b\"; path = other;",
                // Not code: comments, strings and characters.
                "// use include as pull;\n/* include! /* \" */ */",
                "let a = \"include \\\" {include}\"; let b = r#\"\" include!(\"#;",
                "let a = ('\"', '\\'', b'\"', '\\\\'); fn f<'a>(x: &'a str) {} // include",
            ],
            &[
                "#[path = \"../../../outside.rs\"] mod a;",
                "#[path = \"../../docs/kernel.rs\"] mod a;",
                "#[path = \"../missing/../../docs/kernel.rs\"] mod a;",
                "#[path = \"../bin/../part.rs\"] mod a;",
                "#[path = \"ROOT/docs/kernel.rs\"] mod a;",
                "#[path = \"missing.rs\"] mod a;",
                "#[path = \"../part.txt\"] mod a;",
                "#[path = r\"../part.rs\"] mod a;",
                "#[path = \"\\x2e./part.rs\"] mod a;",
                "#[r#path = \"../../docs/kernel.rs\"] mod a;",
                "#[/* a */ path /* b */ = // c\n \"../../docs/kernel.rs\"] mod a;",
                "#[cfg_attr(windows, path = \"../../docs/kernel.rs\")] mod a;",
                "#[path = \"..\"] mod a { #[path = \"part.rs\"] mod b; }",
                "include!(\"../../docs/kernel.rs\");",
                "include!(\"../part.txt\");",
                "include /* a */ ! { /* b */ \"../../docs/kernel.rs\" }",
                "r#include![\"../../docs/kernel.rs\"];",
                "include!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/docs/kernel.rs\"));",
                "include_str!(\"../../LICENSE\");",
                "include_bytes!(b\"../part.txt\");",
                // A quote in a character or a comment must not hide what follows.
                "let a = '\"'; include!(\"../../docs/kernel.rs\"); // \"",
                "/* \" */ include!(\"../../docs/kernel.rs\"); // \"",
                "let a = r\"\\\"; include!(\"../../docs/kernel.rs\"); // \"",
                "fn f<'a>() { include!(\"../../docs/kernel.rs\"); } // '",
                "m!('r\"\\\"\"); include!(\"../../docs/kernel.rs\");",
                "m!(\"a\"r\"\\\"\"); include!(\"../../docs/kernel.rs\");",
                "m!('a'\u{e9}\u{301}r\"\\\"\"); include!(\"../../docs/kernel.rs\");",
                "m!(r#r#\"\\\"# \"); include!(\"../../docs/kernel.rs\");",
                // rustc drops this first line.
                "#!/bin/x \"\ninclude!(\"../../docs/kernel.rs\"); // \"",
                "\u{feff}#!/*!\ninclude!(\"../../docs/kernel.rs\");\n//*/ [allow(unused)]",
                // A new name, or a macro that is handed the name.
                "use include as pull; pull!(\"../../../outside.rs\");",
                "use r#include as pull; pull!(\"../../../outside.rs\");",
                "use core::include as pull;",
                "use core::{line, include /* a */ as\n pull};",
                "use core::include_bytes;",
                "load!(include);",
                "macro_rules! m { ($file:literal) => { include!($file); } }",
                "macro_rules! m { ($file:literal) => { #[path = $file] mod a; } }",
                "macro_rules! m { ($a:meta) => { #[$a] mod a; } } m!(path = \"../../x.rs\");",
                "macro_rules! m { ($a:tt) => { #$a mod a; } } m!([path = \"../../x.rs\"]);",
                "m!(#[x] [path = \"../../docs/kernel.rs\"]);",
                "m!(#[x] path = r\"../../docs/kernel.rs\");",
                // rustc looks for the file from wherever the macro is used.
                "macro_rules! m { () => { include!(\"../part.rs\"); } }",
                // The Mac and Windows file systems ignore case.
                "include!(\"evil.MD\");",
                "#[path = \"evil.MD\"] mod evil;",
                "#[doc = include_str!(\"evil.MD\")] pub struct S;",
            ],
        )
    }

    #[test]
    fn burnos_documentation_cannot_load_other_files() -> Result<()> {
        check_samples(
            "docs",
            &[
                "#[doc = \"text\"] #[doc(hidden)] pub struct S;",
                "/// Results may include a previous\n/// path and include\n/// the doc = text.",
                "//! ```\n//! let path = \"src/path/name.rs\"; let mut path = path;\n//! ```",
            ],
            &[
                "use core::include_str as pull; #[doc = pull!(\"../../a.md\")] pub struct S;",
                "use include_str as pull; #[doc = pull!(\"../../a.md\")] pub struct S;",
                "#[doc = pull!(\"../../a.md\")] pub struct S;",
                "#[doc = /* ] */ include_str!(\"../../a.md\")] pub struct S;",
                "#[doc = /* include_str */ include_str!(\"../../a.md\")] pub struct S;",
                "#[doc = concat!(include_str!(\"../part.txt\"), include_str!(\"../../a.md\"))] struct S;",
                "#[doc = concat!(\"]\", include_str!(\"../../a.md\"))] pub struct S;",
                "macro_rules! d { ($x:expr) => { #[doc = $x] pub struct S; }; }",
                "#![doc = include_str!(\"../part.txt\")]",
                "#[cfg_attr(doctest, doc = include_str!(\"../../a.md\"))] pub struct S;",
                "#[doc = \"```\\ninclu\\x64e!()\\n```\"] pub struct S;",
                "#[doc = \"```\nuse include as pull;\n```\"] pub struct S;",
                // Examples in documentation are compiled too.
                "/// ```\n/// include!(\"/outside.rs\");\n/// ```",
                "/// ```\n/// use include\n///   as pull;\n/// ```",
                "/// ```\n/// #[path // a\n/// = \"/outside.rs\"] mod a;\n/// ```",
                "/// ```\n/// mod outside;\n/// ```",
                "/// ```\n/// // let\n/// #[path = \"/outside.rs\"] mod a;\n/// ```",
                "/**\n * ```\n * #[path\n * = \"/outside.rs\"] mod a;\n */",
                "/// ```\n/// macro_rules! m { ($a:ident) => { #[$a = \"/x.rs\"] mod a; } } m!(path);",
            ],
        )
    }

    #[test]
    fn burnos_source_may_not_name_the_assembly_macros() -> Result<()> {
        let dir = env::temp_dir().join(format!("burnos-audit-names-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        let roots = BTreeSet::from([dir.clone()]);
        for (file, sample, expected) in [
            ("a.rs", "core::arch::asm!(\"nop\")", true),
            ("a.rs", "m!(asm);", true),
            ("a.rs", "use core::arch::{r#global_asm as cpu};", true),
            ("a.rs", "/// ```\n/// core::arch::asm\n/// !(\"nop\")", true),
            // Compiled on a file system that ignores case.
            ("a.RS", "m!(naked_asm);", true),
            ("a.txt", "asm!(\"nop\")", true),
            ("a.rs", "// asm!\nlet a = \"asm!\";", false),
            ("a.md", "asm!(\"nop\")", false),
            ("a.MD", "asm!(\"nop\")", false),
        ] {
            fs::write(dir.join(file), sample)?;
            assert_eq!(check_local(&roots)?, expected, "{file}: {sample}");
            fs::remove_file(dir.join(file))?;
        }
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn inline_assembly_scan_refuses_links() -> Result<()> {
        let dir = env::temp_dir().join(format!("burnos-audit-links-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src"))?;
        fs::write(dir.join("outside.rs"), "")?;
        for target in ["outside.rs", "src", "missing.rs"] {
            let link = dir.join("src/link.rs");
            std::os::unix::fs::symlink(dir.join(target), &link)?;
            let error = has_asm(&dir.join("src")).expect_err(target).to_string();
            assert!(error.contains("Unexpected link at"), "{target}: {error}");
            fs::remove_file(link)?;
        }
        // Reading a pipe or a device could block forever.
        let error = has_asm(Path::new("/dev/null")).expect_err("device");
        assert!(error.to_string().contains("Irregular file at"), "{error}");
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn only_the_reviewed_crates_may_contain_inline_assembly() {
        let reviewed: BTreeSet<_> = ASM.iter().map(|(id, _)| id.to_string()).collect();
        assert!(check_asm(&reviewed).is_ok());
        for id in ["burnos v2.0.0-alpha.1", "new-kernel v1.0.0", "cmov v0.5.5"] {
            let mut found = reviewed.clone();
            found.insert(id.into());
            let error = check_asm(&found).expect_err(id).to_string();
            assert!(error.contains(id), "{error}");
        }
        let mut found = reviewed.clone();
        for id in ["cmov v0.5.4", "zmij v1.0.23"] {
            assert!(found.remove(id));
        }
        let error = check_asm(&found).expect_err("stale entries").to_string();
        assert!(error.contains("cmov v0.5.4, zmij v1.0.23"), "{error}");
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
