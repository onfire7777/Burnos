//! Regressions found by reading and editing files from LibreOffice, python-docx,
//! openpyxl and ReportLab instead of this crate's own fixtures. Each edit here once
//! passed round-trip verification while damaging the document, or never returned.

use burnos::office::{
    EditProposal, ErrorCode, OfficeRegistry, OfficeResult, RoundTripReport,
    capability::FormatKind,
    edit::{ChangePreview, EditBatch, EditOperation, InsertPosition, PartAction, PartChange},
    model::{Anchor, BlockKind, CellCoord, CellValue, Document, DocumentContent, ReadOptions},
};
use std::{path::Path, sync::mpsc, thread, time::Duration};

// ---------------------------------------------------------------- package helpers

fn crc32(data: &[u8]) -> u32 {
    !data.iter().fold(!0u32, |crc, &b| {
        (0..8).fold(crc ^ u32::from(b), |c, _| {
            (c >> 1) ^ (0xedb8_8320 & (c & 1).wrapping_neg())
        })
    })
}

/// Minimal uncompressed ZIP.
fn zip(parts: &[(&str, &str)]) -> Vec<u8> {
    let (mut out, mut directory) = (Vec::new(), Vec::new());
    for (name, body) in parts {
        let offset = out.len() as u32;
        let mut common = Vec::new();
        for field in [20u16, 0x0800, 0, 0, 0x5996] {
            common.extend_from_slice(&field.to_le_bytes());
        }
        common.extend_from_slice(&crc32(body.as_bytes()).to_le_bytes());
        common.extend_from_slice(&(body.len() as u32).to_le_bytes());
        common.extend_from_slice(&(body.len() as u32).to_le_bytes());
        common.extend_from_slice(&(name.len() as u16).to_le_bytes());
        common.extend_from_slice(&0u16.to_le_bytes());

        out.extend_from_slice(b"PK\x03\x04");
        out.extend_from_slice(&common);
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(body.as_bytes());

        directory.extend_from_slice(b"PK\x01\x02\x14\x00");
        directory.extend_from_slice(&common);
        directory.extend_from_slice(&[0; 10]);
        directory.extend_from_slice(&offset.to_le_bytes());
        directory.extend_from_slice(name.as_bytes());
    }
    let start = out.len() as u32;
    out.extend_from_slice(&directory);
    out.extend_from_slice(b"PK\x05\x06\0\0\0\0");
    out.extend_from_slice(&(parts.len() as u16).to_le_bytes());
    out.extend_from_slice(&(parts.len() as u16).to_le_bytes());
    out.extend_from_slice(&(directory.len() as u32).to_le_bytes());
    out.extend_from_slice(&start.to_le_bytes());
    out.extend_from_slice(&[0, 0]);
    out
}

/// The stored (uncompressed) text of one package part.
fn part(package: &[u8], name: &str) -> String {
    let mut at = 0;
    while package[at..].starts_with(b"PK\x03\x04") {
        let u16_at = |i: usize| usize::from(u16::from_le_bytes([package[i], package[i + 1]]));
        let size = u32::from_le_bytes(package[at + 18..at + 22].try_into().unwrap()) as usize;
        let name_len = u16_at(at + 26);
        let body = at + 30 + name_len + u16_at(at + 28);
        if &package[at + 30..at + 30 + name_len] == name.as_bytes() {
            assert_eq!(
                u16_at(at + 8),
                0,
                "{name} is compressed; read it another way"
            );
            return String::from_utf8(package[body..body + size].to_vec()).unwrap();
        }
        at = body + size;
    }
    panic!("{name} not in package");
}

fn read(format: FormatKind, bytes: &[u8]) -> Document {
    OfficeRegistry::with_builtins()
        .read_bytes(format, bytes, None, &ReadOptions::default())
        .unwrap()
}

fn propose(format: FormatKind, bytes: &[u8], op: EditOperation) -> OfficeResult<EditProposal> {
    OfficeRegistry::with_builtins().propose_edit_bytes(
        format,
        bytes,
        Path::new("sample"),
        &EditBatch::single(op),
    )
}

