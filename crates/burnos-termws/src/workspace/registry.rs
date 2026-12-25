//! In-memory project-workspace registry, spoken-alias normalization and
//! ambiguity detection, bounded single-level folder discovery, and pinned
//! workspace guards.

use super::{
    context::build_command_spec,
    identity::{
        OpenDirectory, has_unsafe_text_chars, is_hidden, is_ordinary_dir, validate_component,
    },
};
use crate::{
    error::WorkspaceError,
    traits::{WorkspaceGuard, WorkspaceResolver},
    types::{
        CommandSpec, DiscoveredFolder, DiscoveryPage, EnvPolicy, PathContainmentPolicy,
        ProjectWorkspace, WorkspaceCommandRequest, WorkspaceDiscoveryOptions, WorkspaceId,
        WorkspaceMetadata,
    },
};
use std::{
    fs,
    path::{Path, PathBuf},
};

const DEFAULT_MAX_WORKSPACES: usize = 8;

/// Normalize a spoken project label, alias, or query by lowercasing and keeping
/// only Unicode alphanumeric characters (stripping spaces, hyphens, underscores,
/// and punctuation).
pub fn normalize_spoken_key(input: &str) -> String {
    input
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn slugify(label: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in label.chars() {
        if ch.is_alphanumeric() {
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
            prev_dash = false;
        } else if !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "workspace".into()
    } else {
        out
    }
}

fn format_spoken_summary(label: &str, meta: &WorkspaceMetadata) -> String {
    match &meta.project_kind_hint {
        Some(kind) => format!(
            "{label} ({kind}, {} visible items)",
            meta.visible_entry_count
        ),
        None => format!("{label} ({} visible items)", meta.visible_entry_count),
    }
}

/// Pinned workspace handle backed by an open native directory handle.
#[derive(Clone, Debug)]
pub struct PinnedWorkspace {
    workspace: ProjectWorkspace,
    dir: OpenDirectory,
    containment: PathContainmentPolicy,
}

impl PinnedWorkspace {
    pub fn containment(&self) -> &PathContainmentPolicy {
        &self.containment
    }
}

impl WorkspaceGuard for PinnedWorkspace {
    fn workspace(&self) -> &ProjectWorkspace {
        &self.workspace
    }

    fn verify_identity(&self) -> Result<(), WorkspaceError> {
        self.dir.verify()
    }

    fn resolve_path(&self, relative: &Path) -> Result<PathBuf, WorkspaceError> {
        self.dir.verify()?;
        self.dir.resolve(relative, &self.containment)
    }

    fn resolve_dir(&self, relative: &Path) -> Result<PathBuf, WorkspaceError> {
        self.dir.verify()?;
        self.dir.resolve_dir(relative, &self.containment)
    }

    fn prepare_command(
        &self,
        request: WorkspaceCommandRequest,
        env_policy: &EnvPolicy,
    ) -> Result<CommandSpec, WorkspaceError> {
        self.dir.verify()?;
        build_command_spec(&self.workspace, request, &self.containment, env_policy)
    }
}

#[derive(Clone, Debug)]
struct RegisteredEntry {
    workspace: ProjectWorkspace,
    dir: OpenDirectory,
}

impl RegisteredEntry {
    fn matches_spoken(&self, raw_query: &str, normalized_query: &str) -> bool {
        if self.workspace.id.as_str().eq_ignore_ascii_case(raw_query) {
            return true;
        }
        if normalized_query.is_empty() {
            return false;
        }
        if normalize_spoken_key(self.workspace.id.as_str()) == normalized_query
            || normalize_spoken_key(&self.workspace.label) == normalized_query
        {
            return true;
        }
        self.workspace
            .aliases
            .iter()
            .any(|alias| normalize_spoken_key(alias) == normalized_query)
    }
}

/// Bounded in-memory registry of verified project workspaces.
#[derive(Clone, Debug)]
pub struct WorkspaceRegistry {
    max_workspaces: usize,
    containment: PathContainmentPolicy,
    entries: Vec<RegisteredEntry>,
}

impl Default for WorkspaceRegistry {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_WORKSPACES, PathContainmentPolicy::default())
    }
}

impl WorkspaceRegistry {
    pub fn new(max_workspaces: usize, containment: PathContainmentPolicy) -> Self {
        Self {
            max_workspaces: max_workspaces.max(1),
            containment,
            entries: Vec::new(),
        }
    }

    pub fn with_max_workspaces(max_workspaces: usize) -> Self {
        Self::new(max_workspaces, PathContainmentPolicy::default())
    }

