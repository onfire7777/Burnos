//! Integration tests for the pure-Rust PPTX backend (`burnos::office::pptx`).
//!
//! Exercises deterministic local fixtures under `tests/fixtures/office/pptx/`:
//! - Reading slide order (`<p:sldIdLst>`), titles, text shapes, grouped shapes,
//!   tables, speaker notes, layout names, and core metadata.
//! - Full-text and scoped search across slides, tables, speaker notes, and Unicode text.
//! - Reviewable bounded edits (unified diff/preview + atomic apply + no-op identity).
//! - Round-trip verification of untouched ZIP parts and untouched XML slices.
//! - Explicit format limitation reporting and adversarial/tamper rejection.

use burnos::office::{
    Anchor, ApplyOptions, BlockKind, CapabilityOp, DocumentContent, EditBatch, EditOperation,
    ErrorCode, FormatKind, InsertPosition, LimitationSeverity, MatchMode, OfficeRegistry,
    OfficeToolRequest, OfficeToolResponse, PartAction, ReadOptions, SearchQuery, SearchScope,
    SlideShapeKind, SupportLevel, TextUnitKind, execute_read_only_tool,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/office/pptx")
}

fn temp_workspace() -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "office-pptx-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn pptx_capabilities_and_extensionless_sniffing() {
    let reg = OfficeRegistry::with_builtins();
    let caps = reg.capabilities(FormatKind::Pptx).unwrap();

    assert!(caps.implemented);
    assert!(!caps.read_only);
    assert_eq!(caps.backend_name, "burnos-office-pptx");

    for op in [
        CapabilityOp::ReadMetadata,
        CapabilityOp::ReadStructure,
        CapabilityOp::Search,
        CapabilityOp::ProposeEdit,
        CapabilityOp::ApplyEdit,
        CapabilityOp::RoundTripVerify,
        CapabilityOp::PreserveUntouchedParts,
        CapabilityOp::EditSlideText,
        CapabilityOp::EditTableCell,
        CapabilityOp::EditSpeakerNotes,
        CapabilityOp::EditMetadata,
    ] {
        assert!(caps.supports(op), "expected {op} to be available");
    }

    for unsupported in [
        CapabilityOp::InsertBlock,
        CapabilityOp::DeleteBlock,
        CapabilityOp::EditSheetCell,
        CapabilityOp::EditSheetFormula,
        CapabilityOp::AddPdfAnnotation,
    ] {
        assert_eq!(
            caps.support(unsupported),
            SupportLevel::Unsupported,
            "expected {unsupported} to be unsupported"
        );
    }

    for code in [
        "pptx_smartart_charts_animations_unsupported",
        "pptx_relayout_unsupported",
        "pptx_embedded_media_edit_unsupported",
        "pptx_slide_structure_edit_unsupported",
        "pptx_encrypted_unsupported",
    ] {
        assert!(
            caps.limitation_by_code(code).is_some(),
            "missing declared limitation '{code}'"
        );
    }

    // Extensionless sniffing detects PPTX from the real fixture bytes.
    let raw = fs::read(fixture_dir().join("product_roadmap.pptx")).unwrap();
    assert_eq!(
        reg.detect_format(Path::new("deck_without_ext"), Some(&raw))
            .unwrap(),
        FormatKind::Pptx
    );
}