fn verify(format: FormatKind, before: &[u8], proposal: &EditProposal) -> RoundTripReport {
    OfficeRegistry::with_builtins()
        .verify_round_trip(format, before, proposal.proposed_bytes().unwrap(), proposal)
        .unwrap()
}

/// Propose, require a passing round trip, and return the new package.
fn edit(format: FormatKind, bytes: &[u8], op: EditOperation) -> (Vec<u8>, EditProposal) {
    let proposal = propose(format, bytes, op).unwrap();
    let report = verify(format, bytes, &proposal);
    assert!(report.passed, "{:#?}", report.checks);
    (proposal.proposed_bytes().unwrap().to_vec(), proposal)
}

fn has_code(diagnostics: &[burnos::office::capability::Diagnostic], code: &str) -> bool {
    diagnostics.iter().any(|d| d.code == code)
}

// ---------------------------------------------------------------- PDF

/// One page whose font has a `/ToUnicode` map with the given header text.
fn pdf_with_cmap(cmap: &str) -> Vec<u8> {
    let content = "BT /F1 12 Tf 72 700 Td <0102> Tj ET";
    let objects = [
        "<</Type/Catalog/Pages 2 0 R>>".to_owned(),
        "<</Type/Pages/Kids[3 0 R]/Count 1>>".to_owned(),
        "<</Type/Page/Parent 2 0 R/MediaBox[0 0 612 792]/Contents 4 0 R/Resources<</Font<</F1 5 0 R>>>>>>".to_owned(),
        format!("<</Length {}>>\nstream\n{content}\nendstream", content.len()),
        "<</Type/Font/Subtype/TrueType/BaseFont/AAAAAA+Sample/ToUnicode 6 0 R>>".to_owned(),
        format!("<</Length {}>>\nstream\n{cmap}\nendstream", cmap.len()),
    ];
    let mut out = String::from("%PDF-1.7\n");
    let mut offsets = Vec::new();
    for (i, object) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.push_str(&format!("{} 0 obj\n{object}\nendobj\n", i + 1));
    }
    let xref = out.len();
    out.push_str("xref\n0 7\n0000000000 65535 f \n");
    for offset in offsets {
        out.push_str(&format!("{offset:010} 00000 n \n"));
    }
    out.push_str(&format!(
        "trailer\n<</Size 7/Root 1 0 R>>\nstartxref\n{xref}\n%%EOF\n"
    ));
    out.into_bytes()
}

/// Every PDF writer emits `/CIDSystemInfo << ... >>`. The closing `>>` made the
/// tokenizer loop forever while allocating.
#[test]
fn pdf_with_a_standard_unicode_map_is_read_instead_of_hanging() {
    let maps = [
        "/CIDInit/ProcSet findresource begin\n12 dict begin\nbegincmap\n/CIDSystemInfo<<\n/Registry (Adobe)\n/Ordering (UCS)\n/Supplement 0\n>> def\n1 begincodespacerange\n<00> <FF>\nendcodespacerange\n2 beginbfchar\n<01> <0048>\n<02> <0069>\nendbfchar\nendcmap",
        // Stray and unbalanced delimiters must also make progress.
        "> >> << 2 beginbfchar\n<01> <0048>\n<02> <0069>\nendbfchar > <",
    ];
    for map in maps {
        let bytes = pdf_with_cmap(map);
        let (send, receive) = mpsc::channel();
        thread::spawn(move || {
            // Nobody is listening any more if the test already timed out.
            let _ = send.send(read(FormatKind::Pdf, &bytes));
        });
        let document = receive
            .recv_timeout(Duration::from_secs(20))
            .expect("PDF reader did not finish");
        let DocumentContent::Pages { pages } = document.content else {
            panic!("expected pages");
        };
        assert_eq!(pages[0].text.trim(), "Hi");
    }
}

// ---------------------------------------------------------------- DOCX

fn docx(body: &str) -> Vec<u8> {
    let document = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><w:body>{body}<w:sectPr/></w:body></w:document>"#
    );
    zip(&[
        (
            "[Content_Types].xml",
            r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"/>"#,
        ),
        ("word/document.xml", &document),
    ])
}

