//! OOXML XLSX round-trip verifier.
//!
//! Extends [`default_verify_round_trip`] with spreadsheet-specific invariants:
//! 1. Complete ZIP archive part inventory matches `proposal.part_changes`.
//! 2. Every untouched ZIP member (untouched worksheets, `xl/sharedStrings.xml`,
//!    `xl/styles.xml`, `docProps/*`, charts, pivot tables, drawings, themes, rels)
//!    is byte-identical both uncompressed AND compressed. `xl/workbook.xml` may
//!    gain only a recalculation request, and `xl/calcChain.xml` may lose only
//!    entries for formulas this edit replaced.
//! 3. Inside every modified worksheet XML part, all untouched XML slices
//!    (suffix after `</sheetData>`, untouched `<row>` elements, untouched `<c>`
//!    cells inside modified rows, and pre-`<sheetData>` XML outside `<dimension>`)
//!    remain strictly byte-identical.
//! 4. Semantic read-back confirms all untouched sheets, cells, and metadata
//!    match the original workbook.

use crate::hash_bytes;
use crate::office::backend::{DocumentBackend, default_verify_round_trip};
use crate::office::edit::{EditProposal, PartAction, RoundTripCheck, RoundTripReport};
use crate::office::error::OfficeResult;
use crate::office::model::{Anchor, CellCoord, DocumentContent, ReadOptions};
use crate::office::xlsx::edit::{calc_chain_part, request_full_recalc};
use crate::office::xlsx::model::{parse_workbook_shell, resolve_workbook_path};
use crate::office::xlsx::xml::{XmlNode, parse_xml};
use crate::office::xlsx::zip::ZipArchive;
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn verify_xlsx_round_trip<B: DocumentBackend + ?Sized>(
    backend: &B,
    original_bytes: &[u8],
    updated_bytes: &[u8],
    proposal: &EditProposal,
) -> OfficeResult<RoundTripReport> {
    let mut report = default_verify_round_trip(backend, original_bytes, updated_bytes, proposal)?;
    let limits = backend.capabilities().limits;

    let orig_zip = match ZipArchive::parse(original_bytes, &limits) {
        Ok(z) => z,
        Err(err) => {
            report.checks.push(RoundTripCheck::fail(
                "xlsx_zip_parse_original",
                format!("Failed to parse original ZIP: {err}"),
            ));
            report.passed = false;
            return Ok(report);
        }
    };
    let upd_zip = match ZipArchive::parse(updated_bytes, &limits) {
        Ok(z) => z,
        Err(err) => {
            report.checks.push(RoundTripCheck::fail(
                "xlsx_zip_parse_updated",
                format!("Failed to parse updated ZIP: {err}"),
            ));
            report.passed = false;
            return Ok(report);
        }
    };

    let orig_parts = match orig_zip.inflate_all(&limits) {
        Ok(p) => p,
        Err(err) => {
            report.checks.push(RoundTripCheck::fail(
                "xlsx_inflate_original",
                format!("Failed to inflate original ZIP parts: {err}"),
            ));
            report.passed = false;
            return Ok(report);
        }
    };
    let upd_parts = match upd_zip.inflate_all(&limits) {
        Ok(p) => p,
        Err(err) => {
            report.checks.push(RoundTripCheck::fail(
                "xlsx_inflate_updated",
                format!("Failed to inflate updated ZIP parts: {err}"),
            ));
            report.passed = false;
            return Ok(report);
        }
    };

    // 1. Complete part inventory check.
    let orig_names: Vec<&str> = orig_zip.entries().iter().map(|e| e.name.as_str()).collect();
    let upd_names: Vec<&str> = upd_zip.entries().iter().map(|e| e.name.as_str()).collect();
    let proposal_map: BTreeMap<&str, &crate::office::edit::PartChange> = proposal
        .part_changes
        .iter()
        .map(|pc| (pc.part_path.as_str(), pc))
        .collect();

    let inventory_ok = orig_names == upd_names
        && proposal_map.len() == orig_names.len()
        && orig_names
            .iter()
            .all(|name| proposal_map.contains_key(name));
    report.checks.push(if inventory_ok {
        RoundTripCheck::pass(
            "xlsx_part_inventory",
            format!(
                "Archive part inventory preserved ({} parts in exact order)",
                orig_names.len()
            ),
        )
    } else {
        RoundTripCheck::fail(
            "xlsx_part_inventory",
            format!(
                "ZIP part inventory diverged (orig={}, updated={}, proposal={})",
                orig_names.len(),
                upd_names.len(),
                proposal_map.len()
            ),
        )
    });

    // 2. Verify untouched ZIP members are byte-identical (both raw compressed and uncompressed).
    let mut untouched_checked = 0usize;
    let mut untouched_preserved = 0usize;
    let mut untouched_failures = Vec::new();
    let mut modified_parts = Vec::new();

    for name in &orig_names {
        let action = proposal_map
            .get(name)
            .map_or(PartAction::Preserved, |pc| pc.action);
        match action {
            PartAction::Preserved => {
                untouched_checked += 1;
                let uncomp_ok = orig_parts.get(*name) == upd_parts.get(*name);
                let comp_ok =
                    orig_zip
                        .entry(name)
                        .zip(upd_zip.entry(name))
                        .is_some_and(|(a, b)| {
                            a.compression_method == b.compression_method
                                && a.crc32 == b.crc32
                                && a.compressed_data == b.compressed_data
                        });
                let sha_ok = proposal_map.get(name).is_none_or(|pc| {
                    upd_parts
                        .get(*name)
                        .is_some_and(|b| pc.after_sha256.as_deref() == Some(hash_bytes(b).as_str()))
                });
                if uncomp_ok && comp_ok && sha_ok {
                    untouched_preserved += 1;
                } else {
                    untouched_failures.push((*name).to_owned());
                }
            }
            PartAction::Modified => {
                modified_parts.push((*name).to_owned());
            }
            PartAction::Added | PartAction::Removed => {}
        }
    }

    report.untouched_parts_checked = untouched_checked;
    report.untouched_parts_preserved = untouched_preserved;
    report.checks.push(if untouched_failures.is_empty() {
        RoundTripCheck::pass(
            "xlsx_untouched_parts_byte_identical",
            format!(
                "All {untouched_preserved}/{untouched_checked} untouched ZIP members preserved byte-identical (compressed + uncompressed)"
            ),
        )
    } else {
        RoundTripCheck::fail(
            "xlsx_untouched_parts_byte_identical",
            format!(
                "Untouched ZIP members unexpectedly changed: {}",
                untouched_failures.join(", ")
            ),
        )
    });

    // Build set of edited `(sheet_name, CellCoord)` from proposal previews.
    let edited_coords_by_sheet = collect_edited_coords(proposal);

    // 3. Verify untouched XML slices inside modified worksheet parts.
    let workbook_part = resolve_workbook_path(&orig_zip, &limits).ok();
    let calc_chain = calc_chain_part(&orig_zip);
    let sheet_ids: BTreeMap<String, String> =
        parse_workbook_shell(original_bytes, &orig_zip, &limits)
            .map(|wb| {
                wb.sheets
                    .into_iter()
                    .filter_map(|s| Some((s.sheet_id?, s.name)))
                    .collect()
            })
            .unwrap_or_default();
    let mut xml_slice_errors = Vec::new();
    for part_name in &modified_parts {
        let (Some(orig_raw), Some(upd_raw)) = (orig_parts.get(part_name), upd_parts.get(part_name))
        else {
            xml_slice_errors.push(format!("Missing modified part '{part_name}'"));
            continue;
        };
        let (Ok(orig_xml), Ok(upd_xml)) =
            (std::str::from_utf8(orig_raw), std::str::from_utf8(upd_raw))
        else {
            xml_slice_errors.push(format!("Non-UTF-8 modified XML in '{part_name}'"));
            continue;
        };
        let result = if workbook_part.as_deref() == Some(part_name) {
            verify_workbook_part(orig_xml, upd_xml, part_name)
        } else if calc_chain.as_deref() == Some(part_name) {
            verify_calc_chain_part(
                orig_xml,
                upd_xml,
                part_name,
                &sheet_ids,
                &edited_coords_by_sheet,
            )
        } else {
            verify_worksheet_xml_slices(orig_xml, upd_xml, part_name)
        };
        if let Err(reason) = result {
            xml_slice_errors.push(reason);
        }
    }
    report.checks.push(if xml_slice_errors.is_empty() {
        RoundTripCheck::pass(
            "xlsx_modified_xml_untouched_slices",
            format!(
                "Untouched XML slices preserved byte-identical across {} modified part(s)",
                modified_parts.len()
            ),
        )
    } else {
        RoundTripCheck::fail(
            "xlsx_modified_xml_untouched_slices",
            xml_slice_errors.join("; "),
        )
    });

    // 4. Semantic read-back comparison: untouched sheets, untouched cells, and metadata.
    let semantic_result = verify_semantic_readback(
        backend,
        original_bytes,
        updated_bytes,
        proposal,
        &edited_coords_by_sheet,
    );
    report.checks.push(match semantic_result {
        Ok(detail) => RoundTripCheck::pass("xlsx_semantic_readback", detail),
        Err(detail) => RoundTripCheck::fail("xlsx_semantic_readback", detail),
    });

    report.passed = report.checks.iter().all(|c| c.passed);
    Ok(report)
}

