//! End-to-end integration tests for the pure-Rust local PDF backend (`burnos::office::pdf`),
//! exercising deterministic local fixtures in `tests/fixtures/office/pdf/` through
//! `OfficeRegistry` and the read-only tool schema surface.

use burnos::office::{
    Anchor, ApplyOptions, BlockKind, CapabilityOp, DocumentContent, EditBatch, EditOperation,
    ErrorCode, FormatKind, InsertPosition, LimitationSeverity, MatchMode, OfficeRegistry,
    OfficeToolRequest, OfficeToolResponse, ReadOptions, SearchQuery, SearchScope, SupportLevel,
    execute_read_only_tool,
};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/office/pdf")
}

fn temp_workspace() -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "burnos-office-pdf-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn pdf_capabilities_declare_bounded_lossless_support_and_explicit_limitations() {
    let reg = OfficeRegistry::with_builtins();
    let caps = reg.capabilities(FormatKind::Pdf).unwrap();

    assert!(caps.implemented);
    assert!(!caps.read_only);
    assert_eq!(caps.backend_name, "burnos-office-pdf");
    assert_eq!(
        caps.support(CapabilityOp::ReadMetadata),
        SupportLevel::Supported
    );
    assert_eq!(
        caps.support(CapabilityOp::ReadStructure),
        SupportLevel::Bounded
    );
    assert_eq!(caps.support(CapabilityOp::Search), SupportLevel::Supported);
    assert_eq!(
        caps.support(CapabilityOp::ProposeEdit),
        SupportLevel::Bounded
    );
    assert_eq!(caps.support(CapabilityOp::ApplyEdit), SupportLevel::Bounded);
    assert_eq!(
        caps.support(CapabilityOp::RoundTripVerify),
        SupportLevel::Supported
    );
    assert_eq!(
        caps.support(CapabilityOp::EditMetadata),
        SupportLevel::Bounded
    );
    assert_eq!(
        caps.support(CapabilityOp::AddPdfAnnotation),
        SupportLevel::Bounded
    );
    assert_eq!(
        caps.support(CapabilityOp::EditParagraph),
        SupportLevel::Unsupported
    );
    assert_eq!(
        caps.support(CapabilityOp::InsertBlock),
        SupportLevel::Unsupported
    );
    assert_eq!(
        caps.support(CapabilityOp::DeleteBlock),
        SupportLevel::Unsupported
    );

    for code in [
        "pdf_scanned_ocr_required",
        "pdf_encrypted_unsupported",
        "pdf_complex_glyph_encoding",
        "pdf_reflow_edit_unsupported",
        "pdf_signed_edit_unsupported",
        "pdf_unsupported_stream_filter",
    ] {
        assert!(
            caps.limitation_by_code(code).is_some(),
            "missing declared PDF limitation '{code}'"
        );
    }
}

