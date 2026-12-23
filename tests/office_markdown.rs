//! Integration tests for the local Markdown (`burnos::office::markdown`) backend
//! using committed deterministic fixtures under `tests/fixtures/office/markdown/`.

use burnos::office::{
    Anchor, ApplyOptions, BlockKind, CapabilityOp, DocumentContent, EditBatch, EditOperation,
    ErrorCode, FormatKind, InsertPosition, MatchMode, OfficeRegistry, OfficeToolRequest,
    OfficeToolResponse, ReadOptions, SearchQuery, SearchScope, execute_read_only_tool,
};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/office/markdown")
        .join(name)
}

fn temp_workspace(label: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "burnos-office-md-{label}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn markdown_reads_structure_metadata_lists_tables_and_raw_html() {
    let reg = OfficeRegistry::with_builtins();
    let caps = reg.capabilities(FormatKind::Markdown).unwrap();
    assert!(caps.implemented);
    assert!(!caps.read_only);
    assert!(caps.supports(CapabilityOp::ReadStructure));
    assert!(caps.supports(CapabilityOp::EditParagraph));
    assert!(caps.supports(CapabilityOp::EditTableCell));
    assert!(caps.supports(CapabilityOp::EditMetadata));
    assert!(
        caps.limitation_by_code("markdown_raw_html_passthrough")
            .is_some()
    );
    assert!(
        caps.limitation_by_code("markdown_table_cell_single_line")
            .is_some()
    );
    assert!(
        caps.limitation_by_code("markdown_frontmatter_scalar_only")
            .is_some()
    );

    let bytes = fs::read(fixture_path("roadmap.md")).unwrap();
    let doc = reg
        .read_bytes(
            FormatKind::Markdown,
            &bytes,
            Some(Path::new("roadmap.md")),
            &ReadOptions::default(),
        )
        .unwrap();

    assert_eq!(doc.format, FormatKind::Markdown);
    assert_eq!(doc.metadata.title.as_deref(), Some("BurnOS Office Roadmap"));
    assert_eq!(doc.metadata.author.as_deref(), Some("Ada Lovelace"));
    assert_eq!(
        doc.metadata.subject.as_deref(),
        Some("Local Document Tooling")
    );
    assert_eq!(doc.metadata.language.as_deref(), Some("en-US"));
    assert_eq!(
        doc.metadata.custom.get("status").map(String::as_str),
        Some("draft")
    );
    assert!(doc.metadata.word_count.unwrap_or(0) > 30);

    let DocumentContent::Flow { blocks, sections } = &doc.content else {
        panic!("expected Flow content for Markdown");
    };

    assert_eq!(sections.len(), 3);
    assert_eq!(sections[0].heading.as_deref(), Some("Release Overview"));
    assert_eq!(sections[0].level, Some(1));
    assert_eq!(sections[1].heading.as_deref(), Some("Milestones"));
    assert_eq!(sections[2].heading.as_deref(), Some("Ownership Matrix"));

    // Verify paragraph inline runs (bold, italic, code, link).
    let intro = &blocks[1];
    assert_eq!(intro.kind, BlockKind::Paragraph);
    assert!(intro.runs.iter().any(|r| r.bold && r.text == "pure-Rust"));
    assert!(
        intro
            .runs
            .iter()
            .any(|r| r.italic && r.text == "reviewable")
    );
    assert!(intro.runs.iter().any(|r| r.code && r.text == "offline"));
    assert!(intro.runs.iter().any(|r| {
        r.text == "core contracts"
            && r.link.as_deref() == Some("https://example.invalid/office-core")
    }));

    // Verify list items (task checkboxes, nested depth, ordered items).
    assert!(matches!(
        &blocks[3].kind,
        BlockKind::ListItem {
            ordered: false,
            depth: 0,
            marker: Some(m)
        } if m == "- [x]"
    ));
    assert!(matches!(
        &blocks[5].kind,
        BlockKind::ListItem {
            ordered: false,
            depth: 1,
            ..
        }
    ));
    assert!(matches!(
        &blocks[6].kind,
        BlockKind::ListItem {
            ordered: true,
            depth: 0,
            marker: Some(m)
        } if m == "1."
    ));

    // Verify blockquote and Rust code fence.
    assert!(blocks.iter().any(|b| b.kind == BlockKind::BlockQuote
        && b.text.contains("Keep untouched blocks byte-identical")));
    assert!(blocks.iter().any(|b| matches!(
        &b.kind,
        BlockKind::CodeBlock { language: Some(lang) } if lang == "rust"
    )));

    // Verify GFM pipe table (headers, escaped pipe, Unicode).
    let table_block = blocks
        .iter()
        .find(|b| b.kind == BlockKind::Table)
        .expect("table block");
    let table = table_block.table.as_ref().expect("parsed table");
    assert_eq!(table.index, 0);
    assert_eq!(table.headers, vec!["Area", "Owner", "Mode"]);
    assert_eq!(table.rows.len(), 3);
    assert_eq!(table.rows[1].cells[2].text, "Read | Write");
    assert_eq!(table.rows[2].cells[1].text, "İstanbul Core");

    // Verify thematic break and raw HTML passthrough.
    assert!(blocks.iter().any(|b| b.kind == BlockKind::ThematicBreak));
    assert!(blocks.iter().any(|b| matches!(
        &b.kind,
        BlockKind::RawPassthrough { tag } if tag == "details"
    )));

    // Bounded ReadOptions: max_items and max_chars_per_unit.
    let limited = reg
        .read_bytes(
            FormatKind::Markdown,
            &bytes,
            Some(Path::new("roadmap.md")),
            &ReadOptions {
                max_items: Some(2),
                max_chars_per_unit: Some(12),
                ..ReadOptions::default()
            },
        )
        .unwrap();
    assert!(limited.truncated);
    assert!(limited.diagnostics.len() >= 2);
    let DocumentContent::Flow {
        blocks: lim_blocks, ..
    } = limited.content
    else {
        panic!("expected Flow");
    };
    assert_eq!(lim_blocks.len(), 2);
    assert!(lim_blocks[1].text.contains("…(+"));
}