fn block(index: usize) -> Anchor {
    Anchor::Block { index, id: None }
}

fn replace(anchor: Anchor, old: &str, new: &str) -> EditOperation {
    EditOperation::ReplaceSubstring {
        anchor,
        old_text: old.into(),
        new_text: new.into(),
    }
}

/// The document's debug text after an edit that must pass verification.
fn docx_after(body: &str, op: EditOperation) -> String {
    let before = docx(body);
    let (after, _) = edit(FormatKind::Docx, &before, op);
    format!("{:?}", read(FormatKind::Docx, &after).content)
}

const LINKED: &str = r#"<w:p><w:bookmarkStart w:id="1" w:name="here"/><w:r><w:t xml:space="preserve">See </w:t></w:r><w:hyperlink w:anchor="here"><w:r><w:rPr><w:b/></w:rPr><w:t>the spec</w:t></w:r></w:hyperlink><w:bookmarkEnd w:id="1"/><w:commentRangeStart w:id="0"/><w:r><w:t xml:space="preserve"> before noon</w:t></w:r><w:commentRangeEnd w:id="0"/><w:r><w:commentReference w:id="0"/></w:r></w:p>"#;

#[test]
fn docx_one_word_edit_keeps_formatting_links_bookmarks_and_comments() {
    let before = docx(LINKED);
    // `edit` also proves the verifier's structure check passes.
    let (after, proposal) = edit(FormatKind::Docx, &before, replace(block(0), "noon", "1 pm"));
    let report = verify(FormatKind::Docx, &before, &proposal);
    assert!(
        report
            .checks
            .iter()
            .any(|c| c.name == "inline_structure_preserved" && c.passed)
    );
    let DocumentContent::Flow { blocks, .. } = read(FormatKind::Docx, &after).content else {
        panic!("expected flow");
    };
    let runs: Vec<(&str, bool)> = blocks[0]
        .runs
        .iter()
        .map(|r| (r.text.as_str(), r.bold))
        .collect();
    // The bold link style used to spread over the whole paragraph.
    assert_eq!(
        runs,
        [("See ", false), ("the spec", true), (" before 1 pm", false)]
    );
}