#[test]
fn pptx_reads_slide_order_titles_shapes_groups_tables_notes_and_metadata() {
    let reg = OfficeRegistry::with_builtins();
    let doc = reg
        .read_file(
            &fixture_dir(),
            Path::new("product_roadmap.pptx"),
            &ReadOptions::default(),
        )
        .unwrap();

    assert_eq!(doc.format, FormatKind::Pptx);
    assert!(!doc.truncated);
    assert_eq!(
        doc.metadata.title.as_deref(),
        Some("BurnOS Q4 Product Roadmap")
    );
    assert_eq!(doc.metadata.author.as_deref(), Some("Ada Lovelace"));
    assert_eq!(
        doc.metadata.subject.as_deref(),
        Some("Voice-First Office Tooling")
    );
    assert_eq!(doc.metadata.language.as_deref(), Some("en-US"));
    assert_eq!(doc.metadata.slide_count, Some(3));
    assert!(doc.metadata.word_count.unwrap_or(0) > 30);

    let DocumentContent::Presentation { slides } = &doc.content else {
        panic!("expected Presentation content");
    };
    assert_eq!(slides.len(), 3);

    // Slide 0 comes from slide2.xml per <p:sldIdLst> (non-lexical order).
    let s0 = &slides[0];
    assert_eq!(s0.index, 0);
    assert_eq!(s0.source_part.as_deref(), Some("ppt/slides/slide2.xml"));
    assert_eq!(s0.layout_name.as_deref(), Some("Title Slide"));
    assert_eq!(s0.title.as_deref(), Some("BurnOS 2.0 Launch Plan"));
    assert_eq!(
        s0.notes.as_deref(),
        Some(
            "Highlight offline latency benchmark on Apple Silicon.\nConfirm zero-network startup guarantee."
        )
    );
    assert_eq!(s0.shapes.len(), 4);
    assert_eq!(s0.shapes[0].id, "sp_2");
    assert_eq!(s0.shapes[0].kind, SlideShapeKind::Title);
    assert_eq!(s0.shapes[1].id, "sp_3");
    assert_eq!(s0.shapes[1].kind, SlideShapeKind::Subtitle);
    assert_eq!(
        s0.shapes[1].paragraphs,
        vec![
            "Voice-first Rust assistant for macOS & Windows",
            "Target release: Friday Q4",
        ]
    );
    // Grouped shape sp_11 extracted cleanly.
    assert_eq!(s0.shapes[2].id, "sp_11");
    assert_eq!(s0.shapes[2].kind, SlideShapeKind::TextBox);
    assert_eq!(
        s0.shapes[2].paragraphs,
        vec!["Zero external runtimes required"]
    );
    assert_eq!(s0.shapes[3].id, "pic_12");
    assert_eq!(s0.shapes[3].kind, SlideShapeKind::ImagePlaceholder);

    // Slide 1 comes from slide1.xml and contains a 3x3 table with XML-unescaped text & gridSpan.
    let s1 = &slides[1];
    assert_eq!(s1.index, 1);
    assert_eq!(s1.source_part.as_deref(), Some("ppt/slides/slide1.xml"));
    assert_eq!(s1.layout_name.as_deref(), Some("Title and Content"));
    assert_eq!(s1.title.as_deref(), Some("Milestone Metrics"));
    assert_eq!(
        s1.notes.as_deref(),
        Some("Walk through p95 latency and round-trip checks.")
    );
    let tbl_shape = s1.shapes.iter().find(|s| s.id == "tbl_5").unwrap();
    assert_eq!(tbl_shape.kind, SlideShapeKind::Table);
    let tbl = tbl_shape.table.as_ref().unwrap();
    assert_eq!(tbl.headers, vec!["Component", "Target", "Status"]);
    assert_eq!(tbl.rows.len(), 3);
    assert_eq!(tbl.rows[1].cells[1].text, "p95 < 8ms");
    assert_eq!(tbl.rows[1].cells[2].text, "Draft");
    assert_eq!(tbl.rows[2].cells[1].col_span, 2);
    assert_eq!(tbl.rows[2].cells[1].text, "Byte-preserving round trip");

    // Slide 2 comes from slide3.xml and has an empty notes placeholder -> notes: None.
    let s2 = &slides[2];
    assert_eq!(s2.index, 2);
    assert_eq!(s2.source_part.as_deref(), Some("ppt/slides/slide3.xml"));
    assert_eq!(s2.title.as_deref(), Some("Next Steps"));
    assert_eq!(s2.notes, None);
    assert_eq!(s2.shapes[1].paragraphs.len(), 3);

    // Bounded ReadOptions: slide_range, include_notes=false, max_chars_per_unit.
    let sliced = reg
        .read_file(
            &fixture_dir(),
            Path::new("product_roadmap.pptx"),
            &ReadOptions {
                slide_range: Some((1, 1)),
                include_notes: false,
                max_chars_per_unit: Some(10),
                ..ReadOptions::default()
            },
        )
        .unwrap();
    assert!(sliced.truncated);
    assert_eq!(sliced.metadata.slide_count, Some(3));
    let DocumentContent::Presentation {
        slides: sliced_slides,
    } = &sliced.content
    else {
        panic!("expected Presentation");
    };
    assert_eq!(sliced_slides.len(), 1);
    assert_eq!(sliced_slides[0].index, 1);
    assert_eq!(sliced_slides[0].notes, None);
    assert!(sliced_slides[0].shapes[0].paragraphs[0].contains("…(+"));

    // Invalid slide ranges fail predictably.
    let bad_range = reg
        .read_file(
            &fixture_dir(),
            Path::new("product_roadmap.pptx"),
            &ReadOptions {
                slide_range: Some((2, 1)),
                ..ReadOptions::default()
            },
        )
        .unwrap_err();
    assert_eq!(bad_range.code, ErrorCode::InvalidOperation);

    let oob_range = reg
        .read_file(
            &fixture_dir(),
            Path::new("product_roadmap.pptx"),
            &ReadOptions {
                slide_range: Some((5, 6)),
                ..ReadOptions::default()
            },
        )
        .unwrap_err();
    assert_eq!(oob_range.code, ErrorCode::OutOfRange);
}