    fn pin(&self, entry: &RegisteredEntry) -> Result<PinnedWorkspace, WorkspaceError> {
        entry.dir.verify()?;
        Ok(PinnedWorkspace {
            workspace: entry.workspace.clone(),
            dir: entry.dir.clone(),
            containment: self.containment.clone(),
        })
    }
}

impl WorkspaceResolver for WorkspaceRegistry {
    type Guard = PinnedWorkspace;

    fn register(
        &mut self,
        root: &Path,
        label: Option<String>,
        aliases: Vec<String>,
    ) -> Result<ProjectWorkspace, WorkspaceError> {
        let dir = OpenDirectory::open(root)?;
        let canonical_root = dir.canonical_path().to_path_buf();

        if let Some(existing) = self
            .entries
            .iter()
            .find(|e| e.workspace.canonical_root == canonical_root)
        {
            return Err(WorkspaceError::DuplicateWorkspace {
                id: existing.workspace.id.clone(),
                path: canonical_root,
            });
        }

        if self.entries.len() >= self.max_workspaces {
            return Err(WorkspaceError::CapacityExceeded {
                limit: self.max_workspaces,
            });
        }

        let resolved_label = match label {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() || has_unsafe_text_chars(trimmed) {
                    return Err(WorkspaceError::InvalidRoot {
                        path: canonical_root,
                        reason: "workspace label must be non-empty safe text".into(),
                    });
                }
                trimmed.to_owned()
            }
            None => canonical_root
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|n| !n.trim().is_empty() && !has_unsafe_text_chars(n))
                .map(str::to_owned)
                .ok_or_else(|| WorkspaceError::InvalidRoot {
                    path: canonical_root.clone(),
                    reason: "cannot derive safe label from workspace path".into(),
                })?,
        };

        let id = WorkspaceId::new(slugify(&resolved_label));
        if self.entries.iter().any(|e| e.workspace.id == id) {
            return Err(WorkspaceError::DuplicateWorkspace {
                id,
                path: canonical_root,
            });
        }

        let mut clean_aliases = Vec::new();
        for alias in aliases {
            let trimmed = alias.trim();
            if trimmed.is_empty() || has_unsafe_text_chars(trimmed) {
                continue;
            }
            let norm = normalize_spoken_key(trimmed);
            if norm.is_empty() {
                continue;
            }
            if !clean_aliases
                .iter()
                .any(|existing: &String| normalize_spoken_key(existing) == norm)
            {
                clean_aliases.push(trimmed.to_owned());
            }
        }

        let metadata = dir.inspect(&self.containment)?;
        let spoken_summary = format_spoken_summary(&resolved_label, &metadata);
        let workspace = ProjectWorkspace {
            id,
            label: resolved_label,
            aliases: clean_aliases,
            canonical_root,
            identity: dir.identity(),
            metadata,
            spoken_summary,
        };

        self.entries.push(RegisteredEntry {
            workspace: workspace.clone(),
            dir,
        });
        Ok(workspace)
    }

    fn unregister(&mut self, id: &WorkspaceId) -> Result<ProjectWorkspace, WorkspaceError> {
        let Some(pos) = self.entries.iter().position(|e| &e.workspace.id == id) else {
            return Err(WorkspaceError::NotFound {
                query: id.to_string(),
            });
        };
        Ok(self.entries.remove(pos).workspace)
    }

    fn get(&self, id: &WorkspaceId) -> Result<Self::Guard, WorkspaceError> {
        let Some(entry) = self.entries.iter().find(|e| &e.workspace.id == id) else {
            return Err(WorkspaceError::NotFound {
                query: id.to_string(),
            });
        };
        self.pin(entry)
    }

    fn resolve_spoken(&self, query: &str) -> Result<Self::Guard, WorkspaceError> {
        let trimmed = query.trim();
        let normalized = normalize_spoken_key(trimmed);
        if trimmed.is_empty() || normalized.is_empty() {
            return Err(WorkspaceError::NotFound {
                query: query.to_owned(),
            });
        }

        let matches: Vec<&RegisteredEntry> = self
            .entries
            .iter()
            .filter(|e| e.matches_spoken(trimmed, &normalized))
            .collect();

        match matches.as_slice() {
            [] => Err(WorkspaceError::NotFound {
                query: query.to_owned(),
            }),
            [only] => self.pin(only),
            many => {
                let mut candidates: Vec<String> =
                    many.iter().map(|e| e.workspace.label.clone()).collect();
                candidates.sort();
                Err(WorkspaceError::AmbiguousAlias {
                    query: query.to_owned(),
                    candidates,
                })
            }
        }
    }

    fn list(&self) -> Vec<ProjectWorkspace> {
        self.entries.iter().map(|e| e.workspace.clone()).collect()
    }

    fn discover_under(
        &self,
        root: &Path,
        options: &WorkspaceDiscoveryOptions,
    ) -> Result<DiscoveryPage, WorkspaceError> {
        let root_dir =
            OpenDirectory::open(root).map_err(|err| WorkspaceError::DiscoveryFailed {
                path: root.to_path_buf(),
                reason: err.to_string(),
            })?;
        let canonical_root = root_dir.canonical_path().to_path_buf();

        let filter_key = options
            .filter
            .as_deref()
            .map(normalize_spoken_key)
            .filter(|k| !k.is_empty());

        let strict_visible = PathContainmentPolicy {
            allow_hidden: false,
            reject_symlinks: true,
            ..self.containment.clone()
        };

        let read_dir =
            fs::read_dir(&canonical_root).map_err(|err| WorkspaceError::DiscoveryFailed {
                path: canonical_root.clone(),
                reason: err.to_string(),
            })?;

        let mut entries_scanned = 0usize;
        let mut truncated = false;
        let mut matched: Vec<(String, String, PathBuf)> = Vec::new();

        for entry in read_dir {
            if entries_scanned >= options.max_entries_scanned {
                truncated = true;
                break;
            }
            entries_scanned += 1;

            let Ok(entry) = entry else {
                truncated = true;
                continue;
            };
            let os_name = entry.file_name();
            if validate_component(&os_name, &strict_visible).is_err() {
                continue;
            }
            let Ok(name) = os_name.into_string() else {
                continue;
            };
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !is_ordinary_dir(&meta) || is_hidden(&meta) {
                continue;
            }
            let norm = normalize_spoken_key(&name);
            if let Some(ref needle) = filter_key
                && !norm.contains(needle)
            {
                continue;
            }
            matched.push((norm, name, entry.path()));
        }

        matched.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        if matched.len() > options.max_results {
            matched.truncate(options.max_results);
            truncated = true;
        }
        let total_matched = matched.len();

        let start = options.offset.min(total_matched);
        let end = start.saturating_add(options.page_size).min(total_matched);
        let mut items = Vec::with_capacity(end.saturating_sub(start));
        for (idx, (_norm, label, path)) in matched[start..end].iter().enumerate() {
            let Ok(opened) = OpenDirectory::open(path) else {
                continue;
            };
            if !opened.canonical_path().starts_with(&canonical_root) {
                continue;
            }
            let Ok(metadata) = opened.inspect(&self.containment) else {
                continue;
            };
            let ordinal = start + idx + 1;
            items.push(DiscoveredFolder {
                ordinal,
                label: label.clone(),
                canonical_path: opened.canonical_path().to_path_buf(),
                identity: opened.identity(),
                metadata,
            });
        }

        root_dir.verify()?;
        Ok(DiscoveryPage {
            root: canonical_root,
            items,
            offset: start,
            total_matched,
            entries_scanned,
            truncated,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::test_support::TempDir;

    #[test]
    fn spoken_key_normalization_handles_case_spacing_and_punctuation() {
        assert_eq!(normalize_spoken_key("QA-Demo"), "qademo");
        assert_eq!(normalize_spoken_key("qa demo"), "qademo");
        assert_eq!(normalize_spoken_key("Alpha_Workspace!"), "alphaworkspace");
        assert_eq!(normalize_spoken_key("  ---  "), "");
    }

    #[test]
    fn registry_handles_register_unregister_duplicates_and_capacity() {
        let tmp = TempDir::new("reg-crud");
        let a = tmp.path().join("Alpha");
        let b = tmp.path().join("Beta");
        let c = tmp.path().join("Gamma");
        for dir in [&a, &b, &c] {
            fs::create_dir(dir).unwrap();
        }
        fs::write(a.join("Cargo.toml"), "").unwrap();

        let mut reg = WorkspaceRegistry::with_max_workspaces(2);
        let ws_a = reg
            .register(&a, None, vec!["alpha one".into(), "Alpha-One".into()])
            .unwrap();
        assert_eq!(ws_a.id.as_str(), "alpha");
        assert_eq!(ws_a.aliases, vec!["alpha one"]);
        assert!(ws_a.metadata.has_cargo_toml);

        // Duplicate canonical path rejected.
        assert!(matches!(
            reg.register(&a, Some("Other Name".into()), vec![]),
            Err(WorkspaceError::DuplicateWorkspace { .. })
        ));
        // Duplicate slug id rejected.
        assert!(matches!(
            reg.register(&b, Some("alpha".into()), vec![]),
            Err(WorkspaceError::DuplicateWorkspace { .. })
        ));

        let ws_b = reg.register(&b, None, vec![]).unwrap();
        assert_eq!(reg.list().len(), 2);

        // Capacity enforced.
        assert!(matches!(
            reg.register(&c, None, vec![]),
            Err(WorkspaceError::CapacityExceeded { limit: 2 })
        ));

        // Unregister removes entry without touching disk.
        let removed = reg.unregister(&ws_b.id).unwrap();
        assert_eq!(removed.id, ws_b.id);
        assert!(b.is_dir());
        assert!(matches!(
            reg.unregister(&ws_b.id),
            Err(WorkspaceError::NotFound { .. })
        ));
    }

    #[test]
    fn spoken_resolution_handles_exact_alias_ambiguity_and_toctou_swap() {
        let tmp = TempDir::new("reg-spoken");
        let alpha = tmp.path().join("BurnOS-Alpha");
        let beta = tmp.path().join("Beta-App");
        fs::create_dir(&alpha).unwrap();
        fs::create_dir(&beta).unwrap();

        let mut reg = WorkspaceRegistry::default();
        let ws_a = reg
            .register(
                &alpha,
                Some("BurnOS-Alpha".into()),
                vec!["voice app".into(), "shared".into()],
            )
            .unwrap();
        reg.register(&beta, None, vec!["Shared!".into()]).unwrap();

        let resolved = reg.resolve_spoken("Voice_App").unwrap();
        assert_eq!(resolved.workspace().id, ws_a.id);

        assert!(matches!(
            reg.resolve_spoken("shared"),
            Err(WorkspaceError::AmbiguousAlias { candidates, .. })
                if candidates == ["Beta-App", "BurnOS-Alpha"]
        ));
        assert!(matches!(
            reg.resolve_spoken("unknown"),
            Err(WorkspaceError::NotFound { .. })
        ));

        // Swapping the directory on disk invalidates lookup immediately.
        let parked = tmp.path().join("Alpha-Parked");
        fs::rename(&alpha, &parked).unwrap();
        fs::create_dir(&alpha).unwrap();
        assert!(matches!(
            reg.resolve_spoken("voice app"),
            Err(WorkspaceError::DirectoryIdentityChanged { .. })
        ));
        assert!(matches!(
            reg.get(&ws_a.id),
            Err(WorkspaceError::DirectoryIdentityChanged { .. })
        ));
    }

    #[test]
    fn discover_under_pages_filters_and_excludes_hidden_files_and_symlinks() {
        let tmp = TempDir::new("reg-discover");
        let root = tmp.path().join("Projects");
        fs::create_dir(&root).unwrap();
        for name in ["Delta", "Alpha-One", "Beta", "Gamma", "Epsilon", ".hidden"] {
            fs::create_dir(root.join(name)).unwrap();
        }
        fs::write(root.join("plain-file.txt"), "hi").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("Alpha-One"), root.join("Alpha-Link")).unwrap();

        let reg = WorkspaceRegistry::default();
        let page1 = reg
            .discover_under(
                &root,
                &WorkspaceDiscoveryOptions {
                    page_size: 2,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(page1.total_matched, 5);
        assert!(!page1.truncated);
        let names1: Vec<&str> = page1.items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(names1, vec!["Alpha-One", "Beta"]);
        assert_eq!(page1.items[0].ordinal, 1);
        assert_eq!(page1.items[1].ordinal, 2);

        let page2 = reg
            .discover_under(
                &root,
                &WorkspaceDiscoveryOptions {
                    offset: 2,
                    page_size: 2,
                    ..Default::default()
                },
            )
            .unwrap();
        let names2: Vec<&str> = page2.items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(names2, vec!["Delta", "Epsilon"]);
        assert_eq!(page2.items[0].ordinal, 3);
        assert_eq!(page2.items[1].ordinal, 4);

        let page3 = reg
            .discover_under(
                &root,
                &WorkspaceDiscoveryOptions {
                    offset: 4,
                    page_size: 2,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(page3.items.len(), 1);
        assert_eq!(page3.items[0].label, "Gamma");
        assert_eq!(page3.items[0].ordinal, 5);

        let filtered = reg
            .discover_under(
                &root,
                &WorkspaceDiscoveryOptions {
                    filter: Some("alpha one".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(filtered.total_matched, 1);
        assert_eq!(filtered.items[0].label, "Alpha-One");

        let capped = reg
            .discover_under(
                &root,
                &WorkspaceDiscoveryOptions {
                    max_results: 2,
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(capped.truncated);
        assert_eq!(capped.total_matched, 2);
    }
}
