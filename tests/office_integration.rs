//! Cross-format integration and regression suite verifying all five built-in
//! office backends (Markdown, DOCX, XLSX, PPTX, PDF) together through the
//! unified `OfficeRegistry::with_builtins()` and `execute_read_only_tool` surface.

use burnos::office::{
    Anchor, ApplyOptions, BlockKind, CapabilityOp, CellCoord, CellValue, Document, EditBatch,
    EditOperation, ErrorCode, FormatCapabilities, FormatKind, InsertPosition, MatchMode,
    OfficeRegistry, OfficeToolRequest, OfficeToolResponse, ReadOptions, SearchQuery, SearchScope,
    SupportLevel, execute_read_only_tool, tool_catalog,
};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

fn temp_workspace(tag: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "office-integration-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/office")
}

const XLSX_BUDGET_PARTS: &[&str] = &[
    "[Content_Types].xml",
    "_rels/.rels",
    "docProps/core.xml",
    "docProps/app.xml",
    "xl/workbook.xml",
    "xl/_rels/workbook.xml.rels",
    "xl/sharedStrings.xml",
    "xl/styles.xml",
    "xl/calcChain.xml",
    "xl/worksheets/sheet1.xml",
    "xl/worksheets/_rels/sheet1.xml.rels",
    "xl/comments1.xml",
    "xl/worksheets/sheet2.xml",
    "xl/worksheets/sheet3.xml",
    "xl/drawings/drawing1.xml",
    "xl/charts/chart1.xml",
    "xl/pivotTables/pivotTable1.xml",
];

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// Minimal deterministic pure-Rust STORE ZIP writer for assembling the
/// XML fixtures under `tests/fixtures/office/xlsx/budget/` into an `.xlsx` file.
fn build_stored_zip(parts: &[(&str, &[u8])]) -> Vec<u8> {
    struct Entry {
        name: Vec<u8>,
        crc: u32,
        len: u32,
        offset: u32,
    }
    let mut out = Vec::new();
    let mut entries = Vec::with_capacity(parts.len());

    for &(name, data) in parts {
        let offset = out.len() as u32;
        let crc = crc32(data);
        let len = data.len() as u32;
        let name_bytes = name.as_bytes();
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0x0800u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // STORE
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0x5996u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);
        entries.push(Entry {
            name: name_bytes.to_vec(),
            crc,
            len,
            offset,
        });
    }

    let cd_offset = out.len() as u32;
    for e in &entries {
        out.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0x0800u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0x5996u16.to_le_bytes());
        out.extend_from_slice(&e.crc.to_le_bytes());
        out.extend_from_slice(&e.len.to_le_bytes());
        out.extend_from_slice(&e.len.to_le_bytes());
        out.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&e.offset.to_le_bytes());
        out.extend_from_slice(&e.name);
    }

    let cd_size = (out.len() as u32) - cd_offset;
    let count = entries.len() as u16;
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn load_budget_xlsx_bytes() -> Vec<u8> {
    let root = fixtures_dir().join("xlsx/budget");
    let owned: Vec<(String, Vec<u8>)> = XLSX_BUDGET_PARTS
        .iter()
        .map(|rel| ((*rel).to_owned(), fs::read(root.join(rel)).unwrap()))
        .collect();
    let refs: Vec<(&str, &[u8])> = owned
        .iter()
        .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
        .collect();
    build_stored_zip(&refs)
}

fn populate_all_five_fixtures(dir: &Path) {
    let fx = fixtures_dir();
    fs::copy(fx.join("markdown/roadmap.md"), dir.join("roadmap.md")).unwrap();
    fs::copy(fx.join("docx/handbook.docx"), dir.join("handbook.docx")).unwrap();
    fs::write(dir.join("budget.xlsx"), load_budget_xlsx_bytes()).unwrap();
    fs::copy(
        fx.join("pptx/product_roadmap.pptx"),
        dir.join("product_roadmap.pptx"),
    )
    .unwrap();
    fs::copy(fx.join("pdf/handbook.pdf"), dir.join("handbook.pdf")).unwrap();
}