#[test]
fn pptx_search_across_slides_tables_notes_and_unicode_scopes() {
    let reg = OfficeRegistry::with_builtins();
    let dir = fixture_dir();
    let rel = Path::new("product_roadmap.pptx");

    // Search hitting both slide 0 notes and slide 1 notes.
    let latency = reg
        .search_file(&dir, rel, &SearchQuery::substring("latency"))
        .unwrap();
    assert_eq!(latency.total_matches, 2);
    assert_eq!(
        latency.matches[0].anchor,
        Anchor::SlideNotes { slide_index: 0 }
    );
    assert_eq!(latency.matches[0].unit_kind, TextUnitKind::SlideNotes);
    assert_eq!(
        latency.matches[0]
            .context
            .get("slide_index")
            .map(String::as_str),
        Some("0")
    );
    assert!(latency.matches[0].snippet.contains("latency"));
    assert_eq!(
        latency.matches[1].anchor,
        Anchor::SlideNotes { slide_index: 1 }
    );

    // Exclude speaker notes via SearchScope::Slides.
    let no_notes = reg
        .search_file(
            &dir,
            rel,
            &SearchQuery::substring("latency").with_scope(SearchScope::Slides {
                include_notes: false,
                notes_only: false,
            }),
        )
        .unwrap();
    assert_eq!(no_notes.total_matches, 0);

    // Search only speaker notes.
    let notes_only = reg
        .search_file(
            &dir,
            rel,
            &SearchQuery::substring("zero-network").with_scope(SearchScope::Slides {
                include_notes: true,
                notes_only: true,
            }),
        )
        .unwrap();
    assert_eq!(notes_only.total_matches, 1);
    assert_eq!(notes_only.matches[0].anchor.canonical(), "slide:0/notes");

    // Table-scoped search finds slide 1 table cells with exact cell anchor.
    let tbl_hit = reg
        .search_file(
            &dir,
            rel,
            &SearchQuery::substring("8ms").with_scope(SearchScope::Tables),
        )
        .unwrap();
    assert_eq!(tbl_hit.total_matches, 1);
    assert_eq!(
        tbl_hit.matches[0].anchor.canonical(),
        "slide:1/shape:tbl_5/r1c1"
    );
    assert_eq!(tbl_hit.matches[0].unit_kind, TextUnitKind::SlideTableCell);

    // Unicode case-folding search (Turkish dotted 'İ') on slide 2 body shape.
    let uni = reg
        .search_file(
            &dir,
            rel,
            &SearchQuery::substring("i\u{307}stanbul").with_mode(MatchMode::WholeWord),
        )
        .unwrap();
    assert_eq!(uni.total_matches, 1);
    assert_eq!(uni.matches[0].anchor.canonical(), "slide:2/shape:sp_3");
    assert_eq!(uni.matches[0].matched_text, "İstanbul");

    // Regex search via serializable read-only tool interface.
    let req: OfficeToolRequest = serde_json::from_str(
        r#"{"tool":"office_search","path":"product_roadmap.pptx","query":{"pattern":"p95\\s*<\\s*\\d+ms","mode":"regex"}}"#,
    )
    .unwrap();
    match execute_read_only_tool(&reg, &dir, &req) {
        OfficeToolResponse::Ok { detail, .. } => {
            assert_eq!(detail["total_matches"], 1);
            assert_eq!(
                detail["matches"][0]["location_label"],
                "slide:1/shape:tbl_5/r1c1"
            );
        }
        other => panic!("expected Ok response, got {other:?}"),
    }
}

