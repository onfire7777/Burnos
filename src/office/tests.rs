use crate::office::{
    Anchor, Block, BlockKind, CapabilityOp, CellCoord, CellValue, ChangePreview, DiffLineKind,
    Document, DocumentContent, DocumentMetadata, EditBatch, EditOperation, EditProposal, ErrorCode,
    FormatCapabilities, FormatKind, InlineRun, InsertPosition, Limitation, LimitationSeverity,
    MatchMode, OfficeRegistry, PackageLimits, Page, PartAction, PartChange, ReadOptions,
    SearchQuery, SearchScope, Section, Sheet, SheetCell, Slide, SlideShape, SlideShapeKind,
    SupportLevel, Table, TableCell, TableRow, TextUnitKind, clip_preview, compute_diff_hunks,
    format_unified_diff, search_document,
};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

#[test]
fn cell_coord_a1_parsing_and_formatting() {
    for (a1, row, col, canonical) in [
        ("A1", 1, 1, "A1"),
        ("Z1", 1, 26, "Z1"),
        ("AA10", 10, 27, "AA10"),
        (" $b$12 ", 12, 2, "B12"),
        ("XFD1048576", 1_048_576, 16_384, "XFD1048576"),
    ] {
        let coord = CellCoord::parse_a1(a1).expect(a1);
        assert_eq!((coord.row, coord.col), (row, col));
        assert_eq!(coord.to_a1(), canonical);
    }

    let (s, e) = CellCoord::parse_a1_range("A1:D20").unwrap();
    assert_eq!(s.to_a1(), "A1");
    assert_eq!(e.to_a1(), "D20");

    let (s2, e2) = CellCoord::parse_a1_range("C5").unwrap();
    assert_eq!(s2, e2);
    assert_eq!(s2.to_a1(), "C5");

    for invalid in ["", "0", "A0", "123", "A", "XFE1", "A1048577", "A1B2"] {
        assert!(
            CellCoord::parse_a1(invalid).is_err(),
            "should fail: {invalid}"
        );
    }
    assert!(CellCoord::parse_a1_range("D5:B2").is_err());
}

#[test]
fn anchor_canonical_and_serde_roundtrip() {
    let anchors = vec![
        (Anchor::Document, "document"),
        (
            Anchor::Metadata {
                key: "title".into(),
            },
            "metadata:title",
        ),
        (
            Anchor::Block {
                index: 3,
                id: Some("p_3".into()),
            },
            "block:3(p_3)",
        ),
        (Anchor::Block { index: 4, id: None }, "block:4"),
        (
            Anchor::Section {
                index: 1,
                heading: Some("Summary".into()),
            },
            "section:1",
        ),
        (
            Anchor::TableCell {
                table_index: 0,
                row: 2,
                col: 1,
                block_index: Some(5),
            },
            "table:0/r2c1",
        ),
        (
            Anchor::Sheet {
                sheet: "Budget".into(),
            },
            "sheet:Budget",
        ),
        (
            Anchor::SheetCell {
                sheet: "Budget".into(),
                coord: CellCoord::parse_a1("B4").unwrap(),
            },
            "sheet:Budget!B4",
        ),
        (
            Anchor::SheetRange {
                sheet: "Budget".into(),
                start: CellCoord::parse_a1("A1").unwrap(),
                end: CellCoord::parse_a1("C3").unwrap(),
            },
            "sheet:Budget!A1:C3",
        ),
        (Anchor::Slide { slide_index: 0 }, "slide:0"),
        (
            Anchor::SlideShape {
                slide_index: 2,
                shape_id: "sp_4".into(),
                paragraph_index: Some(1),
            },
            "slide:2/shape:sp_4/p:1",
        ),
        (
            Anchor::SlideTableCell {
                slide_index: 1,
                shape_id: "tbl_1".into(),
                row: 0,
                col: 2,
            },
            "slide:1/shape:tbl_1/r0c2",
        ),
        (Anchor::SlideNotes { slide_index: 2 }, "slide:2/notes"),
        (Anchor::Page { page_number: 5 }, "page:5"),
        (
            Anchor::PageBlock {
                page_number: 5,
                block_index: 2,
            },
            "page:5/block:2",
        ),
        (
            Anchor::LineRange {
                start_line: 10,
                end_line: 10,
            },
            "line:10",
        ),
        (
            Anchor::LineRange {
                start_line: 10,
                end_line: 14,
            },
            "line:10-14",
        ),
    ];

    for (anchor, expected) in anchors {
        assert_eq!(anchor.canonical(), expected);
        let json = serde_json::to_string(&anchor).unwrap();
        let back: Anchor = serde_json::from_str(&json).unwrap();
        assert_eq!(back, anchor);
    }
}

