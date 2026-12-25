//! Format registry and workspace-scoped dispatcher for office documents.
//!
//! [`OfficeRegistry`] decouples core office workflows (path sandboxing, format
//! detection, search, reviewable edit proposals, stale-file checks, pre-commit
//! round-trip verification, and atomic writes) from format-specific backends.
//! Format implementers plug into [`OfficeRegistry::register`] without touching
//! shared core logic.

use crate::hash_bytes;
use crate::office::backend::{DocumentBackend, read_file_bounded, validate_batch_capabilities};
use crate::office::capability::{
    CapabilityOp, FormatCapabilities, FormatKind, LimitationSeverity, PackageLimits,
};
use crate::office::edit::{
    ApplyOptions, ApplyReceipt, EditBatch, EditProposal, RoundTripReport, atomic_write_file,
};
use crate::office::error::{OfficeError, OfficeResult};
use crate::office::model::{Document, ReadOptions};
use crate::office::search::{SearchMatch, SearchQuery, SearchReport};
use crate::office::{docx, markdown, pdf, pptx, xlsx};
use crate::tools::{self, Cancel};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, atomic::Ordering},
};

/// Result of searching multiple office files across a workspace directory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceSearchHit {
    pub path: PathBuf,
    pub hit: SearchMatch,
}

/// Bounded report for a multi-document workspace search.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceSearchReport {
    pub query: String,
    pub files_scanned: usize,
    pub files_skipped: usize,
    pub truncated: bool,
    pub hits: Vec<WorkspaceSearchHit>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<OfficeError>,
}

/// Immutable review handle. Only `propose_edit` can bind a proposal to a workspace.
/// Serialization returns the preview, never a handle that can be submitted for apply.
#[derive(Debug, Serialize)]
pub struct PreparedEdit {
    #[serde(flatten)]
    proposal: EditProposal,
    #[serde(skip)]
    root: PathBuf,
    dry_run: bool,
}

impl std::ops::Deref for PreparedEdit {
    type Target = EditProposal;
    fn deref(&self) -> &Self::Target {
        &self.proposal
    }
}

/// Registry dispatching office-document operations to registered [`DocumentBackend`]s.
#[derive(Clone, Default)]
pub struct OfficeRegistry {
    backends: BTreeMap<FormatKind, Arc<dyn DocumentBackend>>,
}

impl std::fmt::Debug for OfficeRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let formats: Vec<_> = self.backends.keys().copied().collect();
        f.debug_struct("OfficeRegistry")
            .field("formats", &formats)
            .finish()
    }
}

impl OfficeRegistry {
    /// Create an empty registry with no backends registered.
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a registry pre-populated with all five built-in format modules
    /// (`markdown`, `docx`, `xlsx`, `pptx`, `pdf`).
    pub fn with_builtins() -> Self {
        let mut reg = Self::new();
        reg.register_boxed(markdown::backend());
        reg.register_boxed(docx::backend());
        reg.register_boxed(xlsx::backend());
        reg.register_boxed(pptx::backend());
        reg.register_boxed(pdf::backend());
        reg
    }

    /// Register or replace a backend for its declared [`FormatKind`].
    pub fn register(
        &mut self,
        backend: Arc<dyn DocumentBackend>,
    ) -> Option<Arc<dyn DocumentBackend>> {
        self.backends.insert(backend.format(), backend)
    }

    /// Convenience wrapper to register a boxed [`DocumentBackend`].
    pub fn register_boxed(
        &mut self,
        backend: Box<dyn DocumentBackend>,
    ) -> Option<Arc<dyn DocumentBackend>> {
        self.register(Arc::from(backend))
    }

    /// Look up the registered backend for `format`.
    pub fn backend(&self, format: FormatKind) -> OfficeResult<&Arc<dyn DocumentBackend>> {
        self.backends
            .get(&format)
            .ok_or_else(|| OfficeError::backend_not_registered(format))
    }

    /// List all formats currently registered.
    pub fn registered_formats(&self) -> Vec<FormatKind> {
        self.backends.keys().copied().collect()
    }