#[test]
fn read_handbook_fixture_extracts_metadata_pages_encoding_annotations_and_scanned_warning() {
    let reg = OfficeRegistry::with_builtins();
    let root = fixtures_dir();
    let doc = reg
        .read_file(&root, Path::new("handbook.pdf"), &ReadOptions::default())
        .unwrap();

    assert_eq!(doc.format, FormatKind::Pdf);
    assert!(!doc.truncated);
    assert_eq!(doc.metadata.title.as_deref(), Some("BurnOS Local Handbook"));
    assert_eq!(doc.metadata.author.as_deref(), Some("Ada Lovelace"));
    assert_eq!(
        doc.metadata.subject.as_deref(),
        Some("Offline PDF Reference")
    );
    assert_eq!(doc.metadata.language.as_deref(), Some("en-US"));
    assert_eq!(doc.metadata.created.as_deref(), Some("D:20261221120000Z"));
    assert_eq!(
        doc.metadata.custom.get("keywords").map(String::as_str),
        Some("pdf, rust, offline")
    );
    assert_eq!(doc.metadata.page_count, Some(3));
    assert!(!doc.metadata.encrypted);

    let DocumentContent::Pages { pages } = &doc.content else {
        panic!("expected DocumentContent::Pages");
    };
    assert_eq!(pages.len(), 3);

    // Page 1: WinAnsi + Differences (é + fi ligature) + TJ kerning.
    assert_eq!(pages[0].page_number, 1);
    assert!(pages[0].has_extractable_text);
    assert_eq!(pages[0].width_pt, Some(612.0));
    assert_eq!(pages[0].height_pt, Some(792.0));
    assert!(pages[0].text.contains("BurnOS Offline Handbook"));
    assert!(
        pages[0].text.contains("café"),
        "page 1 text: {}",
        pages[0].text
    );
    assert!(
        pages[0].text.contains("specification"),
        "page 1 text: {}",
        pages[0].text
    );
    assert!(pages[0].blocks.len() >= 2);
    assert_eq!(pages[0].blocks[0].anchor.canonical(), "page:1/block:0");

    // Page 2: Multi-block text + existing Alice annotation.
    assert_eq!(pages[1].page_number, 2);
    assert!(pages[1].has_extractable_text);
    assert!(pages[1].text.contains("Architecture Overview"));
    assert!(pages[1].text.contains("Deterministic pure Rust round-trip"));
    assert!(pages[1].blocks.iter().any(|b| {
        b.style.as_deref() == Some("pdf_annotation")
            && b.text == "[Note by Alice] Initial review note on page two"
    }));

    // Page 3: Scanned / image-only page triggers explicit OCR warning.
    assert_eq!(pages[2].page_number, 3);
    assert!(!pages[2].has_extractable_text);
    assert!(pages[2].text.is_empty());
    assert!(
        doc.diagnostics.iter().any(|d| {
            d.code == "pdf_scanned_ocr_required"
                && d.severity == LimitationSeverity::Warning
                && d.anchor == Some(Anchor::Page { page_number: 3 })
                && d.message.contains("OCR")
        }),
        "expected OCR warning on page 3, got {:?}",
        doc.diagnostics
    );

    // Bounded ReadOptions: page_range, max_items, max_chars_per_unit, and out-of-range checks.
    let slice = reg
        .read_file(
            &root,
            Path::new("handbook.pdf"),
            &ReadOptions {
                page_range: Some((2, 2)),
                ..ReadOptions::default()
            },
        )
        .unwrap();
    let DocumentContent::Pages { pages: slice_pages } = &slice.content else {
        panic!("expected Pages");
    };
    assert_eq!(slice_pages.len(), 1);
    assert_eq!(slice_pages[0].page_number, 2);
    assert_eq!(slice.metadata.page_count, Some(3));

    let clipped = reg
        .read_file(
            &root,
            Path::new("handbook.pdf"),
            &ReadOptions {
                max_items: Some(1),
                max_chars_per_unit: Some(12),
                ..ReadOptions::default()
            },
        )
        .unwrap();
    assert!(clipped.truncated);
    assert!(
        clipped
            .diagnostics
            .iter()
            .any(|d| d.code == "pdf_read_truncated")
    );
    let DocumentContent::Pages {
        pages: clipped_pages,
    } = &clipped.content
    else {
        panic!("expected Pages");
    };
    assert_eq!(clipped_pages.len(), 1);
    assert!(clipped_pages[0].text.contains("…(+"));

    assert_eq!(
        reg.read_file(
            &root,
            Path::new("handbook.pdf"),
            &ReadOptions {
                page_range: Some((4, 5)),
                ..ReadOptions::default()
            },
        )
        .unwrap_err()
        .code,
        ErrorCode::OutOfRange
    );
    assert_eq!(
        reg.read_file(
            &root,
            Path::new("handbook.pdf"),
            &ReadOptions {
                page_range: Some((0, 1)),
                ..ReadOptions::default()
            },
        )
        .unwrap_err()
        .code,
        ErrorCode::InvalidOperation
    );
}