#[test]
fn format_detection_extensions_and_magic_sniffing() {
    let reg = OfficeRegistry::with_builtins();

    assert_eq!(
        reg.detect_format(Path::new("notes.MD"), None).unwrap(),
        FormatKind::Markdown
    );
    assert_eq!(
        reg.detect_format(Path::new("guide.markdown"), None)
            .unwrap(),
        FormatKind::Markdown
    );
    assert_eq!(
        reg.detect_format(Path::new("report.docx"), None).unwrap(),
        FormatKind::Docx
    );
    assert_eq!(
        reg.detect_format(Path::new("model.xlsx"), None).unwrap(),
        FormatKind::Xlsx
    );
    assert_eq!(
        reg.detect_format(Path::new("deck.pptx"), None).unwrap(),
        FormatKind::Pptx
    );
    assert_eq!(
        reg.detect_format(Path::new("paper.pdf"), None).unwrap(),
        FormatKind::Pdf
    );

    // Extensionless sniffing via magic headers.
    assert_eq!(
        reg.detect_format(Path::new("blob"), Some(b"%PDF-1.7\n"))
            .unwrap(),
        FormatKind::Pdf
    );
    assert_eq!(
        reg.detect_format(
            Path::new("blob"),
            Some(b"PK\x03\x04...word/document.xml...")
        )
        .unwrap(),
        FormatKind::Docx
    );
    assert_eq!(
        reg.detect_format(Path::new("blob"), Some(b"PK\x03\x04...xl/workbook.xml..."))
            .unwrap(),
        FormatKind::Xlsx
    );
    assert_eq!(
        reg.detect_format(
            Path::new("blob"),
            Some(b"PK\x03\x04...ppt/presentation.xml...")
        )
        .unwrap(),
        FormatKind::Pptx
    );

    let err = reg
        .detect_format(Path::new("archive.bin"), Some(b"random binary"))
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::UnsupportedFormat);
}

#[test]
fn package_limits_guard_catches_bombs_and_traversal() {
    let limits = PackageLimits {
        max_file_bytes: 1024,
        max_zip_entries: 10,
        max_part_bytes: 500_000,
        max_total_uncompressed_bytes: 1_000_000,
        max_compression_ratio: 200,
        ratio_floor_bytes: 10_000,
    };

    assert!(limits.check_entry_count(FormatKind::Docx, 10).is_ok());
    assert_eq!(
        limits
            .check_entry_count(FormatKind::Docx, 11)
            .unwrap_err()
            .code,
        ErrorCode::ResourceLimit
    );

    assert!(
        limits
            .check_part(FormatKind::Docx, "word/document.xml", 2_000, 40_000)
            .is_ok()
    );
    assert!(
        limits
            .check_part(FormatKind::Docx, "word/sub/document.xml", 2_000, 4_000)
            .is_ok()
    );
    assert_eq!(
        limits
            .check_part(FormatKind::Docx, "word/big.xml", 100, 50_000)
            .unwrap_err()
            .code,
        ErrorCode::ResourceLimit
    );
    assert_eq!(
        limits
            .check_part(FormatKind::Docx, "word/huge.xml", 600_000, 600_000)
            .unwrap_err()
            .code,
        ErrorCode::ResourceLimit
    );
    assert_eq!(
        limits
            .check_total(FormatKind::Xlsx, 200, 100_000)
            .unwrap_err()
            .code,
        ErrorCode::ResourceLimit
    );
    assert_eq!(
        limits
            .check_total(FormatKind::Xlsx, 1_100_000, 1_100_000)
            .unwrap_err()
            .code,
        ErrorCode::ResourceLimit
    );

    for bad_entry in [
        "",
        "../secret.xml",
        "word/../../etc/passwd",
        "word/\0hidden.xml",
        "C:/Windows/win.ini",
    ] {
        assert_eq!(
            PackageLimits::validate_archive_entry_name(bad_entry)
                .unwrap_err()
                .code,
            ErrorCode::ResourceLimit,
            "should reject {bad_entry:?}"
        );
    }
}

