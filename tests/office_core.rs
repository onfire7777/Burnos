//! External integration tests verifying that downstream format backends can plug
//! into `burnos::office::OfficeRegistry` without modifying shared core logic.

use burnos::hash_bytes;
use burnos::office::{
    Anchor, ApplyOptions, Block, BlockKind, CapabilityOp, ChangePreview, Diagnostic, Document,
    DocumentBackend, DocumentContent, DocumentMetadata, EditBatch, EditOperation, EditProposal,
    ErrorCode, FormatCapabilities, FormatKind, Limitation, LimitationSeverity, OfficeError,
    OfficeRegistry, OfficeResult, OfficeToolRequest, OfficeToolResponse, Page, ReadOptions,
    RoundTripCheck, RoundTripReport, SearchQuery, SearchScope, SupportLevel,
    default_verify_round_trip, execute_read_only_tool, tool_catalog, validate_batch_capabilities,
};

fn fixture() -> std::path::PathBuf {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "office-core-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir(&dir).unwrap();
    dir
}
use std::{
    fs,
    path::Path,
    sync::{Arc, atomic::AtomicBool},
};

/// Minimal external Markdown backend plugged in at runtime without touching core code.
struct PluggedMarkdownBackend {
    force_roundtrip_failure: bool,
}

impl PluggedMarkdownBackend {
    fn new(force_roundtrip_failure: bool) -> Self {
        Self {
            force_roundtrip_failure,
        }
    }
}

impl DocumentBackend for PluggedMarkdownBackend {
    fn format(&self) -> FormatKind {
        FormatKind::Markdown
    }

    fn capabilities(&self) -> FormatCapabilities {
        FormatCapabilities::new(FormatKind::Markdown, "test-plugged-markdown", "0.1.0")
            .with_op(CapabilityOp::ReadMetadata, SupportLevel::Supported)
            .with_op(CapabilityOp::ReadStructure, SupportLevel::Supported)
            .with_op(CapabilityOp::Search, SupportLevel::Supported)
            .with_op(CapabilityOp::ProposeEdit, SupportLevel::Supported)
            .with_op(CapabilityOp::ApplyEdit, SupportLevel::Supported)
            .with_op(CapabilityOp::RoundTripVerify, SupportLevel::Supported)
            .with_op(CapabilityOp::EditParagraph, SupportLevel::Supported)
    }

    fn read_bytes(
        &self,
        bytes: &[u8],
        path: Option<&Path>,
        _options: &ReadOptions,
    ) -> OfficeResult<Document> {
        let text = std::str::from_utf8(bytes).map_err(|e| {
            OfficeError::malformed(FormatKind::Markdown, format!("Invalid UTF-8: {e}"))
        })?;

        let mut blocks = Vec::new();
        for (idx, line) in text.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let (kind, body) = if let Some(rest) = trimmed.strip_prefix("# ") {
                (BlockKind::Heading { level: 1 }, rest)
            } else {
                (BlockKind::Paragraph, line)
            };
            blocks.push(Block {
                anchor: Anchor::Block {
                    index: blocks.len(),
                    id: None,
                },
                kind,
                text: body.to_owned(),
                runs: Vec::new(),
                table: None,
                style: None,
                line_span: Some((idx + 1, idx + 1)),
                source_part: None,
            });
        }

        let title = blocks.iter().find_map(|b| match b.kind {
            BlockKind::Heading { level: 1 } => Some(b.text.clone()),
            _ => None,
        });