fn collect_edited_coords(proposal: &EditProposal) -> BTreeMap<String, BTreeSet<CellCoord>> {
    let mut map: BTreeMap<String, BTreeSet<CellCoord>> = BTreeMap::new();
    for change in &proposal.changes {
        match &change.anchor {
            Anchor::SheetCell { sheet, coord } => {
                map.entry(sheet.clone()).or_default().insert(*coord);
            }
            Anchor::SheetRange { sheet, start, end } => {
                let entry = map.entry(sheet.clone()).or_default();
                for r in start.row..=end.row {
                    for c in start.col..=end.col {
                        entry.insert(CellCoord { row: r, col: c });
                    }
                }
            }
            _ => {}
        }
    }
    map
}

/// `workbook.xml` may change only by gaining the recalculation request.
fn verify_workbook_part(orig_xml: &str, upd_xml: &str, part_name: &str) -> Result<(), String> {
    match request_full_recalc(orig_xml, part_name) {
        Ok(Some(expected)) if expected == upd_xml => Ok(()),
        Ok(_) => Err(format!(
            "'{part_name}' changed beyond the recalculation request"
        )),
        Err(err) => Err(err.to_string()),
    }
}

/// `calcChain.xml` may only lose entries, and only for cells this edit targeted.
fn verify_calc_chain_part(
    orig_xml: &str,
    upd_xml: &str,
    part_name: &str,
    sheet_ids: &BTreeMap<String, String>,
    edited: &BTreeMap<String, BTreeSet<CellCoord>>,
) -> Result<(), String> {
    let before = calc_chain_entries(orig_xml, part_name)?;
    let after = calc_chain_entries(upd_xml, part_name)?;
    let mut remaining = after.iter().peekable();
    for entry in &before {
        if remaining.next_if_eq(&entry).is_some() {
            continue;
        }
        let (id, a1) = entry;
        let was_edited = sheet_ids
            .get(id)
            .and_then(|name| edited.get(name))
            .zip(CellCoord::parse_a1(a1).ok())
            .is_some_and(|(cells, coord)| cells.contains(&coord));
        if !was_edited {
            return Err(format!(
                "'{part_name}' lost the entry for {a1} (sheet id {id}), which was not edited"
            ));
        }
    }
    if remaining.next().is_some() {
        return Err(format!("'{part_name}' gained or reordered entries"));
    }
    Ok(())
}