#[test]
fn pptx_reviewable_diff_preview_apply_and_roundtrip_preservation() {
    let ws = temp_workspace();
    let rel = Path::new("roadmap.pptx");
    let orig_bytes = fs::read(fixture_dir().join("product_roadmap.pptx")).unwrap();
    fs::write(ws.join(rel), &orig_bytes).unwrap();

    let reg = OfficeRegistry::with_builtins();

    // Multi-part bounded edit batch covering slide shape substring, single paragraph,
    // table cell with XML escaping, existing notes, empty notes population, and metadata.
    let batch = EditBatch::new(vec![
        EditOperation::ReplaceSubstring {
            anchor: Anchor::SlideShape {
                slide_index: 0,
                shape_id: "sp_3".into(),
                paragraph_index: Some(0),
            },
            old_text: "Rust".into(),
            new_text: "pure-Rust".into(),
        },
        EditOperation::ReplaceText {
            anchor: Anchor::SlideShape {
                slide_index: 2,
                shape_id: "sp_3".into(),
                paragraph_index: Some(1),
            },
            expected: Some("Verify untouched XML parts remain byte-identical".into()),
            new_text: "Verify untouched XML parts & media remain byte-identical".into(),
        },
        EditOperation::ReplaceText {
            anchor: Anchor::SlideTableCell {
                slide_index: 1,
                shape_id: "tbl_5".into(),
                row: 1,
                col: 2,
            },
            expected: Some("Draft".into()),
            new_text: "Verified & Shipped".into(),
        },
        EditOperation::SetSlideNotes {
            slide_index: 0,
            notes: "Highlight offline latency benchmark on Apple Silicon.\nConfirm zero-network startup guarantee.\nDemo PPTX round-trip diff preview.".into(),
        },
        EditOperation::SetSlideNotes {
            slide_index: 2,
            notes: "Thank reviewers and open Q&A.".into(),
        },
        EditOperation::SetMetadata {
            key: "title".into(),
            value: "BurnOS Q4 Product Roadmap (Final)".into(),
        },
    ])
    .with_reason("Finalize Q4 launch deck");

    // 1. Propose reviewable edit: must not mutate file on disk.
    let prepared = reg.propose_edit(&ws, rel, &batch).unwrap();
    assert!(!prepared.is_no_op());
    assert_eq!(prepared.operations_applied, 6);
    assert_eq!(prepared.changes.len(), 6);
    assert!(
        prepared
            .unified_diff
            .contains("-Voice-first Rust assistant for macOS & Windows")
    );
    assert!(
        prepared
            .unified_diff
            .contains("+Voice-first pure-Rust assistant for macOS & Windows")
    );
    assert!(prepared.unified_diff.contains("-Draft"));
    assert!(prepared.unified_diff.contains("+Verified & Shipped"));
    assert!(
        prepared
            .unified_diff
            .contains("+Demo PPTX round-trip diff preview.")
    );
    assert!(
        prepared
            .unified_diff
            .contains("+Thank reviewers and open Q&A.")
    );
    assert!(prepared.diagnostics.iter().any(
        |d| d.code == "pptx_relayout_unsupported" && d.severity == LimitationSeverity::Warning
    ));
    // File on disk is untouched during preview!
    assert_eq!(fs::read(ws.join(rel)).unwrap(), orig_bytes);

    let modified_parts: Vec<&str> = prepared
        .part_changes
        .iter()
        .filter(|p| p.action == PartAction::Modified)
        .map(|p| p.part_path.as_str())
        .collect();
    assert_eq!(modified_parts.len(), 6);
    let preserved_parts: Vec<&str> = prepared
        .part_changes
        .iter()
        .filter(|p| p.action == PartAction::Preserved)
        .map(|p| p.part_path.as_str())
        .collect();
    assert_eq!(preserved_parts.len(), 19);
    for untouched in [
        "ppt/theme/theme1.xml",
        "ppt/slideLayouts/slideLayout1.xml",
        "ppt/slideLayouts/slideLayout2.xml",
        "ppt/slideMasters/slideMaster1.xml",
        "ppt/media/logo.png",
        "ppt/notesSlides/notesSlide1.xml",
        "docProps/app.xml",
    ] {
        assert!(
            preserved_parts.contains(&untouched),
            "expected '{untouched}' to be preserved"
        );
    }

    // Autonomous read-only tool path must refuse apply with ReviewRequired.
    let apply_tool_req = OfficeToolRequest::OfficeApplyEdit {
        proposal_id: prepared.id.clone(),
        options: ApplyOptions::default(),
    };
    match execute_read_only_tool(&reg, &ws, &apply_tool_req) {
        OfficeToolResponse::Error { error, .. } => {
            assert_eq!(error.code, ErrorCode::ReviewRequired);
        }
        other => panic!("expected ReviewRequired, got {other:?}"),
    }

    // 2. Apply in-place with sibling backup and mandatory round-trip verification.
    let receipt = reg
        .apply_edit(&ws, &prepared, &ApplyOptions::default())
        .unwrap();
    let rt = receipt
        .round_trip
        .as_ref()
        .expect("round-trip report present");
    assert!(rt.passed, "round-trip checks failed: {rt:?}");
    assert_eq!(rt.untouched_parts_checked, 19);
    assert_eq!(rt.untouched_parts_preserved, 19);
    for expected_check in [
        "base_hash_matches",
        "proposed_hash_matches",
        "reparse_succeeds",
        "zip_part_inventory_preserved",
        "untouched_parts_byte_identical",
        "modified_xml_untouched_slices_preserved",
        "reparse_content_matches_proposal",
    ] {
        assert!(
            rt.checks
                .iter()
                .any(|c| c.name == expected_check && c.passed),
            "expected passing check '{expected_check}' in {rt:?}"
        );
    }

    let backup_rel = receipt.backup_path.expect("sibling backup created");
    assert_eq!(fs::read(ws.join(&backup_rel)).unwrap(), orig_bytes);

    // 3. Re-read updated PPTX from disk and confirm all edits & preserved parts.
    let updated_doc = reg.read_file(&ws, rel, &ReadOptions::default()).unwrap();
    assert_eq!(
        updated_doc.metadata.title.as_deref(),
        Some("BurnOS Q4 Product Roadmap (Final)")
    );
    let DocumentContent::Presentation { slides } = &updated_doc.content else {
        panic!("expected Presentation");
    };
    assert_eq!(
        slides[0].shapes[1].paragraphs,
        vec![
            "Voice-first pure-Rust assistant for macOS & Windows",
            "Target release: Friday Q4",
        ]
    );
    assert_eq!(
        slides[0].notes.as_deref(),
        Some(
            "Highlight offline latency benchmark on Apple Silicon.\nConfirm zero-network startup guarantee.\nDemo PPTX round-trip diff preview."
        )
    );
    let tbl = slides[1].shapes[1].table.as_ref().unwrap();
    assert_eq!(tbl.rows[1].cells[2].text, "Verified & Shipped");
    assert_eq!(tbl.rows[1].cells[1].text, "p95 < 8ms");
    assert_eq!(
        slides[2].shapes[1].paragraphs,
        vec![
            "Review unified diffs before applying edits",
            "Verify untouched XML parts & media remain byte-identical",
            "Validate İstanbul Unicode search snippets",
        ]
    );
    assert_eq!(
        slides[2].notes.as_deref(),
        Some("Thank reviewers and open Q&A.")
    );

    // 4. No-op edit returns byte-identical original bytes without rewriting.
    let current_bytes = fs::read(ws.join(rel)).unwrap();
    let noop_batch = EditBatch::single(EditOperation::ReplaceText {
        anchor: Anchor::SlideShape {
            slide_index: 0,
            shape_id: "sp_2".into(),
            paragraph_index: Some(0),
        },
        expected: Some("BurnOS 2.0 Launch Plan".into()),
        new_text: "BurnOS 2.0 Launch Plan".into(),
    });
    let noop = reg.propose_edit(&ws, rel, &noop_batch).unwrap();
    assert!(noop.is_no_op());
    assert_eq!(noop.operations_applied, 0);
    assert!(noop.changes.is_empty());
    let noop_receipt = reg
        .apply_edit(&ws, &noop, &ApplyOptions::default())
        .unwrap();
    assert!(noop_receipt.backup_path.is_none());
    assert_eq!(fs::read(ws.join(rel)).unwrap(), current_bytes);

    fs::remove_dir_all(&ws).unwrap();
}

