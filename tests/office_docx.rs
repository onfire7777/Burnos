//! Integration tests for the bounded pure-Rust DOCX (`burnos::office::docx`) backend
//! using committed deterministic OOXML fixtures under `tests/fixtures/office/docx/`.

use burnos::office::{
    Anchor, ApplyOptions, BlockKind, CapabilityOp, DocumentContent, EditBatch, EditOperation,
    ErrorCode, FormatKind, InsertPosition, MatchMode, OfficeRegistry, PartAction, ReadOptions,
    SearchQuery, SearchScope,
};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/office/docx")
        .join(name)
}

fn temp_workspace(label: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "burnos-office-docx-{label}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn docx_reads_metadata_headings_runs_lists_tables_and_passthroughs() {
    let reg = OfficeRegistry::with_builtins();
    let caps = reg.capabilities(FormatKind::Docx).unwrap();
    assert!(caps.implemented);
    assert!(!caps.read_only);
    assert!(caps.supports(CapabilityOp::ReadStructure));
    assert!(caps.supports(CapabilityOp::Search));
    assert!(caps.supports(CapabilityOp::EditParagraph));
    assert!(caps.supports(CapabilityOp::EditTableCell));
    assert!(caps.supports(CapabilityOp::InsertBlock));
    assert!(caps.supports(CapabilityOp::DeleteBlock));
    assert!(caps.supports(CapabilityOp::EditMetadata));
    assert!(caps.supports(CapabilityOp::PreserveUntouchedParts));
    for code in [
        "docx_tracked_changes_unsupported",
        "docx_macros_ole_unsupported",
        "docx_drawingml_passthrough",
        "docx_encrypted_unsupported",
        "docx_headers_footers_passthrough",
    ] {
        assert!(
            caps.limitation_by_code(code).is_some(),
            "missing declared DOCX limitation '{code}'"
        );
    }

    let bytes = fs::read(fixture_path("handbook.docx")).unwrap();
    // Extensionless sniffing detects real DOCX bytes cleanly.
    assert_eq!(
        reg.detect_format(Path::new("blob"), Some(&bytes)).unwrap(),
        FormatKind::Docx
    );

    let doc = reg
        .read_bytes(
            FormatKind::Docx,
            &bytes,
            Some(Path::new("handbook.docx")),
            &ReadOptions::default(),
        )
        .unwrap();

    assert_eq!(doc.format, FormatKind::Docx);
    assert_eq!(doc.metadata.title.as_deref(), Some("BurnOS Field Handbook"));
    assert_eq!(doc.metadata.author.as_deref(), Some("Grace Hopper"));
    assert_eq!(
        doc.metadata.subject.as_deref(),
        Some("Offline Office Operations")
    );
    assert_eq!(doc.metadata.language.as_deref(), Some("en-US"));
    assert_eq!(doc.metadata.page_count, Some(3));
    assert_eq!(doc.metadata.word_count, Some(42));
    assert_eq!(
        doc.metadata.custom.get("category").map(String::as_str),
        Some("Engineering")
    );
    assert_eq!(
        doc.metadata.custom.get("application").map(String::as_str),
        Some("BurnOS Fixture Generator")
    );

    let DocumentContent::Flow { blocks, sections } = &doc.content else {
        panic!("expected Flow content for DOCX");
    };
    assert_eq!(blocks.len(), 7);
    assert_eq!(sections.len(), 2);
    assert_eq!(
        sections[0].heading.as_deref(),
        Some("BurnOS Field Handbook")
    );
    assert_eq!(sections[1].heading.as_deref(), Some("Deployment Schedule"));

    // Block 0: Heading1 with w14:paraId.
    assert_eq!(blocks[0].kind, BlockKind::Heading { level: 1 });
    assert_eq!(blocks[0].anchor.canonical(), "block:0(00000001)");
    assert_eq!(blocks[0].text, "BurnOS Field Handbook");

    // Block 1: Styled runs + hyperlink resolved from word/_rels/document.xml.rels.
    assert_eq!(blocks[1].kind, BlockKind::Paragraph);
    assert_eq!(blocks[1].text, "Overview: offline handbook reference");
    assert!(
        blocks[1]
            .runs
            .iter()
            .any(|r| r.bold && r.text == "Overview: ")
    );
    assert!(
        blocks[1]
            .runs
            .iter()
            .any(|r| r.italic && r.text == "offline ")
    );
    assert!(blocks[1].runs.iter().any(|r| {
        r.text == "handbook reference"
            && r.link.as_deref() == Some("https://example.invalid/handbook")
    }));

    // Block 3: List item with depth 0.
    assert!(matches!(
        blocks[3].kind,
        BlockKind::ListItem { depth: 0, .. }
    ));

    // Block 4: Table with tblHeader + 3x3 cells.
    assert_eq!(blocks[4].kind, BlockKind::Table);
    let table = blocks[4].table.as_ref().expect("DOCX table");
    assert_eq!(table.index, 0);
    assert_eq!(table.headers, vec!["Region", "Owner", "Status"]);
    assert_eq!(table.rows.len(), 3);
    assert_eq!(table.rows[1].cells[1].text, "İstanbul Hub");
    assert_eq!(table.rows[1].cells[2].text, "Pending review");
    assert_eq!(table.rows[1].cells[2].anchor.canonical(), "table:0/r1c2");

    // Block 6: DrawingML passthrough emits Info diagnostic.
    assert_eq!(
        blocks[6].kind,
        BlockKind::RawPassthrough {
            tag: "w:drawing".into()
        }
    );
    assert!(
        doc.diagnostics
            .iter()
            .any(|d| d.code == "docx_drawingml_passthrough")
    );

    // Bounded ReadOptions.
    let truncated = reg
        .read_bytes(
            FormatKind::Docx,
            &bytes,
            Some(Path::new("handbook.docx")),
            &ReadOptions {
                max_items: Some(3),
                max_chars_per_unit: Some(10),
                ..ReadOptions::default()
            },
        )
        .unwrap();
    assert!(truncated.truncated);
    let DocumentContent::Flow { blocks: tb, .. } = truncated.content else {
        panic!("expected Flow");
    };
    assert_eq!(tb.len(), 3);
    assert!(tb[0].text.contains("…(+"));
}