#[test]
fn search_across_pdf_pages_metadata_scopes_and_workspace() {
    let reg = OfficeRegistry::with_builtins();
    let root = fixtures_dir();

    // Cross-page search returns page numbers and UTF-8 snippets.
    let all = reg
        .search_file(
            &root,
            Path::new("handbook.pdf"),
            &SearchQuery::substring("round-trip"),
        )
        .unwrap();
    assert_eq!(all.total_matches, 1);
    assert_eq!(
        all.matches[0]
            .context
            .get("page_number")
            .map(String::as_str),
        Some("2")
    );
    assert!(all.matches[0].snippet.contains("round-trip"));

    // Page-range scoped search excludes page 1 when scoped to pages 2..=3.
    let page1_only = reg
        .search_file(
            &root,
            Path::new("handbook.pdf"),
            &SearchQuery::substring("café").with_scope(SearchScope::Pages {
                start_page: Some(1),
                end_page: Some(1),
            }),
        )
        .unwrap();
    assert_eq!(page1_only.total_matches, 1);
    assert_eq!(
        page1_only.matches[0]
            .context
            .get("page_number")
            .map(String::as_str),
        Some("1")
    );

    let page2_miss = reg
        .search_file(
            &root,
            Path::new("handbook.pdf"),
            &SearchQuery::substring("café").with_scope(SearchScope::Pages {
                start_page: Some(2),
                end_page: Some(3),
            }),
        )
        .unwrap();
    assert_eq!(page2_miss.total_matches, 0);

    // Metadata search finds author independently of page text.
    let meta_hit = reg
        .search_file(
            &root,
            Path::new("handbook.pdf"),
            &SearchQuery::substring("Lovelace")
                .with_mode(MatchMode::WholeWord)
                .with_scope(SearchScope::Metadata),
        )
        .unwrap();
    assert_eq!(meta_hit.total_matches, 1);
    assert_eq!(meta_hit.matches[0].anchor.canonical(), "metadata:author");

    // Regex search on CJK fixture finds ToUnicode-decoded characters.
    let cjk_hit = reg
        .search_file(
            &root,
            Path::new("complex_cjk.pdf"),
            &SearchQuery::substring(r"Alpha\s+東京").with_mode(MatchMode::Regex),
        )
        .unwrap();
    assert_eq!(cjk_hit.total_matches, 1);
    assert_eq!(cjk_hit.matches[0].matched_text, "Alpha 東京");

    // Workspace search scans all readable PDFs and records structured error for encrypted.pdf.
    let cancel = Arc::new(AtomicBool::new(false));
    let ws = reg
        .search_workspace(
            &root,
            Path::new(""),
            &SearchQuery::substring("Terms"),
            &cancel,
        )
        .unwrap();
    assert_eq!(ws.files_scanned, 4);
    assert_eq!(ws.hits.len(), 1);
    assert_eq!(ws.hits[0].path, Path::new("signed.pdf"));
    assert!(ws.errors.iter().any(|e| {
        e.code == ErrorCode::FormatLimitation
            && e.limitation.as_ref().map(|l| l.code.as_str()) == Some("pdf_encrypted_unsupported")
    }));
}

#[test]
fn explicit_limitations_on_encrypted_cjk_signed_and_unsupported_edits() {
    let reg = OfficeRegistry::with_builtins();
    let root = fixtures_dir();

    // 1. Encrypted PDF refused cleanly on read, search, and edit.
    let enc_read = reg
        .read_file(&root, Path::new("encrypted.pdf"), &ReadOptions::default())
        .unwrap_err();
    assert_eq!(enc_read.code, ErrorCode::FormatLimitation);
    assert_eq!(
        enc_read.limitation.as_ref().map(|l| l.code.as_str()),
        Some("pdf_encrypted_unsupported")
    );
    assert!(enc_read.suggestion.is_some());

    let enc_search = reg
        .search_file(
            &root,
            Path::new("encrypted.pdf"),
            &SearchQuery::substring("x"),
        )
        .unwrap_err();
    assert_eq!(enc_search.code, ErrorCode::FormatLimitation);

    // 2. Complex CJK / Type0 without ToUnicode emits warning anchored to page 1.
    let cjk_doc = reg
        .read_file(&root, Path::new("complex_cjk.pdf"), &ReadOptions::default())
        .unwrap();
    let DocumentContent::Pages { pages } = &cjk_doc.content else {
        panic!("expected Pages");
    };
    assert!(pages[0].text.contains("Alpha 東京"));
    assert!(cjk_doc.diagnostics.iter().any(|d| {
        d.code == "pdf_complex_glyph_encoding"
            && d.severity == LimitationSeverity::Warning
            && d.anchor == Some(Anchor::Page { page_number: 1 })
            && d.message.contains("Japan1")
    }));

    // 3. Signed PDF reads cleanly with info diagnostic, refuses mutations cleanly.
    let signed_doc = reg
        .read_file(&root, Path::new("signed.pdf"), &ReadOptions::default())
        .unwrap();
    assert!(
        signed_doc
            .diagnostics
            .iter()
            .any(|d| d.code == "pdf_signed_edit_unsupported")
    );
    let signed_edit = reg
        .propose_edit(
            &root,
            Path::new("signed.pdf"),
            &EditBatch::single(EditOperation::SetMetadata {
                key: "title".into(),
                value: "Tampered".into(),
            }),
        )
        .unwrap_err();
    assert_eq!(signed_edit.code, ErrorCode::FormatLimitation);
    assert_eq!(
        signed_edit.limitation.as_ref().map(|l| l.code.as_str()),
        Some("pdf_signed_edit_unsupported")
    );

    // 4. Arbitrary reflow edits on handbook.pdf fail cleanly with pdf_reflow_edit_unsupported.
    for op in [
        EditOperation::ReplaceText {
            anchor: Anchor::Page { page_number: 1 },
            expected: None,
            new_text: "Rewritten page".into(),
        },
        EditOperation::ReplaceSubstring {
            anchor: Anchor::PageBlock {
                page_number: 1,
                block_index: 0,
            },
            old_text: "Handbook".into(),
            new_text: "Manual".into(),
        },
        EditOperation::InsertBlock {
            position: InsertPosition::End,
            kind: BlockKind::Paragraph,
            text: "New paragraph".into(),
            style: None,
        },
        EditOperation::DeleteBlock {
            anchor: Anchor::PageBlock {
                page_number: 1,
                block_index: 0,
            },
            expected: None,
        },
    ] {
        let err = reg
            .propose_edit(&root, Path::new("handbook.pdf"), &EditBatch::single(op))
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::UnsupportedOperation);
        assert_eq!(
            err.limitation.as_ref().map(|l| l.code.as_str()),
            Some("pdf_reflow_edit_unsupported")
        );
        assert!(err.suggestion.is_some());
    }

    // 5. Out-of-range or empty page annotations fail cleanly.
    assert_eq!(
        reg.propose_edit(
            &root,
            Path::new("handbook.pdf"),
            &EditBatch::single(EditOperation::AddPageAnnotation {
                page_number: 99,
                text: "Out of bounds".into(),
                author: None,
            }),
        )
        .unwrap_err()
        .code,
        ErrorCode::OutOfRange
    );
    assert_eq!(
        reg.propose_edit(
            &root,
            Path::new("handbook.pdf"),
            &EditBatch::single(EditOperation::AddPageAnnotation {
                page_number: 1,
                text: "   ".into(),
                author: None,
            }),
        )
        .unwrap_err()
        .code,
        ErrorCode::InvalidOperation
    );
}