    /// Inspect explicit capabilities and limitations for a single format.
    pub fn capabilities(&self, format: FormatKind) -> OfficeResult<FormatCapabilities> {
        Ok(self.backend(format)?.capabilities())
    }

    /// Inspect capabilities and limitations across all registered formats.
    pub fn all_capabilities(&self) -> Vec<FormatCapabilities> {
        self.backends.values().map(|b| b.capabilities()).collect()
    }

    /// Detect the [`FormatKind`] for a path using its extension first, then falling
    /// back to registered backend magic-byte sniffers if `bytes` is provided.
    pub fn detect_format(&self, path: &Path, bytes: Option<&[u8]>) -> OfficeResult<FormatKind> {
        if let Some(ext_fmt) = FormatKind::from_path(path) {
            return Ok(ext_fmt);
        }
        if let Some(raw) = bytes {
            let mut matched = Vec::new();
            for (fmt, backend) in &self.backends {
                if backend.sniff(raw) {
                    matched.push(*fmt);
                }
            }
            if matched.len() == 1 {
                return Ok(matched[0]);
            }
        }
        Err(OfficeError::unsupported_format(path))
    }

    /// Read and parse an office document inside `workspace_root`.
    pub fn read_file(
        &self,
        workspace_root: &Path,
        rel_path: &Path,
        options: &ReadOptions,
    ) -> OfficeResult<Document> {
        let (format, bytes) = self.load(workspace_root, rel_path)?;
        self.read_bytes(format, &bytes, Some(rel_path), options)
    }

    /// Parse raw bytes using the backend registered for `format`.
    pub fn read_bytes(
        &self,
        format: FormatKind,
        bytes: &[u8],
        path: Option<&Path>,
        options: &ReadOptions,
    ) -> OfficeResult<Document> {
        let backend = self.backend(format)?;
        let caps = backend.capabilities();
        caps.require(CapabilityOp::ReadStructure)?;
        let max_bytes = caps.limits.max_file_bytes;
        if (bytes.len() as u64) > max_bytes {
            return Err(OfficeError::resource_limit(
                Some(format),
                format!(
                    "Document payload is {} bytes, exceeding limit {max_bytes}",
                    bytes.len()
                ),
            ));
        }
        backend.read_bytes(bytes, path, options)
    }

    /// Search a single office document inside `workspace_root`.
    pub fn search_file(
        &self,
        workspace_root: &Path,
        rel_path: &Path,
        query: &SearchQuery,
    ) -> OfficeResult<SearchReport> {
        let (format, bytes) = self.load(workspace_root, rel_path)?;
        self.search_bytes(format, &bytes, Some(rel_path), query)
    }

    /// Search raw bytes using the backend registered for `format`.
    pub fn search_bytes(
        &self,
        format: FormatKind,
        bytes: &[u8],
        path: Option<&Path>,
        query: &SearchQuery,
    ) -> OfficeResult<SearchReport> {
        let backend = self.backend(format)?;
        query.validate()?;
        let caps = backend.capabilities();
        caps.require(CapabilityOp::Search)?;
        let max_bytes = caps.limits.max_file_bytes;
        if (bytes.len() as u64) > max_bytes {
            return Err(OfficeError::resource_limit(
                Some(format),
                format!(
                    "Document payload is {} bytes, exceeding limit {max_bytes}",
                    bytes.len()
                ),
            ));
        }
        backend.search_bytes(bytes, path, query)
    }

