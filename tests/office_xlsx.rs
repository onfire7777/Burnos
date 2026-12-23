//! Deterministic end-to-end integration tests for the pure-Rust XLSX backend.
//!
//! Exercises reading, bounded range extraction, cross-sheet & formula search,
//! reviewable diff/preview generation, atomic apply, byte-identical round-trip
//! preservation of untouched worksheets/shared strings/styles/metadata/charts/
//! pivot tables/conditional formatting, and explicit limitation/safety errors.

use burnos::office::{
    Anchor, ApplyOptions, CapabilityOp, CellCoord, CellValue, DocumentContent, EditBatch,
    EditOperation, ErrorCode, FormatKind, LimitationSeverity, MatchMode, OfficeRegistry,
    OfficeToolRequest, OfficeToolResponse, PartAction, ReadOptions, SearchQuery, SearchScope,
    SupportLevel, TextUnitKind, execute_read_only_tool,
};
use std::{
    collections::BTreeMap,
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
        "office-xlsx-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn fixture_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/office/xlsx/budget")
}

/// Ordered list of deterministic XML fixture parts under `tests/fixtures/office/xlsx/budget/`.
const BUDGET_PARTS: &[&str] = &[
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

fn load_budget_parts() -> Vec<(String, Vec<u8>)> {
    let root = fixture_root();
    BUDGET_PARTS
        .iter()
        .map(|rel| {
            let bytes = fs::read(root.join(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"));
            ((*rel).to_owned(), bytes)
        })
        .collect()
}

/// Minimal deterministic pure-Rust ZIP packager for synthetic test fixtures
/// supporting both STORE (method 0) and RFC 1951 DEFLATE (method 8, stored or
/// fixed-Huffman blocks).
fn build_zip(parts: &[(&str, &[u8])], compress: bool) -> Vec<u8> {
    build_zip_with_flags(
        &parts
            .iter()
            .map(|&(name, data)| {
                let method = if compress { 8 } else { 0 };
                (name, data, method, 0x0800u16)
            })
            .collect::<Vec<_>>(),
    )
}

fn build_zip_with_flags(parts: &[(&str, &[u8], u16, u16)]) -> Vec<u8> {
    struct Rec {
        name: Vec<u8>,
        method: u16,
        flags: u16,
        crc: u32,
        comp_len: u32,
        uncomp_len: u32,
        offset: u32,
    }
    let mut out = Vec::new();
    let mut recs = Vec::with_capacity(parts.len());

    for &(name, data, method, flags) in parts {
        let crc = crc32(data);
        let payload = if method == 8 {
            deflate_fixed(data)
        } else {
            data.to_vec()
        };
        let offset = out.len() as u32;
        let name_bytes = name.as_bytes();
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&(if method == 8 { 20u16 } else { 10u16 }).to_le_bytes());
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0x5996u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(&payload);
        recs.push(Rec {
            name: name_bytes.to_vec(),
            method,
            flags,
            crc,
            comp_len: payload.len() as u32,
            uncomp_len: data.len() as u32,
            offset,
        });
    }

    let cd_offset = out.len() as u32;
    for r in &recs {
        out.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&(if r.method == 8 { 20u16 } else { 10u16 }).to_le_bytes());
        out.extend_from_slice(&r.flags.to_le_bytes());
        out.extend_from_slice(&r.method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0x5996u16.to_le_bytes());
        out.extend_from_slice(&r.crc.to_le_bytes());
        out.extend_from_slice(&r.comp_len.to_le_bytes());
        out.extend_from_slice(&r.uncomp_len.to_le_bytes());
        out.extend_from_slice(&(r.name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&r.offset.to_le_bytes());
        out.extend_from_slice(&r.name);
    }
    let cd_size = (out.len() as u32) - cd_offset;
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(recs.len() as u16).to_le_bytes());
    out.extend_from_slice(&(recs.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

/// Simple spec-compliant RFC 1951 fixed-Huffman literal encoder for test ZIPs.
fn deflate_fixed(data: &[u8]) -> Vec<u8> {
    struct W {
        out: Vec<u8>,
        buf: u64,
        count: u32,
    }
    impl W {
        fn push_lsb(&mut self, val: u32, bits: u32) {
            self.buf |= u64::from(val) << self.count;
            self.count += bits;
            while self.count >= 8 {
                self.out.push((self.buf & 0xFF) as u8);
                self.buf >>= 8;
                self.count -= 8;
            }
        }
        fn push_msb(&mut self, val: u32, bits: u32) {
            let mut rev = 0u32;
            for i in 0..bits {
                if (val >> (bits - 1 - i)) & 1 != 0 {
                    rev |= 1 << i;
                }
            }
            self.push_lsb(rev, bits);
        }
    }
    let mut w = W {
        out: Vec::new(),
        buf: 0,
        count: 0,
    };
    w.push_lsb(1, 1); // BFINAL=1
    w.push_lsb(1, 2); // BTYPE=01 (fixed Huffman)
    for &b in data {
        if b <= 143 {
            w.push_msb(u32::from(b) + 0x30, 8);
        } else {
            w.push_msb(u32::from(b - 144) + 0x190, 9);
        }
    }
    w.push_msb(0, 7); // EOB (256)
    if w.count > 0 {
        w.out.push((w.buf & 0xFF) as u8);
    }
    w.out
}

/// Read raw ZIP entry table `(name -> (method, crc32, compressed_bytes))` independently
/// to verify byte-exact preservation of untouched archive parts in tests.
fn inspect_zip_raw_members(bytes: &[u8]) -> BTreeMap<String, (u16, u32, Vec<u8>)> {
    let eocd = (0..=bytes.len() - 22)
        .rev()
        .find(|&p| &bytes[p..p + 4] == b"PK\x05\x06")
        .expect("EOCD");
    let count = u16::from_le_bytes([bytes[eocd + 10], bytes[eocd + 11]]) as usize;
    let cd_off = u32::from_le_bytes(bytes[eocd + 16..eocd + 20].try_into().unwrap()) as usize;
    let mut pos = cd_off;
    let mut map = BTreeMap::new();
    for _ in 0..count {
        assert_eq!(&bytes[pos..pos + 4], b"PK\x01\x02");
        let method = u16::from_le_bytes([bytes[pos + 10], bytes[pos + 11]]);
        let crc = u32::from_le_bytes(bytes[pos + 16..pos + 20].try_into().unwrap());
        let comp = u32::from_le_bytes(bytes[pos + 20..pos + 24].try_into().unwrap()) as usize;
        let nlen = u16::from_le_bytes([bytes[pos + 28], bytes[pos + 29]]) as usize;
        let elen = u16::from_le_bytes([bytes[pos + 30], bytes[pos + 31]]) as usize;
        let clen = u16::from_le_bytes([bytes[pos + 32], bytes[pos + 33]]) as usize;
        let lh = u32::from_le_bytes(bytes[pos + 42..pos + 46].try_into().unwrap()) as usize;
        let name = std::str::from_utf8(&bytes[pos + 46..pos + 46 + nlen])
            .unwrap()
            .to_owned();
        let lnlen = u16::from_le_bytes([bytes[lh + 26], bytes[lh + 27]]) as usize;
        let lelen = u16::from_le_bytes([bytes[lh + 28], bytes[lh + 29]]) as usize;
        let data_start = lh + 30 + lnlen + lelen;
        let raw = bytes[data_start..data_start + comp].to_vec();
        map.insert(name, (method, crc, raw));
        pos += 46 + nlen + elen + clen;
    }
    map
}

fn budget_xlsx_bytes(compress: bool) -> Vec<u8> {
    let owned = load_budget_parts();
    let refs: Vec<(&str, &[u8])> = owned
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_slice()))
        .collect();
    build_zip(&refs, compress)
}

#[test]
fn xlsx_capabilities_and_read_only_tool_catalog_contract() {
    let reg = OfficeRegistry::with_builtins();
    let caps = reg.capabilities(FormatKind::Xlsx).unwrap();
    assert!(caps.implemented);
    assert!(!caps.read_only);
    assert_eq!(
        caps.support(CapabilityOp::ReadMetadata),
        SupportLevel::Supported
    );
    assert_eq!(
        caps.support(CapabilityOp::ReadStructure),
        SupportLevel::Supported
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
        caps.support(CapabilityOp::EditSheetCell),
        SupportLevel::Bounded
    );
    assert_eq!(
        caps.support(CapabilityOp::EditSheetFormula),
        SupportLevel::Bounded
    );
    assert_eq!(
        caps.support(CapabilityOp::PreserveUntouchedParts),
        SupportLevel::Supported
    );

    for code in [
        "xlsx_formula_recalculation_unsupported",
        "xlsx_charts_pivots_passthrough",
        "xlsx_conditional_formatting_passthrough",
        "xlsx_macros_unsupported",
        "xlsx_encrypted_unsupported",
        "xlsx_shared_or_array_formula_edit_unsupported",
        "xlsx_sheet_protection_unsupported",
    ] {
        assert!(
            caps.limitation_by_code(code).is_some(),
            "missing declared limitation {code}"
        );
    }

    // Exercise read-only tool schema path on a workspace XLSX file.
    let dir = temp_workspace("tools");
    let rel = Path::new("budget.xlsx");
    fs::write(dir.join(rel), budget_xlsx_bytes(true)).unwrap();

    let read_req: OfficeToolRequest = serde_json::from_str(
        r#"{"tool":"office_read","path":"budget.xlsx","options":{"sheet":"Summary","cell_range":["A1","D2"]}}"#,
    )
    .unwrap();
    match execute_read_only_tool(&reg, &dir, &read_req) {
        OfficeToolResponse::Ok { detail, .. } => {
            assert_eq!(detail["format"], "xlsx");
            assert_eq!(detail["content"]["sheets"][0]["name"], "Summary");
            assert_eq!(
                detail["content"]["sheets"][0]["cells"]["B2"]["formula"],
                "=SUM(LineItems!B2:B3)"
            );
        }
        other => panic!("expected Ok response, got {other:?}"),
    }

    let apply_req: OfficeToolRequest =
        serde_json::from_str(r#"{"tool":"office_apply_edit","proposal_id":"0123456789abcdef"}"#)
            .unwrap();
    match execute_read_only_tool(&reg, &dir, &apply_req) {
        OfficeToolResponse::Error { error, .. } => {
            assert_eq!(error.code, ErrorCode::ReviewRequired);
        }
        other => panic!("expected ReviewRequired, got {other:?}"),
    }

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn xlsx_read_all_cell_types_metadata_diagnostics_and_bounded_options() {
    let reg = OfficeRegistry::with_builtins();

    // Verify both DEFLATE-compressed and STORE-encoded packages parse identically.
    for compress in [true, false] {
        let bytes = budget_xlsx_bytes(compress);
        // Extensionless magic-byte sniffing detects real XLSX archives cleanly.
        assert_eq!(
            reg.detect_format(Path::new("untitled_blob"), Some(&bytes))
                .unwrap(),
            FormatKind::Xlsx
        );

        let doc = reg
            .read_bytes(
                FormatKind::Xlsx,
                &bytes,
                Some(Path::new("budget.xlsx")),
                &ReadOptions::default(),
            )
            .unwrap();

        assert_eq!(doc.format, FormatKind::Xlsx);
        assert_eq!(doc.metadata.title.as_deref(), Some("Q4 Operating Budget"));
        assert_eq!(doc.metadata.author.as_deref(), Some("A. Rivera"));
        assert_eq!(doc.metadata.subject.as_deref(), Some("FY2026 Planning"));
        assert_eq!(doc.metadata.language.as_deref(), Some("en-US"));
        assert_eq!(doc.metadata.sheet_count, Some(3));
        assert_eq!(
            doc.metadata.custom.get("company").map(String::as_str),
            Some("Acme Fictional")
        );
        assert!(!doc.truncated);

        // Explicit limitation diagnostics must be surfaced on read.
        let diag_codes: Vec<&str> = doc.diagnostics.iter().map(|d| d.code.as_str()).collect();
        for expected in [
            "xlsx_formula_recalculation_unsupported",
            "xlsx_charts_pivots_passthrough",
            "xlsx_drawings_passthrough",
            "xlsx_conditional_formatting_passthrough",
            "xlsx_shared_formula_expansion_unsupported",
        ] {
            assert!(
                diag_codes.contains(&expected),
                "missing expected read diagnostic {expected}; got {diag_codes:?}"
            );
        }

        let DocumentContent::Workbook {
            sheets,
            active_sheet,
        } = &doc.content
        else {
            panic!("expected Workbook content");
        };
        assert_eq!(active_sheet.as_deref(), Some("Summary"));
        assert_eq!(
            sheets.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            vec!["Summary", "LineItems", "Assumptions"]
        );

        let summary = &sheets[0];
        assert_eq!(
            summary.cell_a1("A2").unwrap().unwrap().value,
            CellValue::Text("Café Revenue — Zürich".into())
        );
        let b2 = summary.cell_a1("B2").unwrap().unwrap();
        assert_eq!(b2.value, CellValue::Number(4200.0));
        assert_eq!(b2.formula.as_deref(), Some("=SUM(LineItems!B2:B3)"));
        assert_eq!(b2.number_format.as_deref(), Some("$#,##0.00"));
        assert_eq!(b2.comment.as_deref(), Some("Verify Q4 café revenue total"));

        assert_eq!(
            summary.cell_a1("C2").unwrap().unwrap().value,
            CellValue::Bool(true)
        );
        assert_eq!(
            summary.cell_a1("C3").unwrap().unwrap().value,
            CellValue::Bool(false)
        );
        assert_eq!(
            summary.cell_a1("D2").unwrap().unwrap().value,
            CellValue::DateTime("2026-12-22".into())
        );
        assert_eq!(
            summary.cell_a1("D3").unwrap().unwrap().value,
            CellValue::Error("#N/A".into())
        );
        assert_eq!(
            summary.cell_a1("A4").unwrap().unwrap().value,
            CellValue::Text("Manual Override".into())
        );
        assert_eq!(
            summary.cell_a1("B4").unwrap().unwrap().value,
            CellValue::Number(150.5)
        );
        assert_eq!(
            summary.cell_a1("C4").unwrap().unwrap().value,
            CellValue::DateTime("2026-12-31".into())
        );
    }

    // Bounded ReadOptions: sheet filter, A1 range, max_items, max_chars_per_unit, include_formulas=false.
    let bytes = budget_xlsx_bytes(true);
    let range_doc = reg
        .read_bytes(
            FormatKind::Xlsx,
            &bytes,
            None,
            &ReadOptions {
                sheet: Some("summary".into()), // case-insensitive match
                cell_range: Some(CellCoord::parse_a1_range("A1:B2").unwrap()),
                include_formulas: false,
                ..ReadOptions::default()
            },
        )
        .unwrap();
    let DocumentContent::Workbook { sheets, .. } = &range_doc.content else {
        panic!("expected workbook");
    };
    assert_eq!(sheets.len(), 1);
    assert_eq!(sheets[0].cells.len(), 4);
    assert!(sheets[0].cell_a1("C2").unwrap().is_none());
    assert!(sheets[0].cell_a1("B2").unwrap().unwrap().formula.is_none());
    assert_eq!(sheets[0].total_rows, Some(4));
    assert_eq!(sheets[0].total_cols, Some(4));

    let capped = reg
        .read_bytes(
            FormatKind::Xlsx,
            &bytes,
            None,
            &ReadOptions {
                sheet: Some("Summary".into()),
                max_items: Some(3),
                max_chars_per_unit: Some(6),
                ..ReadOptions::default()
            },
        )
        .unwrap();
    assert!(capped.truncated);
    assert!(
        capped
            .diagnostics
            .iter()
            .any(|d| d.code == "xlsx_read_truncated")
    );
    assert!(
        capped
            .diagnostics
            .iter()
            .any(|d| d.code == "xlsx_unit_preview_clipped")
    );

    let missing_sheet = reg
        .read_bytes(
            FormatKind::Xlsx,
            &bytes,
            None,
            &ReadOptions {
                sheet: Some("DoesNotExist".into()),
                ..ReadOptions::default()
            },
        )
        .unwrap_err();
    assert_eq!(missing_sheet.code, ErrorCode::TargetNotFound);
}

#[test]
fn xlsx_search_across_sheets_values_formulas_unicode_and_workspace() {
    let dir = temp_workspace("search");
    let rel = Path::new("budget.xlsx");
    fs::write(dir.join(rel), budget_xlsx_bytes(true)).unwrap();

    let reg = OfficeRegistry::with_builtins();

    // Cross-sheet Unicode search returns exact sheet name & A1 coordinate.
    let uni = reg
        .search_file(&dir, rel, &SearchQuery::substring("zürich"))
        .unwrap();
    assert_eq!(uni.total_matches, 1);
    assert_eq!(
        uni.matches[0].anchor,
        Anchor::SheetCell {
            sheet: "Summary".into(),
            coord: CellCoord::parse_a1("A2").unwrap(),
        }
    );
    assert_eq!(uni.matches[0].location_label, "sheet:Summary!A2");
    assert_eq!(
        uni.matches[0].context.get("sheet").map(String::as_str),
        Some("Summary")
    );
    assert_eq!(
        uni.matches[0].context.get("cell").map(String::as_str),
        Some("A2")
    );

    // Search formulas across all sheets vs excluding formulas.
    let with_formulas = reg
        .search_file(
            &dir,
            rel,
            &SearchQuery::substring("SUM(").with_scope(SearchScope::Sheets {
                sheet: None,
                include_formulas: true,
            }),
        )
        .unwrap();
    assert_eq!(with_formulas.total_matches, 2);
    assert!(
        with_formulas
            .matches
            .iter()
            .all(|m| m.unit_kind == TextUnitKind::SheetCellFormula)
    );
    let locs: Vec<&str> = with_formulas
        .matches
        .iter()
        .map(|m| m.location_label.as_str())
        .collect();
    assert_eq!(locs, vec!["sheet:Summary!B2", "sheet:LineItems!E2"]);

    let without_formulas = reg
        .search_file(
            &dir,
            rel,
            &SearchQuery::substring("SUM(").with_scope(SearchScope::Sheets {
                sheet: None,
                include_formulas: false,
            }),
        )
        .unwrap();
    assert_eq!(without_formulas.total_matches, 0);

    // Scoped to a single sheet + regex search.
    let scoped = reg
        .search_file(
            &dir,
            rel,
            &SearchQuery::substring(r"fictional\s+synthetic")
                .with_mode(MatchMode::Regex)
                .with_scope(SearchScope::Sheets {
                    sheet: Some("Assumptions".into()),
                    include_formulas: false,
                }),
        )
        .unwrap();
    assert_eq!(scoped.total_matches, 1);
    assert_eq!(scoped.matches[0].location_label, "sheet:Assumptions!B2");

    // Workspace search finds matches inside .xlsx files automatically.
    let cancel = Arc::new(AtomicBool::new(false));
    let ws = reg
        .search_workspace(
            &dir,
            Path::new(""),
            &SearchQuery::substring("Hardware"),
            &cancel,
        )
        .unwrap();
    assert_eq!(ws.files_scanned, 1);
    assert_eq!(ws.hits.len(), 1);
    assert_eq!(ws.hits[0].path, rel);
    assert_eq!(ws.hits[0].hit.location_label, "sheet:LineItems!A2");

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn xlsx_reviewable_edits_apply_and_roundtrip_preserve_untouched_parts() {
    let dir = temp_workspace("edit");
    let rel = Path::new("budget.xlsx");
    let original_bytes = budget_xlsx_bytes(true);
    fs::write(dir.join(rel), &original_bytes).unwrap();
    let orig_members = inspect_zip_raw_members(&original_bytes);

    let reg = OfficeRegistry::with_builtins();

    // Propose a multi-operation batch targeting only sheet1 ("Summary"):
    // 1. Update text with XML special chars & preserved spaces (ReplaceText with expected check)
    // 2. Replace unique substring in inline string cell A4
    // 3. Update formula on B2 (no cached value -> clears stale <v> and warns)
    // 4. Update a bounded 2x2 range starting at A6, below the merged A5:B5
    //    (expands <dimension> and inserts new rows!)
    let batch = EditBatch::new(vec![
        EditOperation::ReplaceText {
            anchor: Anchor::SheetCell {
                sheet: "Summary".into(),
                coord: CellCoord::parse_a1("A3").unwrap(),
            },
            expected: Some("Contingency Reserve".into()),
            new_text: "  Reserve & Buffer <Q4>  ".into(),
        },
        EditOperation::ReplaceSubstring {
            anchor: Anchor::SheetCell {
                sheet: "Summary".into(),
                coord: CellCoord::parse_a1("A4").unwrap(),
            },
            old_text: "Manual".into(),
            new_text: "Reviewed".into(),
        },
        EditOperation::SetCell {
            sheet: "Summary".into(),
            coord: CellCoord::parse_a1("B2").unwrap(),
            value: None,
            formula: Some("=SUM(LineItems!B2:B3)+100".into()),
        },
        EditOperation::SetCellRange {
            sheet: "Summary".into(),
            start: CellCoord::parse_a1("A6").unwrap(),
            rows: vec![
                vec![
                    CellValue::Text("Audit Note".into()),
                    CellValue::Number(99.25),
                ],
                vec![CellValue::Bool(true), CellValue::Error("#REF!".into())],
            ],
        },
    ]);

    let proposal = reg.propose_edit(&dir, rel, &batch).unwrap();

    // Proposal must be reviewable and MUST NOT touch disk yet.
    assert_eq!(fs::read(dir.join(rel)).unwrap(), original_bytes);
    assert_eq!(proposal.operations_applied, 4);
    assert!(!proposal.is_no_op());
    assert!(proposal.unified_diff.contains("-Contingency Reserve"));
    assert!(proposal.unified_diff.contains("+  Reserve & Buffer <Q4>  "));
    assert!(proposal.unified_diff.contains("-Manual Override"));
    assert!(proposal.unified_diff.contains("+Reviewed Override"));
    assert!(proposal.unified_diff.contains("+=SUM(LineItems!B2:B3)+100"));
    assert!(
        proposal
            .spoken_summary
            .contains("2 archive part(s) updated")
    );
    assert!(
        proposal
            .diagnostics
            .iter()
            .any(|d| d.code == "xlsx_formula_recalculation_unsupported"
                && d.severity == LimitationSeverity::Warning)
    );
    assert!(
        proposal
            .diagnostics
            .iter()
            .any(|d| d.code == "xlsx_charts_pivots_passthrough")
    );
    assert!(
        proposal
            .diagnostics
            .iter()
            .any(|d| d.code == "xlsx_conditional_formatting_passthrough")
    );

    // Part inventory: the edited sheet, plus workbook.xml for its recalculation request.
    // All other 15 parts are Preserved.
    let modified_parts: Vec<&str> = proposal
        .part_changes
        .iter()
        .filter(|p| p.action == PartAction::Modified)
        .map(|p| p.part_path.as_str())
        .collect();
    assert_eq!(
        modified_parts,
        vec!["xl/workbook.xml", "xl/worksheets/sheet1.xml"]
    );
    assert_eq!(
        proposal
            .part_changes
            .iter()
            .filter(|p| p.action == PartAction::Preserved)
            .count(),
        BUDGET_PARTS.len() - 2
    );

    // Apply in-place (creates backup, runs full OOXML round-trip verifier, atomic rename, SHA-256 read-back).
    let receipt = reg
        .apply_edit(&dir, &proposal, &ApplyOptions::default())
        .unwrap();
    let rt = receipt.round_trip.as_ref().expect("round-trip report");
    assert!(rt.passed);
    assert_eq!(rt.untouched_parts_checked, BUDGET_PARTS.len() - 2);
    assert_eq!(rt.untouched_parts_preserved, BUDGET_PARTS.len() - 2);
    assert!(
        rt.checks
            .iter()
            .any(|c| c.name == "xlsx_untouched_parts_byte_identical" && c.passed)
    );
    assert!(
        rt.checks
            .iter()
            .any(|c| c.name == "xlsx_modified_xml_untouched_slices" && c.passed)
    );
    assert!(
        rt.checks
            .iter()
            .any(|c| c.name == "xlsx_semantic_readback" && c.passed)
    );

    // Verify backup matches original bytes verbatim.
    let backup = receipt.backup_path.expect("backup path");
    assert_eq!(fs::read(dir.join(&backup)).unwrap(), original_bytes);

    // Independently verify EVERY untouched ZIP member retained exact raw compressed bytes & CRC!
    let updated_bytes = fs::read(dir.join(rel)).unwrap();
    let upd_members = inspect_zip_raw_members(&updated_bytes);
    assert_eq!(orig_members.len(), upd_members.len());
    for (name, orig_val) in &orig_members {
        if matches!(
            name.as_str(),
            "xl/worksheets/sheet1.xml" | "xl/workbook.xml"
        ) {
            assert_ne!(upd_members.get(name), Some(orig_val));
        } else {
            assert_eq!(
                upd_members.get(name),
                Some(orig_val),
                "untouched member '{name}' must remain byte-identical"
            );
        }
    }

    // Re-read the written workbook and verify every updated & untouched cell, style, and comment.
    let reloaded = reg.read_file(&dir, rel, &ReadOptions::default()).unwrap();
    assert_eq!(
        reloaded.metadata.title.as_deref(),
        Some("Q4 Operating Budget")
    );
    let DocumentContent::Workbook { sheets, .. } = &reloaded.content else {
        panic!("expected workbook");
    };
    let s1 = &sheets[0];
    assert_eq!(
        s1.cell_a1("A3").unwrap().unwrap().value,
        CellValue::Text("  Reserve & Buffer <Q4>  ".into())
    );
    assert_eq!(
        s1.cell_a1("A4").unwrap().unwrap().value,
        CellValue::Text("Reviewed Override".into())
    );
    let b2 = s1.cell_a1("B2").unwrap().unwrap();
    assert_eq!(b2.formula.as_deref(), Some("=SUM(LineItems!B2:B3)+100"));
    assert_eq!(b2.value, CellValue::Empty, "stale cached value cleared");
    assert_eq!(
        b2.number_format.as_deref(),
        Some("$#,##0.00"),
        "original cell style preserved"
    );
    assert_eq!(b2.comment.as_deref(), Some("Verify Q4 café revenue total"));
    assert_eq!(
        s1.cell_a1("A6").unwrap().unwrap().value,
        CellValue::Text("Audit Note".into())
    );
    assert_eq!(
        s1.cell_a1("B6").unwrap().unwrap().value,
        CellValue::Number(99.25)
    );
    assert_eq!(
        s1.cell_a1("A7").unwrap().unwrap().value,
        CellValue::Bool(true)
    );
    assert_eq!(
        s1.cell_a1("B7").unwrap().unwrap().value,
        CellValue::Error("#REF!".into())
    );
    // Untouched cells & sheets intact.
    assert_eq!(
        s1.cell_a1("A2").unwrap().unwrap().value,
        CellValue::Text("Café Revenue — Zürich".into())
    );
    assert_eq!(
        sheets[1].cell_a1("A2").unwrap().unwrap().value,
        CellValue::Text("Hardware & Cloud".into())
    );
    assert_eq!(
        sheets[2].cell_a1("B1").unwrap().unwrap().value,
        CellValue::Number(0.1)
    );

    // No-op edit returns byte-identical original file without rewriting.
    let noop_proposal = reg
        .propose_edit(
            &dir,
            rel,
            &EditBatch::single(EditOperation::SetCell {
                sheet: "Summary".into(),
                coord: CellCoord::parse_a1("B6").unwrap(),
                value: Some(CellValue::Number(99.25)),
                formula: None,
            }),
        )
        .unwrap();
    assert!(noop_proposal.is_no_op());
    let noop_receipt = reg
        .apply_edit(&dir, &noop_proposal, &ApplyOptions::default())
        .unwrap();
    assert!(noop_receipt.backup_path.is_none());
    assert_eq!(fs::read(dir.join(rel)).unwrap(), updated_bytes);

    // Replacing a date-styled cell with a plain Number drops date style so read-back keeps Number.
    let date_to_num = reg
        .propose_edit(
            &dir,
            rel,
            &EditBatch::single(EditOperation::SetCell {
                sheet: "Summary".into(),
                coord: CellCoord::parse_a1("D2").unwrap(),
                value: Some(CellValue::Number(42.0)),
                formula: None,
            }),
        )
        .unwrap();
    let alt_out = Path::new("budget-alt.xlsx");
    reg.apply_edit(
        &dir,
        &date_to_num,
        &ApplyOptions {
            output_path: Some(alt_out.to_path_buf()),
        },
    )
    .unwrap();
    let alt_doc = reg
        .read_file(&dir, alt_out, &ReadOptions::default())
        .unwrap();
    let DocumentContent::Workbook {
        sheets: alt_sheets, ..
    } = &alt_doc.content
    else {
        panic!("expected workbook");
    };
    assert_eq!(
        alt_sheets[0].cell_a1("D2").unwrap().unwrap().value,
        CellValue::Number(42.0)
    );

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn xlsx_explicit_limitations_refuse_macros_protection_shared_formulas_and_encryption() {
    let reg = OfficeRegistry::with_builtins();

    // 1. Shared formula and array formula cells on LineItems are blocked from silent mutation.
    let budget = budget_xlsx_bytes(true);
    for (cell, label) in [
        ("D2", "shared master"),
        ("D3", "shared follower"),
        ("E2", "array"),
    ] {
        let err = reg
            .propose_edit_bytes(
                FormatKind::Xlsx,
                &budget,
                Path::new("budget.xlsx"),
                &EditBatch::single(EditOperation::SetCell {
                    sheet: "LineItems".into(),
                    coord: CellCoord::parse_a1(cell).unwrap(),
                    value: Some(CellValue::Number(1.0)),
                    formula: None,
                }),
            )
            .unwrap_err();
        assert_eq!(
            err.code,
            ErrorCode::FormatLimitation,
            "{label} cell {cell} should fail with FormatLimitation"
        );
        assert_eq!(
            err.limitation.as_ref().map(|l| l.code.as_str()),
            Some("xlsx_shared_or_array_formula_edit_unsupported")
        );
    }

    // 2. Macro-enabled workbook (xl/vbaProject.bin): readable with warning, edits blocked!
    let mut macro_parts = load_budget_parts();
    macro_parts.push(("xl/vbaProject.bin".into(), b"FAKE_VBA_BINARY".to_vec()));
    let macro_refs: Vec<(&str, &[u8])> = macro_parts
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_slice()))
        .collect();
    let macro_bytes = build_zip(&macro_refs, true);

    let macro_doc = reg
        .read_bytes(
            FormatKind::Xlsx,
            &macro_bytes,
            Some(Path::new("macro.xlsx")),
            &ReadOptions::default(),
        )
        .unwrap();
    assert!(
        macro_doc
            .diagnostics
            .iter()
            .any(|d| d.code == "xlsx_macros_unsupported"
                && d.severity == LimitationSeverity::Warning)
    );

    let macro_edit_err = reg
        .propose_edit_bytes(
            FormatKind::Xlsx,
            &macro_bytes,
            Path::new("macro.xlsx"),
            &EditBatch::single(EditOperation::SetCell {
                sheet: "Assumptions".into(),
                coord: CellCoord::parse_a1("B1").unwrap(),
                value: Some(CellValue::Number(0.2)),
                formula: None,
            }),
        )
        .unwrap_err();
    assert_eq!(macro_edit_err.code, ErrorCode::FormatLimitation);
    assert_eq!(
        macro_edit_err.limitation.as_ref().map(|l| l.code.as_str()),
        Some("xlsx_macros_unsupported")
    );

    // 3. Protected worksheet: read succeeds with diagnostic, edit blocked on protected sheet
    //    while unprotected sibling sheet remains editable!
    let mut prot_parts = load_budget_parts();
    for (name, data) in &mut prot_parts {
        if name == "xl/worksheets/sheet3.xml" {
            let xml = String::from_utf8(data.clone()).unwrap().replace(
                "</worksheet>",
                "  <sheetProtection sheet=\"1\" objects=\"1\"/>\n</worksheet>",
            );
            *data = xml.into_bytes();
        }
    }
    let prot_refs: Vec<(&str, &[u8])> = prot_parts
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_slice()))
        .collect();
    let prot_bytes = build_zip(&prot_refs, false);

    let prot_doc = reg
        .read_bytes(FormatKind::Xlsx, &prot_bytes, None, &ReadOptions::default())
        .unwrap();
    assert!(
        prot_doc
            .diagnostics
            .iter()
            .any(|d| d.code == "xlsx_sheet_protection_unsupported")
    );
    let prot_err = reg
        .propose_edit_bytes(
            FormatKind::Xlsx,
            &prot_bytes,
            Path::new("protected.xlsx"),
            &EditBatch::single(EditOperation::SetCell {
                sheet: "Assumptions".into(),
                coord: CellCoord::parse_a1("B1").unwrap(),
                value: Some(CellValue::Number(0.15)),
                formula: None,
            }),
        )
        .unwrap_err();
    assert_eq!(prot_err.code, ErrorCode::FormatLimitation);
    assert_eq!(
        prot_err.limitation.as_ref().map(|l| l.code.as_str()),
        Some("xlsx_sheet_protection_unsupported")
    );

    // 4. Encrypted OLE2 workbook & encrypted ZIP entry rejected explicitly.
    let ole2 = [0xD0u8, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1, 0, 0, 0, 0];
    let ole_err = reg
        .read_bytes(FormatKind::Xlsx, &ole2, None, &ReadOptions::default())
        .unwrap_err();
    assert_eq!(ole_err.code, ErrorCode::FormatLimitation);
    assert_eq!(
        ole_err.limitation.as_ref().map(|l| l.code.as_str()),
        Some("xlsx_encrypted_unsupported")
    );

    let enc_zip = build_zip_with_flags(&[("xl/workbook.xml", b"<workbook/>", 0, 0x0001)]);
    let enc_err = reg
        .read_bytes(FormatKind::Xlsx, &enc_zip, None, &ReadOptions::default())
        .unwrap_err();
    assert_eq!(enc_err.code, ErrorCode::FormatLimitation);
    assert_eq!(
        enc_err.limitation.as_ref().map(|l| l.code.as_str()),
        Some("xlsx_encrypted_unsupported")
    );
}

#[test]
fn xlsx_rejects_malformed_archives_traversal_duplicates_xxe_overlaps_and_tampered_roundtrip() {
    let reg = OfficeRegistry::with_builtins();
    let budget = budget_xlsx_bytes(false);

    // Duplicate ZIP entry names rejected.
    let dup_zip = build_zip(
        &[("xl/workbook.xml", b"<a/>"), ("XL/WORKBOOK.XML", b"<b/>")],
        false,
    );
    assert_eq!(
        reg.read_bytes(FormatKind::Xlsx, &dup_zip, None, &ReadOptions::default())
            .unwrap_err()
            .code,
        ErrorCode::MalformedDocument
    );

    // Path traversal entry rejected.
    let trav_zip = build_zip(&[("../escape.xml", b"<a/>")], false);
    assert_eq!(
        reg.read_bytes(FormatKind::Xlsx, &trav_zip, None, &ReadOptions::default())
            .unwrap_err()
            .code,
        ErrorCode::ResourceLimit
    );

    // XXE DOCTYPE inside workbook XML rejected.
    let xxe_zip = build_zip(
        &[(
            "xl/workbook.xml",
            b"<!DOCTYPE wb [<!ENTITY x SYSTEM \"file:///etc/passwd\">]><workbook/>",
        )],
        false,
    );
    assert_eq!(
        reg.read_bytes(FormatKind::Xlsx, &xxe_zip, None, &ReadOptions::default())
            .unwrap_err()
            .code,
        ErrorCode::MalformedDocument
    );

    // Overlapping edits in one batch rejected.
    let overlap_err = reg
        .propose_edit_bytes(
            FormatKind::Xlsx,
            &budget,
            Path::new("budget.xlsx"),
            &EditBatch::new(vec![
                EditOperation::SetCell {
                    sheet: "Summary".into(),
                    coord: CellCoord::parse_a1("B4").unwrap(),
                    value: Some(CellValue::Number(1.0)),
                    formula: None,
                },
                EditOperation::SetCell {
                    sheet: "Summary".into(),
                    coord: CellCoord::parse_a1("B4").unwrap(),
                    value: Some(CellValue::Number(2.0)),
                    formula: None,
                },
            ]),
        )
        .unwrap_err();
    assert_eq!(overlap_err.code, ErrorCode::InvalidOperation);

    // Oversized SetCellRange rejected before allocation.
    let huge_rows = vec![vec![CellValue::Number(1.0); 50]; 50]; // 2,500 > 2,000 limit
    let limit_err = reg
        .propose_edit_bytes(
            FormatKind::Xlsx,
            &budget,
            Path::new("budget.xlsx"),
            &EditBatch::single(EditOperation::SetCellRange {
                sheet: "Summary".into(),
                start: CellCoord::parse_a1("A1").unwrap(),
                rows: huge_rows,
            }),
        )
        .unwrap_err();
    assert_eq!(limit_err.code, ErrorCode::ResourceLimit);

    // Tampered updated bytes fail round-trip verification explicitly.
    let proposal = reg
        .propose_edit_bytes(
            FormatKind::Xlsx,
            &budget,
            Path::new("budget.xlsx"),
            &EditBatch::single(EditOperation::SetCell {
                sheet: "Summary".into(),
                coord: CellCoord::parse_a1("B4").unwrap(),
                value: Some(CellValue::Number(200.0)),
                formula: None,
            }),
        )
        .unwrap();
    // Construct a tampered ZIP that mutates an untouched worksheet (sheet3.xml).
    let mut tampered_parts = load_budget_parts();
    for (name, data) in &mut tampered_parts {
        if name == "xl/worksheets/sheet3.xml" {
            let xml = String::from_utf8(data.clone())
                .unwrap()
                .replace("0.1", "0.99");
            *data = xml.into_bytes();
        }
    }
    let tampered_refs: Vec<(&str, &[u8])> = tampered_parts
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_slice()))
        .collect();
    let tampered_bytes = build_zip(&tampered_refs, false);
    let rt_report = reg
        .verify_round_trip(FormatKind::Xlsx, &budget, &tampered_bytes, &proposal)
        .unwrap();
    assert!(!rt_report.passed);
    assert!(
        rt_report
            .checks
            .iter()
            .any(|c| c.name == "xlsx_untouched_parts_byte_identical" && !c.passed)
    );
}