fn sample_flow_doc() -> Document {
    let mut meta = DocumentMetadata {
        title: Some("Launch Roadmap".into()),
        author: Some("Ada".into()),
        file_size_bytes: 256,
        sha256: "abc".into(),
        ..DocumentMetadata::default()
    };
    meta.custom.insert("status".into(), "draft".into());

    let table = Table {
        index: 0,
        headers: vec!["Area".into(), "Owner".into()],
        rows: vec![TableRow {
            cells: vec![
                TableCell {
                    anchor: Anchor::TableCell {
                        table_index: 0,
                        row: 0,
                        col: 0,
                        block_index: Some(2),
                    },
                    text: "Voice".into(),
                    col_span: 1,
                    row_span: 1,
                },
                TableCell {
                    anchor: Anchor::TableCell {
                        table_index: 0,
                        row: 0,
                        col: 1,
                        block_index: Some(2),
                    },
                    text: "İstanbul Core".into(),
                    col_span: 1,
                    row_span: 1,
                },
            ],
        }],
    };

    Document {
        format: FormatKind::Docx,
        path: Some(PathBuf::from("roadmap.docx")),
        metadata: meta,
        content: DocumentContent::Flow {
            blocks: vec![
                Block {
                    anchor: Anchor::Block { index: 0, id: None },
                    kind: BlockKind::Heading { level: 1 },
                    text: "Release Plan".into(),
                    runs: vec![InlineRun::plain("Release Plan")],
                    table: None,
                    style: Some("Heading1".into()),
                    line_span: Some((1, 1)),
                    source_part: Some("word/document.xml".into()),
                },
                Block {
                    anchor: Anchor::Block { index: 1, id: None },
                    kind: BlockKind::Paragraph,
                    text: "We ship core voice features and coreline diagnostics on Friday.".into(),
                    runs: vec![],
                    table: None,
                    style: Some("Normal".into()),
                    line_span: Some((3, 3)),
                    source_part: Some("word/document.xml".into()),
                },
                Block {
                    anchor: Anchor::Block { index: 2, id: None },
                    kind: BlockKind::Table,
                    text: String::new(),
                    runs: vec![],
                    table: Some(table),
                    style: None,
                    line_span: None,
                    source_part: Some("word/document.xml".into()),
                },
            ],
            sections: vec![Section {
                index: 0,
                heading: Some("Release Plan".into()),
                level: Some(1),
                block_range: (0, 3),
            }],
        },
        truncated: false,
        diagnostics: Vec::new(),
        capabilities: FormatCapabilities::new(FormatKind::Docx, "test-docx", "1.0"),
    }
}

#[test]
fn search_matching_modes_unicode_and_scopes() {
    let doc = sample_flow_doc();

    // Case-insensitive substring matches "core" in paragraph (twice: core, coreline) and table ("İstanbul Core").
    let all = search_document(&doc, &SearchQuery::substring("core")).unwrap();
    assert_eq!(all.total_matches, 3);
    assert!(!all.truncated);

    // WholeWord skips "coreline" but matches "core" and "Core".
    let word = search_document(
        &doc,
        &SearchQuery::substring("core").with_mode(MatchMode::WholeWord),
    )
    .unwrap();
    assert_eq!(word.total_matches, 2);

    // Case-sensitive finds only lowercase "core" (2 in paragraph, 0 in table).
    let cs = search_document(&doc, &SearchQuery::substring("core").case_sensitive(true)).unwrap();
    assert_eq!(cs.total_matches, 2);

    // Unicode case-folding across Turkish dotted capital 'İ' (U+0130, byte length changes on lowercase).
    let uni = search_document(
        &doc,
        &SearchQuery::substring("i\u{307}stanbul").with_scope(SearchScope::Tables),
    )
    .unwrap();
    assert_eq!(uni.total_matches, 1);
    assert_eq!(uni.matches[0].anchor.canonical(), "table:0/r0c1");
    assert_eq!(uni.matches[0].matched_text, "İstanbul");

    // Regex search + invalid regex error.
    let rx = search_document(
        &doc,
        &SearchQuery::substring(r"Fri\w+").with_mode(MatchMode::Regex),
    )
    .unwrap();
    assert_eq!(rx.total_matches, 1);
    assert_eq!(rx.matches[0].matched_text, "Friday");

    let bad_rx = search_document(
        &doc,
        &SearchQuery::substring("[unclosed").with_mode(MatchMode::Regex),
    )
    .unwrap_err();
    assert_eq!(bad_rx.code, ErrorCode::InvalidOperation);

    // Scoped filtering: Headings vs Metadata vs truncation.
    let head = search_document(
        &doc,
        &SearchQuery::substring("plan").with_scope(SearchScope::Headings),
    )
    .unwrap();
    assert_eq!(head.total_matches, 1);
    assert_eq!(head.matches[0].unit_kind, TextUnitKind::Heading);

    let meta = search_document(
        &doc,
        &SearchQuery::substring("draft").with_scope(SearchScope::Metadata),
    )
    .unwrap();
    assert_eq!(meta.total_matches, 1);
    assert_eq!(meta.matches[0].anchor.canonical(), "metadata:status");

    let capped =
        search_document(&doc, &SearchQuery::substring("core").with_max_matches(1)).unwrap();
    assert_eq!(capped.total_matches, 3);
    assert_eq!(capped.matches.len(), 1);
    assert!(capped.truncated);
}

