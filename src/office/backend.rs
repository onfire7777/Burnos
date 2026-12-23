//! Format-backend trait contract and shared verification helpers.
//!
//! Each office format (`markdown`, `docx`, `xlsx`, `pptx`, `pdf`) implements
//! [`DocumentBackend`] inside its own submodule so parallel format workers
//! never edit shared core files. External or test backends can also implement
//! [`DocumentBackend`] and plug directly into [`crate::office::OfficeRegistry`].

use crate::hash_bytes;
use crate::office::capability::{CapabilityOp, FormatCapabilities, FormatKind};
use crate::office::edit::{EditBatch, EditProposal, RoundTripCheck, RoundTripReport};
use crate::office::error::{OfficeError, OfficeResult};
use crate::office::model::{Document, ReadOptions};
use crate::office::search::{SearchQuery, SearchReport, search_document};
use std::{fs, io::Read, path::Path};

/// Contract implemented by every local office-document format backend.
///
/// All methods operate on in-memory byte slices so workspace sandboxing,
/// symlink checks, stale-document detection, atomic file replacement, and
/// backup creation are enforced centrally by [`crate::office::OfficeRegistry`].
pub trait DocumentBackend: Send + Sync {
    /// Primary format family served by this backend.
    fn format(&self) -> FormatKind;

    /// Explicit capabilities, resource limits, and documented format limitations.
    fn capabilities(&self) -> FormatCapabilities;

    /// Optional magic-byte sniffing to assist format detection when extensions are absent.
    fn sniff(&self, _bytes: &[u8]) -> bool {
        false
    }

    /// Parse `bytes` into the common [`Document`] representation.
    fn read_bytes(
        &self,
        _bytes: &[u8],
        _path: Option<&Path>,
        _options: &ReadOptions,
    ) -> OfficeResult<Document> {
        let caps = self.capabilities();
        caps.require(CapabilityOp::ReadStructure)?;
        Err(OfficeError::unsupported_operation(
            self.format(),
            CapabilityOp::ReadStructure,
            None,
        ))
    }

    /// Execute full-text or structured search on `bytes`.
    ///
    /// Defaults to parsing via [`Self::read_bytes`] and running the shared
    /// [`search_document`] engine so format backends get uniform search for free.
    fn search_bytes(
        &self,
        bytes: &[u8],
        path: Option<&Path>,
        query: &SearchQuery,
    ) -> OfficeResult<SearchReport> {
        let caps = self.capabilities();
        caps.require(CapabilityOp::Search)?;
        let doc = self.read_bytes(bytes, path, &ReadOptions::default())?;
        search_document(&doc, query)
    }

    /// Compute a reviewable [`EditProposal`] (diff + preview + staged bytes) without
    /// modifying any file on disk.
    ///
    /// Backends that are read-only or do not support an operation in `batch` MUST
    /// fail cleanly with [`crate::office::ErrorCode::UnsupportedOperation`] or
    /// [`crate::office::ErrorCode::FormatLimitation`] rather than silently dropping data.
    fn propose_edit_bytes(
        &self,
        _bytes: &[u8],
        _target_path: &Path,
        batch: &EditBatch,
    ) -> OfficeResult<EditProposal> {
        let caps = self.capabilities();
        caps.require(CapabilityOp::ProposeEdit)?;
        for op in &batch.operations {
            caps.require(op.required_capability())?;
        }
        Err(OfficeError::unsupported_operation(
            self.format(),
            CapabilityOp::ProposeEdit,
            caps.limitations.first().cloned(),
        ))
    }

    /// Verify round-trip integrity between `original_bytes` and `updated_bytes`.
    ///
    /// Defaults to [`default_verify_round_trip`]: confirms hashes match the proposal,
    /// verifies no-op byte identity, and re-parses `updated_bytes` via `read_bytes`.
    /// OOXML backends (`docx`, `xlsx`, `pptx`) should extend this to verify every
    /// untouched ZIP entry remained byte-identical.
    fn verify_round_trip(
        &self,
        original_bytes: &[u8],
        updated_bytes: &[u8],
        proposal: &EditProposal,
    ) -> OfficeResult<RoundTripReport> {
        default_verify_round_trip(self, original_bytes, updated_bytes, proposal)
    }
}