    /// Bounded recursive search across all recognized office files under `workspace_root/dir`.
    ///
    /// Respects BurnOS workspace path guards, skips hidden/symlink/target/node_modules
    /// entries, and honors `cancel`.
    pub fn search_workspace(
        &self,
        workspace_root: &Path,
        dir: &Path,
        query: &SearchQuery,
        cancel: &Cancel,
    ) -> OfficeResult<WorkspaceSearchReport> {
        query.validate()?;
        if cancel.load(Ordering::Relaxed) {
            return Err(OfficeError::invalid_operation("Workspace search cancelled"));
        }
        let _ = resolve_workspace_path(workspace_root, dir)?;
        let mut todo = vec![dir.to_owned()];
        let mut hits = Vec::new();
        let mut errors = Vec::new();
        let mut files_scanned = 0usize;
        let mut files_skipped = 0usize;
        let mut visited_entries = 0usize;
        let mut truncated = false;

        while let Some(rel_dir) = todo.pop() {
            if cancel.load(Ordering::Relaxed) {
                return Err(OfficeError::invalid_operation("Workspace search cancelled"));
            }
            let abs_dir = match resolve_workspace_path(workspace_root, &rel_dir) {
                Ok(p) => p,
                Err(err) => {
                    errors.push(err);
                    continue;
                }
            };
            let read_dir = match fs::read_dir(&abs_dir) {
                Ok(rd) => rd,
                Err(err) => {
                    errors.push(OfficeError::io(format!(
                        "Could not read folder '{}': {err}",
                        rel_dir.display()
                    )));
                    continue;
                }
            };
            let mut entries = Vec::new();
            for res in read_dir.take(2_001 - visited_entries) {
                match res {
                    Ok(entry) => entries.push(entry),
                    Err(err) => errors.push(OfficeError::io(format!(
                        "Could not inspect entry in '{}': {err}",
                        rel_dir.display()
                    ))),
                }
            }
            entries.sort_by_key(|e| e.file_name());

            for entry in entries {
                if cancel.load(Ordering::Relaxed) {
                    return Err(OfficeError::invalid_operation("Workspace search cancelled"));
                }
                visited_entries += 1;
                if visited_entries > 2_000 || hits.len() >= query.max_matches {
                    truncated = true;
                    break;
                }
                let name = entry.file_name();
                if tools::check_component(&name).is_err()
                    || name == "target"
                    || name == "node_modules"
                {
                    continue;
                }
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                if ft.is_symlink() || is_windows_reparse_point(&entry) {
                    continue;
                }
                let rel_path = rel_dir.join(&name);
                if ft.is_dir() {
                    if rel_path.components().count() <= 10 {
                        todo.push(rel_path);
                    }
                    continue;
                }
                let Some(fmt) = FormatKind::from_path(&rel_path) else {
                    continue;
                };
                let Ok(backend) = self.backend(fmt) else {
                    files_skipped += 1;
                    continue;
                };
                if !backend.capabilities().supports(CapabilityOp::Search) {
                    files_skipped += 1;
                    continue;
                }
                files_scanned += 1;
                let remaining = query.max_matches.saturating_sub(hits.len());
                if remaining == 0 {
                    truncated = true;
                    break;
                }
                let mut per_file_query = query.clone();
                per_file_query.max_matches = remaining;
                match self.search_file(workspace_root, &rel_path, &per_file_query) {
                    Ok(report) => {
                        if report.truncated {
                            truncated = true;
                        }
                        for hit in report.matches {
                            hits.push(WorkspaceSearchHit {
                                path: rel_path.clone(),
                                hit,
                            });
                        }
                    }
                    Err(err) => errors.push(err),
                }
            }
            if truncated {
                break;
            }
        }

        Ok(WorkspaceSearchReport {
            query: query.pattern.clone(),
            files_scanned,
            files_skipped,
            truncated,
            hits,
            errors,
        })
    }

    /// Resolve and bound reads for every path-based entry point.
    fn load(&self, workspace_root: &Path, rel_path: &Path) -> OfficeResult<(FormatKind, Vec<u8>)> {
        let resolved = resolve_existing_file(workspace_root, rel_path)?;
        let ext_hint = FormatKind::from_path(rel_path);
        let max_bytes = ext_hint
            .and_then(|f| self.backends.get(&f))
            .map_or(PackageLimits::default().max_file_bytes, |b| {
                b.capabilities().limits.max_file_bytes
            });
        let bytes = read_file_bounded(&resolved, ext_hint, max_bytes)?;
        let format = self.detect_format(rel_path, Some(&bytes))?;
        Ok((format, bytes))
    }