#[test]
fn pptx_limitations_preserved_and_unsupported_edits_fail_explicitly() {
    let ws = temp_workspace();
    let rel = Path::new("complex.pptx");
    let orig_bytes = fs::read(fixture_dir().join("complex_limitations.pptx")).unwrap();
    fs::write(ws.join(rel), &orig_bytes).unwrap();

    let reg = OfficeRegistry::with_builtins();

    // Read surfaces SmartArt, chart, image, transition, and animation placeholders + diagnostics.
    let doc = reg.read_file(&ws, rel, &ReadOptions::default()).unwrap();
    let DocumentContent::Presentation { slides } = &doc.content else {
        panic!("expected Presentation");
    };
    assert_eq!(slides.len(), 1);
    assert_eq!(slides[0].layout_name.as_deref(), Some("Rich Media Layout"));
    assert_eq!(slides[0].shapes.len(), 4);
    assert_eq!(slides[0].shapes[0].kind, SlideShapeKind::Title);
    assert_eq!(slides[0].shapes[1].kind, SlideShapeKind::ImagePlaceholder);
    assert_eq!(slides[0].shapes[2].kind, SlideShapeKind::ChartPlaceholder);
    assert_eq!(
        slides[0].shapes[3].kind,
        SlideShapeKind::SmartArtPlaceholder
    );
    assert!(
        doc.diagnostics
            .iter()
            .filter(|d| d.code == "pptx_smartart_charts_animations_unsupported")
            .count()
            >= 4,
        "expected diagnostics for chart, SmartArt, transition, and animation: {:?}",
        doc.diagnostics
    );

    // Embedded image edit -> explicit FormatLimitation.
    let pic_err = reg
        .propose_edit(
            &ws,
            rel,
            &EditBatch::single(EditOperation::ReplaceText {
                anchor: Anchor::SlideShape {
                    slide_index: 0,
                    shape_id: "pic_3".into(),
                    paragraph_index: None,
                },
                expected: None,
                new_text: "cannot edit image".into(),
            }),
        )
        .unwrap_err();
    assert_eq!(pic_err.code, ErrorCode::FormatLimitation);
    assert_eq!(
        pic_err.limitation.as_ref().map(|l| l.code.as_str()),
        Some("pptx_embedded_media_edit_unsupported")
    );

    // Chart edit -> explicit FormatLimitation.
    let chart_err = reg
        .propose_edit(
            &ws,
            rel,
            &EditBatch::single(EditOperation::ReplaceText {
                anchor: Anchor::SlideShape {
                    slide_index: 0,
                    shape_id: "chart_4".into(),
                    paragraph_index: None,
                },
                expected: None,
                new_text: "cannot edit chart".into(),
            }),
        )
        .unwrap_err();
    assert_eq!(chart_err.code, ErrorCode::FormatLimitation);
    assert_eq!(
        chart_err.limitation.as_ref().map(|l| l.code.as_str()),
        Some("pptx_smartart_charts_animations_unsupported")
    );

    // SmartArt edit -> explicit FormatLimitation.
    let smartart_err = reg
        .propose_edit(
            &ws,
            rel,
            &EditBatch::single(EditOperation::ReplaceText {
                anchor: Anchor::SlideShape {
                    slide_index: 0,
                    shape_id: "smartart_5".into(),
                    paragraph_index: None,
                },
                expected: None,
                new_text: "cannot edit smartart".into(),
            }),
        )
        .unwrap_err();
    assert_eq!(smartart_err.code, ErrorCode::FormatLimitation);
    assert_eq!(
        smartart_err.limitation.as_ref().map(|l| l.code.as_str()),
        Some("pptx_smartart_charts_animations_unsupported")
    );

    // Slide 0 has no linked notesSlide part -> explicit FormatLimitation.
    let no_notes_err = reg
        .propose_edit(
            &ws,
            rel,
            &EditBatch::single(EditOperation::SetSlideNotes {
                slide_index: 0,
                notes: "New note".into(),
            }),
        )
        .unwrap_err();
    assert_eq!(no_notes_err.code, ErrorCode::FormatLimitation);
    assert_eq!(
        no_notes_err.limitation.as_ref().map(|l| l.code.as_str()),
        Some("pptx_slide_structure_edit_unsupported")
    );

    // InsertBlock / DeleteBlock -> explicit UnsupportedOperation with limitation.
    let insert_err = reg
        .propose_edit(
            &ws,
            rel,
            &EditBatch::single(EditOperation::InsertBlock {
                position: InsertPosition::End,
                kind: BlockKind::Paragraph,
                text: "New slide".into(),
                style: None,
            }),
        )
        .unwrap_err();
    assert_eq!(insert_err.code, ErrorCode::UnsupportedOperation);
    assert_eq!(
        insert_err.limitation.as_ref().map(|l| l.code.as_str()),
        Some("pptx_slide_structure_edit_unsupported")
    );

    // Editing the supported Title shape preserves chart, SmartArt, image, theme, layout,
    // transition, and animation parts and XML slices verbatim.
    let prepared = reg
        .propose_edit(
            &ws,
            rel,
            &EditBatch::single(EditOperation::ReplaceText {
                anchor: Anchor::SlideShape {
                    slide_index: 0,
                    shape_id: "sp_2".into(),
                    paragraph_index: None,
                },
                expected: Some("Architecture Overview".into()),
                new_text: "System Architecture Overview".into(),
            }),
        )
        .unwrap();
    let out_rel = Path::new("complex-updated.pptx");
    let receipt = reg
        .apply_edit(
            &ws,
            &prepared,
            &ApplyOptions {
                output_path: Some(out_rel.to_path_buf()),
            },
        )
        .unwrap();
    let rt = receipt.round_trip.as_ref().unwrap();
    assert!(rt.passed);
    assert_eq!(rt.untouched_parts_checked, 10);
    assert_eq!(rt.untouched_parts_preserved, 10);

    let updated = reg
        .read_file(&ws, out_rel, &ReadOptions::default())
        .unwrap();
    let DocumentContent::Presentation { slides: u_slides } = &updated.content else {
        panic!("expected Presentation");
    };
    assert_eq!(
        u_slides[0].title.as_deref(),
        Some("System Architecture Overview")
    );
    assert_eq!(u_slides[0].shapes.len(), 4);

    fs::remove_dir_all(&ws).unwrap();
}

