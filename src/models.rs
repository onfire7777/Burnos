//! Local model data only. BurnOS never starts a server, runs a manifest,
//! copies a model template or accepts an arbitrary path from speech.
use crate::Result;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

pub const BUILTIN_SHA256: &str = "7f4030143c1c477224c5434f8272c662a8b042079a0a584f0a27a1684fe2e1fa";
const MAX_MANIFEST: u64 = 64 * 1024;
const MAX_WEIGHT: u64 = 32 * 1024 * 1024 * 1024;
const LAYER: &str = "application/vnd.ollama.image.model";

fn is_gguf(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("gguf"))
}

fn strip_gguf(name: &str) -> &str {
    if is_gguf(name) && name.len() > 5 {
        &name[..name.len() - 5]
    } else {
        name
    }
}

fn join_segments(root: &Path, segments: &[&str]) -> PathBuf {
    segments
        .iter()
        .fold(root.to_path_buf(), |path, part| path.join(part))
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum Selection {
    #[default]
    BuiltIn,
    File {
        name: String,
        sha256: String,
    },
    Installed {
        tag: String,
        sha256: String,
    },
}

impl Selection {
    pub fn label(&self) -> String {
        match self {
            Self::BuiltIn => "Built-in Qwen3 0.6B".into(),
            Self::File { name, .. } if safe_name(name) => strip_gguf(name).into(),
            Self::Installed { tag, .. } if safe_name(tag) => {
                format!("Qwen3 {}", tag.to_ascii_uppercase())
            }
            _ => "Unavailable model".into(),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Candidate {
    pub model: Selection,
    pub bytes: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct Library {
    pub bundled: PathBuf,
    files: PathBuf,
    installed: Option<PathBuf>,
}

#[derive(Deserialize)]
struct Manifest {
    #[serde(rename = "schemaVersion")]
    version: u32,
    layers: Vec<Layer>,
}
#[derive(Deserialize)]
struct Layer {
    #[serde(rename = "mediaType")]
    media_type: String,
    digest: String,
    size: u64,
}

fn safe_name(name: &str) -> bool {
    name.len() <= 80
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_. ".contains(&b))
        && !name.ends_with([' ', '.'])
        && !name.contains("..")
}
fn valid_hash(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}
fn local_file(dir: &Path, name: &str) -> Result<PathBuf> {
    if !safe_name(name) {
        return Err("Invalid model file name".into());
    }
    let path = dir.join(name);
    let info = fs::symlink_metadata(&path)?;
    if !info.is_file() || info.len() > MAX_WEIGHT || info.len() < 24 {
        return Err("Unsupported local model file".into());
    }
    let dir = dir.canonicalize()?;
    let path = path.canonicalize()?;
    if path.parent() != Some(dir.as_path()) {
        return Err("Invalid model location".into());
    }
    Ok(path)
}

fn names(dir: &Path) -> Vec<String> {
    let Ok(items) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<_> = items
        .take(256)
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|s| safe_name(s))
        .collect();
    names.sort();
    names
}

fn check_header(path: &Path) -> Result<u64> {
    let mut file = File::open(path)?;
    let mut header = [0; 8];
    file.read_exact(&mut header)?;
    if !matches!(&header, b"GGUF\x02\0\0\0" | b"GGUF\x03\0\0\0") {
        return Err("Expected GGUF version 2 or 3".into());
    }
    Ok(file.metadata()?.len())
}

fn sha256(path: &Path, cancel: &AtomicBool) -> Result<String> {
    let mut file = File::open(path)?;
    let mut h = Sha256::new();
    let mut block = vec![0; 512 * 1024];
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err("Model change cancelled".into());
        }
        let n = file.read(&mut block)?;
        if n == 0 {
            break;
        }
        h.update(&block[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

impl Library {
    #[cfg(test)]
    pub(crate) fn managed_only(&mut self) {
        self.installed = None;
    }
    pub fn new(bundled: PathBuf, profile: &Path) -> Self {
        let installed = std::env::var_os("OLLAMA_MODELS")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
                    .map(|s| PathBuf::from(s).join(".ollama").join("models"))
            })
            .filter(|p| p.is_absolute());
        Self {
            bundled,
            files: profile.join("models"),
            installed,
        }
    }

    // Both supported registry layouts use immutable content-addressed blobs.
    // Only a V2 tag may be a symlink and its target must be a manifest blob.
    fn manifest(root: &Path, dir: &Path, tag: &str, v2: bool) -> Result<Candidate> {
        let location = dir.join(tag);
        let metadata = fs::symlink_metadata(&location)?;
        let bytes = if v2 && metadata.is_symlink() {
            let target = location.canonicalize()?;
            let name = target
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or("Invalid manifest link")?;
            let hash = name
                .strip_prefix("sha256-")
                .filter(|s| valid_hash(s))
                .ok_or("Invalid manifest digest")?;
            if target != local_file(&root.join("blobs"), name)? {
                return Err("Untrusted manifest link".into());
            }
            let bytes = read_manifest(&target)?;
            if crate::hash_bytes(&bytes) != hash {
                return Err("Manifest changed".into());
            }
            bytes
        } else if metadata.is_file() {
            read_manifest(&location)?
        } else {
            return Err("Unsupported model manifest".into());
        };
        let info: Manifest = serde_json::from_slice(&bytes)?;
        if info.version != 2 {
            return Err("Unsupported manifest version".into());
        }
        let mut models = info.layers.into_iter().filter(|l| l.media_type == LAYER);
        let layer = models.next().ok_or("No model weight")?;
        if models.next().is_some() {
            return Err("Use one dense GGUF file".into());
        }
        let hash = layer
            .digest
            .strip_prefix("sha256:")
            .filter(|h| valid_hash(h))
            .ok_or("Invalid model digest")?
            .to_ascii_lowercase();
        let path = installed_blob(root, &hash)?;
        let size = check_header(&path)?;
        if size != layer.size {
            return Err("Installed model size changed".into());
        }
        Ok(Candidate {
            model: Selection::Installed {
                tag: tag.into(),
                sha256: hash,
            },
            bytes: size,
        })
    }

    pub fn list(&self) -> Vec<Candidate> {
        let mut records = vec![Candidate {
            model: Selection::BuiltIn,
            bytes: self.bundled.metadata().map_or(0, |m| m.len()),
        }];
        if let Some(root) = self.installed.as_ref().and_then(|p| p.canonicalize().ok()) {
            let mut tags = BTreeMap::new();
            for (segments, v2) in [
                (&["manifests-v2", "ollama.com", "library", "qwen3"][..], true),
                (
                    &["manifests", "registry.ollama.ai", "library", "qwen3"][..],
                    false,
                ),
            ] {
                let dir = join_segments(&root, segments);
                if dir.canonicalize().ok().as_ref() != Some(&dir) {
                    continue;
                }
                for tag in names(&dir) {
                    if tags.contains_key(&tag) {
                        continue;
                    }
                    if let Ok(entry) = Self::manifest(&root, &dir, &tag, v2) {
                        tags.insert(tag, entry);
                    }
                }
            }
            let mut seen = BTreeSet::from([BUILTIN_SHA256.to_owned()]);
            for entry in tags.into_values() {
                if let Selection::Installed { sha256, .. } = &entry.model
                    && seen.insert(sha256.clone())
                {
                    records.push(entry);
                }
            }
        }
        if fs::symlink_metadata(&self.files).is_ok_and(|m| m.is_dir()) {
            for name in names(&self.files).into_iter().filter(|s| is_gguf(s)) {
                if let Ok(bytes) = local_file(&self.files, &name).and_then(|p| check_header(&p)) {
                    records.push(Candidate {
                        model: Selection::File {
                            name,
                            sha256: String::new(),
                        },
                        bytes,
                    });
                }
            }
        }
        records[1..].sort_by_key(|r| r.bytes);
        records.truncate(32);
        records
    }

    /// Only a freshly selected local file may acquire a new hash. Stored
    /// selections keep using the exact weight the user chose, even after a
    /// registry tag changes or a download replaces a file with the same name.
    pub fn resolve(
        &self,
        model: &Selection,
        announced: Option<u64>,
        cancel: &AtomicBool,
    ) -> Result<(Selection, PathBuf)> {
        if cancel.load(Ordering::Acquire) {
            return Err("Model change cancelled".into());
        }
        let (path, expected) = match model {
            Selection::BuiltIn => return Ok((model.clone(), self.bundled.clone())),
            Selection::File { name, sha256 }
                if is_gguf(name)
                    && fs::symlink_metadata(&self.files).is_ok_and(|m| m.is_dir()) =>
            {
                (local_file(&self.files, name)?, sha256)
            }
            Selection::Installed { tag, sha256 } if safe_name(tag) && valid_hash(sha256) => {
                let root = self
                    .installed
                    .as_ref()
                    .ok_or("Model storage unavailable")?
                    .canonicalize()?;
                (installed_blob(&root, sha256)?, sha256)
            }
            _ => return Err("Invalid model selection. Say show models.".into()),
        };
        let bytes = check_header(&path)?;
        if announced.is_some_and(|n| n != bytes) {
            return Err("The model changed. Say show models again.".into());
        }
        let hash = sha256(&path, cancel)?;
        if let Selection::File { name, .. } = model
            && announced.is_some()
            && expected.is_empty()
        {
            return Ok((
                Selection::File {
                    name: name.clone(),
                    sha256: hash,
                },
                path,
            ));
        }
        if hash != *expected {
            return Err("The model data changed. Say show models.".into());
        }
        Ok((model.clone(), path))
    }
}

fn installed_blob(root: &Path, hash: &str) -> Result<PathBuf> {
    let dir = root.join("blobs");
    if dir.canonicalize()? != dir {
        return Err("Invalid model directory".into());
    }
    local_file(&dir, &format!("sha256-{hash}"))
}
fn read_manifest(path: &Path) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAX_MANIFEST + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_MANIFEST {
        return Err("Manifest too large".into());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{hash_bytes, store::fixture};
    const DATA: &[u8] = b"GGUF\x03\0\0\0abcdefghijklmnopqrst";
    const OLD: &str = "manifests/registry.ollama.ai/library/qwen3";
    const NEW: &str = "manifests-v2/ollama.com/library/qwen3";
    fn manifest(h: &str) -> String {
        serde_json::json!({"schemaVersion":2,"layers":[
            {"mediaType":LAYER,"digest":format!("sha256:{h}"),"size":DATA.len()},
            {"mediaType":"application/vnd.ollama.image.template","digest":"unused","size":1}
        ]})
        .to_string()
    }

    #[test]
    fn both_manifest_layouts_are_read_only_and_weights_are_pinned() -> Result<()> {
        let dir = fixture();
        for part in ["blobs", OLD, NEW] {
            fs::create_dir_all(dir.join(part))?;
        }
        let library = Library {
            bundled: dir.join("builtin"),
            files: dir.join("models"),
            installed: Some(dir.clone()),
        };
        let h = hash_bytes(DATA);
        let path = dir.join("blobs").join(format!("sha256-{h}"));
        fs::write(&path, DATA)?;
        let line = manifest(&h);
        let old = dir.join(OLD);
        let new = dir.join(NEW);
        fs::write(old.join("legacy"), &line)?;
        fs::write(old.join("invalid"), manifest("../bad"))?;
        fs::write(old.join("empty"), "{}")?;
        fs::write(new.join("large"), "x".repeat(MAX_MANIFEST as usize + 1))?;
        fs::write(new.join("modern"), &line)?;
        let choices = library.list();
        assert_eq!(choices.len(), 2, "{choices:?}");
        let cancel = AtomicBool::new(false);
        let model = choices[1].model.clone();
        assert_eq!(
            library.resolve(&model, None, &cancel)?.1,
            path.canonicalize()?
        );
        fs::remove_file(old.join("legacy"))?;
        let modern = library.list()[1].clone();
        assert_eq!(modern.model.label(), "Qwen3 MODERN");
        fs::write(new.join("modern"), manifest(&"a".repeat(64)))?;
        assert_eq!(library.list().len(), 1);
        // Repointing a tag must not change a stored selection.
        assert!(library.resolve(&modern.model, None, &cancel).is_ok());
        fs::write(&path, b"GGUF\x03\0\0\0Abcdefghijklmnopqrst")?;
        assert!(library.resolve(&model, None, &cancel).is_err());
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn only_verified_v2_links_inside_the_blob_store_are_followed() -> Result<()> {
        use std::os::unix::fs::symlink;
        let dir = fixture();
        for part in ["blobs", "elsewhere", OLD, NEW] {
            fs::create_dir_all(dir.join(part))?;
        }
        let library = Library {
            bundled: dir.join("builtin"),
            files: dir.join("models"),
            installed: Some(dir.clone()),
        };
        let h = hash_bytes(DATA);
        fs::write(dir.join("blobs").join(format!("sha256-{h}")), DATA)?;
        let line = manifest(&h);
        let name = format!("sha256-{}", hash_bytes(line.as_bytes()));
        let inside = dir.join("blobs").join(&name);
        let outside = dir.join("elsewhere").join(&name);
        fs::write(&inside, &line)?;
        fs::write(&outside, &line)?;
        symlink(&outside, dir.join(NEW).join("wrong"))?;
        symlink(&inside, dir.join(OLD).join("link"))?;
        assert_eq!(library.list().len(), 1);
        symlink(&inside, dir.join(NEW).join("good"))?;
        assert_eq!(library.list()[1].model.label(), "Qwen3 GOOD");
        fs::write(&inside, format!("{line} "))?;
        assert_eq!(library.list().len(), 1);
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn file_choices_need_a_fresh_selection_and_matching_digest() -> Result<()> {
        let dir = fixture();
        let library = Library {
            bundled: dir.join("builtin"),
            files: dir.join("models"),
            installed: None,
        };
        fs::create_dir_all(&library.files)?;
        let path = library.files.join("Qwen GGUF.gguf");
        fs::write(&path, DATA)?;
        fs::write(library.files.join(".private.gguf"), DATA)?;
        fs::write(library.files.join("wrong.gguf"), [0; 60])?;
        fs::write(library.files.join("prompt.txt"), DATA)?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&path, library.files.join("link.gguf"))?;
        let choices = library.list();
        assert_eq!(choices.len(), 2, "{choices:?}");
        let cancel = AtomicBool::new(false);
        let file = &choices[1].model;
        let bytes = choices[1].bytes;
        assert!(library.resolve(file, None, &cancel).is_err());
        assert!(library.resolve(file, Some(bytes + 1), &cancel).is_err());
        let (selection, _) = library.resolve(file, Some(bytes), &cancel)?;
        assert_eq!(
            library.resolve(&selection, None, &cancel)?.1,
            path.canonicalize()?
        );
        assert!(!safe_name("../model.gguf"));
        assert!(!safe_name(r"X:\model.gguf"));
        assert!(!safe_name("demo\nsay confirm.gguf"));
        cancel.store(true, Ordering::Release);
        assert!(library.resolve(&selection, None, &cancel).is_err());
        cancel.store(false, Ordering::Release);
        fs::write(path, b"GGUF\x03\0\0\0Abcdefghijklmnopqrst")?;
        assert!(library.resolve(&selection, None, &cancel).is_err());
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn case_insensitive_gguf_segment_joins_and_32_gib_weight_limit() -> Result<()> {
        assert_eq!(MAX_WEIGHT, 32 * 1024 * 1024 * 1024);
        assert!(is_gguf("Qwen3-32B-Q4.GGUF"));
        assert!(is_gguf("model.GgUf"));
        assert!(!is_gguf("model.gguf.bak"));
        assert_eq!(
            Selection::File {
                name: "Qwen3-32B-Q4.GGUF".into(),
                sha256: String::new(),
            }
            .label(),
            "Qwen3-32B-Q4"
        );
        let joined = join_segments(
            Path::new("root"),
            &["manifests-v2", "ollama.com", "library", "qwen3"],
        );
        let expected = Path::new("root")
            .join("manifests-v2")
            .join("ollama.com")
            .join("library")
            .join("qwen3");
        assert_eq!(joined, expected);

        let dir = fixture();
        let library = Library {
            bundled: dir.join("builtin"),
            files: dir.join("models"),
            installed: None,
        };
        fs::create_dir_all(&library.files)?;
        let upper = library.files.join("Qwen3-Upper.GGUF");
        fs::write(&upper, DATA)?;
        let choices = library.list();
        assert_eq!(choices.len(), 2, "{choices:?}");
        assert_eq!(choices[1].model.label(), "Qwen3-Upper");
        let cancel = AtomicBool::new(false);
        let (selection, resolved) =
            library.resolve(&choices[1].model, Some(choices[1].bytes), &cancel)?;
        assert_eq!(resolved, upper.canonicalize()?);
        assert_eq!(
            library.resolve(&selection, None, &cancel)?.1,
            upper.canonicalize()?
        );
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