        Ok(Document {
            format: FormatKind::Markdown,
            path: path.map(Path::to_path_buf),
            metadata: DocumentMetadata {
                title,
                file_size_bytes: bytes.len() as u64,
                sha256: hash_bytes(bytes),
                word_count: Some(text.split_whitespace().count()),
                ..DocumentMetadata::default()
            },
            content: DocumentContent::Flow {
                blocks,
                sections: Vec::new(),
            },
            truncated: false,
            diagnostics: Vec::new(),
            capabilities: self.capabilities(),
        })
    }

    fn propose_edit_bytes(
        &self,
        bytes: &[u8],
        target_path: &Path,
        batch: &EditBatch,
    ) -> OfficeResult<EditProposal> {
        let caps = self.capabilities();
        validate_batch_capabilities(&caps, batch)?;

        let original = std::str::from_utf8(bytes).map_err(|e| {
            OfficeError::malformed(FormatKind::Markdown, format!("Invalid UTF-8: {e}"))
        })?;
        let mut updated = original.to_owned();
        let mut previews = Vec::new();

        for op in &batch.operations {
            match op {
                EditOperation::ReplaceSubstring {
                    anchor,
                    old_text,
                    new_text,
                } => {
                    if updated.matches(old_text).count() != 1 {
                        return Err(OfficeError::target_not_found(
                            FormatKind::Markdown,
                            format!("Expected exactly 1 match for '{old_text}'"),
                        ));
                    }
                    let before = updated.clone();
                    updated = updated.replacen(old_text, new_text, 1);
                    previews.push(ChangePreview::from_text(
                        anchor.clone(),
                        format!("Replace '{old_text}' with '{new_text}'"),
                        before,
                        updated.clone(),
                    ));
                }
                _ => {
                    return Err(OfficeError::unsupported_operation(
                        FormatKind::Markdown,
                        op.required_capability(),
                        None,
                    ));
                }
            }
        }

        Ok(EditProposal::build(
            FormatKind::Markdown,
            target_path.to_path_buf(),
            bytes,
            updated.into_bytes(),
            batch.operations.len(),
            previews,
            Vec::new(),
        ))
    }

    fn verify_round_trip(
        &self,
        original_bytes: &[u8],
        updated_bytes: &[u8],
        proposal: &EditProposal,
    ) -> OfficeResult<RoundTripReport> {
        let mut report = default_verify_round_trip(self, original_bytes, updated_bytes, proposal)?;
        if self.force_roundtrip_failure {
            report.passed = false;
            report.checks.push(RoundTripCheck::fail(
                "custom_invariant",
                "Simulated round-trip invariant violation",
            ));
        }
        Ok(report)
    }
}

/// Minimal read-only PDF backend proving explicit limitation reporting.
struct PluggedReadOnlyPdfBackend;

impl DocumentBackend for PluggedReadOnlyPdfBackend {
    fn format(&self) -> FormatKind {
        FormatKind::Pdf
    }

    fn capabilities(&self) -> FormatCapabilities {
        FormatCapabilities::new(FormatKind::Pdf, "test-readonly-pdf", "0.1.0")
            .with_read_only(true)
            .with_op(CapabilityOp::ReadMetadata, SupportLevel::Supported)
            .with_op(CapabilityOp::ReadStructure, SupportLevel::Bounded)
            .with_op(CapabilityOp::Search, SupportLevel::Supported)
            .with_op(CapabilityOp::ProposeEdit, SupportLevel::ReadOnly)
            .with_op(CapabilityOp::ApplyEdit, SupportLevel::ReadOnly)
            .with_limitation(
                Limitation::new(
                    "pdf_reflow_edit_unsupported",
                    "PDF reflow editing",
                    LimitationSeverity::Blocking,
                    "Arbitrary PDF editing is disabled in read-only mode to prevent silent corruption.",
                )
                .affecting([CapabilityOp::ProposeEdit, CapabilityOp::ApplyEdit])
                .with_fallback("Edit the source DOCX/Markdown file instead"),
            )
    }

    fn sniff(&self, bytes: &[u8]) -> bool {
        bytes.starts_with(b"%PDF-")
    }

    fn read_bytes(
        &self,
        bytes: &[u8],
        path: Option<&Path>,
        _options: &ReadOptions,
    ) -> OfficeResult<Document> {
        if !bytes.starts_with(b"%PDF-") {
            return Err(OfficeError::malformed(
                FormatKind::Pdf,
                "Missing %PDF- header",
            ));
        }
        let body = String::from_utf8_lossy(bytes);
        Ok(Document {
            format: FormatKind::Pdf,
            path: path.map(Path::to_path_buf),
            metadata: DocumentMetadata {
                file_size_bytes: bytes.len() as u64,
                sha256: hash_bytes(bytes),
                page_count: Some(2),
                ..DocumentMetadata::default()
            },
            content: DocumentContent::Pages {
                pages: vec![
                    Page {
                        page_number: 1,
                        text: body.into_owned(),
                        blocks: Vec::new(),
                        has_extractable_text: true,
                        width_pt: Some(612.0),
                        height_pt: Some(792.0),
                    },
                    Page {
                        page_number: 2,
                        text: String::new(),
                        blocks: Vec::new(),
                        has_extractable_text: false,
                        width_pt: Some(612.0),
                        height_pt: Some(792.0),
                    },
                ],
            },
            truncated: false,
            diagnostics: vec![
                Diagnostic::warning(
                    "pdf_scanned_ocr_required",
                    "Page 2 has no extractable text layer",
                )
                .with_anchor(Anchor::Page { page_number: 2 }),
            ],
            capabilities: self.capabilities(),
        })
    }
}