#[test]
fn docx_replacement_across_runs_and_breaks_stays_in_place() {
    let after = docx_after(
        r#"<w:p><w:r><w:t>one</w:t><w:tab/><w:t>two</w:t></w:r><w:r><w:rPr><w:i/></w:rPr><w:t>three</w:t></w:r></w:p>"#,
        replace(block(0), "e\ttwoth", "E\nX\tY"),
    );
    assert!(after.contains(r#"text: "onE\nX\tYree""#), "{after}");

    let before = docx(LINKED);
    let (_, proposal) = edit(
        FormatKind::Docx,
        &before,
        replace(block(0), "spec before", "plan after"),
    );
    assert!(has_code(&proposal.diagnostics, "docx_runs_consolidated"));
}

const NESTED: &str = r#"<w:tbl><w:tr><w:tc><w:p><w:r><w:t>Outer</w:t></w:r></w:p><w:tbl><w:tr><w:tc><w:p><w:r><w:t>INNER</w:t></w:r></w:p></w:tc></w:tr></w:tbl><w:p/></w:tc></w:tr></w:tbl>"#;

#[test]
fn docx_cell_edit_keeps_a_nested_table_or_is_refused() {
    let before = docx(NESTED);
    let document = read(FormatKind::Docx, &before);
    assert!(document.truncated, "the inner text is not extracted");
    assert!(has_code(&document.diagnostics, "docx_text_not_extracted"));

    let cell = Anchor::TableCell {
        table_index: 0,
        row: 0,
        col: 0,
        block_index: None,
    };
    let (after, _) = edit(
        FormatKind::Docx,
        &before,
        replace(cell.clone(), "Outer", "Changed"),
    );
    // Still reported as unread, so the nested table is still there.
    assert!(has_code(
        &read(FormatKind::Docx, &after).diagnostics,
        "docx_text_not_extracted"
    ));

    let refused = propose(FormatKind::Docx, &before, replace(cell, "Outer", "a\nb")).unwrap_err();
    assert_eq!(refused.code, ErrorCode::FormatLimitation);
}

#[test]
fn docx_verifier_rejects_an_edit_that_drops_a_link() {
    let before = docx(LINKED);
    let after = docx("<w:p><w:r><w:t>See the spec before 1 pm</w:t></w:r></w:p>");
    let document = burnos::hash_bytes(part(&after, "word/document.xml").as_bytes());
    let proposal = EditProposal::build(
        FormatKind::Docx,
        "sample".into(),
        &before,
        after,
        1,
        vec![ChangePreview::from_text(
            block(0),
            "Replace substring in block:0",
            "noon",
            "1 pm",
        )],
        vec![PartChange {
            part_path: "word/document.xml".into(),
            action: PartAction::Modified,
            before_sha256: None,
            after_sha256: Some(document),
        }],
    );
    let report = verify(FormatKind::Docx, &before, &proposal);
    assert!(!report.passed);
    assert!(
        report
            .checks
            .iter()
            .any(|c| c.name == "inline_structure_preserved" && !c.passed)
    );
}

#[test]
fn docx_content_controls_are_read_and_only_safe_edits_are_allowed() {
    let control = |settings: &str| {
        docx(&format!(
            "<w:p><w:r><w:t>Intro</w:t></w:r></w:p><w:sdt><w:sdtPr>{settings}</w:sdtPr><w:sdtContent><w:p><w:r><w:t>Inside control</w:t></w:r></w:p></w:sdtContent></w:sdt>"
        ))
    };
    let open = control("");
    let document = read(FormatKind::Docx, &open);
    assert!(!document.truncated);
    assert!(format!("{:?}", document.content).contains("Inside control"));
    let (after, _) = edit(
        FormatKind::Docx,
        &open,
        replace(block(1), "Inside", "Within"),
    );
    assert!(format!("{:?}", read(FormatKind::Docx, &after).content).contains("Within control"));

    let structural = [
        EditOperation::DeleteBlock {
            anchor: block(1),
            expected: None,
        },
        EditOperation::InsertBlock {
            position: InsertPosition::After(block(1)),
            kind: BlockKind::Paragraph,
            text: "New".into(),
            style: None,
        },
    ];
    for op in structural {
        let refused = propose(FormatKind::Docx, &open, op).unwrap_err();
        assert_eq!(refused.code, ErrorCode::FormatLimitation);
    }
    for settings in [
        r#"<w:lock w:val="contentLocked"/>"#,
        r#"<w:dataBinding w:xpath="/a"/>"#,
    ] {
        let op = replace(block(1), "Inside", "Within");
        let refused = propose(FormatKind::Docx, &control(settings), op).unwrap_err();
        assert_eq!(refused.code, ErrorCode::FormatLimitation);
    }
}

#[test]
fn docx_deleting_a_block_with_a_bookmark_is_still_allowed() {
    let body = format!("{LINKED}<w:p><w:r><w:t>Next</w:t></w:r></w:p>");
    let after = docx_after(
        &body,
        EditOperation::DeleteBlock {
            anchor: block(0),
            expected: None,
        },
    );
    assert!(after.contains("Next") && !after.contains("the spec"));
}

// ---------------------------------------------------------------- XLSX

const SHEET_NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";

/// Sheet `Data` with a number, a date, two formulas and a merged range.
fn xlsx(calc_chain: &str, second_formula: &str) -> Vec<u8> {
    let workbook = format!(
        r#"<workbook xmlns="{SHEET_NS}" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Data" sheetId="7" r:id="rId1"/></sheets><definedNames/></workbook>"#
    );
    let sheet = format!(
        r#"<worksheet xmlns="{SHEET_NS}"><sheetData><row r="1"><c r="A1"><v>150.5</v></c><c r="B1" s="1"><v>46378</v></c><c r="C1"><f>A1*2</f><v>301</v></c>{second_formula}</row><row r="2"><c r="A2" t="inlineStr"><is><t>Merged</t></is></c></row></sheetData><mergeCells count="1"><mergeCell ref="A2:C2"/></mergeCells></worksheet>"#
    );
    let chain = format!(r#"<calcChain xmlns="{SHEET_NS}">{calc_chain}</calcChain>"#);
    let styles = format!(
        r#"<styleSheet xmlns="{SHEET_NS}"><cellXfs count="2"><xf numFmtId="0"/><xf numFmtId="14"/></cellXfs></styleSheet>"#
    );
    zip(&[
        ("xl/workbook.xml", &workbook),
        (
            "xl/_rels/workbook.xml.rels",
            r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#,
        ),
        ("xl/worksheets/sheet1.xml", &sheet),
        ("xl/styles.xml", &styles),
        ("xl/calcChain.xml", &chain),
    ])
}

fn two_formulas() -> Vec<u8> {
    xlsx(
        r#"<c r="C1" i="7"/><c r="D1"/>"#,
        "<c r=\"D1\"><f>A1*3</f><v>451.5</v></c>",
    )
}

fn at(a1: &str) -> Anchor {
    Anchor::SheetCell {
        sheet: "Data".into(),
        coord: CellCoord::parse_a1(a1).unwrap(),
    }
}

fn replace_text(a1: &str, new_text: &str) -> EditOperation {
    EditOperation::ReplaceText {
        anchor: at(a1),
        expected: None,
        new_text: new_text.into(),
    }
}

fn set_value(a1: &str, value: CellValue) -> EditOperation {
    EditOperation::SetCell {
        sheet: "Data".into(),
        coord: CellCoord::parse_a1(a1).unwrap(),
        value: Some(value),
        formula: None,
    }
}

fn value(bytes: &[u8], a1: &str) -> CellValue {
    let DocumentContent::Workbook { sheets, .. } = read(FormatKind::Xlsx, bytes).content else {
        panic!("expected workbook");
    };
    sheets[0].cells[&CellCoord::parse_a1(a1).unwrap()]
        .value
        .clone()
}

#[test]
fn xlsx_text_edits_keep_numbers_and_dates_typed() {
    let before = two_formulas();
    let date = |s: &str| CellValue::DateTime(s.into());
    let CellValue::DateTime(original) = value(&before, "B1") else {
        panic!("fixture date");
    };
    assert!(original.starts_with("2026-12-22"), "{original}");

    let (after, _) = edit(FormatKind::Xlsx, &before, replace_text("A1", "175"));
    assert_eq!(value(&after, "A1"), CellValue::Number(175.0));
    let (after, _) = edit(FormatKind::Xlsx, &before, replace(at("A1"), "150", "-2"));
    assert_eq!(value(&after, "A1"), CellValue::Number(-2.5));
    let (after, _) = edit(FormatKind::Xlsx, &before, replace_text("B1", "2028-02-29"));
    assert_eq!(value(&after, "B1"), date("2028-02-29"));

    // Anything else becomes text, and the reviewer is told.
    for (cell, text) in [
        ("A1", "about 175"),
        ("A1", "007"),
        ("A1", "1e999"),
        ("A1", "NaN"),
        ("B1", "2027-02-29"),
    ] {
        let (after, proposal) = edit(FormatKind::Xlsx, &before, replace_text(cell, text));
        assert_eq!(value(&after, cell), CellValue::Text(text.into()));
        assert!(has_code(&proposal.diagnostics, "xlsx_cell_type_changed"));
    }
}

#[test]
fn xlsx_text_edits_do_not_replace_formulas_or_hidden_merged_cells() {
    let before = two_formulas();
    for op in [
        replace_text("C1", "9"),
        replace(at("C1"), "301", "9"),
        set_value("B2", CellValue::Text("hidden".into())),
    ] {
        let refused = propose(FormatKind::Xlsx, &before, op).unwrap_err();
        assert_eq!(refused.code, ErrorCode::InvalidOperation);
    }
}

#[test]
fn xlsx_edit_requests_recalculation_and_warns_about_old_results() {
    let before = two_formulas();
    assert!(!has_code(
        &read(FormatKind::Xlsx, &before).diagnostics,
        "xlsx_cached_values_may_be_stale"
    ));
    let (after, proposal) = edit(
        FormatKind::Xlsx,
        &before,
        set_value("A1", CellValue::Number(10.0)),
    );
    let modified: Vec<&str> = proposal
        .part_changes
        .iter()
        .filter(|p| p.action == PartAction::Modified)
        .map(|p| p.part_path.as_str())
        .collect();
    assert_eq!(modified, ["xl/workbook.xml", "xl/worksheets/sheet1.xml"]);
    // The stored result is still the old one, so the reader has to say so.
    assert_eq!(value(&after, "C1"), CellValue::Number(301.0));
    assert!(has_code(
        &read(FormatKind::Xlsx, &after).diagnostics,
        "xlsx_cached_values_may_be_stale"
    ));
    // A second edit finds the request already there and leaves workbook.xml alone.
    let (_, again) = edit(
        FormatKind::Xlsx,
        &after,
        set_value("A1", CellValue::Number(11.0)),
    );
    assert_eq!(
        again
            .part_changes
            .iter()
            .filter(|p| p.action == PartAction::Modified)
            .count(),
        1
    );
}

#[test]
fn xlsx_replacing_a_formula_removes_its_calculation_chain_entry() {
    let (after, proposal) = edit(
        FormatKind::Xlsx,
        &two_formulas(),
        set_value("C1", CellValue::Number(5.0)),
    );
    assert_eq!(value(&after, "C1"), CellValue::Number(5.0));
    assert!(
        proposal
            .part_changes
            .iter()
            .any(|p| p.part_path == "xl/calcChain.xml" && p.action == PartAction::Modified)
    );
    // D1 relied on C1's sheet id. Replacing D1 now must still find its entry, which is
    // then the last one, so the edit is refused instead of leaving an empty chain.
    let refused = propose(
        FormatKind::Xlsx,
        &after,
        set_value("D1", CellValue::Number(6.0)),
    )
    .unwrap_err();
    assert_eq!(refused.code, ErrorCode::InvalidOperation);
}

// ---------------------------------------------------------------- QA defect regressions

#[test]
fn pdf_cmap_bfrange_amplification_is_bounded() {
    use std::fmt::Write;

    // 1. Distinct-key amplification: 64 ranges x 65,536 entries (~4.19M entries if uncapped).
    let mut distinct = String::from(
        "begincmap\n1 begincodespacerange\n<000000> <3FFFFF>\nendcodespacerange\n64 beginbfrange\n",
    );
    for idx in 0u8..64 {
        let _ = writeln!(distinct, "<{idx:02X}0000> <{idx:02X}FFFF> <0041>");
    }
    distinct.push_str("endbfrange\nendcmap");

    // 2. Duplicate-key amplification: 64 identical 65,536-entry ranges.
    let mut duplicate = String::from(
        "begincmap\n1 begincodespacerange\n<000000> <00FFFF>\nendcodespacerange\n64 beginbfrange\n",
    );
    for _ in 0..64 {
        duplicate.push_str("<000000> <00FFFF> <0041>\n");
    }
    duplicate.push_str("endbfrange\nendcmap");

    for cmap in [distinct, duplicate] {
        let bytes = pdf_with_cmap(&cmap);
        assert!(bytes.len() < 3_000, "crafted PDF should remain tiny");
        let (send, receive) = mpsc::channel();
        thread::spawn(move || {
            let _ = send.send(read(FormatKind::Pdf, &bytes));
        });
        let doc = receive
            .recv_timeout(Duration::from_secs(5))
            .expect("CMap parsing exceeded 5s bound");
        assert!(
            has_code(&doc.diagnostics, "pdf_complex_glyph_encoding"),
            "expected truncation diagnostic, got: {:#?}",
            doc.diagnostics
        );
    }
}

#[test]
fn pdf_multiline_and_sequential_annotations_round_trip() {
    let base = pdf_with_cmap(
        "begincmap\n1 begincodespacerange\n<00> <FF>\nendcodespacerange\n2 beginbfchar\n<01> <0048>\n<02> <0069>\nendbfchar\nendcmap",
    );
    let batch = EditBatch::new(vec![
        EditOperation::AddPageAnnotation {
            page_number: 1,
            text: "Line 1\nLine 2\nLine 3".into(),
            author: Some("QA".into()),
        },
        EditOperation::AddPageAnnotation {
            page_number: 1,
            text: "Second note\nWith café — 日本語".into(),
            author: None,
        },
    ]);
    let registry = OfficeRegistry::with_builtins();
    let proposal = registry
        .propose_edit_bytes(FormatKind::Pdf, &base, Path::new("sample.pdf"), &batch)
        .unwrap();
    let updated = proposal.proposed_bytes().unwrap();
    let report = registry
        .verify_round_trip(FormatKind::Pdf, &base, updated, &proposal)
        .unwrap();
    assert!(report.passed, "{:#?}", report.checks);
    assert!(
        report
            .checks
            .iter()
            .any(|c| c.name == "changes_verified" && c.passed),
        "{:#?}",
        report.checks
    );

    let after = read(FormatKind::Pdf, updated);
    let DocumentContent::Pages { pages } = after.content else {
        panic!("expected pages");
    };
    let annots: Vec<&str> = pages[0]
        .blocks
        .iter()
        .filter(|b| b.style.as_deref() == Some("pdf_annotation"))
        .map(|b| b.text.as_str())
        .collect();
    assert!(
        annots.contains(&"[Note by QA] Line 1\nLine 2\nLine 3"),
        "{annots:?}"
    );
    assert!(
        annots.contains(&"[Note] Second note\nWith café — 日本語"),
        "{annots:?}"
    );
}

#[test]
fn docx_verifier_duplicate_delete_proposal_does_not_panic() {
    let body = concat!(
        r#"<w:p><w:hyperlink r:id="rId1"><w:r><w:t>Link</w:t></w:r></w:hyperlink></w:p>"#,
        r#"<w:p><w:r><w:t>Keep me</w:t></w:r></w:p>"#,
    );
    let orig = docx(body);
    let updated = docx(r#"<w:p><w:r><w:t>Keep me</w:t></w:r></w:p>"#);
    let dup = ChangePreview::from_text(block(0), "Delete DOCX block block:0", "Link", "");
    let crafted = EditProposal::build(
        FormatKind::Docx,
        Path::new("sample.docx").to_path_buf(),
        &orig,
        updated.clone(),
        2,
        vec![dup.clone(), dup],
        vec![
            PartChange {
                part_path: "[Content_Types].xml".into(),
                action: PartAction::Preserved,
                before_sha256: None,
                after_sha256: None,
            },
            PartChange {
                part_path: "word/document.xml".into(),
                action: PartAction::Modified,
                before_sha256: None,
                after_sha256: None,
            },
        ],
    );
    let report = OfficeRegistry::with_builtins()
        .verify_round_trip(FormatKind::Docx, &orig, &updated, &crafted)
        .unwrap();
    assert!(
        !report.passed,
        "duplicate delete proposal must fail verification"
    );
    assert!(
        report
            .checks
            .iter()
            .any(|c| c.name == "inline_structure_preserved" && !c.passed),
        "{:#?}",
        report.checks
    );
}

#[test]
fn docx_replace_substring_crlf_noop_is_clean() {
    let body = concat!(
        r#"<w:p><w:r><w:t>First</w:t><w:br/><w:t>Second</w:t></w:r></w:p>"#,
        r#"<w:tbl><w:tr><w:tc><w:p><w:r><w:t>CellA</w:t><w:br/><w:t>CellB</w:t></w:r></w:p></w:tc></w:tr></w:tbl>"#,
    );
    let before = docx(body);

    for anchor in [
        block(0),
        Anchor::TableCell {
            table_index: 0,
            row: 0,
            col: 0,
            block_index: Some(1),
        },
    ] {
        let proposal = propose(FormatKind::Docx, &before, replace(anchor, "\n", "\r\n")).unwrap();
        assert!(
            proposal.is_no_op(),
            "CRLF-equivalent replacement must be a no-op"
        );
        assert_eq!(proposal.operations_applied, 0);
        assert_eq!(proposal.proposed_bytes().unwrap(), before.as_slice());
        let report = verify(FormatKind::Docx, &before, &proposal);
        assert!(report.passed, "{:#?}", report.checks);
    }
}

#[test]
fn docx_delete_and_insert_at_different_indices_in_same_batch() {
    let body = concat!(
        r#"<w:p><w:r><w:t>Zero</w:t></w:r></w:p>"#,
        r#"<w:p><w:r><w:t>One</w:t></w:r></w:p>"#,
        r#"<w:p><w:r><w:t>Two</w:t></w:r></w:p>"#,
    );
    let before = docx(body);
    let batch = EditBatch::new(vec![
        EditOperation::DeleteBlock {
            anchor: block(0),
            expected: Some("Zero".into()),
        },
        EditOperation::InsertBlock {
            position: InsertPosition::After(block(2)),
            kind: BlockKind::Paragraph,
            text: "Three".into(),
            style: None,
        },
    ]);
    let registry = OfficeRegistry::with_builtins();
    let proposal = registry
        .propose_edit_bytes(FormatKind::Docx, &before, Path::new("sample.docx"), &batch)
        .unwrap();
    let updated = proposal.proposed_bytes().unwrap();
    let report = registry
        .verify_round_trip(FormatKind::Docx, &before, updated, &proposal)
        .unwrap();
    assert!(report.passed, "{:#?}", report.checks);
    assert!(
        report
            .checks
            .iter()
            .any(|c| c.name == "untouched_xml_slices_preserved" && c.passed),
        "{:#?}",
        report.checks
    );

    let DocumentContent::Flow { blocks, .. } = read(FormatKind::Docx, updated).content else {
        panic!("expected Flow");
    };
    let texts: Vec<&str> = blocks.iter().map(|b| b.text.as_str()).collect();
    assert_eq!(texts, ["One", "Two", "Three"]);
}

#[test]
fn markdown_delete_and_insert_at_different_indices_in_same_batch() {
    let before = b"Zero\n\nOne\n\nTwo\n";
    let batch = EditBatch::new(vec![
        EditOperation::DeleteBlock {
            anchor: block(0),
            expected: Some("Zero".into()),
        },
        EditOperation::InsertBlock {
            position: InsertPosition::After(block(2)),
            kind: BlockKind::Paragraph,
            text: "Three".into(),
            style: None,
        },
    ]);
    let registry = OfficeRegistry::with_builtins();
    let proposal = registry
        .propose_edit_bytes(FormatKind::Markdown, before, Path::new("sample.md"), &batch)
        .unwrap();
    let updated = proposal.proposed_bytes().unwrap();
    let report = registry
        .verify_round_trip(FormatKind::Markdown, before, updated, &proposal)
        .unwrap();
    assert!(report.passed, "{:#?}", report.checks);
    assert_eq!(report.untouched_parts_checked, 2);
    assert_eq!(report.untouched_parts_preserved, 2);
    assert!(
        report
            .checks
            .iter()
            .any(|c| c.name == "untouched_blocks_preserved" && c.passed),
        "{:#?}",
        report.checks
    );

    let DocumentContent::Flow { blocks, .. } = read(FormatKind::Markdown, updated).content else {
        panic!("expected Flow");
    };
    let texts: Vec<&str> = blocks.iter().map(|b| b.text.as_str()).collect();
    assert_eq!(texts, ["One", "Two", "Three"]);

    // CRLF-equivalent substring no-op in Markdown is also clean.
    let multiline = b"Alpha\nBeta\n";
    let noop = propose(
        FormatKind::Markdown,
        multiline,
        replace(block(0), "\n", "\r\n"),
    )
    .unwrap();
    assert!(noop.is_no_op());
    assert_eq!(noop.proposed_bytes().unwrap(), multiline);
}
