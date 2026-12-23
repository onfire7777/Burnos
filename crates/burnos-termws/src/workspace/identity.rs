//! Canonical root validation, native directory identity (`dev`/`ino` on Unix,
//! `FileIdInfo` on Windows), and strict workspace path containment.
//!
//! EXCLUSIVE OWNERSHIP: task `t_a98eecfb` (`burnos-impl`).

use crate::{
    error::WorkspaceError,
    types::{DirectoryIdentity, PathContainmentPolicy, WorkspaceMetadata},
};
use std::{
    ffi::OsStr,
    fs::{self, File},
    path::{Component, Path, PathBuf},
    sync::Arc,
};

const MAX_METADATA_SCAN_ENTRIES: usize = 4096;

/// Open directory handle for detecting replacement of a registered root.
#[derive(Clone, Debug)]
pub struct OpenDirectory {
    canonical_path: PathBuf,
    identity: DirectoryIdentity,
    _handle: Arc<File>,
}

impl OpenDirectory {
    /// Validate `path` as an ordinary local directory (non-symlink, non-reparse),
    /// canonicalize it, and acquire an open native directory handle pinned to its
    /// filesystem identity (`dev`/`ino` on Unix, `FileIdInfo` on Windows).
    pub fn open(path: &Path) -> Result<Self, WorkspaceError> {
        validate_root(path)?;
        // Strip trailing separators and `.` before inspecting the final entry;
        // otherwise POSIX may follow a symlink even with symlink_metadata.
        let inspected: PathBuf = path.components().collect();
        let invalid = |err: std::io::Error| WorkspaceError::InvalidRoot {
            path: path.to_owned(),
            reason: err.to_string(),
        };
        if !is_ordinary_dir(&fs::symlink_metadata(&inspected).map_err(invalid)?) {
            return Err(WorkspaceError::InvalidRoot {
                path: path.to_owned(),
                reason: "expected a directory, not a link or reparse point".into(),
            });
        }
        // Apply native no-follow flags to the original entry, not only to a
        // path that canonicalization might already have dereferenced.
        let (handle, identity) = open_native_directory(&inspected)?;
        let canonical_path = fs::canonicalize(&inspected).map_err(invalid)?;
        if canonical_path != inspected {
            validate_root(&canonical_path)?;
            if open_native_directory(&canonical_path)?.1 != identity {
                return Err(WorkspaceError::DirectoryIdentityChanged {
                    path: canonical_path,
                });
            }
        }
        Ok(Self {
            canonical_path,
            identity,
            _handle: Arc::new(handle),
        })
    }

    pub fn canonical_path(&self) -> &Path {
        &self.canonical_path
    }

    pub fn identity(&self) -> DirectoryIdentity {
        self.identity
    }

    /// Re-open the canonical directory path and verify its native identity has
    /// not changed on disk.
    pub fn verify(&self) -> Result<(), WorkspaceError> {
        verify_directory_identity(&self.canonical_path, self.identity).map(|_| ())
    }
}

/// Re-open `canonical_path` and verify its canonical location and native
/// `DirectoryIdentity` still match `expected`.
pub(crate) fn verify_directory_identity(
    canonical_path: &Path,
    expected: DirectoryIdentity,
) -> Result<OpenDirectory, WorkspaceError> {
    let reopened = OpenDirectory::open(canonical_path).map_err(|_| {
        WorkspaceError::DirectoryIdentityChanged {
            path: canonical_path.to_path_buf(),
        }
    })?;
    if reopened.canonical_path != canonical_path || reopened.identity != expected {
        return Err(WorkspaceError::DirectoryIdentityChanged {
            path: canonical_path.to_path_buf(),
        });
    }
    Ok(reopened)
}

/// Validate a workspace-relative path component by component, rejecting `..`,
/// absolute/prefix components, symlinks/reparse points, hidden entries (when
/// disallowed), and verifying canonical containment under `canonical_root`.
pub fn resolve_contained_path(
    canonical_root: &Path,
    relative: &Path,
    policy: &PathContainmentPolicy,
) -> Result<PathBuf, WorkspaceError> {
    let root = OpenDirectory::open(canonical_root)?;
    root.resolve(relative, policy)
}