#[test]
fn search_scopes_across_workbook_presentation_and_pages() {
    // 1. Workbook (XLSX)
    let mut cells = BTreeMap::new();
    let b2 = CellCoord::parse_a1("B2").unwrap();
    cells.insert(
        b2,
        SheetCell {
            coord: b2,
            value: CellValue::Number(4200.0),
            formula: Some("=SUM(B1:B1)*2".into()),
            number_format: None,
            comment: None,
        },
    );
    let wb_doc = Document {
        format: FormatKind::Xlsx,
        path: Some(PathBuf::from("budget.xlsx")),
        metadata: DocumentMetadata::default(),
        content: DocumentContent::Workbook {
            sheets: vec![Sheet {
                name: "Summary".into(),
                index: 0,
                cells,
                used_range: Some((b2, b2)),
                truncated: false,
                total_rows: Some(2),
                total_cols: Some(2),
                source_part: Some("xl/worksheets/sheet1.xml".into()),
            }],
            active_sheet: Some("Summary".into()),
        },
        truncated: false,
        diagnostics: Vec::new(),
        capabilities: FormatCapabilities::new(FormatKind::Xlsx, "test-xlsx", "1.0"),
    };
    // A populated sheet must survive the same JSON envelope used by office_read.
    let json = serde_json::to_value(&wb_doc).expect("cell coordinates must be JSON map keys");
    assert_eq!(json["content"]["sheets"][0]["cells"]["B2"]["coord"], "B2");
    assert_eq!(serde_json::from_value::<Document>(json).unwrap(), wb_doc);
    let formula_hit = search_document(
        &wb_doc,
        &SearchQuery::substring("SUM").with_scope(SearchScope::Sheets {
            sheet: Some("summary".into()),
            include_formulas: true,
        }),
    )
    .unwrap();
    assert_eq!(formula_hit.total_matches, 1);
    assert_eq!(
        formula_hit.matches[0].anchor.canonical(),
        "sheet:Summary!B2"
    );
    assert_eq!(
        formula_hit.matches[0].unit_kind,
        TextUnitKind::SheetCellFormula
    );

    let no_formula = search_document(
        &wb_doc,
        &SearchQuery::substring("SUM").with_scope(SearchScope::Sheets {
            sheet: None,
            include_formulas: false,
        }),
    )
    .unwrap();
    assert_eq!(no_formula.total_matches, 0);

    // 2. Presentation (PPTX)
    let pptx_doc = Document {
        format: FormatKind::Pptx,
        path: Some(PathBuf::from("deck.pptx")),
        metadata: DocumentMetadata::default(),
        content: DocumentContent::Presentation {
            slides: vec![Slide {
                index: 0,
                title: Some("Q4 Goals".into()),
                shapes: vec![SlideShape {
                    id: "sp_1".into(),
                    name: Some("Title 1".into()),
                    kind: SlideShapeKind::Title,
                    anchor: Anchor::SlideShape {
                        slide_index: 0,
                        shape_id: "sp_1".into(),
                        paragraph_index: None,
                    },
                    paragraphs: vec!["Q4 Launch Goals".into()],
                    table: None,
                }],
                notes: Some("Mention latency benchmark".into()),
                layout_name: Some("Title Slide".into()),
                source_part: Some("ppt/slides/slide1.xml".into()),
            }],
        },
        truncated: false,
        diagnostics: Vec::new(),
        capabilities: FormatCapabilities::new(FormatKind::Pptx, "test-pptx", "1.0"),
    };
    let notes_only = search_document(
        &pptx_doc,
        &SearchQuery::substring("latency").with_scope(SearchScope::Slides {
            include_notes: true,
            notes_only: true,
        }),
    )
    .unwrap();
    assert_eq!(notes_only.total_matches, 1);
    assert_eq!(notes_only.matches[0].anchor.canonical(), "slide:0/notes");

    let shapes_only = search_document(
        &pptx_doc,
        &SearchQuery::substring("latency").with_scope(SearchScope::Slides {
            include_notes: false,
            notes_only: false,
        }),
    )
    .unwrap();
    assert_eq!(shapes_only.total_matches, 0);

    // 3. Pages (PDF)
    let pdf_doc = Document {
        format: FormatKind::Pdf,
        path: Some(PathBuf::from("manual.pdf")),
        metadata: DocumentMetadata::default(),
        content: DocumentContent::Pages {
            pages: vec![
                Page {
                    page_number: 1,
                    text: "Cover page keyword".into(),
                    blocks: vec![],
                    has_extractable_text: true,
                    width_pt: Some(612.0),
                    height_pt: Some(792.0),
                },
                Page {
                    page_number: 2,
                    text: "Architecture keyword details".into(),
                    blocks: vec![],
                    has_extractable_text: true,
                    width_pt: Some(612.0),
                    height_pt: Some(792.0),
                },
            ],
        },
        truncated: false,
        diagnostics: Vec::new(),
        capabilities: FormatCapabilities::new(FormatKind::Pdf, "test-pdf", "1.0"),
    };
    let page2 = search_document(
        &pdf_doc,
        &SearchQuery::substring("keyword").with_scope(SearchScope::Pages {
            start_page: Some(2),
            end_page: Some(2),
        }),
    )
    .unwrap();
    assert_eq!(page2.total_matches, 1);
    assert_eq!(page2.matches[0].anchor.canonical(), "page:2");
}