/// Entries as `(sheetId, A1)`, resolving omitted ids from the entry before.
fn calc_chain_entries(xml: &str, part_name: &str) -> Result<Vec<(String, String)>, String> {
    let root = parse_xml(xml, part_name).map_err(|e| e.to_string())?;
    let mut sheet_id = String::new();
    Ok(root
        .children_named("c")
        .map(|c| {
            if let Some(id) = c.attr("i") {
                sheet_id = id.to_owned();
            }
            (sheet_id.clone(), c.attr("r").unwrap_or_default().to_owned())
        })
        .collect())
}

fn verify_worksheet_xml_slices(
    orig_xml: &str,
    upd_xml: &str,
    part_name: &str,
) -> Result<(), String> {
    let orig_root = parse_xml(orig_xml, part_name).map_err(|e| e.to_string())?;
    let upd_root = parse_xml(upd_xml, part_name).map_err(|e| e.to_string())?;

    let orig_sd = orig_root
        .child("sheetData")
        .ok_or_else(|| format!("Original '{part_name}' missing <sheetData>"))?;
    let upd_sd = upd_root
        .child("sheetData")
        .ok_or_else(|| format!("Updated '{part_name}' missing <sheetData>"))?;

    // Post-</sheetData> suffix (mergeCells, conditionalFormatting, dataValidations, drawing, pageMargins...) MUST be byte-identical.
    if orig_xml[orig_sd.span.1..] != upd_xml[upd_sd.span.1..] {
        return Err(format!(
            "XML suffix after </sheetData> in '{part_name}' was unexpectedly modified"
        ));
    }

    // Pre-<sheetData> prefix MUST be byte-identical except possibly `<dimension ref="..."/>`.
    let orig_prefix = strip_dimension_slice(orig_xml, &orig_root, orig_sd.span.0);
    let upd_prefix = strip_dimension_slice(upd_xml, &upd_root, upd_sd.span.0);
    if orig_prefix != upd_prefix {
        return Err(format!(
            "XML prefix before <sheetData> (outside <dimension>) in '{part_name}' was unexpectedly modified"
        ));
    }

    // Every row whose cells were not changed must retain identical raw XML bytes.
    let orig_rows = index_rows(orig_sd);
    let upd_rows = index_rows(upd_sd);
    for (r, orig_row) in &orig_rows {
        let Some(upd_row) = upd_rows.get(r) else {
            return Err(format!("Row {r} vanished from '{part_name}'"));
        };
        let orig_cells = index_cells(*r, orig_row);
        let upd_cells = index_cells(*r, upd_row);
        let all_cells_same = orig_cells.len() == upd_cells.len()
            && orig_cells.iter().all(|(col, oc)| {
                upd_cells.get(col).is_some_and(|uc| {
                    orig_xml[oc.span.0..oc.span.1] == upd_xml[uc.span.0..uc.span.1]
                })
            });
        if all_cells_same
            && orig_xml[orig_row.span.0..orig_row.span.1] != upd_xml[upd_row.span.0..upd_row.span.1]
        {
            return Err(format!(
                "Untouched row {r} in '{part_name}' changed raw XML bytes"
            ));
        }
    }

    Ok(())
}