impl OpenDirectory {
    /// The caller must have just opened or reverified this pin. Check again
    /// after traversal: a path is a snapshot, not an OS sandbox capability.
    pub(super) fn resolve(
        &self,
        relative: &Path,
        policy: &PathContainmentPolicy,
    ) -> Result<PathBuf, WorkspaceError> {
        let root = self.canonical_path();
        let escape = |reason: &str| WorkspaceError::PathEscape {
            workspace_root: root.to_owned(),
            requested: relative.to_owned(),
            reason: reason.into(),
        };
        // Validate all input lexically before probing even the first component.
        // Don't allocate a component vector proportional to untrusted input.
        let validate = |suffix: &Path| {
            let mut depth = 0;
            for component in suffix.components() {
                match component {
                    Component::CurDir => continue,
                    Component::Normal(name) => {
                        depth += 1;
                        if depth > policy.max_depth {
                            return Err(WorkspaceError::DisallowedComponent {
                                component: name.to_string_lossy().into_owned(),
                                reason: "path exceeds the maximum depth".into(),
                            });
                        }
                        validate_component(name, policy)?;
                    }
                    Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                        return Err(escape("expected a relative path without parent traversal"));
                    }
                }
            }
            Ok(())
        };
        let canonicalize = |path: &Path| {
            let resolved = fs::canonicalize(path)
                .map_err(|e| WorkspaceError::io("canonicalize_contained_path", e))?;
            let suffix = resolved
                .strip_prefix(root)
                .map_err(|_| escape("canonical target escapes workspace root"))?;
            validate(suffix)?;
            Ok::<_, WorkspaceError>(resolved)
        };
        validate(relative)?;
        let mut current = root.to_owned();
        for component in relative.components() {
            let Component::Normal(name) = component else {
                continue;
            };
            current.push(name);
            let mut meta = fs::symlink_metadata(&current)
                .map_err(|e| WorkspaceError::io("resolve_contained_path", e))?;
            if meta.is_symlink() || is_reparse_point(&meta) {
                if policy.reject_symlinks {
                    return Err(escape("symlinks and reparse points are disallowed"));
                }
                // Even an opt-in link must terminate inside the root *before*
                // probing the next component, not just at the end of the walk.
                current = canonicalize(&current)?;
                meta = fs::symlink_metadata(&current)
                    .map_err(|e| WorkspaceError::io("resolve_link_target", e))?;
            }
            if (!meta.is_dir() && !meta.is_file())
                || is_reparse_point(&meta)
                || (!policy.allow_hidden && is_hidden(&meta))
            {
                return Err(WorkspaceError::DisallowedComponent {
                    component: name.to_string_lossy().into_owned(),
                    reason: "special or hidden filesystem object".into(),
                });
            }
        }
        let resolved = canonicalize(&current)?;
        self.verify()?;
        Ok(resolved)
    }

    pub(super) fn resolve_dir(
        &self,
        relative: &Path,
        policy: &PathContainmentPolicy,
    ) -> Result<PathBuf, WorkspaceError> {
        let path = self.resolve(relative, policy)?;
        if !path.is_dir() {
            return Err(WorkspaceError::NotADirectory { path });
        }
        Ok(path)
    }
}

/// Inspect single-level lightweight project markers inside an already-validated
/// workspace directory (bounded entry scan, never recurses).
pub fn inspect_metadata(
    canonical_root: &Path,
    policy: &PathContainmentPolicy,
) -> Result<WorkspaceMetadata, WorkspaceError> {
    OpenDirectory::open(canonical_root)?.inspect(policy)
}