#[test]
fn unified_diff_hunks_and_proposal_preview_generation() {
    assert!(compute_diff_hunks("same\nline", "same\nline", 3).is_empty());

    let old = "line1\nline2\nWe plan to ship on Friday.\nline4\nline5\nline6\nline7\nline8\nline9\nline10";
    let new =
        "line1\nline2\nWe ship Friday.\nline4\nline5\nline6\nline7\nline8\nline9\nline10\nline11";

    let hunks = compute_diff_hunks(old, new, 1);
    assert_eq!(hunks.len(), 2, "distant changes should produce 2 hunks");
    assert!(
        hunks[0]
            .lines
            .iter()
            .any(|l| l.kind == DiffLineKind::Removed && l.text == "We plan to ship on Friday.")
    );
    assert!(
        hunks[0]
            .lines
            .iter()
            .any(|l| l.kind == DiffLineKind::Added && l.text == "We ship Friday.")
    );
    assert!(
        hunks[1]
            .lines
            .iter()
            .any(|l| l.kind == DiffLineKind::Added && l.text == "line11")
    );

    let diff_text = format_unified_diff("a/doc.md", "b/doc.md", old, new, 1);
    assert!(diff_text.contains("--- a/doc.md"));
    assert!(diff_text.contains("+++ b/doc.md"));
    assert!(diff_text.contains("-We plan to ship on Friday."));
    assert!(diff_text.contains("+We ship Friday."));

    let preview = ChangePreview::from_text(
        Anchor::Block { index: 1, id: None },
        "Replace release date paragraph",
        "We plan to ship on Friday.",
        "We ship Friday.",
    );
    let proposal = EditProposal::build(
        FormatKind::Docx,
        PathBuf::from("release.docx"),
        b"original-bytes",
        b"updated-bytes".to_vec(),
        1,
        vec![preview],
        vec![
            PartChange {
                part_path: "word/document.xml".into(),
                action: PartAction::Modified,
                before_sha256: Some("aaa".into()),
                after_sha256: Some("bbb".into()),
            },
            PartChange {
                part_path: "word/styles.xml".into(),
                action: PartAction::Preserved,
                before_sha256: Some("ccc".into()),
                after_sha256: Some("ccc".into()),
            },
        ],
    );

    assert!(!proposal.is_no_op());
    assert_eq!(proposal.id.len(), 16);
    assert!(
        proposal
            .spoken_summary
            .contains("Edit release.docx: 1 change")
    );
    assert!(
        proposal
            .spoken_summary
            .contains("1 archive part(s) updated, 1 preserved byte-identical")
    );
    assert!(
        proposal
            .unified_diff
            .contains("-We plan to ship on Friday.")
    );
    assert!(proposal.unified_diff.contains("+We ship Friday."));
    assert_eq!(proposal.proposed_bytes().unwrap(), b"updated-bytes");

    // Serialized JSON must not leak raw binary bytes, and deserializing clears staged bytes.
    let serialized = serde_json::to_string(&proposal).unwrap();
    assert!(!serialized.contains("proposed_bytes"));
    let restored: EditProposal = serde_json::from_str(&serialized).unwrap();
    assert_eq!(
        restored.proposed_bytes().unwrap_err().code,
        ErrorCode::InvalidOperation
    );
}