    /// Stage an immutable preview. No workspace files are created during review.
    pub fn propose_edit(
        &self,
        workspace_root: &Path,
        rel_path: &Path,
        batch: &EditBatch,
    ) -> OfficeResult<PreparedEdit> {
        let root = workspace_root.canonicalize()?;
        let (format, bytes) = self.load(&root, rel_path)?;
        let proposal = self.propose_edit_bytes(format, &bytes, rel_path, batch)?;
        Ok(PreparedEdit {
            proposal,
            root,
            dry_run: batch.dry_run,
        })
    }

    /// Generate a reviewable [`EditProposal`] purely in memory from `bytes`.
    pub fn propose_edit_bytes(
        &self,
        format: FormatKind,
        bytes: &[u8],
        target_path: &Path,
        batch: &EditBatch,
    ) -> OfficeResult<EditProposal> {
        let backend = self.backend(format)?;
        let caps = backend.capabilities();
        if (bytes.len() as u64) > caps.limits.max_file_bytes {
            return Err(OfficeError::resource_limit(
                Some(format),
                format!(
                    "Document payload is {} bytes, exceeding limit {}",
                    bytes.len(),
                    caps.limits.max_file_bytes
                ),
            ));
        }
        validate_batch_capabilities(&caps, batch)?;
        let proposal = backend.propose_edit_bytes(bytes, target_path, batch)?;
        let staged = proposal.proposed_bytes()?;
        if staged.len() as u64 > caps.limits.max_file_bytes {
            return Err(OfficeError::resource_limit(
                Some(format),
                "Proposed file exceeds size limit",
            ));
        }
        if proposal.format != format
            || proposal.target_path != target_path
            || proposal.base_sha256 != hash_bytes(bytes)
            || proposal.proposed_sha256 != hash_bytes(staged)
            || (!proposal.is_no_op()
                && (proposal.operations_applied == 0
                    || proposal.changes.is_empty()
                    || proposal.unified_diff.is_empty()))
        {
            return Err(OfficeError::verification_failed(
                format,
                "Backend returned an inconsistent or unreviewable edit",
            ));
        }
        Ok(proposal)
    }