impl OpenDirectory {
    pub(super) fn inspect(
        &self,
        policy: &PathContainmentPolicy,
    ) -> Result<WorkspaceMetadata, WorkspaceError> {
        let entries = fs::read_dir(self.canonical_path())
            .map_err(|err| WorkspaceError::io("inspect_metadata", err))?;
        let mut meta = WorkspaceMetadata::default();
        for (index, entry) in entries.enumerate() {
            if index >= MAX_METADATA_SCAN_ENTRIES {
                meta.truncated_scan = true;
                break;
            }
            let Ok(entry) = entry else {
                meta.truncated_scan = true;
                continue;
            };
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            // DirEntry::metadata does not follow links. Neither the marker
            // scan nor discovery should ever opt into linked project files.
            let Ok(info) = entry.metadata() else {
                meta.truncated_scan = true;
                continue;
            };
            if info.is_symlink() || is_reparse_point(&info) || !(info.is_dir() || info.is_file()) {
                continue;
            }
            match name.as_str() {
                ".git" => meta.has_git = true, // regular file in a Git worktree
                "Cargo.toml" if info.is_file() => meta.has_cargo_toml = true,
                "package.json" if info.is_file() => meta.has_package_json = true,
                "pyproject.toml" if info.is_file() => meta.has_pyproject = true,
                "go.mod" if info.is_file() => meta.has_go_mod = true,
                _ => {}
            }
            if !name.starts_with('.')
                && !is_hidden(&info)
                && validate_component(name.as_ref(), policy).is_ok()
            {
                meta.visible_entry_count += 1;
            }
        }
        self.verify()?;
        meta.project_kind_hint = derive_project_kind_hint(&meta);
        Ok(meta)
    }
}

fn derive_project_kind_hint(meta: &WorkspaceMetadata) -> Option<String> {
    let mut kinds = Vec::new();
    if meta.has_cargo_toml {
        kinds.push("rust");
    }
    if meta.has_go_mod {
        kinds.push("go");
    }
    if meta.has_pyproject {
        kinds.push("python");
    }
    if meta.has_package_json {
        kinds.push("node");
    }

    if !kinds.is_empty() {
        return Some(kinds.join("+"));
    }
    if meta.has_git {
        return Some("git".into());
    }
    None
}

/// Validate one path component name against containment naming/safety rules.
pub(crate) fn validate_component(
    name: &OsStr,
    policy: &PathContainmentPolicy,
) -> Result<(), WorkspaceError> {
    let Some(text) = name.to_str() else {
        return Err(WorkspaceError::DisallowedComponent {
            component: name.to_string_lossy().into_owned(),
            reason: "component must be valid UTF-8".into(),
        });
    };
    let reason = if text.is_empty() || text.len() > policy.max_component_bytes {
        "empty or oversized path component"
    } else if !policy.allow_hidden && text.starts_with('.') {
        "hidden path components are disallowed"
    } else if has_unsafe_text_chars(text) {
        "component contains control or bidi characters"
    } else if text.contains([':', '\\', '/']) {
        "component contains separator or drive characters"
    } else if text.ends_with([' ', '.']) {
        "component ends in a space or dot"
    } else {
        return Ok(());
    };
    Err(WorkspaceError::DisallowedComponent {
        component: text.to_owned(),
        reason: reason.into(),
    })
}

/// Returns `true` if `text` contains NUL, any Unicode control char, or Unicode
/// bidirectional control/override characters.
pub(crate) fn has_unsafe_text_chars(text: &str) -> bool {
    text.chars()
        .any(|c| c == '\0' || c.is_control() || is_bidi_control(c))
}

const fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

/// Returns `true` when `meta` describes a real, ordinary directory (not a
/// symlink and not a Windows reparse point).
pub(crate) fn is_ordinary_dir(meta: &fs::Metadata) -> bool {
    meta.is_dir() && !meta.is_symlink() && !is_reparse_point(meta)
}

fn validate_root(path: &Path) -> Result<(), WorkspaceError> {
    if !path.is_absolute()
        || path.parent().is_none()
        || path.components().any(|p| p == Component::ParentDir)
        || path.to_str().is_none_or(has_unsafe_text_chars)
    {
        return Err(WorkspaceError::InvalidRoot {
            path: path.to_owned(),
            reason: "expected a named absolute directory without traversal or unsafe text".into(),
        });
    }
    #[cfg(windows)]
    check_local_location(path)?;
    Ok(())
}