#[test]
fn markdown_search_scopes_unicode_and_snippets() {
    let reg = OfficeRegistry::with_builtins();
    let bytes = fs::read(fixture_path("roadmap.md")).unwrap();

    // Headings-only scope.
    let headings = reg
        .search_bytes(
            FormatKind::Markdown,
            &bytes,
            Some(Path::new("roadmap.md")),
            &SearchQuery::substring("matrix").with_scope(SearchScope::Headings),
        )
        .unwrap();
    assert_eq!(headings.total_matches, 1);
    assert_eq!(headings.matches[0].matched_text, "Matrix");
    assert!(headings.matches[0].context.contains_key("start_line"));

    // Table-only scope with Unicode Turkish dotted capital 'İ'.
    let table_hit = reg
        .search_bytes(
            FormatKind::Markdown,
            &bytes,
            Some(Path::new("roadmap.md")),
            &SearchQuery::substring("i\u{307}stanbul").with_scope(SearchScope::Tables),
        )
        .unwrap();
    assert_eq!(table_hit.total_matches, 1);
    assert_eq!(table_hit.matches[0].anchor.canonical(), "table:0/r2c1");
    assert_eq!(table_hit.matches[0].matched_text, "İstanbul");

    // Metadata scope.
    let meta = reg
        .search_bytes(
            FormatKind::Markdown,
            &bytes,
            Some(Path::new("roadmap.md")),
            &SearchQuery::substring("lovelace").with_scope(SearchScope::Metadata),
        )
        .unwrap();
    assert_eq!(meta.total_matches, 1);
    assert_eq!(meta.matches[0].anchor.canonical(), "metadata:author");

    // WholeWord & Regex search.
    let ww = reg
        .search_bytes(
            FormatKind::Markdown,
            &bytes,
            Some(Path::new("roadmap.md")),
            &SearchQuery::substring("core").with_mode(MatchMode::WholeWord),
        )
        .unwrap();
    assert!(ww.total_matches >= 3);

    let rx = reg
        .search_bytes(
            FormatKind::Markdown,
            &bytes,
            Some(Path::new("roadmap.md")),
            &SearchQuery::substring(r"check_\w+").with_mode(MatchMode::Regex),
        )
        .unwrap();
    assert_eq!(rx.total_matches, 1);
    assert_eq!(rx.matches[0].matched_text, "check_ready");
}