    /// Desktop owner only: call after fresh approval of this handle and destination.
    /// Tool input, a serialized preview or an ID alone cannot commit a write.
    /// An in-place edit requires a sibling snapshot; copies must be new files.
    pub fn apply_edit(
        &self,
        workspace_root: &Path,
        proposal: &PreparedEdit,
        options: &ApplyOptions,
    ) -> OfficeResult<ApplyReceipt> {
        let format = proposal.format;
        let root = workspace_root.canonicalize()?;
        if root != proposal.root {
            return Err(OfficeError::outside_workspace(
                "Proposal belongs to a different workspace",
            ));
        }
        if proposal.dry_run {
            return Err(OfficeError::review_required(
                "Dry run only. Prepare a new proposal for review.",
            ));
        }
        let caps = self.capabilities(format)?;
        caps.require(CapabilityOp::ApplyEdit)?;
        caps.require(CapabilityOp::RoundTripVerify)?;
        let staged_bytes = proposal.proposed_bytes()?;
        if staged_bytes.len() as u64 > caps.limits.max_file_bytes {
            return Err(OfficeError::resource_limit(
                Some(format),
                "Proposed file exceeds size limit",
            ));
        }
        let source = &proposal.target_path;
        let read_current = || -> OfficeResult<Vec<u8>> {
            let path = resolve_existing_file(&root, source)?;
            let bytes = read_file_bounded(&path, Some(format), caps.limits.max_file_bytes)?;
            let actual = hash_bytes(&bytes);
            if actual != proposal.base_sha256 {
                return Err(
                    OfficeError::stale_document(source, &proposal.base_sha256, &actual)
                        .with_format(format),
                );
            }
            Ok(bytes)
        };
        let current = read_current()?;
        let dest_rel = options
            .output_path
            .clone()
            .unwrap_or_else(|| source.clone());
        let in_place = options.output_path.is_none();
        if !in_place && FormatKind::from_path(&dest_rel) != Some(format) {
            return Err(OfficeError::invalid_operation(
                "Output must have the same document format",
            ));
        }
        let dest_abs = resolve_writable_target(&root, &dest_rel)?;
        if !in_place && dest_abs.try_exists()? {
            return Err(OfficeError::output_exists(&dest_rel).with_format(format));
        }
        let report = self.verify_round_trip(format, &current, staged_bytes, proposal)?;
        if !report.passed
            || report.checks.is_empty()
            || report.checks.iter().any(|check| !check.passed)
            || report.format != format
            || report.before_sha256 != proposal.base_sha256
            || report.after_sha256 != proposal.proposed_sha256
            || report.untouched_parts_preserved != report.untouched_parts_checked
            || report
                .diagnostics
                .iter()
                .chain(&proposal.diagnostics)
                .any(|d| d.severity == LimitationSeverity::Blocking)
        {
            return Err(OfficeError::verification_failed(
                format,
                "Round-trip checks failed before write",
            )
            .with_detail("round_trip", json!(report)));
        }
        let round_trip = Some(report);
        let mut backup_path = None;
        if !in_place || !proposal.is_no_op() {
            if in_place {
                let name = source
                    .file_name()
                    .and_then(|n| n.to_str())
                    .ok_or_else(|| OfficeError::outside_workspace("Invalid target name"))?;
                let backup =
                    source.with_file_name(format!("{name}.bak.{}", &proposal.base_sha256[..16]));
                let abs = resolve_writable_target(&root, &backup)?;
                if abs.try_exists()? {
                    if read_file_bounded(&abs, Some(format), caps.limits.max_file_bytes)? != current
                    {
                        return Err(OfficeError::output_exists(&backup));
                    }
                } else {
                    atomic_write_file(&abs, &current, false, || read_current().map(drop))?;
                }
                backup_path = Some(backup);
            }
            // Re-check *after* the potentially expensive verifier and temp-file sync.
            atomic_write_file(&dest_abs, staged_bytes, in_place, || {
                read_current()?;
                if resolve_writable_target(&root, &dest_rel)? != dest_abs {
                    return Err(OfficeError::outside_workspace(
                        "Destination changed during review",
                    ));
                }
                Ok(())
            })?;
        }

        // Read back from disk and verify exact SHA-256 match.
        let written_bytes =
            read_file_bounded(&dest_abs, Some(proposal.format), caps.limits.max_file_bytes)?;
        let written_sha = hash_bytes(&written_bytes);
        if written_sha != proposal.proposed_sha256 {
            return Err(OfficeError::verification_failed(
                proposal.format,
                format!(
                    "Post-write verification hash mismatch for '{}': expected {}, got {written_sha}",
                    dest_rel.display(),
                    proposal.proposed_sha256
                ),
            ));
        }

        let mut diagnostics = proposal.diagnostics.clone();
        if let Some(rt) = &round_trip {
            diagnostics.extend(rt.diagnostics.clone());
        }

        Ok(ApplyReceipt {
            proposal_id: proposal.id.clone(),
            format: proposal.format,
            written_path: dest_rel,
            backup_path,
            before_sha256: proposal.base_sha256.clone(),
            after_sha256: written_sha,
            bytes_written: written_bytes.len() as u64,
            round_trip,
            diagnostics,
        })
    }

    /// Run a backend's round-trip verification directly on raw bytes.
    pub fn verify_round_trip(
        &self,
        format: FormatKind,
        original_bytes: &[u8],
        updated_bytes: &[u8],
        proposal: &EditProposal,
    ) -> OfficeResult<RoundTripReport> {
        let backend = self.backend(format)?;
        let caps = backend.capabilities();
        caps.require(CapabilityOp::RoundTripVerify)?;
        if format != proposal.format {
            return Err(OfficeError::verification_failed(
                format,
                "Proposal has another format",
            ));
        }
        if original_bytes.len().max(updated_bytes.len()) as u64 > caps.limits.max_file_bytes {
            return Err(OfficeError::resource_limit(
                Some(format),
                "Round-trip input exceeds size limit",
            ));
        }
        backend.verify_round_trip(original_bytes, updated_bytes, proposal)
    }
}

fn resolve_workspace_path(root: &Path, rel: &Path) -> OfficeResult<PathBuf> {
    tools::resolve(root, rel).map_err(|e| map_resolve_error(rel, e))
}