fn directory_metadata(handle: &File, path: &Path) -> Result<fs::Metadata, WorkspaceError> {
    let meta = handle
        .metadata()
        .map_err(|e| WorkspaceError::io("stat_native_directory", e))?;
    if !is_ordinary_dir(&meta) {
        return Err(WorkspaceError::InvalidRoot {
            path: path.to_owned(),
            reason: "handle does not identify an ordinary directory".into(),
        });
    }
    Ok(meta)
}

#[cfg(windows)]
pub(crate) fn is_reparse_point(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
pub(crate) fn is_reparse_point(_meta: &fs::Metadata) -> bool {
    false
}

#[cfg(windows)]
pub(super) fn is_hidden(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN;
    meta.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0
}

#[cfg(not(windows))]
pub(super) fn is_hidden(_meta: &fs::Metadata) -> bool {
    false
}

#[cfg(windows)]
fn check_local_location(path: &Path) -> Result<(), WorkspaceError> {
    use std::path::Prefix;
    use windows_sys::Win32::{
        Storage::FileSystem::GetDriveTypeW,
        System::WindowsProgramming::{DRIVE_FIXED, DRIVE_RAMDISK, DRIVE_REMOVABLE},
    };
    let drive = path
        .components()
        .next()
        .and_then(|c| match c {
            Component::Prefix(p) => match p.kind() {
                Prefix::Disk(d) | Prefix::VerbatimDisk(d) => Some(d),
                _ => None,
            },
            _ => None,
        })
        .ok_or_else(|| WorkspaceError::InvalidRoot {
            path: path.to_path_buf(),
            reason: "workspace root must reside on a local drive".into(),
        })?;
    let root = [drive as u16, b':' as u16, b'\\' as u16, 0];
    // SAFETY: `root` is a valid NUL-terminated UTF-16 drive root path (`X:\`).
    let drive_type = unsafe { GetDriveTypeW(root.as_ptr()) };
    if !matches!(drive_type, DRIVE_FIXED | DRIVE_REMOVABLE | DRIVE_RAMDISK) {
        return Err(WorkspaceError::InvalidRoot {
            path: path.to_path_buf(),
            reason: "workspace root must reside on a local drive".into(),
        });
    }
    Ok(())
}

#[cfg(unix)]
fn open_native_directory(path: &Path) -> Result<(File, DirectoryIdentity), WorkspaceError> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let handle = File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .map_err(|err| WorkspaceError::InvalidRoot {
            path: path.to_path_buf(),
            reason: format!("failed to open native directory handle: {err}"),
        })?;
    let stat = directory_metadata(&handle, path)?;
    Ok((
        handle,
        DirectoryIdentity {
            volume_id: stat.dev(),
            file_id: u128::from(stat.ino()).to_le_bytes(),
        },
    ))
}