#[test]
fn lossless_incremental_edit_review_apply_roundtrip_and_chained_updates() {
    let dir = temp_workspace();
    let orig_bytes = fs::read(fixtures_dir().join("handbook.pdf")).unwrap();
    let rel = Path::new("handbook.pdf");
    fs::write(dir.join(rel), &orig_bytes).unwrap();

    let reg = OfficeRegistry::with_builtins();

    // 1. Propose bounded metadata + page annotation batch.
    let batch = EditBatch::new(vec![
        EditOperation::SetMetadata {
            key: "title".into(),
            value: "BurnOS — Local Handbook v2".into(),
        },
        EditOperation::ReplaceSubstring {
            anchor: Anchor::Metadata {
                key: "subject".into(),
            },
            old_text: "Offline".into(),
            new_text: "Pure-Rust Offline".into(),
        },
        EditOperation::AddPageAnnotation {
            page_number: 1,
            text: "Confirm café diacritic rendering".into(),
            author: Some("Bob".into()),
        },
        EditOperation::AddPageAnnotation {
            page_number: 2,
            text: "Follow-up verification note".into(),
            author: Some("Reviewer".into()),
        },
    ]);
    let proposal = reg.propose_edit(&dir, rel, &batch).unwrap();
    assert!(!proposal.is_no_op());
    assert_eq!(proposal.operations_applied, 4);
    assert!(proposal.unified_diff.contains("-BurnOS Local Handbook"));
    assert!(
        proposal
            .unified_diff
            .contains("+BurnOS — Local Handbook v2")
    );
    assert!(
        proposal
            .unified_diff
            .contains("+[Note by Bob] Confirm café diacritic rendering")
    );
    assert!(!proposal.unified_diff.contains("%PDF-"));
    // Original file on disk must remain byte-identical until apply_edit is explicitly called.
    assert_eq!(fs::read(dir.join(rel)).unwrap(), orig_bytes);

    // 2. Read-only tool executor surfaces capabilities/propose_edit and refuses apply_edit.
    let cap_resp = execute_read_only_tool(
        &reg,
        &dir,
        &OfficeToolRequest::OfficeCapabilities {
            format: Some(FormatKind::Pdf),
        },
    );
    match cap_resp {
        OfficeToolResponse::Ok { detail, .. } => {
            assert_eq!(detail["implemented"], true);
            assert_eq!(detail["read_only"], false);
        }
        other => panic!("expected Ok, got {other:?}"),
    }
    let apply_blocked = execute_read_only_tool(
        &reg,
        &dir,
        &OfficeToolRequest::OfficeApplyEdit {
            proposal_id: proposal.id.clone(),
            options: ApplyOptions::default(),
        },
    );
    match apply_blocked {
        OfficeToolResponse::Error { error, .. } => {
            assert_eq!(error.code, ErrorCode::ReviewRequired);
        }
        other => panic!("expected ReviewRequired, got {other:?}"),
    }

    // 3. Apply in place with sibling backup and mandatory round-trip verification.
    let receipt = reg
        .apply_edit(&dir, &proposal, &ApplyOptions::default())
        .unwrap();
    let rt = receipt.round_trip.as_ref().expect("round_trip report");
    assert!(rt.passed);
    assert_eq!(rt.untouched_parts_checked, 4); // 1 original prefix + 3 original pages
    assert_eq!(rt.untouched_parts_preserved, 4);
    assert!(
        rt.checks
            .iter()
            .any(|c| c.name == "original_prefix_preserved" && c.passed)
    );
    assert!(
        rt.checks
            .iter()
            .any(|c| c.name == "page_text_preserved" && c.passed)
    );

    let backup = receipt.backup_path.expect("sibling backup created");
    assert_eq!(fs::read(dir.join(&backup)).unwrap(), orig_bytes);

    let after_first = fs::read(dir.join(rel)).unwrap();
    assert!(
        after_first.starts_with(&orig_bytes),
        "incremental update must preserve every original byte verbatim"
    );

    // Verify read-back of updated metadata, untouched metadata, original text, and both annotations.
    let doc_v2 = reg.read_file(&dir, rel, &ReadOptions::default()).unwrap();
    assert_eq!(
        doc_v2.metadata.title.as_deref(),
        Some("BurnOS — Local Handbook v2")
    );
    assert_eq!(
        doc_v2.metadata.subject.as_deref(),
        Some("Pure-Rust Offline PDF Reference")
    );
    assert_eq!(doc_v2.metadata.author.as_deref(), Some("Ada Lovelace"));
    assert_eq!(
        doc_v2.metadata.custom.get("keywords").map(String::as_str),
        Some("pdf, rust, offline")
    );

    let note_search = reg
        .search_file(&dir, rel, &SearchQuery::substring("diacritic"))
        .unwrap();
    assert_eq!(note_search.total_matches, 1);
    assert_eq!(
        note_search.matches[0]
            .context
            .get("page_number")
            .map(String::as_str),
        Some("1")
    );

    // 4. Second chained incremental update (verifies /Prev chain) written to alternate output_path.
    let batch2 = EditBatch::single(EditOperation::AddPageAnnotation {
        page_number: 3,
        text: "Page 3 requires OCR pass".into(),
        author: Some("QA".into()),
    });
    let proposal2 = reg.propose_edit(&dir, rel, &batch2).unwrap();
    let alt_rel = Path::new("handbook-annotated.pdf");
    let receipt2 = reg
        .apply_edit(
            &dir,
            &proposal2,
            &ApplyOptions {
                output_path: Some(alt_rel.to_path_buf()),
            },
        )
        .unwrap();
    assert!(receipt2.backup_path.is_none());
    assert!(receipt2.round_trip.as_ref().is_some_and(|r| r.passed));

    let after_second = fs::read(dir.join(alt_rel)).unwrap();
    assert!(after_second.starts_with(&after_first));
    assert!(after_second.starts_with(&orig_bytes));

    let doc_v3 = reg
        .read_file(&dir, alt_rel, &ReadOptions::default())
        .unwrap();
    let DocumentContent::Pages { pages: v3_pages } = &doc_v3.content else {
        panic!("expected Pages");
    };
    // Page 3 still accurately reports no embedded content-stream text layer, while holding QA's note!
    assert!(!v3_pages[2].has_extractable_text);
    assert!(v3_pages[2].blocks.iter().any(|b| {
        b.style.as_deref() == Some("pdf_annotation")
            && b.text == "[Note by QA] Page 3 requires OCR pass"
    }));
    // Original Alice note on page 2 and Bob note on page 1 still present across /Prev chain!
    assert!(v3_pages[1].blocks.iter().any(|b| b.text.contains("Alice")));
    assert!(v3_pages[0].blocks.iter().any(|b| b.text.contains("Bob")));

    // 5. No-op metadata edit preserves exact bytes without rewriting.
    let noop = reg
        .propose_edit(
            &dir,
            alt_rel,
            &EditBatch::single(EditOperation::SetMetadata {
                key: "title".into(),
                value: "BurnOS — Local Handbook v2".into(),
            }),
        )
        .unwrap();
    assert!(noop.is_no_op());
    assert_eq!(noop.operations_applied, 0);
    let noop_receipt = reg
        .apply_edit(&dir, &noop, &ApplyOptions::default())
        .unwrap();
    assert!(noop_receipt.backup_path.is_none());
    assert_eq!(fs::read(dir.join(alt_rel)).unwrap(), after_second);

    fs::remove_dir_all(&dir).unwrap();
}