#[test]
fn pptx_rejects_overlapping_invalid_encrypted_and_tampered_inputs() {
    let reg = OfficeRegistry::with_builtins();
    let roadmap_bytes = fs::read(fixture_dir().join("product_roadmap.pptx")).unwrap();
    let path = Path::new("product_roadmap.pptx");

    // 1. Overlapping edits (whole shape + paragraph of same shape).
    let overlap_err = reg
        .propose_edit_bytes(
            FormatKind::Pptx,
            &roadmap_bytes,
            path,
            &EditBatch::new(vec![
                EditOperation::ReplaceText {
                    anchor: Anchor::SlideShape {
                        slide_index: 0,
                        shape_id: "sp_3".into(),
                        paragraph_index: None,
                    },
                    expected: None,
                    new_text: "Whole".into(),
                },
                EditOperation::ReplaceText {
                    anchor: Anchor::SlideShape {
                        slide_index: 0,
                        shape_id: "sp_3".into(),
                        paragraph_index: Some(0),
                    },
                    expected: None,
                    new_text: "Part".into(),
                },
            ]),
        )
        .unwrap_err();
    assert_eq!(overlap_err.code, ErrorCode::InvalidOperation);

    // 2. Ambiguous ReplaceSubstring (letter 's' appears multiple times).
    let ambig_err = reg
        .propose_edit_bytes(
            FormatKind::Pptx,
            &roadmap_bytes,
            path,
            &EditBatch::single(EditOperation::ReplaceSubstring {
                anchor: Anchor::SlideShape {
                    slide_index: 0,
                    shape_id: "sp_3".into(),
                    paragraph_index: Some(0),
                },
                old_text: "s".into(),
                new_text: "S".into(),
            }),
        )
        .unwrap_err();
    assert_eq!(ambig_err.code, ErrorCode::InvalidOperation);

    // 3. Expected text mismatch.
    let mismatch_err = reg
        .propose_edit_bytes(
            FormatKind::Pptx,
            &roadmap_bytes,
            path,
            &EditBatch::single(EditOperation::ReplaceText {
                anchor: Anchor::SlideShape {
                    slide_index: 0,
                    shape_id: "sp_2".into(),
                    paragraph_index: Some(0),
                },
                expected: Some("Wrong Title".into()),
                new_text: "New Title".into(),
            }),
        )
        .unwrap_err();
    assert_eq!(mismatch_err.code, ErrorCode::InvalidOperation);

    // 4. Illegal XML control character rejected before staging.
    let ctrl_err = reg
        .propose_edit_bytes(
            FormatKind::Pptx,
            &roadmap_bytes,
            path,
            &EditBatch::single(EditOperation::ReplaceText {
                anchor: Anchor::SlideShape {
                    slide_index: 0,
                    shape_id: "sp_2".into(),
                    paragraph_index: Some(0),
                },
                expected: None,
                new_text: "Bad\0Control".into(),
            }),
        )
        .unwrap_err();
    assert_eq!(ctrl_err.code, ErrorCode::InvalidOperation);

    // 5. Out-of-range slide and table cell coordinates.
    let oob_slide = reg
        .propose_edit_bytes(
            FormatKind::Pptx,
            &roadmap_bytes,
            path,
            &EditBatch::single(EditOperation::SetSlideNotes {
                slide_index: 99,
                notes: "Oops".into(),
            }),
        )
        .unwrap_err();
    assert_eq!(oob_slide.code, ErrorCode::OutOfRange);

    let oob_cell = reg
        .propose_edit_bytes(
            FormatKind::Pptx,
            &roadmap_bytes,
            path,
            &EditBatch::single(EditOperation::ReplaceText {
                anchor: Anchor::SlideTableCell {
                    slide_index: 1,
                    shape_id: "tbl_5".into(),
                    row: 10,
                    col: 0,
                },
                expected: None,
                new_text: "Oops".into(),
            }),
        )
        .unwrap_err();
    assert_eq!(oob_cell.code, ErrorCode::OutOfRange);

    // 6. Encrypted OLE2/CFB PPTX package fails with explicit FormatLimitation.
    let ole2_encrypted = b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1encrypted-pptx-payload";
    let enc_err = reg
        .read_bytes(
            FormatKind::Pptx,
            ole2_encrypted,
            Some(Path::new("secret.pptx")),
            &ReadOptions::default(),
        )
        .unwrap_err();
    assert_eq!(enc_err.code, ErrorCode::FormatLimitation);
    assert_eq!(
        enc_err.limitation.as_ref().map(|l| l.code.as_str()),
        Some("pptx_encrypted_unsupported")
    );

    // 7. Malformed non-ZIP bytes fail cleanly.
    let bad_err = reg
        .read_bytes(
            FormatKind::Pptx,
            b"not a zip file",
            Some(Path::new("broken.pptx")),
            &ReadOptions::default(),
        )
        .unwrap_err();
    assert_eq!(bad_err.code, ErrorCode::MalformedDocument);

    // 8. Round-trip verification catches tampered bytes (e.g. proposal claiming only
    //    slide 0 changed while updated bytes actually come from another edit).
    let prop_a = reg
        .propose_edit_bytes(
            FormatKind::Pptx,
            &roadmap_bytes,
            path,
            &EditBatch::single(EditOperation::ReplaceText {
                anchor: Anchor::SlideShape {
                    slide_index: 0,
                    shape_id: "sp_2".into(),
                    paragraph_index: Some(0),
                },
                expected: None,
                new_text: "Title A".into(),
            }),
        )
        .unwrap();
    let prop_b = reg
        .propose_edit_bytes(
            FormatKind::Pptx,
            &roadmap_bytes,
            path,
            &EditBatch::single(EditOperation::ReplaceText {
                anchor: Anchor::SlideShape {
                    slide_index: 1,
                    shape_id: "sp_2".into(),
                    paragraph_index: Some(0),
                },
                expected: None,
                new_text: "Title B".into(),
            }),
        )
        .unwrap();
    let rt_tampered = reg
        .verify_round_trip(
            FormatKind::Pptx,
            &roadmap_bytes,
            prop_b.proposed_bytes().unwrap(),
            &prop_a,
        )
        .unwrap();
    assert!(!rt_tampered.passed);
    assert!(
        rt_tampered
            .checks
            .iter()
            .any(|c| c.name == "untouched_parts_byte_identical" && !c.passed)
    );
}