#[test]
fn docx_search_body_tables_headings_and_metadata() {
    let reg = OfficeRegistry::with_builtins();
    let bytes = fs::read(fixture_path("handbook.docx")).unwrap();

    // Body search with stable w14:paraId anchor.
    let body_hit = reg
        .search_bytes(
            FormatKind::Docx,
            &bytes,
            Some(Path::new("handbook.docx")),
            &SearchQuery::substring("Friday")
                .with_mode(MatchMode::WholeWord)
                .with_scope(SearchScope::Body),
        )
        .unwrap();
    assert_eq!(body_hit.total_matches, 1);
    assert_eq!(body_hit.matches[0].anchor.canonical(), "block:5(00000005)");
    assert!(body_hit.matches[0].snippet.contains("Friday morning"));

    // Table search with Turkish Unicode case-folding.
    let tbl_hit = reg
        .search_bytes(
            FormatKind::Docx,
            &bytes,
            Some(Path::new("handbook.docx")),
            &SearchQuery::substring("i\u{307}stanbul").with_scope(SearchScope::Tables),
        )
        .unwrap();
    assert_eq!(tbl_hit.total_matches, 1);
    assert_eq!(tbl_hit.matches[0].anchor.canonical(), "table:0/r1c1");
    assert_eq!(tbl_hit.matches[0].matched_text, "İstanbul");

    // Headings and Metadata scopes.
    let heading_hit = reg
        .search_bytes(
            FormatKind::Docx,
            &bytes,
            Some(Path::new("handbook.docx")),
            &SearchQuery::substring("schedule").with_scope(SearchScope::Headings),
        )
        .unwrap();
    assert_eq!(heading_hit.total_matches, 1);
    assert_eq!(
        heading_hit.matches[0].anchor.canonical(),
        "block:2(00000003)"
    );

    let meta_hit = reg
        .search_bytes(
            FormatKind::Docx,
            &bytes,
            Some(Path::new("handbook.docx")),
            &SearchQuery::substring("Hopper").with_scope(SearchScope::Metadata),
        )
        .unwrap();
    assert_eq!(meta_hit.total_matches, 1);
    assert_eq!(meta_hit.matches[0].anchor.canonical(), "metadata:author");
}