#[test]
fn builtin_stubs_declare_capabilities_and_fail_predictably() {
    let reg = OfficeRegistry::with_builtins();
    assert_eq!(reg.registered_formats(), FormatKind::ALL.to_vec());

    let expected_codes = [
        (FormatKind::Markdown, "markdown_raw_html_passthrough"),
        (FormatKind::Docx, "docx_macros_ole_unsupported"),
        (FormatKind::Xlsx, "xlsx_formula_recalculation_unsupported"),
        (FormatKind::Pptx, "pptx_relayout_unsupported"),
        (FormatKind::Pdf, "pdf_reflow_edit_unsupported"),
    ];

    for (fmt, expected_lim_code) in expected_codes {
        let caps = reg.capabilities(fmt).unwrap();
        // Concrete formats replace these placeholders independently. Their own
        // fixture suites assert the supported subset, not scaffold-only invariants.
        assert_eq!(caps.format, fmt);
        if caps.implemented {
            assert!(caps.supports(CapabilityOp::ReadStructure));
            assert!(caps.supports(CapabilityOp::Search));
            continue;
        }
        assert!(caps.read_only);
        assert_eq!(
            caps.support(CapabilityOp::ReadStructure),
            SupportLevel::Unsupported
        );
        assert!(caps.limitation_by_code("backend_not_implemented").is_some());
        assert!(
            caps.limitation_by_code(expected_lim_code).is_some(),
            "missing expected baseline limitation {expected_lim_code} on {fmt}"
        );

        let read_err = reg
            .read_bytes(
                fmt,
                b"sample",
                Some(Path::new("file")),
                &ReadOptions::default(),
            )
            .unwrap_err();
        assert_eq!(read_err.code, ErrorCode::UnsupportedOperation);
        assert_eq!(read_err.format, Some(fmt));
        assert_eq!(
            read_err.limitation.as_ref().map(|l| l.code.as_str()),
            Some("backend_not_implemented")
        );

        let edit_err = reg
            .propose_edit_bytes(
                fmt,
                b"sample",
                Path::new("file"),
                &EditBatch::single(EditOperation::SetMetadata {
                    key: "title".into(),
                    value: "New".into(),
                }),
            )
            .unwrap_err();
        assert_eq!(edit_err.code, ErrorCode::UnsupportedOperation);
        assert!(edit_err.suggestion.is_some());
    }
}