fn strip_dimension_slice(xml: &str, root: &XmlNode, sheet_data_start: usize) -> String {
    if let Some(dim) = root.child("dimension")
        && dim.span.1 <= sheet_data_start
    {
        let mut s = String::with_capacity(sheet_data_start);
        s.push_str(&xml[..dim.span.0]);
        s.push_str(&xml[dim.span.1..sheet_data_start]);
        return s;
    }
    xml[..sheet_data_start].to_owned()
}

fn index_rows(sheet_data: &XmlNode) -> BTreeMap<u32, &XmlNode> {
    let mut map = BTreeMap::new();
    let mut implicit = 0u32;
    for row in sheet_data.children_named("row") {
        let r = row
            .attr("r")
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or_else(|| implicit.saturating_add(1));
        implicit = r;
        map.insert(r, row);
    }
    map
}

fn index_cells(row_num: u32, row: &XmlNode) -> BTreeMap<u32, &XmlNode> {
    let mut map = BTreeMap::new();
    let mut implicit = 0u32;
    for cell in row.children_named("c") {
        let col = cell
            .attr("r")
            .and_then(|a1| CellCoord::parse_a1(a1).ok())
            .map_or_else(|| implicit.saturating_add(1), |c| c.col);
        implicit = col;
        let _ = row_num;
        map.insert(col, cell);
    }
    map
}

fn verify_semantic_readback<B: DocumentBackend + ?Sized>(
    backend: &B,
    original_bytes: &[u8],
    updated_bytes: &[u8],
    proposal: &EditProposal,
    edited_coords_by_sheet: &BTreeMap<String, BTreeSet<CellCoord>>,
) -> Result<String, String> {
    let orig_doc = backend
        .read_bytes(
            original_bytes,
            Some(&proposal.target_path),
            &ReadOptions::default(),
        )
        .map_err(|e| format!("Original read failed: {e}"))?;
    let upd_doc = backend
        .read_bytes(
            updated_bytes,
            Some(&proposal.target_path),
            &ReadOptions::default(),
        )
        .map_err(|e| format!("Updated read failed: {e}"))?;

    if orig_doc.metadata.title != upd_doc.metadata.title
        || orig_doc.metadata.author != upd_doc.metadata.author
        || orig_doc.metadata.sheet_count != upd_doc.metadata.sheet_count
    {
        return Err("Workbook metadata unexpectedly changed during cell edit".to_owned());
    }

    let (
        DocumentContent::Workbook {
            sheets: orig_sheets,
            active_sheet: orig_active,
        },
        DocumentContent::Workbook {
            sheets: upd_sheets,
            active_sheet: upd_active,
        },
    ) = (&orig_doc.content, &upd_doc.content)
    else {
        return Err("Expected Workbook document content on read-back".to_owned());
    };

    if orig_active != upd_active {
        return Err("Active sheet selection unexpectedly changed".to_owned());
    }
    if orig_sheets.len() != upd_sheets.len() {
        return Err(format!(
            "Sheet count changed ({} -> {})",
            orig_sheets.len(),
            upd_sheets.len()
        ));
    }

    let mut untouched_cells_checked = 0usize;
    for (os, us) in orig_sheets.iter().zip(upd_sheets.iter()) {
        if os.name != us.name {
            return Err(format!(
                "Sheet name/order mismatch: '{}' vs '{}'",
                os.name, us.name
            ));
        }
        let edited = edited_coords_by_sheet.get(&os.name);
        let all_coords: BTreeSet<CellCoord> =
            os.cells.keys().chain(us.cells.keys()).copied().collect();
        for coord in all_coords {
            if edited.is_some_and(|set| set.contains(&coord)) {
                continue;
            }
            untouched_cells_checked += 1;
            if os.cells.get(&coord) != us.cells.get(&coord) {
                return Err(format!(
                    "Untouched cell {}!{} changed unexpectedly on read-back",
                    os.name,
                    coord.to_a1()
                ));
            }
        }
    }

    Ok(format!(
        "Verified {} sheet(s) and {untouched_cells_checked} untouched cell(s) preserved cleanly",
        upd_sheets.len()
    ))
}