#[test]
fn docx_reviewable_edits_apply_and_untouched_part_roundtrip() {
    let dir = temp_workspace("roundtrip");
    let rel = Path::new("handbook.docx");
    let orig_bytes = fs::read(fixture_path("handbook.docx")).unwrap();
    fs::write(dir.join(rel), &orig_bytes).unwrap();

    let reg = OfficeRegistry::with_builtins();

    // Multi-op bounded DOCX edit: styled paragraph substring + table cell (with '&') + core metadata.
    let batch = EditBatch::new(vec![
        EditOperation::ReplaceSubstring {
            anchor: Anchor::Block {
                index: 5,
                id: Some("00000005".into()),
            },
            old_text: "Friday morning".into(),
            new_text: "Monday afternoon".into(),
        },
        EditOperation::ReplaceText {
            anchor: Anchor::TableCell {
                table_index: 0,
                row: 1,
                col: 2,
                block_index: None,
            },
            expected: Some("Pending review".into()),
            new_text: "Approved & verified".into(),
        },
        EditOperation::SetMetadata {
            key: "title".into(),
            value: "BurnOS Field Handbook v2".into(),
        },
    ])
    .with_reason("Update schedule, EMEA status, and document title");

    let prepared = reg.propose_edit(&dir, rel, &batch).unwrap();
    assert!(!prepared.is_no_op());
    assert_eq!(prepared.operations_applied, 3);
    assert!(
        prepared
            .unified_diff
            .contains("-Target launch window is Friday morning.")
    );
    assert!(
        prepared
            .unified_diff
            .contains("+Target launch window is Monday afternoon.")
    );
    assert!(prepared.unified_diff.contains("+Approved & verified"));
    assert!(prepared.unified_diff.contains("+BurnOS Field Handbook v2"));

    // Verify part accountability: exactly 2 parts modified, 11 untouched parts preserved!
    let modified_parts: Vec<&str> = prepared
        .part_changes
        .iter()
        .filter(|p| p.action == PartAction::Modified)
        .map(|p| p.part_path.as_str())
        .collect();
    assert_eq!(
        modified_parts,
        vec!["docProps/core.xml", "word/document.xml"]
    );

    let preserved_parts: Vec<&str> = prepared
        .part_changes
        .iter()
        .filter(|p| p.action == PartAction::Preserved)
        .map(|p| p.part_path.as_str())
        .collect();
    assert_eq!(preserved_parts.len(), 11);
    assert!(preserved_parts.contains(&"word/styles.xml"));
    assert!(preserved_parts.contains(&"word/settings.xml"));
    assert!(preserved_parts.contains(&"word/header1.xml"));
    assert!(preserved_parts.contains(&"word/footer1.xml"));
    assert!(preserved_parts.contains(&"word/theme/theme1.xml"));
    assert!(preserved_parts.contains(&"word/media/pixel.png"));

    // File on disk untouched before apply.
    assert_eq!(fs::read(dir.join(rel)).unwrap(), orig_bytes);

    let receipt = reg
        .apply_edit(&dir, &prepared, &ApplyOptions::default())
        .unwrap();
    let rt = receipt.round_trip.as_ref().expect("round-trip report");
    assert!(rt.passed, "round-trip checks failed: {:#?}", rt.checks);
    assert_eq!(rt.untouched_parts_checked, 11);
    assert_eq!(rt.untouched_parts_preserved, 11);
    for check_name in [
        "part_inventory_matches",
        "untouched_parts_byte_identical",
        "modified_xml_well_formed",
        "sect_pr_preserved",
        "untouched_xml_slices_preserved",
    ] {
        assert!(
            rt.checks.iter().any(|c| c.name == check_name && c.passed),
            "expected passing check '{check_name}' in {:#?}",
            rt.checks
        );
    }

    // Re-read confirms edits persisted AND original bold formatting on block 5 survived!
    let reread = reg.read_file(&dir, rel, &ReadOptions::default()).unwrap();
    assert_eq!(
        reread.metadata.title.as_deref(),
        Some("BurnOS Field Handbook v2")
    );
    let DocumentContent::Flow { blocks, .. } = &reread.content else {
        panic!("expected Flow");
    };
    assert_eq!(blocks[5].text, "Target launch window is Monday afternoon.");
    assert_eq!(blocks[5].anchor.canonical(), "block:5(00000005)");
    assert!(
        blocks[5].runs.iter().any(|r| r.bold),
        "bold <w:rPr> formatting must survive paragraph edit"
    );
    let tbl = blocks[4].table.as_ref().unwrap();
    assert_eq!(tbl.rows[1].cells[2].text, "Approved & verified");
    assert_eq!(
        blocks[6].kind,
        BlockKind::RawPassthrough {
            tag: "w:drawing".into()
        }
    );

    // InsertBlock at End with a quoted/special-character style escapes XML attributes safely,
    // lands cleanly before <w:sectPr>, and DeleteBlock removes it cleanly.
    let insert_prop = reg
        .propose_edit(
            &dir,
            rel,
            &EditBatch::single(EditOperation::InsertBlock {
                position: InsertPosition::End,
                kind: BlockKind::Paragraph,
                text: "Appended sign-off paragraph.".into(),
                style: Some("Custom \"Quoted\" & Style".into()),
            }),
        )
        .unwrap();
    let insert_rec = reg
        .apply_edit(&dir, &insert_prop, &ApplyOptions::default())
        .unwrap();
    assert!(insert_rec.round_trip.as_ref().is_some_and(|r| r.passed));

    let after_insert = reg.read_file(&dir, rel, &ReadOptions::default()).unwrap();
    let DocumentContent::Flow { blocks: bi, .. } = &after_insert.content else {
        panic!("expected Flow");
    };
    assert_eq!(bi.len(), 8);
    assert_eq!(bi[7].text, "Appended sign-off paragraph.");
    assert_eq!(bi[7].style.as_deref(), Some("Custom \"Quoted\" & Style"));

    let del_prop = reg
        .propose_edit(
            &dir,
            rel,
            &EditBatch::single(EditOperation::DeleteBlock {
                anchor: Anchor::Block { index: 7, id: None },
                expected: Some("Appended sign-off paragraph.".into()),
            }),
        )
        .unwrap();
    let del_rec = reg
        .apply_edit(&dir, &del_prop, &ApplyOptions::default())
        .unwrap();
    assert!(del_rec.round_trip.as_ref().is_some_and(|r| r.passed));

    // No-op proposal must return byte-identical output.
    let noop = reg
        .propose_edit(
            &dir,
            rel,
            &EditBatch::single(EditOperation::ReplaceText {
                anchor: Anchor::Block { index: 0, id: None },
                expected: Some("BurnOS Field Handbook".into()),
                new_text: "BurnOS Field Handbook".into(),
            }),
        )
        .unwrap();
    assert!(noop.is_no_op());
    assert_eq!(noop.operations_applied, 0);

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn docx_explicit_limitations_and_security_guards() {
    let reg = OfficeRegistry::with_builtins();

    // 1. Tracked changes fixture: read succeeds with anchored warning; plain block edits work, revised block edit refused.
    let tracked_bytes = fs::read(fixture_path("tracked_changes.docx")).unwrap();
    let tracked_doc = reg
        .read_bytes(
            FormatKind::Docx,
            &tracked_bytes,
            Some(Path::new("tracked_changes.docx")),
            &ReadOptions::default(),
        )
        .unwrap();
    assert!(
        tracked_doc
            .diagnostics
            .iter()
            .any(|d| d.code == "docx_tracked_changes_unsupported")
    );

    // Editing clean paragraph 0 succeeds.
    let ok_prop = reg
        .propose_edit_bytes(
            FormatKind::Docx,
            &tracked_bytes,
            Path::new("tracked_changes.docx"),
            &EditBatch::single(EditOperation::ReplaceText {
                anchor: Anchor::Block { index: 0, id: None },
                expected: Some("Clean editable summary paragraph.".into()),
                new_text: "Updated clean summary.".into(),
            }),
        )
        .unwrap();
    let rt = reg
        .verify_round_trip(
            FormatKind::Docx,
            &tracked_bytes,
            ok_prop.proposed_bytes().unwrap(),
            &ok_prop,
        )
        .unwrap();
    assert!(rt.passed);

    // Editing paragraph 1 (contains <w:ins>/<w:del>) fails with FormatLimitation.
    let rev_err = reg
        .propose_edit_bytes(
            FormatKind::Docx,
            &tracked_bytes,
            Path::new("tracked_changes.docx"),
            &EditBatch::single(EditOperation::ReplaceText {
                anchor: Anchor::Block { index: 1, id: None },
                expected: None,
                new_text: "Attempted overwrite".into(),
            }),
        )
        .unwrap_err();
    assert_eq!(rev_err.code, ErrorCode::FormatLimitation);
    assert_eq!(
        rev_err.limitation.as_ref().map(|l| l.code.as_str()),
        Some("docx_tracked_changes_unsupported")
    );

    // 2. Macro + OLE fixture: read succeeds with warnings, editing refused with Blocking FormatLimitation.
    let macro_bytes = fs::read(fixture_path("macro_ole.docx")).unwrap();
    let macro_doc = reg
        .read_bytes(
            FormatKind::Docx,
            &macro_bytes,
            Some(Path::new("macro_ole.docx")),
            &ReadOptions::default(),
        )
        .unwrap();
    assert!(
        macro_doc
            .diagnostics
            .iter()
            .any(|d| d.code == "docx_macros_ole_unsupported")
    );

    let macro_err = reg
        .propose_edit_bytes(
            FormatKind::Docx,
            &macro_bytes,
            Path::new("macro_ole.docx"),
            &EditBatch::single(EditOperation::ReplaceText {
                anchor: Anchor::Block { index: 0, id: None },
                expected: None,
                new_text: "Should refuse".into(),
            }),
        )
        .unwrap_err();
    assert_eq!(macro_err.code, ErrorCode::FormatLimitation);
    assert_eq!(
        macro_err.limitation.as_ref().map(|l| l.code.as_str()),
        Some("docx_macros_ole_unsupported")
    );

    // 3. DrawingML block in handbook.docx refuses destructive overwrite.
    let handbook_bytes = fs::read(fixture_path("handbook.docx")).unwrap();
    let draw_err = reg
        .propose_edit_bytes(
            FormatKind::Docx,
            &handbook_bytes,
            Path::new("handbook.docx"),
            &EditBatch::single(EditOperation::ReplaceText {
                anchor: Anchor::Block { index: 6, id: None },
                expected: None,
                new_text: "Overwrite drawing".into(),
            }),
        )
        .unwrap_err();
    assert_eq!(draw_err.code, ErrorCode::FormatLimitation);
    assert_eq!(
        draw_err.limitation.as_ref().map(|l| l.code.as_str()),
        Some("docx_drawingml_passthrough")
    );

    // 4. Encrypted OLE CFB DOCX fails with FormatLimitation.
    let encrypted_stub = b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1encrypted-docx-wrapper";
    let enc_err = reg
        .read_bytes(
            FormatKind::Docx,
            encrypted_stub,
            Some(Path::new("secret.docx")),
            &ReadOptions::default(),
        )
        .unwrap_err();
    assert_eq!(enc_err.code, ErrorCode::FormatLimitation);
    assert_eq!(
        enc_err.limitation.as_ref().map(|l| l.code.as_str()),
        Some("docx_encrypted_unsupported")
    );

    // 5. Malformed non-ZIP bytes fail cleanly with MalformedDocument.
    let bad_err = reg
        .read_bytes(
            FormatKind::Docx,
            b"not a zip archive at all",
            Some(Path::new("corrupt.docx")),
            &ReadOptions::default(),
        )
        .unwrap_err();
    assert_eq!(bad_err.code, ErrorCode::MalformedDocument);
}