#[test]
fn edit_operation_capability_mapping_and_clip_preview() {
    let op_insert = EditOperation::InsertBlock {
        position: InsertPosition::End,
        kind: BlockKind::Paragraph,
        text: "Hello".into(),
        style: None,
    };
    assert_eq!(op_insert.required_capability(), CapabilityOp::InsertBlock);

    let op_formula = EditOperation::SetCell {
        sheet: "S1".into(),
        coord: CellCoord::parse_a1("A1").unwrap(),
        value: None,
        formula: Some("=1+1".into()),
    };
    assert_eq!(
        op_formula.required_capability(),
        CapabilityOp::EditSheetFormula
    );

    let op_pdf = EditOperation::AddPageAnnotation {
        page_number: 1,
        text: "Check figure 2".into(),
        author: Some("Reviewer".into()),
    };
    assert_eq!(op_pdf.required_capability(), CapabilityOp::AddPdfAnnotation);

    let (clipped, trunc) = clip_preview("αβγδεζηθ", 4);
    assert!(trunc);
    assert_eq!(clipped, "αβγδ…(+4 chars)");

    let (full, trunc2) = clip_preview("hello", 10);
    assert!(!trunc2);
    assert_eq!(full, "hello");

    let custom_caps = FormatCapabilities::new(FormatKind::Pdf, "custom-pdf", "1.0")
        .with_read_only(true)
        .with_op(CapabilityOp::ReadStructure, SupportLevel::Supported)
        .with_op(CapabilityOp::EditParagraph, SupportLevel::ReadOnly)
        .with_limitation(
            Limitation::new(
                "read_only_pdf",
                "PDF reflow",
                LimitationSeverity::Blocking,
                "PDF is read-only",
            )
            .affecting([CapabilityOp::EditParagraph]),
        );
    assert!(custom_caps.require(CapabilityOp::ReadStructure).is_ok());
    let err = custom_caps
        .require(CapabilityOp::EditParagraph)
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::UnsupportedOperation);
    assert_eq!(err.limitation.unwrap().code, "read_only_pdf");
}

#[test]
fn diff_discloses_line_terminator_edits_and_empty_ranges() {
    let diff = format_unified_diff("before", "after", "last", "last\n", 1);
    assert_eq!(
        diff,
        "--- before\n+++ after\n@@ -1,1 +1,1 @@\n-last\n\\ No newline at end of file\n+last\n"
    );
    assert!(format_unified_diff("a", "b", "a\r\n", "a\n", 1).contains("-a\r\n+a\n"));
    assert!(format_unified_diff("a", "b", "", "a\n", 0).contains("@@ -0,0 +1,1 @@"));
    assert!(format_unified_diff("a", "b", "a\n", "", 0).contains("@@ -1,1 +0,0 @@"));
    assert_eq!(
        compute_diff_hunks("one\ntwo", "1\ntwo", usize::MAX).len(),
        1
    );
}

#[test]
fn search_handles_zero_context_truncated_sources_and_untrusted_limits() {
    let mut doc = sample_flow_doc();
    doc.truncated = true;
    let result = search_document(
        &doc,
        &SearchQuery::substring("Friday").with_snippet_radius(0),
    )
    .unwrap();
    assert_eq!(result.matches[0].snippet, "…Friday…");
    assert!(result.truncated);
    for query in [
        SearchQuery::substring("x").with_snippet_radius(usize::MAX),
        SearchQuery::substring("x").with_max_matches(usize::MAX),
        SearchQuery::substring("x".repeat(4097)),
    ] {
        assert_eq!(
            search_document(&doc, &query).unwrap_err().code,
            ErrorCode::ResourceLimit
        );
    }
    assert_eq!(crate::office::extract_snippet("a👍b", 1, 5, 0), "…👍…");
}

#[test]
fn read_only_is_a_ceiling_not_an_advisory_flag() {
    let caps = FormatCapabilities::new(FormatKind::Pdf, "readonly", "1")
        .with_read_only(true)
        .with_op(CapabilityOp::ProposeEdit, SupportLevel::Supported)
        .with_op(CapabilityOp::ApplyEdit, SupportLevel::Bounded);
    assert!(!caps.supports(CapabilityOp::ApplyEdit));
    assert!(caps.require(CapabilityOp::ProposeEdit).is_err());
}

#[test]
fn unsupported_nested_request_fields_and_archive_aliases_are_rejected() {
    for input in [
        r#"{"tool":"office_read","path":"x.md","options":{"unknown":true}}"#,
        r#"{"tool":"office_search","path":"x.md","query":{"pattern":"needle","all_files":true}}"#,
        r#"{"tool":"office_propose_edit","path":"x.md","batch":{"operations":[],"auto_apply":true}}"#,
        r#"{"tool":"office_apply_edit","proposal_id":"test","options":{"verify_round_trip":false}}"#,
    ] {
        assert!(serde_json::from_str::<crate::office::OfficeToolRequest>(input).is_err());
    }
    for path in [
        "/absolute.xml",
        "\\server\\file.xml",
        "word/a/../b.xml",
        "word//b.xml",
    ] {
        assert!(
            PackageLimits::validate_archive_entry_name(path).is_err(),
            "{path}"
        );
    }
}