/// Shared baseline round-trip verification usable directly or as a foundation
/// for format-specific verifiers.
pub fn default_verify_round_trip<B: DocumentBackend + ?Sized>(
    backend: &B,
    original_bytes: &[u8],
    updated_bytes: &[u8],
    proposal: &EditProposal,
) -> OfficeResult<RoundTripReport> {
    let before_sha256 = hash_bytes(original_bytes);
    let after_sha256 = hash_bytes(updated_bytes);
    let mut checks = Vec::new();
    let mut diagnostics = Vec::new();

    // 1. Original bytes match proposal base hash.
    let base_ok = before_sha256 == proposal.base_sha256;
    checks.push(if base_ok {
        RoundTripCheck::pass(
            "base_hash_matches",
            "Original bytes match proposal base SHA-256",
        )
    } else {
        RoundTripCheck::fail(
            "base_hash_matches",
            format!(
                "Expected base SHA-256 {}, got {before_sha256}",
                proposal.base_sha256
            ),
        )
    });

    // 2. Updated bytes match staged proposal hash.
    let staged_ok = after_sha256 == proposal.proposed_sha256;
    checks.push(if staged_ok {
        RoundTripCheck::pass(
            "proposed_hash_matches",
            "Updated bytes match staged proposal SHA-256",
        )
    } else {
        RoundTripCheck::fail(
            "proposed_hash_matches",
            format!(
                "Expected proposed SHA-256 {}, got {after_sha256}",
                proposal.proposed_sha256
            ),
        )
    });

    // 3. No-op proposals must remain byte-for-byte identical.
    if proposal.changes.is_empty() && proposal.operations_applied == 0 {
        let identical = original_bytes == updated_bytes;
        checks.push(if identical {
            RoundTripCheck::pass(
                "noop_byte_identical",
                "Zero-change proposal preserved original bytes identically",
            )
        } else {
            RoundTripCheck::fail(
                "noop_byte_identical",
                "Zero-change proposal unexpectedly altered output bytes",
            )
        });
    }

    // 4. Updated bytes must re-parse cleanly through the backend.
    match backend.read_bytes(
        updated_bytes,
        Some(&proposal.target_path),
        &ReadOptions::default(),
    ) {
        Ok(reparsed) => {
            diagnostics.extend(reparsed.diagnostics);
            checks.push(RoundTripCheck::pass(
                "reparse_succeeds",
                format!(
                    "Reparsed {} output cleanly ({} bytes)",
                    backend.format().display_name(),
                    updated_bytes.len()
                ),
            ));
        }
        Err(err) => {
            checks.push(RoundTripCheck::fail(
                "reparse_succeeds",
                format!("Reparse failed: {err}"),
            ));
        }
    }

    let passed = checks.iter().all(|c| c.passed);
    Ok(RoundTripReport {
        passed,
        format: backend.format(),
        before_sha256,
        after_sha256,
        untouched_parts_checked: 0,
        untouched_parts_preserved: 0,
        checks,
        diagnostics,
    })
}

/// Validate that `batch` is non-empty and every requested operation is supported by `caps`.
pub fn validate_batch_capabilities(
    caps: &FormatCapabilities,
    batch: &EditBatch,
) -> OfficeResult<()> {
    caps.require(CapabilityOp::ProposeEdit)?;
    if batch.operations.is_empty() {
        return Err(OfficeError::invalid_operation(
            "EditBatch must contain at least one operation",
        )
        .with_format(caps.format));
    }
    if batch.operations.len() > 256 {
        return Err(OfficeError::resource_limit(
            Some(caps.format),
            "Use at most 256 operations per proposal",
        ));
    }
    for op in &batch.operations {
        caps.require(op.required_capability())?;
    }
    Ok(())
}

/// Read a regular file with an explicit byte ceiling checked before and during reading.
pub(super) fn read_file_bounded(
    path: &Path,
    format: Option<FormatKind>,
    max_bytes: u64,
) -> OfficeResult<Vec<u8>> {
    let file = fs::File::open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(OfficeError::outside_workspace(format!(
            "Expected a regular file at '{}'",
            path.display()
        )));
    }
    if meta.len() > max_bytes {
        return Err(OfficeError::resource_limit(
            format,
            format!(
                "File '{}' is {} bytes, exceeding the {max_bytes} byte limit",
                path.display(),
                meta.len()
            ),
        ));
    }
    let mut bytes = Vec::with_capacity((meta.len() as usize).min(1024 * 1024));
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if (bytes.len() as u64) > max_bytes {
        return Err(OfficeError::resource_limit(
            format,
            format!(
                "File '{}' grew past the {max_bytes} byte limit while reading",
                path.display()
            ),
        ));
    }
    Ok(bytes)
}