#[test]
fn plugged_backend_supports_read_search_review_apply_and_roundtrip() {
    let dir = fixture();
    let rel = Path::new("notes.md");
    fs::write(
        dir.join(rel),
        "# Launch Notes\n\nWe plan to ship on Friday.\n",
    )
    .unwrap();

    let mut reg = OfficeRegistry::with_builtins();
    let replaced = reg.register(Arc::new(PluggedMarkdownBackend::new(false)));
    assert!(replaced.is_some(), "should replace built-in stub cleanly");

    // Read
    let doc = reg.read_file(&dir, rel, &ReadOptions::default()).unwrap();
    assert_eq!(doc.format, FormatKind::Markdown);
    assert_eq!(doc.metadata.title.as_deref(), Some("Launch Notes"));

    // Search single file + workspace search
    let report = reg
        .search_file(&dir, rel, &SearchQuery::substring("friday"))
        .unwrap();
    assert_eq!(report.total_matches, 1);
    assert_eq!(report.matches[0].anchor.canonical(), "block:1");

    let cancel = Arc::new(AtomicBool::new(false));
    let ws_report = reg
        .search_workspace(
            &dir,
            Path::new(""),
            &SearchQuery::substring("Launch"),
            &cancel,
        )
        .unwrap();
    assert_eq!(ws_report.files_scanned, 1);
    // Metadata title and the heading are independently addressable.
    assert_eq!(ws_report.hits.len(), 2);
    assert_eq!(ws_report.hits[0].path, rel);

    // Propose reviewable edit (file on disk must remain untouched!)
    let batch = EditBatch::single(EditOperation::ReplaceSubstring {
        anchor: Anchor::Document,
        old_text: "We plan to ship on Friday.".into(),
        new_text: "We ship Friday.".into(),
    });
    let proposal = reg.propose_edit(&dir, rel, &batch).unwrap();
    assert!(
        proposal
            .unified_diff
            .contains("-We plan to ship on Friday.")
    );
    assert!(proposal.unified_diff.contains("+We ship Friday."));
    assert_eq!(
        fs::read_to_string(dir.join(rel)).unwrap(),
        "# Launch Notes\n\nWe plan to ship on Friday.\n"
    );

    // Apply with backup + round-trip verification
    let receipt = reg
        .apply_edit(&dir, &proposal, &ApplyOptions::default())
        .unwrap();
    assert_eq!(receipt.written_path, rel);
    assert!(receipt.round_trip.as_ref().is_some_and(|r| r.passed));
    let backup = receipt.backup_path.expect("backup path created");
    assert_eq!(
        fs::read_to_string(dir.join(&backup)).unwrap(),
        "# Launch Notes\n\nWe plan to ship on Friday.\n"
    );
    assert_eq!(
        fs::read_to_string(dir.join(rel)).unwrap(),
        "# Launch Notes\n\nWe ship Friday.\n"
    );

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn apply_enforces_stale_guard_alternate_output_roundtrip_gate_and_sandbox() {
    let dir = fixture();
    let rel = Path::new("spec.md");
    fs::write(dir.join(rel), "# Spec\n\nDraft v1\n").unwrap();

    let mut reg = OfficeRegistry::new();
    reg.register(Arc::new(PluggedMarkdownBackend::new(false)));

    let proposal = reg
        .propose_edit(
            &dir,
            rel,
            &EditBatch::single(EditOperation::ReplaceSubstring {
                anchor: Anchor::Document,
                old_text: "Draft v1".into(),
                new_text: "Final v2".into(),
            }),
        )
        .unwrap();

    // Alternate outputs must be created without overwriting anything.
    let copy_rel = Path::new("spec-out.md");
    reg.apply_edit(
        &dir,
        &proposal,
        &ApplyOptions {
            output_path: Some(copy_rel.to_path_buf()),
        },
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(dir.join(copy_rel)).unwrap(),
        "# Spec\n\nFinal v2\n"
    );
    let exists_err = reg
        .apply_edit(
            &dir,
            &proposal,
            &ApplyOptions {
                output_path: Some(copy_rel.to_path_buf()),
            },
        )
        .unwrap_err();
    assert_eq!(exists_err.code, ErrorCode::OutputExists);

    // Pre-commit round-trip failure must NOT mutate the file on disk.
    let mut strict_reg = OfficeRegistry::new();
    strict_reg.register(Arc::new(PluggedMarkdownBackend::new(true)));
    let rt_err = strict_reg
        .apply_edit(&dir, &proposal, &ApplyOptions::default())
        .unwrap_err();
    assert_eq!(rt_err.code, ErrorCode::VerificationFailed);
    assert_eq!(
        fs::read_to_string(dir.join(rel)).unwrap(),
        "# Spec\n\nDraft v1\n"
    );

    // Concurrent modification triggers StaleDocument.
    fs::write(dir.join(rel), "# Spec\n\nConcurrent edit\n").unwrap();
    let stale_err = reg
        .apply_edit(&dir, &proposal, &ApplyOptions::default())
        .unwrap_err();
    assert_eq!(stale_err.code, ErrorCode::StaleDocument);
    assert!(stale_err.detail.contains_key("expected_sha256"));
    assert!(stale_err.detail.contains_key("actual_sha256"));
    assert_eq!(
        fs::read_to_string(dir.join(rel)).unwrap(),
        "# Spec\n\nConcurrent edit\n"
    );

    // Workspace sandbox rejects traversal, absolute paths, hidden files, and symlinks.
    for bad in ["../outside.md", "/etc/hosts", ".hidden.md"] {
        assert_eq!(
            reg.read_file(&dir, Path::new(bad), &ReadOptions::default())
                .unwrap_err()
                .code,
            ErrorCode::OutsideWorkspace,
            "should block {bad}"
        );
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(dir.join(rel), dir.join("link.md")).unwrap();
        assert_eq!(
            reg.read_file(&dir, Path::new("link.md"), &ReadOptions::default())
                .unwrap_err()
                .code,
            ErrorCode::OutsideWorkspace
        );
    }

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn read_only_pdf_backend_and_tool_schema_review_gate() {
    let dir = fixture();
    let rel = Path::new("brief.pdf");
    fs::write(dir.join(rel), b"%PDF-1.7\nBurnOS architecture brief\n").unwrap();

    let mut reg = OfficeRegistry::with_builtins();
    reg.register(Arc::new(PluggedReadOnlyPdfBackend));

    // Read succeeds and surfaces scanned-page diagnostic.
    let doc = reg.read_file(&dir, rel, &ReadOptions::default()).unwrap();
    assert_eq!(doc.metadata.page_count, Some(2));
    assert_eq!(doc.diagnostics.len(), 1);
    assert_eq!(doc.diagnostics[0].code, "pdf_scanned_ocr_required");

    // Page-scoped search succeeds.
    let search = reg
        .search_file(
            &dir,
            rel,
            &SearchQuery::substring("architecture").with_scope(SearchScope::Pages {
                start_page: Some(1),
                end_page: Some(1),
            }),
        )
        .unwrap();
    assert_eq!(search.total_matches, 1);
    assert_eq!(search.matches[0].anchor.canonical(), "page:1");

    // Edit attempt fails predictably with structured limitation.
    let edit_err = reg
        .propose_edit(
            &dir,
            rel,
            &EditBatch::single(EditOperation::ReplaceText {
                anchor: Anchor::Page { page_number: 1 },
                expected: None,
                new_text: "Edited".into(),
            }),
        )
        .unwrap_err();
    assert_eq!(edit_err.code, ErrorCode::UnsupportedOperation);
    assert_eq!(
        edit_err.limitation.as_ref().map(|l| l.code.as_str()),
        Some("pdf_reflow_edit_unsupported")
    );
    assert!(edit_err.suggestion.is_some());

    // Tool schema catalog & JSON envelope dispatch.
    assert_eq!(tool_catalog().len(), 5);
    let cap_req: OfficeToolRequest =
        serde_json::from_str(r#"{"tool":"office_capabilities","format":"pdf"}"#).unwrap();
    assert!(cap_req.is_read_only());
    match execute_read_only_tool(&reg, &dir, &cap_req) {
        OfficeToolResponse::Ok {
            command, detail, ..
        } => {
            assert_eq!(command, "office_capabilities");
            assert_eq!(detail["read_only"], true);
        }
        other => panic!("expected Ok response, got {other:?}"),
    }

    // Unknown fields rejected by serde(deny_unknown_fields).
    assert!(
        serde_json::from_str::<OfficeToolRequest>(r#"{"tool":"office_capabilities","bogus":true}"#)
            .is_err()
    );

    // Autonomous read-only tool executor must refuse apply without explicit user review.
    let apply_req: OfficeToolRequest =
        serde_json::from_str(r#"{"tool":"office_apply_edit","proposal_id":"0123456789abcdef"}"#)
            .unwrap();
    assert!(!apply_req.is_read_only());
    match execute_read_only_tool(&reg, &dir, &apply_req) {
        OfficeToolResponse::Error { command, error } => {
            assert_eq!(command, "office_apply_edit");
            assert_eq!(error.code, ErrorCode::ReviewRequired);
        }
        other => panic!("expected ReviewRequired error, got {other:?}"),
    }

    fs::remove_dir_all(&dir).unwrap();
}

fn reviewed_fixture() -> (OfficeRegistry, std::path::PathBuf, EditBatch) {
    let mut reg = OfficeRegistry::new();
    reg.register(Arc::new(PluggedMarkdownBackend::new(false)));
    let dir = fixture();
    fs::write(dir.join("draft.md"), "Draft\n").unwrap();
    let batch = EditBatch::single(EditOperation::ReplaceSubstring {
        anchor: Anchor::Document,
        old_text: "Draft".into(),
        new_text: "Ready".into(),
    });
    (reg, dir, batch)
}

#[test]
fn default_commit_preserves_original_and_never_clobbers_a_backup() {
    let (reg, dir, batch) = reviewed_fixture();
    let path = Path::new("draft.md");
    let proposal = reg.propose_edit(&dir, path, &batch).unwrap();
    let receipt = reg
        .apply_edit(&dir, &proposal, &ApplyOptions::default())
        .unwrap();
    let backup = dir.join(
        receipt
            .backup_path
            .expect("in-place commit requires a backup"),
    );
    assert_eq!(fs::read(&backup).unwrap(), b"Draft\n");
    fs::write(&backup, "unrelated").unwrap();
    fs::write(dir.join(path), "Draft\n").unwrap();
    let next = reg.propose_edit(&dir, path, &batch).unwrap();
    let error = reg
        .apply_edit(&dir, &next, &ApplyOptions::default())
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::OutputExists);
    assert_eq!(fs::read(&backup).unwrap(), b"unrelated");
    assert_eq!(fs::read(dir.join(path)).unwrap(), b"Draft\n");
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn identical_bytes_in_another_workspace_do_not_authorize_a_write() {
    let (reg, dir, batch) = reviewed_fixture();
    let (_, other, _) = reviewed_fixture();
    let p = reg
        .propose_edit(&dir, Path::new("draft.md"), &batch)
        .unwrap();
    assert_eq!(
        reg.apply_edit(&other, &p, &ApplyOptions::default())
            .unwrap_err()
            .code,
        ErrorCode::OutsideWorkspace
    );
    assert_eq!(fs::read(other.join("draft.md")).unwrap(), b"Draft\n");
    fs::remove_dir_all(other).unwrap();
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn dry_run_is_preview_only() {
    let (reg, dir, batch) = reviewed_fixture();
    let p = reg
        .propose_edit(&dir, Path::new("draft.md"), &batch.dry_run(true))
        .unwrap();
    assert!(p.unified_diff.contains("+Ready"));
    assert_eq!(
        reg.apply_edit(&dir, &p, &ApplyOptions::default())
            .unwrap_err()
            .code,
        ErrorCode::ReviewRequired
    );
    assert_eq!(fs::read(dir.join("draft.md")).unwrap(), b"Draft\n");
    fs::remove_dir_all(dir).unwrap();
}