#[cfg(windows)]
fn open_native_directory(path: &Path) -> Result<(File, DirectoryIdentity), WorkspaceError> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO,
        FILE_READ_ATTRIBUTES, FileIdInfo, GetFileInformationByHandleEx,
    };
    let handle = File::options()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|err| WorkspaceError::InvalidRoot {
            path: path.to_path_buf(),
            reason: format!("failed to open native directory handle: {err}"),
        })?;
    directory_metadata(&handle, path)?;
    let mut info = FILE_ID_INFO::default();
    // SAFETY: `handle` is an open file handle with `FILE_READ_ATTRIBUTES` and
    // `info` is the exact Win32 output struct for `FileIdInfo`.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            handle.as_raw_handle(),
            FileIdInfo,
            std::ptr::from_mut(&mut info).cast(),
            std::mem::size_of_val(&info) as u32,
        )
    };
    if ok == 0 {
        return Err(WorkspaceError::io(
            "get_file_information_by_handle_ex",
            std::io::Error::last_os_error(),
        ));
    }
    Ok((
        handle,
        DirectoryIdentity {
            volume_id: info.VolumeSerialNumber,
            file_id: info.FileId.Identifier,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::test_support::TempDir;

    #[test]
    fn open_directory_validates_and_pins_identity() {
        let tmp = TempDir::new("identity-open");
        let root = tmp.path().join("project");
        fs::create_dir(&root).unwrap();

        let opened = OpenDirectory::open(&root).unwrap();
        assert_eq!(opened.canonical_path(), root.as_path());
        assert_ne!(opened.identity().file_id, [0u8; 16]);
        opened.verify().unwrap();
    }

    #[test]
    fn open_directory_rejects_relative_missing_file_and_filesystem_root() {
        let tmp = TempDir::new("identity-invalid");
        let file = tmp.path().join("not-a-dir.txt");
        fs::write(&file, "hello").unwrap();

        assert!(matches!(
            OpenDirectory::open(Path::new("relative/path")),
            Err(WorkspaceError::InvalidRoot { .. })
        ));
        assert!(matches!(
            OpenDirectory::open(&tmp.path().join("missing")),
            Err(WorkspaceError::InvalidRoot { .. })
        ));
        assert!(matches!(
            OpenDirectory::open(&file),
            Err(WorkspaceError::InvalidRoot { .. })
        ));
        #[cfg(unix)]
        assert!(matches!(
            OpenDirectory::open(Path::new("/")),
            Err(WorkspaceError::InvalidRoot { .. })
        ));
    }

    #[test]
    fn open_directory_detects_toctou_swap() {
        let tmp = TempDir::new("identity-toctou");
        let ws = tmp.path().join("demo");
        let moved = tmp.path().join("demo-moved");
        fs::create_dir(&ws).unwrap();

        let opened = OpenDirectory::open(&ws).unwrap();
        opened.verify().unwrap();

        // Replace directory at the exact same path with a fresh directory.
        fs::rename(&ws, &moved).unwrap();
        fs::create_dir(&ws).unwrap();

        assert!(matches!(
            opened.verify(),
            Err(WorkspaceError::DirectoryIdentityChanged { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn open_directory_rejects_symlink_root_even_with_trailing_slash() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new("identity-symlink-root");
        let real = tmp.path().join("real");
        let link = tmp.path().join("link");
        fs::create_dir(&real).unwrap();
        symlink(&real, &link).unwrap();

        assert!(matches!(
            OpenDirectory::open(&link),
            Err(WorkspaceError::InvalidRoot { .. })
        ));

        let with_slash = PathBuf::from(format!("{}/", link.display()));
        assert!(matches!(
            OpenDirectory::open(&with_slash),
            Err(WorkspaceError::InvalidRoot { .. })
        ));
    }

    #[test]
    fn resolve_contained_path_allows_valid_relative_paths_and_curdir() {
        let tmp = TempDir::new("resolve-valid");
        let ws = tmp.path().join("ws");
        let nested = ws.join("src").join("nested");
        fs::create_dir_all(&nested).unwrap();
        let file = nested.join("main.rs");
        fs::write(&file, "fn main() {}\n").unwrap();

        let policy = PathContainmentPolicy::default();

        assert_eq!(
            resolve_contained_path(&ws, Path::new(""), &policy).unwrap(),
            ws
        );
        assert_eq!(
            resolve_contained_path(&ws, Path::new("."), &policy).unwrap(),
            ws
        );
        assert_eq!(
            resolve_contained_path(&ws, Path::new("src/./nested"), &policy).unwrap(),
            nested
        );
        assert_eq!(
            resolve_contained_path(&ws, Path::new("src/nested/main.rs"), &policy).unwrap(),
            file
        );
    }

    #[test]
    fn resolve_contained_path_rejects_traversal_and_absolute_paths() {
        let tmp = TempDir::new("resolve-escape");
        let ws = tmp.path().join("ws");
        let sub = ws.join("a");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let policy = PathContainmentPolicy::default();

        assert!(matches!(
            resolve_contained_path(&ws, Path::new(".."), &policy),
            Err(WorkspaceError::PathEscape { .. })
        ));
        assert!(matches!(
            resolve_contained_path(&ws, Path::new("a/../../outside"), &policy),
            Err(WorkspaceError::PathEscape { .. })
        ));
        // Even if the leading segment does not exist, `..` still yields PathEscape.
        assert!(matches!(
            resolve_contained_path(&ws, Path::new("missing/../../outside"), &policy),
            Err(WorkspaceError::PathEscape { .. })
        ));
        assert!(matches!(
            resolve_contained_path(&ws, &outside, &policy),
            Err(WorkspaceError::PathEscape { .. })
        ));
    }

    #[test]
    fn resolve_contained_path_enforces_hidden_depth_and_component_rules() {
        let tmp = TempDir::new("resolve-policy");
        let ws = tmp.path().join("ws");
        fs::create_dir_all(ws.join("a/b/c")).unwrap();
        fs::write(ws.join(".env"), "KEY=val\n").unwrap();

        let strict = PathContainmentPolicy::default();
        assert!(matches!(
            resolve_contained_path(&ws, Path::new(".env"), &strict),
            Err(WorkspaceError::DisallowedComponent { .. })
        ));

        let allow_hidden = PathContainmentPolicy {
            allow_hidden: true,
            ..Default::default()
        };
        assert_eq!(
            resolve_contained_path(&ws, Path::new(".env"), &allow_hidden).unwrap(),
            ws.join(".env")
        );

        let shallow = PathContainmentPolicy {
            max_depth: 2,
            ..Default::default()
        };
        assert!(matches!(
            resolve_contained_path(&ws, Path::new("a/b/c"), &shallow),
            Err(WorkspaceError::DisallowedComponent { .. })
        ));

        let short_name = PathContainmentPolicy {
            max_component_bytes: 4,
            ..Default::default()
        };
        assert!(matches!(
            resolve_contained_path(&ws, Path::new("abcdef"), &short_name),
            Err(WorkspaceError::DisallowedComponent { .. })
        ));

        assert!(matches!(
            resolve_contained_path(&ws, Path::new("bad\u{202e}name"), &strict),
            Err(WorkspaceError::DisallowedComponent { .. })
        ));
        assert!(matches!(
            resolve_contained_path(&ws, Path::new("trailing."), &strict),
            Err(WorkspaceError::DisallowedComponent { .. })
        ));
        assert!(matches!(
            resolve_contained_path(&ws, Path::new("trailing "), &strict),
            Err(WorkspaceError::DisallowedComponent { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn resolve_contained_path_rejects_symlink_escape_and_internal_symlink() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new("resolve-symlink");
        let ws = tmp.path().join("ws");
        let outside = tmp.path().join("outside");
        let internal = ws.join("real_sub");
        fs::create_dir_all(&internal).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("secret.txt"), "nope").unwrap();
        fs::write(internal.join("ok.txt"), "yes").unwrap();

        symlink(&outside, ws.join("escape_link")).unwrap();
        symlink(&internal, ws.join("internal_link")).unwrap();

        let strict = PathContainmentPolicy::default();
        assert!(matches!(
            resolve_contained_path(&ws, Path::new("escape_link"), &strict),
            Err(WorkspaceError::PathEscape { .. })
        ));
        assert!(matches!(
            resolve_contained_path(&ws, Path::new("escape_link/secret.txt"), &strict),
            Err(WorkspaceError::PathEscape { .. })
        ));
        assert!(matches!(
            resolve_contained_path(&ws, Path::new("internal_link/ok.txt"), &strict),
            Err(WorkspaceError::PathEscape { .. })
        ));

        // Even with reject_symlinks = false, escaping symlinks MUST be rejected.
        let allow_internal = PathContainmentPolicy {
            reject_symlinks: false,
            ..Default::default()
        };
        assert!(matches!(
            resolve_contained_path(&ws, Path::new("escape_link/secret.txt"), &allow_internal),
            Err(WorkspaceError::PathEscape { .. })
        ));
        assert_eq!(
            resolve_contained_path(&ws, Path::new("internal_link/ok.txt"), &allow_internal)
                .unwrap(),
            internal.join("ok.txt")
        );
    }

    #[test]
    fn inspect_metadata_detects_markers_and_counts_visible_entries() {
        let tmp = TempDir::new("metadata");
        let ws = tmp.path().join("rust-app");
        fs::create_dir_all(ws.join(".git")).unwrap();
        fs::write(ws.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        fs::write(ws.join("README.md"), "# demo\n").unwrap();
        fs::write(ws.join(".hidden"), "secret\n").unwrap();
        fs::create_dir(ws.join("src")).unwrap();

        let meta = inspect_metadata(&ws, &PathContainmentPolicy::default()).unwrap();
        assert!(meta.has_git);
        assert!(meta.has_cargo_toml);
        assert!(!meta.has_package_json);
        assert!(!meta.has_pyproject);
        assert!(!meta.has_go_mod);
        assert_eq!(meta.visible_entry_count, 3); // Cargo.toml, README.md, src
        assert!(!meta.truncated_scan);
        assert_eq!(meta.project_kind_hint.as_deref(), Some("rust"));
    }

    #[cfg(unix)]
    #[test]
    fn opt_in_links_must_not_leave_the_root_then_reenter() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new("bounce");
        let root = tmp.path().join("project");
        let outside = tmp.path().join("project-other");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&outside).unwrap();
        symlink(&outside, root.join("out")).unwrap();
        symlink(&root, outside.join("back")).unwrap();
        let policy = PathContainmentPolicy {
            reject_symlinks: false,
            ..Default::default()
        };
        assert!(matches!(
            resolve_contained_path(&root, Path::new("out/back"), &policy),
            Err(WorkspaceError::PathEscape { .. })
        ));
        assert!(matches!(
            resolve_contained_path(&root, Path::new("out/absent"), &policy),
            Err(WorkspaceError::PathEscape { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn metadata_ignores_links_and_spurious_markers_even_with_relaxed_path_policy() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new("markers");
        let root = tmp.path().join("project");
        fs::create_dir_all(root.join("Cargo.toml")).unwrap();
        fs::write(root.join("package.json"), "").unwrap();
        fs::write(root.join("pyproject.toml"), "").unwrap();
        symlink(root.join("package.json"), root.join("go.mod")).unwrap();
        let policy = PathContainmentPolicy {
            reject_symlinks: false,
            ..Default::default()
        };
        let meta = inspect_metadata(&root, &policy).unwrap();
        assert!(!meta.has_cargo_toml && !meta.has_go_mod);
        assert!(meta.has_pyproject && meta.has_package_json);
        assert_eq!(meta.visible_entry_count, 3);
        let link = tmp.path().join("linked");
        symlink(&root, &link).unwrap();
        assert!(inspect_metadata(&link, &policy).is_err());
    }

    #[test]
    fn root_cannot_walk_up_from_an_apparently_selected_folder() {
        let tmp = TempDir::new("parent");
        let root = tmp.path().join("project");
        fs::create_dir(&root).unwrap();
        assert!(matches!(
            OpenDirectory::open(Path::new(&format!(
                "{}{}..",
                root.display(),
                std::path::MAIN_SEPARATOR
            ))),
            Err(WorkspaceError::InvalidRoot { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn root_checks_the_resolved_name_as_well_as_the_input() {
        let tmp = TempDir::new("canonical");
        let parent = tmp.path().join("bad\u{202e}parent");
        fs::create_dir_all(parent.join("project")).unwrap();
        let alias = tmp.path().join("parent");
        std::os::unix::fs::symlink(parent, &alias).unwrap();
        assert!(matches!(
            OpenDirectory::open(&alias.join("project")),
            Err(WorkspaceError::InvalidRoot { .. })
        ));
    }
}