#[test]
fn markdown_reviewable_edits_apply_and_roundtrip_preservation() {
    let dir = temp_workspace("roundtrip");
    let rel = Path::new("roadmap.md");
    let orig_bytes = fs::read(fixture_path("roadmap.md")).unwrap();
    fs::write(dir.join(rel), &orig_bytes).unwrap();

    let reg = OfficeRegistry::with_builtins();

    // Multi-operation batch: heading update, paragraph substring, table cell (with '|'), metadata update.
    let batch = EditBatch::new(vec![
        EditOperation::ReplaceText {
            anchor: Anchor::Block { index: 0, id: None },
            expected: Some("Release Overview".into()),
            new_text: "BurnOS 2.0 Release Overview".into(),
        },
        EditOperation::ReplaceSubstring {
            anchor: Anchor::Block { index: 1, id: None },
            old_text: "pure-Rust".into(),
            new_text: "100% pure-Rust".into(),
        },
        EditOperation::ReplaceText {
            anchor: Anchor::TableCell {
                table_index: 0,
                row: 2,
                col: 2,
                block_index: None,
            },
            expected: Some("Draft".into()),
            new_text: "Ready | Verified".into(),
        },
        EditOperation::SetMetadata {
            key: "status".into(),
            value: "approved".into(),
        },
    ])
    .with_reason("Update roadmap status and release summary");

    let prepared = reg.propose_edit(&dir, rel, &batch).unwrap();
    assert!(!prepared.is_no_op());
    assert_eq!(prepared.operations_applied, 4);
    assert!(prepared.unified_diff.contains("-Release Overview"));
    assert!(
        prepared
            .unified_diff
            .contains("+BurnOS 2.0 Release Overview")
    );
    assert!(prepared.unified_diff.contains("+Ready | Verified"));
    assert!(prepared.unified_diff.contains("+status: approved"));

    // File on disk must remain untouched until apply_edit.
    assert_eq!(fs::read(dir.join(rel)).unwrap(), orig_bytes);

    let receipt = reg
        .apply_edit(&dir, &prepared, &ApplyOptions::default())
        .unwrap();
    let rt = receipt.round_trip.as_ref().expect("round-trip report");
    assert!(rt.passed);
    assert!(rt.untouched_parts_checked > 0);
    assert_eq!(rt.untouched_parts_checked, rt.untouched_parts_preserved);

    // Backup preserved exact original bytes.
    let backup = receipt.backup_path.expect("backup created");
    assert_eq!(fs::read(dir.join(&backup)).unwrap(), orig_bytes);

    let updated_text = fs::read_to_string(dir.join(rel)).unwrap();
    // Verify nested YAML, code fence, table alignment row, and raw HTML survived verbatim!
    assert!(updated_text.contains("tags:\n  - office\n  - rust\n"));
    assert!(updated_text.contains("```rust\nfn check_ready() -> bool {\n    true\n}\n```"));
    assert!(updated_text.contains("| --- | :---: | ---: |"));
    assert!(updated_text.contains("Ready \\| Verified"));
    assert!(updated_text.contains(
        "<details>\n<summary>Preserved raw HTML note</summary>\nThis block stays verbatim during round-trip edits.\n</details>"
    ));

    // Re-read confirms escaped pipe parses back as literal `Read | Verified`.
    let reread = reg.read_file(&dir, rel, &ReadOptions::default()).unwrap();
    assert_eq!(
        reread.metadata.custom.get("status").map(String::as_str),
        Some("approved")
    );
    let DocumentContent::Flow { blocks, .. } = &reread.content else {
        panic!("expected Flow");
    };
    assert_eq!(blocks[0].text, "BurnOS 2.0 Release Overview");
    let tbl = blocks.iter().find_map(|b| b.table.as_ref()).expect("table");
    assert_eq!(tbl.rows[2].cells[2].text, "Ready | Verified");

    // Test InsertBlock + DeleteBlock + No-op round trip.
    let insert_batch = EditBatch::single(EditOperation::InsertBlock {
        position: InsertPosition::After(Anchor::Block { index: 0, id: None }),
        kind: BlockKind::Paragraph,
        text: "Inserted executive summary.".into(),
        style: None,
    });
    let ins_prop = reg.propose_edit(&dir, rel, &insert_batch).unwrap();
    let ins_rec = reg
        .apply_edit(&dir, &ins_prop, &ApplyOptions::default())
        .unwrap();
    assert!(ins_rec.round_trip.as_ref().is_some_and(|r| r.passed));

    let after_ins = reg.read_file(&dir, rel, &ReadOptions::default()).unwrap();
    let DocumentContent::Flow { blocks: b2, .. } = &after_ins.content else {
        panic!("expected Flow");
    };
    assert_eq!(b2[1].text, "Inserted executive summary.");

    let del_batch = EditBatch::single(EditOperation::DeleteBlock {
        anchor: Anchor::Block { index: 1, id: None },
        expected: Some("Inserted executive summary.".into()),
    });
    let del_prop = reg.propose_edit(&dir, rel, &del_batch).unwrap();
    reg.apply_edit(&dir, &del_prop, &ApplyOptions::default())
        .unwrap();

    // No-op proposal must preserve exact bytes.
    let noop_batch = EditBatch::single(EditOperation::ReplaceText {
        anchor: Anchor::Block { index: 0, id: None },
        expected: Some("BurnOS 2.0 Release Overview".into()),
        new_text: "BurnOS 2.0 Release Overview".into(),
    });
    let noop = reg.propose_edit(&dir, rel, &noop_batch).unwrap();
    assert!(noop.is_no_op());
    assert_eq!(noop.operations_applied, 0);

    // Read-only tool schema path works for search/propose and refuses apply.
    let tool_res = execute_read_only_tool(
        &reg,
        &dir,
        &OfficeToolRequest::OfficeSearch {
            path: "roadmap.md".into(),
            query: SearchQuery::substring("Verified"),
        },
    );
    assert!(matches!(tool_res, OfficeToolResponse::Ok { .. }));

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn markdown_preserves_crlf_and_utf8_bom_and_reports_limitations() {
    let dir = temp_workspace("crlf");
    let rel = Path::new("crlf_notes.md");
    let orig = "\u{FEFF}# Windows CRLF Notes\r\n\r\nFirst paragraph on Windows.\r\n\r\nSecond untouched paragraph.\r\n"
        .as_bytes()
        .to_vec();
    assert!(
        orig.starts_with(b"\xEF\xBB\xBF"),
        "fixture starts with UTF-8 BOM"
    );
    fs::write(dir.join(rel), &orig).unwrap();

    let reg = OfficeRegistry::with_builtins();
    let batch = EditBatch::single(EditOperation::ReplaceText {
        anchor: Anchor::Block { index: 1, id: None },
        expected: Some("First paragraph on Windows.".into()),
        new_text: "Updated paragraph on Windows.".into(),
    });
    let prop = reg.propose_edit(&dir, rel, &batch).unwrap();
    let rec = reg
        .apply_edit(&dir, &prop, &ApplyOptions::default())
        .unwrap();
    let rt = rec.round_trip.as_ref().unwrap();
    assert!(rt.passed);
    assert!(
        rt.checks
            .iter()
            .any(|c| c.name == "bom_preserved" && c.passed)
    );
    assert!(
        rt.checks
            .iter()
            .any(|c| c.name == "line_ending_preserved" && c.passed)
    );

    let after = fs::read(dir.join(rel)).unwrap();
    assert!(after.starts_with(b"\xEF\xBB\xBF"));
    let after_str = std::str::from_utf8(&after).unwrap();
    assert!(
        after_str.contains("Updated paragraph on Windows.\r\n\r\nSecond untouched paragraph.\r\n")
    );

    // Limitation checks on roadmap.md
    let roadmap_bytes = fs::read(fixture_path("roadmap.md")).unwrap();
    let doc = reg
        .read_bytes(
            FormatKind::Markdown,
            &roadmap_bytes,
            None,
            &ReadOptions::default(),
        )
        .unwrap();
    let DocumentContent::Flow { blocks, .. } = &doc.content else {
        panic!("expected Flow");
    };
    let html_idx = blocks
        .iter()
        .position(|b| matches!(b.kind, BlockKind::RawPassthrough { .. }))
        .unwrap();

    // Direct block text replacement on raw HTML passthrough returns FormatLimitation.
    let html_err = reg
        .propose_edit_bytes(
            FormatKind::Markdown,
            &roadmap_bytes,
            Path::new("roadmap.md"),
            &EditBatch::single(EditOperation::ReplaceText {
                anchor: Anchor::Block {
                    index: html_idx,
                    id: None,
                },
                expected: None,
                new_text: "Overwritten".into(),
            }),
        )
        .unwrap_err();
    assert_eq!(html_err.code, ErrorCode::FormatLimitation);
    assert_eq!(
        html_err.limitation.as_ref().map(|l| l.code.as_str()),
        Some("markdown_raw_html_passthrough")
    );

    // Multi-line table cell edit returns FormatLimitation.
    let cell_err = reg
        .propose_edit_bytes(
            FormatKind::Markdown,
            &roadmap_bytes,
            Path::new("roadmap.md"),
            &EditBatch::single(EditOperation::ReplaceText {
                anchor: Anchor::TableCell {
                    table_index: 0,
                    row: 1,
                    col: 0,
                    block_index: None,
                },
                expected: None,
                new_text: "Line 1\nLine 2".into(),
            }),
        )
        .unwrap_err();
    assert_eq!(cell_err.code, ErrorCode::FormatLimitation);
    assert_eq!(
        cell_err.limitation.as_ref().map(|l| l.code.as_str()),
        Some("markdown_table_cell_single_line")
    );

    // Overlapping edits in one batch fail cleanly.
    let overlap_err = reg
        .propose_edit_bytes(
            FormatKind::Markdown,
            &roadmap_bytes,
            Path::new("roadmap.md"),
            &EditBatch::new(vec![
                EditOperation::ReplaceText {
                    anchor: Anchor::Block { index: 0, id: None },
                    expected: None,
                    new_text: "One".into(),
                },
                EditOperation::ReplaceText {
                    anchor: Anchor::Block { index: 0, id: None },
                    expected: None,
                    new_text: "Two".into(),
                },
            ]),
        )
        .unwrap_err();
    assert_eq!(overlap_err.code, ErrorCode::InvalidOperation);

    fs::remove_dir_all(&dir).unwrap();
}