#[test]
fn all_five_builtin_backends_are_wired_implemented_and_advertise_limitations() {
    let reg = OfficeRegistry::with_builtins();
    assert_eq!(reg.registered_formats(), FormatKind::ALL.to_vec());

    // Tool catalog contract: 4 read-only tools + 1 review-gated apply tool.
    let catalog = tool_catalog();
    assert_eq!(catalog.len(), 5);
    assert_eq!(catalog.iter().filter(|t| t.read_only).count(), 4);
    assert_eq!(catalog.iter().filter(|t| t.requires_review).count(), 1);
    assert!(
        catalog
            .iter()
            .any(|t| t.name == "office_apply_edit" && !t.read_only && t.requires_review)
    );

    let dir = temp_workspace("caps");
    let req: OfficeToolRequest = serde_json::from_str(r#"{"tool":"office_capabilities"}"#).unwrap();
    let caps_list: Vec<FormatCapabilities> = match execute_read_only_tool(&reg, &dir, &req) {
        OfficeToolResponse::Ok {
            command, detail, ..
        } => {
            assert_eq!(command, "office_capabilities");
            serde_json::from_value(detail["formats"].clone()).unwrap()
        }
        other => panic!("expected Ok capabilities response, got {other:?}"),
    };
    assert_eq!(caps_list.len(), 5);

    let expected_limitations: &[(FormatKind, &[&str])] = &[
        (
            FormatKind::Markdown,
            &[
                "markdown_raw_html_passthrough",
                "markdown_table_cell_single_line",
                "markdown_frontmatter_scalar_only",
            ],
        ),
        (
            FormatKind::Docx,
            &[
                "docx_tracked_changes_unsupported",
                "docx_macros_ole_unsupported",
                "docx_drawingml_passthrough",
                "docx_encrypted_unsupported",
                "docx_headers_footers_passthrough",
            ],
        ),
        (
            FormatKind::Xlsx,
            &[
                "xlsx_formula_recalculation_unsupported",
                "xlsx_charts_pivots_passthrough",
                "xlsx_conditional_formatting_passthrough",
                "xlsx_macros_unsupported",
                "xlsx_encrypted_unsupported",
                "xlsx_shared_or_array_formula_edit_unsupported",
                "xlsx_sheet_protection_unsupported",
            ],
        ),
        (
            FormatKind::Pptx,
            &[
                "pptx_smartart_charts_animations_unsupported",
                "pptx_relayout_unsupported",
                "pptx_embedded_media_edit_unsupported",
                "pptx_slide_structure_edit_unsupported",
                "pptx_encrypted_unsupported",
            ],
        ),
        (
            FormatKind::Pdf,
            &[
                "pdf_scanned_ocr_required",
                "pdf_encrypted_unsupported",
                "pdf_complex_glyph_encoding",
                "pdf_reflow_edit_unsupported",
                "pdf_signed_edit_unsupported",
                "pdf_unsupported_stream_filter",
            ],
        ),
    ];

    for (fmt, codes) in expected_limitations {
        let caps = caps_list
            .iter()
            .find(|c| c.format == *fmt)
            .unwrap_or_else(|| panic!("missing capabilities for {fmt}"));
        assert!(caps.implemented, "{fmt} must be implemented");
        assert!(!caps.read_only, "{fmt} supports bounded reviewable edits");
        assert!(
            caps.limitation_by_code("backend_not_implemented").is_none(),
            "{fmt} must not carry stub backend_not_implemented limitation"
        );
        for op in [
            CapabilityOp::ReadMetadata,
            CapabilityOp::ReadStructure,
            CapabilityOp::Search,
            CapabilityOp::ProposeEdit,
            CapabilityOp::ApplyEdit,
            CapabilityOp::RoundTripVerify,
            CapabilityOp::PreserveUntouchedParts,
        ] {
            assert!(caps.supports(op), "{fmt} should support {op}");
        }
        for &code in *codes {
            assert!(
                caps.limitation_by_code(code).is_some(),
                "{fmt} missing documented limitation '{code}'"
            );
        }
    }

    // PDF explicitly keeps content-stream reflow operations Unsupported.
    let pdf_caps = reg.capabilities(FormatKind::Pdf).unwrap();
    for reflow_op in [
        CapabilityOp::EditParagraph,
        CapabilityOp::InsertBlock,
        CapabilityOp::DeleteBlock,
        CapabilityOp::EditTableCell,
    ] {
        assert_eq!(pdf_caps.support(reflow_op), SupportLevel::Unsupported);
    }

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn extensionless_magic_sniffing_disambiguates_all_real_fixtures_and_rejects_ambiguity() {
    let reg = OfficeRegistry::with_builtins();
    let fx = fixtures_dir();
    let dir = temp_workspace("sniff");

    let md_bytes = fs::read(fx.join("markdown/roadmap.md")).unwrap();
    let docx_bytes = fs::read(fx.join("docx/handbook.docx")).unwrap();
    let xlsx_bytes = load_budget_xlsx_bytes();
    let pptx_bytes = fs::read(fx.join("pptx/product_roadmap.pptx")).unwrap();
    let pdf_bytes = fs::read(fx.join("pdf/handbook.pdf")).unwrap();

    // Plain-text Markdown without extension must not falsely match any binary sniffer.
    assert_eq!(
        reg.detect_format(Path::new("no_ext_md"), Some(&md_bytes))
            .unwrap_err()
            .code,
        ErrorCode::UnsupportedFormat
    );

    // All four binary formats must uniquely disambiguate with zero cross-format collisions.
    for (name, bytes, expected_fmt) in [
        ("blob_docx", docx_bytes.as_slice(), FormatKind::Docx),
        ("blob_xlsx", xlsx_bytes.as_slice(), FormatKind::Xlsx),
        ("blob_pptx", pptx_bytes.as_slice(), FormatKind::Pptx),
        ("blob_pdf", pdf_bytes.as_slice(), FormatKind::Pdf),
    ] {
        assert_eq!(
            reg.detect_format(Path::new(name), Some(bytes)).unwrap(),
            expected_fmt,
            "extensionless sniff mismatch for {name}"
        );
        fs::write(dir.join(name), bytes).unwrap();
        let doc = reg
            .read_file(&dir, Path::new(name), &ReadOptions::default())
            .unwrap();
        assert_eq!(doc.format, expected_fmt);
    }

    // Ambiguous ZIP claiming both DOCX and XLSX parts must be rejected rather than guessed.
    let ambiguous = build_stored_zip(&[
        ("word/document.xml", b"<w:document/>"),
        ("xl/workbook.xml", b"<workbook/>"),
    ]);
    assert_eq!(
        reg.detect_format(Path::new("ambiguous_blob"), Some(&ambiguous))
            .unwrap_err()
            .code,
        ErrorCode::UnsupportedFormat
    );

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn unified_workspace_search_spans_all_five_formats_and_isolates_limitation_errors() {
    let reg = OfficeRegistry::with_builtins();
    let fx = fixtures_dir();
    let dir = temp_workspace("ws-search");

    populate_all_five_fixtures(&dir);
    // Add limitation / edge-case fixtures alongside standard documents.
    fs::copy(
        fx.join("docx/tracked_changes.docx"),
        dir.join("tracked_changes.docx"),
    )
    .unwrap();
    fs::copy(fx.join("docx/macro_ole.docx"), dir.join("macro_ole.docx")).unwrap();
    fs::copy(
        fx.join("pptx/complex_limitations.pptx"),
        dir.join("complex_limitations.pptx"),
    )
    .unwrap();
    fs::copy(fx.join("pdf/signed.pdf"), dir.join("signed.pdf")).unwrap();
    fs::copy(fx.join("pdf/complex_cjk.pdf"), dir.join("complex_cjk.pdf")).unwrap();
    fs::copy(fx.join("pdf/encrypted.pdf"), dir.join("encrypted.pdf")).unwrap();

    let cancel = Arc::new(AtomicBool::new(false));

    // Cross-format search for "BurnOS" hits across all 5 format families while
    // isolating encrypted.pdf as a non-fatal FormatLimitation error.
    let report = reg
        .search_workspace(
            &dir,
            Path::new(""),
            &SearchQuery::substring("BurnOS").with_max_matches(200),
            &cancel,
        )
        .unwrap();
    assert_eq!(report.files_scanned, 11);
    assert_eq!(report.files_skipped, 0);

    let hit_formats: BTreeSet<FormatKind> = report.hits.iter().map(|h| h.hit.format).collect();
    assert_eq!(
        hit_formats,
        BTreeSet::from(FormatKind::ALL),
        "expected workspace search hits across all 5 formats, got {hit_formats:?}"
    );
    assert!(
        report.errors.iter().any(|e| {
            e.code == ErrorCode::FormatLimitation
                && e.limitation.as_ref().map(|l| l.code.as_str())
                    == Some("pdf_encrypted_unsupported")
        }),
        "expected encrypted.pdf FormatLimitation error in report.errors: {:?}",
        report.errors
    );

    // Unicode Turkish dotted-I case folding across Markdown, DOCX, and PPTX in one sweep.
    let uni = reg
        .search_workspace(
            &dir,
            Path::new(""),
            &SearchQuery::substring("i\u{307}stanbul").with_mode(MatchMode::WholeWord),
            &cancel,
        )
        .unwrap();
    let uni_formats: BTreeSet<FormatKind> = uni.hits.iter().map(|h| h.hit.format).collect();
    assert!(uni_formats.contains(&FormatKind::Markdown));
    assert!(uni_formats.contains(&FormatKind::Docx));
    assert!(uni_formats.contains(&FormatKind::Pptx));

    // Cancellation stops workspace search immediately.
    let cancelled = Arc::new(AtomicBool::new(true));
    let cancel_err = reg
        .search_workspace(
            &dir,
            Path::new(""),
            &SearchQuery::substring("BurnOS"),
            &cancelled,
        )
        .unwrap_err();
    assert_eq!(cancel_err.code, ErrorCode::InvalidOperation);

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn unified_tool_surface_review_gate_and_atomic_apply_across_all_five_formats() {
    let reg = OfficeRegistry::with_builtins();
    let dir = temp_workspace("full-loop");
    populate_all_five_fixtures(&dir);

    struct FormatCase<'a> {
        format: FormatKind,
        file: &'a str,
        search_pattern: &'a str,
        batch: EditBatch,
        verify_search_after: &'a str,
        expect_untouched_parts: bool,
    }

    let cases = vec![
        FormatCase {
            format: FormatKind::Markdown,
            file: "roadmap.md",
            search_pattern: "offline",
            batch: EditBatch::single(EditOperation::ReplaceSubstring {
                anchor: Anchor::Block { index: 1, id: None },
                old_text: "offline".into(),
                new_text: "air-gapped".into(),
            })
            .with_reason("Clarify offline constraint"),
            verify_search_after: "air-gapped",
            expect_untouched_parts: false,
        },
        FormatCase {
            format: FormatKind::Docx,
            file: "handbook.docx",
            search_pattern: "Friday morning",
            batch: EditBatch::single(EditOperation::ReplaceSubstring {
                anchor: Anchor::Block {
                    index: 5,
                    id: Some("00000005".into()),
                },
                old_text: "Friday morning".into(),
                new_text: "Tuesday afternoon".into(),
            })
            .with_reason("Update launch window"),
            verify_search_after: "Tuesday afternoon",
            expect_untouched_parts: true,
        },
        FormatCase {
            format: FormatKind::Xlsx,
            file: "budget.xlsx",
            search_pattern: "Contingency",
            batch: EditBatch::single(EditOperation::SetCell {
                sheet: "Summary".into(),
                coord: CellCoord::parse_a1("B3").unwrap(),
                value: Some(CellValue::Number(19500.0)),
                formula: None,
            })
            .with_reason("Revise contingency budget"),
            verify_search_after: "19500",
            expect_untouched_parts: true,
        },
        FormatCase {
            format: FormatKind::Pptx,
            file: "product_roadmap.pptx",
            search_pattern: "zero-network",
            batch: EditBatch::single(EditOperation::SetSlideNotes {
                slide_index: 0,
                notes: "Emphasize zero-network deterministic parity.".into(),
            })
            .with_reason("Tighten speaker notes"),
            verify_search_after: "deterministic parity",
            expect_untouched_parts: true,
        },
        FormatCase {
            format: FormatKind::Pdf,
            file: "handbook.pdf",
            search_pattern: "round-trip",
            batch: EditBatch::new(vec![
                EditOperation::SetMetadata {
                    key: "title".into(),
                    value: "BurnOS Integrated Office Handbook".into(),
                },
                EditOperation::AddPageAnnotation {
                    page_number: 1,
                    text: "Verified cross-format QA note".into(),
                    author: Some("QA Reviewer".into()),
                },
            ])
            .with_reason("Record QA review note losslessly"),
            verify_search_after: "Verified cross-format QA note",
            expect_untouched_parts: false,
        },
    ];

    for case in cases {
        let rel = Path::new(case.file);
        let original_bytes = fs::read(dir.join(rel)).unwrap();

        // 1. Read via JSON tool surface.
        let read_req = OfficeToolRequest::OfficeRead {
            path: case.file.into(),
            options: ReadOptions::default(),
        };
        match execute_read_only_tool(&reg, &dir, &read_req) {
            OfficeToolResponse::Ok { detail, .. } => {
                let doc: Document = serde_json::from_value(detail).unwrap();
                assert_eq!(doc.format, case.format);
            }
            other => panic!("office_read failed for {}: {other:?}", case.file),
        }

        // 2. Search via JSON tool surface.
        let search_req = OfficeToolRequest::OfficeSearch {
            path: case.file.into(),
            query: SearchQuery::substring(case.search_pattern),
        };
        match execute_read_only_tool(&reg, &dir, &search_req) {
            OfficeToolResponse::Ok { detail, .. } => {
                assert!(
                    detail["total_matches"].as_u64().unwrap_or(0) >= 1,
                    "expected match for '{}' in {}",
                    case.search_pattern,
                    case.file
                );
            }
            other => panic!("office_search failed for {}: {other:?}", case.file),
        }

        // 3. Propose edit via JSON tool surface (read-only: disk stays byte-identical).
        let propose_req = OfficeToolRequest::OfficeProposeEdit {
            path: case.file.into(),
            batch: case.batch.clone(),
        };
        let proposal_id = match execute_read_only_tool(&reg, &dir, &propose_req) {
            OfficeToolResponse::Ok {
                summary, detail, ..
            } => {
                assert!(!summary.is_empty());
                assert!(
                    !detail["unified_diff"]
                        .as_str()
                        .unwrap_or_default()
                        .is_empty(),
                    "expected non-empty unified_diff for {}",
                    case.file
                );
                assert!(
                    detail.get("proposed_bytes").is_none(),
                    "JSON preview must never expose raw staged bytes"
                );
                detail["id"].as_str().unwrap().to_owned()
            }
            other => panic!("office_propose_edit failed for {}: {other:?}", case.file),
        };
        assert_eq!(
            fs::read(dir.join(rel)).unwrap(),
            original_bytes,
            "propose_edit must never mutate {} on disk",
            case.file
        );

        // 4. Autonomous read-only tool path MUST refuse apply_edit with ReviewRequired.
        let apply_req = OfficeToolRequest::OfficeApplyEdit {
            proposal_id,
            options: ApplyOptions::default(),
        };
        match execute_read_only_tool(&reg, &dir, &apply_req) {
            OfficeToolResponse::Error { error, .. } => {
                assert_eq!(error.code, ErrorCode::ReviewRequired);
            }
            other => panic!("expected ReviewRequired for {}, got {other:?}", case.file),
        }

        // 5. Desktop-owner reviewed apply: atomic write + sibling backup + round-trip check.
        let prepared = reg.propose_edit(&dir, rel, &case.batch).unwrap();

        // Cross-format alternate output extension mismatch must be rejected.
        let wrong_ext = if case.format == FormatKind::Markdown {
            PathBuf::from("wrong.pdf")
        } else {
            PathBuf::from("wrong.md")
        };
        let mismatch_err = reg
            .apply_edit(
                &dir,
                &prepared,
                &ApplyOptions {
                    output_path: Some(wrong_ext),
                },
            )
            .unwrap_err();
        assert_eq!(mismatch_err.code, ErrorCode::InvalidOperation);

        let receipt = reg
            .apply_edit(&dir, &prepared, &ApplyOptions::default())
            .unwrap();
        let rt = receipt.round_trip.as_ref().expect("round-trip report");
        assert!(rt.passed, "round-trip failed for {}", case.file);
        assert_eq!(rt.untouched_parts_preserved, rt.untouched_parts_checked);
        if case.expect_untouched_parts {
            assert!(
                rt.untouched_parts_checked > 0,
                "expected untouched OOXML parts verified for {}",
                case.file
            );
        }

        // Backup contains exact original bytes.
        let backup = receipt.backup_path.as_ref().expect("sibling backup");
        assert_eq!(fs::read(dir.join(backup)).unwrap(), original_bytes);

        // Updated file persists the change cleanly on read-back search.
        let after = reg
            .search_file(&dir, rel, &SearchQuery::substring(case.verify_search_after))
            .unwrap();
        assert!(
            after.total_matches >= 1,
            "expected '{}' after applying edit to {}",
            case.verify_search_after,
            case.file
        );

        // Re-applying the now-stale proposal fails with StaleDocument.
        let stale = reg
            .apply_edit(&dir, &prepared, &ApplyOptions::default())
            .unwrap_err();
        assert_eq!(stale.code, ErrorCode::StaleDocument);
    }

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn cross_format_explicit_limitation_and_unsupported_operation_matrix() {
    let reg = OfficeRegistry::with_builtins();
    let fx = fixtures_dir();
    let dir = temp_workspace("limitations");

    populate_all_five_fixtures(&dir);
    fs::copy(
        fx.join("docx/tracked_changes.docx"),
        dir.join("tracked_changes.docx"),
    )
    .unwrap();
    fs::copy(fx.join("docx/macro_ole.docx"), dir.join("macro_ole.docx")).unwrap();
    fs::copy(
        fx.join("pptx/complex_limitations.pptx"),
        dir.join("complex_limitations.pptx"),
    )
    .unwrap();
    fs::copy(fx.join("pdf/signed.pdf"), dir.join("signed.pdf")).unwrap();
    fs::copy(fx.join("pdf/encrypted.pdf"), dir.join("encrypted.pdf")).unwrap();

    // 1. Markdown: multi-line GFM table cell refused cleanly.
    let md_err = reg
        .propose_edit(
            &dir,
            Path::new("roadmap.md"),
            &EditBatch::single(EditOperation::ReplaceText {
                anchor: Anchor::TableCell {
                    table_index: 0,
                    row: 0,
                    col: 1,
                    block_index: None,
                },
                expected: None,
                new_text: "Line 1\nLine 2".into(),
            }),
        )
        .unwrap_err();
    assert_eq!(md_err.code, ErrorCode::FormatLimitation);
    assert_eq!(
        md_err.limitation.as_ref().map(|l| l.code.as_str()),
        Some("markdown_table_cell_single_line")
    );

    // 2. DOCX: tracked-changes paragraph & macro-enabled package edits refused.
    let docx_tc_err = reg
        .propose_edit(
            &dir,
            Path::new("tracked_changes.docx"),
            &EditBatch::single(EditOperation::ReplaceText {
                anchor: Anchor::Block { index: 1, id: None },
                expected: None,
                new_text: "Overwrite tracked change".into(),
            }),
        )
        .unwrap_err();
    assert_eq!(docx_tc_err.code, ErrorCode::FormatLimitation);
    assert_eq!(
        docx_tc_err.limitation.as_ref().map(|l| l.code.as_str()),
        Some("docx_tracked_changes_unsupported")
    );

    let docx_macro_err = reg
        .propose_edit(
            &dir,
            Path::new("macro_ole.docx"),
            &EditBatch::single(EditOperation::ReplaceText {
                anchor: Anchor::Block { index: 0, id: None },
                expected: None,
                new_text: "Edit macro doc".into(),
            }),
        )
        .unwrap_err();
    assert_eq!(docx_macro_err.code, ErrorCode::FormatLimitation);
    assert_eq!(
        docx_macro_err.limitation.as_ref().map(|l| l.code.as_str()),
        Some("docx_macros_ole_unsupported")
    );

    // 3. XLSX: unsupported metadata edit & shared/array formula cell edit refused.
    let xlsx_meta_err = reg
        .propose_edit(
            &dir,
            Path::new("budget.xlsx"),
            &EditBatch::single(EditOperation::SetMetadata {
                key: "title".into(),
                value: "New Title".into(),
            }),
        )
        .unwrap_err();
    assert_eq!(xlsx_meta_err.code, ErrorCode::UnsupportedOperation);

    let xlsx_shared_err = reg
        .propose_edit(
            &dir,
            Path::new("budget.xlsx"),
            &EditBatch::single(EditOperation::SetCell {
                sheet: "LineItems".into(),
                coord: CellCoord::parse_a1("D2").unwrap(),
                value: Some(CellValue::Number(1.0)),
                formula: None,
            }),
        )
        .unwrap_err();
    assert_eq!(xlsx_shared_err.code, ErrorCode::FormatLimitation);
    assert_eq!(
        xlsx_shared_err.limitation.as_ref().map(|l| l.code.as_str()),
        Some("xlsx_shared_or_array_formula_edit_unsupported")
    );

    // 4. PPTX: structural block insertion & missing notesSlide creation refused.
    let pptx_insert_err = reg
        .propose_edit(
            &dir,
            Path::new("product_roadmap.pptx"),
            &EditBatch::single(EditOperation::InsertBlock {
                position: InsertPosition::End,
                kind: BlockKind::Paragraph,
                text: "New slide".into(),
                style: None,
            }),
        )
        .unwrap_err();
    assert_eq!(pptx_insert_err.code, ErrorCode::UnsupportedOperation);
    assert_eq!(
        pptx_insert_err.limitation.as_ref().map(|l| l.code.as_str()),
        Some("pptx_slide_structure_edit_unsupported")
    );

    let pptx_notes_err = reg
        .propose_edit(
            &dir,
            Path::new("complex_limitations.pptx"),
            &EditBatch::single(EditOperation::SetSlideNotes {
                slide_index: 0,
                notes: "Cannot create missing notesSlide".into(),
            }),
        )
        .unwrap_err();
    assert_eq!(pptx_notes_err.code, ErrorCode::FormatLimitation);
    assert_eq!(
        pptx_notes_err.limitation.as_ref().map(|l| l.code.as_str()),
        Some("pptx_slide_structure_edit_unsupported")
    );

    // 5. PDF: reflow edit, digitally signed edit, and encrypted read all refused cleanly.
    let pdf_reflow_err = reg
        .propose_edit(
            &dir,
            Path::new("handbook.pdf"),
            &EditBatch::single(EditOperation::ReplaceText {
                anchor: Anchor::Page { page_number: 1 },
                expected: None,
                new_text: "Reflow attempt".into(),
            }),
        )
        .unwrap_err();
    assert_eq!(pdf_reflow_err.code, ErrorCode::UnsupportedOperation);
    assert_eq!(
        pdf_reflow_err.limitation.as_ref().map(|l| l.code.as_str()),
        Some("pdf_reflow_edit_unsupported")
    );

    let pdf_signed_doc = reg
        .read_file(&dir, Path::new("signed.pdf"), &ReadOptions::default())
        .unwrap();
    assert!(
        pdf_signed_doc
            .diagnostics
            .iter()
            .any(|d| d.code == "pdf_signed_edit_unsupported")
    );
    let pdf_signed_err = reg
        .propose_edit(
            &dir,
            Path::new("signed.pdf"),
            &EditBatch::single(EditOperation::AddPageAnnotation {
                page_number: 1,
                text: "Blocked note".into(),
                author: None,
            }),
        )
        .unwrap_err();
    assert_eq!(pdf_signed_err.code, ErrorCode::FormatLimitation);
    assert_eq!(
        pdf_signed_err.limitation.as_ref().map(|l| l.code.as_str()),
        Some("pdf_signed_edit_unsupported")
    );

    let pdf_enc_err = reg
        .read_file(&dir, Path::new("encrypted.pdf"), &ReadOptions::default())
        .unwrap_err();
    assert_eq!(pdf_enc_err.code, ErrorCode::FormatLimitation);
    assert_eq!(
        pdf_enc_err.limitation.as_ref().map(|l| l.code.as_str()),
        Some("pdf_encrypted_unsupported")
    );

    // Sanity check: page-scoped search on signed.pdf still works read-only.
    let signed_search = reg
        .search_file(
            &dir,
            Path::new("signed.pdf"),
            &SearchQuery::substring("Signed").with_scope(SearchScope::Pages {
                start_page: Some(1),
                end_page: Some(1),
            }),
        )
        .unwrap();
    assert!(signed_search.total_matches >= 1);

    fs::remove_dir_all(&dir).unwrap();
}