fn resolve_existing_file(root: &Path, rel: &Path) -> OfficeResult<PathBuf> {
    let resolved = resolve_workspace_path(root, rel)?;
    if !fs::symlink_metadata(&resolved)?.is_file() {
        return Err(OfficeError::outside_workspace(format!(
            "Expected a regular file at '{}'",
            rel.display()
        )));
    }
    Ok(resolved)
}

fn resolve_writable_target(root: &Path, rel: &Path) -> OfficeResult<PathBuf> {
    let parent_rel = rel.parent().unwrap_or_else(|| Path::new(""));
    let file_name = rel.file_name().ok_or_else(|| {
        OfficeError::outside_workspace("Specify a file name inside the workspace")
    })?;
    tools::check_component(file_name).map_err(|e| OfficeError::outside_workspace(e.to_string()))?;

    let parent_abs = resolve_workspace_path(root, parent_rel)?;
    if !fs::symlink_metadata(&parent_abs)?.is_dir() {
        return Err(OfficeError::outside_workspace(format!(
            "Parent folder '{}' is not a regular directory",
            parent_rel.display()
        )));
    }

    let dest = parent_abs.join(file_name);
    match fs::symlink_metadata(&dest) {
        Ok(_) => {
            // Reuse all BurnOS path checks, including Windows reparse-point rejection.
            resolve_existing_file(root, rel)?;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    Ok(dest)
}

#[cfg(any(windows, test))]
fn has_reparse_point_attr(file_attributes: u32) -> bool {
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    file_attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

fn is_windows_reparse_point(entry: &fs::DirEntry) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        let meta = fs::symlink_metadata(entry.path()).or_else(|_| entry.metadata());
        return meta.is_ok_and(|m| has_reparse_point_attr(m.file_attributes()));
    }
    #[cfg(not(windows))]
    {
        let _ = entry;
        false
    }
}

fn map_resolve_error(rel: &Path, err: Box<dyn std::error::Error + Send + Sync>) -> OfficeError {
    if let Some(io_err) = err.downcast_ref::<std::io::Error>()
        && io_err.kind() == std::io::ErrorKind::NotFound
    {
        return OfficeError::file_not_found(rel);
    }
    OfficeError::outside_workspace(err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::office::error::ErrorCode;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    fn temp_dir(tag: &str) -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "burnos-office-reg-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn reparse_point_attribute_bit_matches_windows_junction_flag() {
        assert!(has_reparse_point_attr(0x400));
        assert!(has_reparse_point_attr(0x410));
        assert!(!has_reparse_point_attr(0x10));
        assert!(!has_reparse_point_attr(0));
    }

    #[test]
    fn search_workspace_records_per_dir_errors_without_aborting_walk() {
        let root = temp_dir("walk");
        let good = root.join("good");
        let blocked = root.join("blocked");
        fs::create_dir_all(&good).unwrap();
        fs::create_dir_all(&blocked).unwrap();
        fs::write(good.join("notes.md"), "# Roadmap\n\nNeedle value\n").unwrap();
        fs::write(blocked.join("hidden.md"), "Needle hidden\n").unwrap();

        let reg = OfficeRegistry::with_builtins();
        let cancel = Arc::new(AtomicBool::new(false));

        // Invalid root dir still fails upfront.
        let err = reg
            .search_workspace(
                &root,
                Path::new("../outside"),
                &SearchQuery::substring("Needle"),
                &cancel,
            )
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::OutsideWorkspace);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000)).unwrap();
            let restricted = fs::read_dir(&blocked).is_err();
            let report = reg
                .search_workspace(
                    &root,
                    Path::new(""),
                    &SearchQuery::substring("Needle"),
                    &cancel,
                )
                .unwrap();
            fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();

            assert!(
                report
                    .hits
                    .iter()
                    .any(|h| h.path == Path::new("good/notes.md")),
                "good subdir hits should survive unreadable sibling: {report:?}"
            );
            if restricted {
                assert!(
                    !report.errors.is_empty(),
                    "unreadable subdir error must be recorded in report.errors"
                );
            }
        }

        fs::remove_dir_all(&root).unwrap();
    }
}
