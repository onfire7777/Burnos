//! Reviewable surgical OOXML worksheet editing for XLSX workbooks.
//!
//! Edits target only the specific `<c>` / `<row>` spans inside modified
//! `xl/worksheets/*.xml` parts. Text updates serialize as standard OOXML
//! inline strings (`t="inlineStr"`) while preserving the cell's original style
//! attribute (`s="..."`), so `xl/sharedStrings.xml`, `xl/styles.xml`,
//! `docProps/*`, untouched worksheets, charts, pivot tables, and drawings remain
//! 100% byte-identical on round trip.
//!
//! In workbooks with formulas, two more parts change in a fixed way:
//! `xl/workbook.xml` gains `fullCalcOnLoad="1"` because dependent results are now
//! old, and `xl/calcChain.xml` loses the entries of formulas that were replaced.

use crate::hash_bytes;
use crate::office::backend::validate_batch_capabilities;
use crate::office::capability::{Diagnostic, FormatCapabilities, FormatKind};
use crate::office::edit::{
    ChangePreview, EditBatch, EditOperation, EditProposal, PartAction, PartChange,
};
use crate::office::error::{OfficeError, OfficeResult};
use crate::office::model::{Anchor, CellCoord, CellValue, MAX_SHEET_COL, MAX_SHEET_ROW, SheetCell};
use crate::office::xlsx::model::{
    CellFormulaKind, ParsedSheet, ParsedWorkbook, SheetDescriptor, StyleTable,
    macros_blocking_limitation, normalize_formula_display, parse_workbook_shell, parse_worksheet,
    read_utf8_part, resolve_workbook_path, shared_array_formula_limitation,
    sheet_protection_limitation, strip_formula_prefix,
};
use crate::office::xlsx::xml::{XmlNode, escape_attr, escape_text, parse_xml};
use crate::office::xlsx::zip::ZipArchive;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

const MAX_RANGE_ROWS: usize = 500;
const MAX_RANGE_COLS: usize = 100;
const MAX_RANGE_CELLS: usize = 2_000;

#[derive(Clone, Debug)]
struct PlannedCellWrite {
    coord: CellCoord,
    new_value: CellValue,
    new_formula: Option<String>,
    /// True when the operation explicitly supplied a cached value alongside a formula.
    explicit_cached_value: bool,
}

#[derive(Clone, Debug)]
struct SheetEditPlan {
    desc: SheetDescriptor,
    original_xml: String,
    parsed: ParsedSheet,
    writes: BTreeMap<CellCoord, PlannedCellWrite>,
}

/// Compute an in-memory reviewable [`EditProposal`] for an XLSX workbook.
pub(super) fn propose_xlsx_edit(
    bytes: &[u8],
    target_path: &Path,
    batch: &EditBatch,
    capabilities: &FormatCapabilities,
) -> OfficeResult<EditProposal> {
    validate_batch_capabilities(capabilities, batch)?;
    let limits = &capabilities.limits;

    let mut archive = ZipArchive::parse(bytes, limits)?;
    let original_parts = archive.inflate_all(limits)?;
    let wb = parse_workbook_shell(bytes, &archive, limits)?;

    if wb.features.has_macros {
        return Err(OfficeError::format_limitation(
            FormatKind::Xlsx,
            macros_blocking_limitation(),
        ));
    }

    let mut plans_by_part: BTreeMap<String, SheetEditPlan> = BTreeMap::new();
    let mut touched_cells: BTreeSet<(String, CellCoord)> = BTreeSet::new();
    let mut previews: Vec<ChangePreview> = Vec::new();
    let mut diagnostics: Vec<Diagnostic> = Vec::new();
    let mut operations_applied = 0usize;
    let mut wrote_formula = false;
    let mut touched_sheet_with_formulas = false;
    let mut touched_conditional_formatting = false;

    for op in &batch.operations {
        match op {
            EditOperation::SetCell {
                sheet,
                coord,
                value,
                formula,
            } => {
                if value.is_none() && formula.is_none() {
                    return Err(OfficeError::invalid_operation(
                        "SetCell requires at least one of 'value' or 'formula'",
                    )
                    .with_format(FormatKind::Xlsx));
                }
                if let Some(v) = value {
                    validate_cell_value(v)?;
                }
                let clean_formula = match formula {
                    Some(raw) => {
                        let stripped = strip_formula_prefix(raw);
                        if stripped.is_empty() {
                            return Err(OfficeError::invalid_operation("Formula cannot be empty")
                                .with_format(FormatKind::Xlsx));
                        }
                        Some(normalize_formula_display(stripped))
                    }
                    None => None,
                };

                let plan = load_sheet_plan(&archive, &wb, sheet, limits, &mut plans_by_part)?;
                ensure_cell_editable(plan, *coord, &mut touched_cells)?;
                if plan.parsed.has_formulas {
                    touched_sheet_with_formulas = true;
                }
                if plan.parsed.has_conditional_formatting {
                    touched_conditional_formatting = true;
                }

                let existing = plan.parsed.cells.get(coord);
                let new_val = value.clone().unwrap_or(CellValue::Empty);
                let explicit_cached = value.is_some() && clean_formula.is_some();

                let before_repr = format_cell_repr(existing);
                let after_repr = format_new_repr(&new_val, clean_formula.as_deref());
                let is_same = existing_matches(existing, &new_val, clean_formula.as_deref());

                if !is_same {
                    if clean_formula.is_some() {
                        wrote_formula = true;
                    }
                    plan.writes.insert(
                        *coord,
                        PlannedCellWrite {
                            coord: *coord,
                            new_value: new_val,
                            new_formula: clean_formula.clone(),
                            explicit_cached_value: explicit_cached,
                        },
                    );
                    operations_applied += 1;
                    let summary = if clean_formula.is_some() {
                        format!("Update formula at {}!{}", plan.desc.name, coord.to_a1())
                    } else {
                        format!("Set cell {}!{}", plan.desc.name, coord.to_a1())
                    };
                    previews.push(ChangePreview::from_text(
                        Anchor::SheetCell {
                            sheet: plan.desc.name.clone(),
                            coord: *coord,
                        },
                        summary,
                        before_repr,
                        after_repr,
                    ));
                }
            }
            EditOperation::SetCellRange { sheet, start, rows } => {
                if rows.is_empty() || rows.iter().all(Vec::is_empty) {
                    return Err(OfficeError::invalid_operation(
                        "SetCellRange requires at least one non-empty row",
                    )
                    .with_format(FormatKind::Xlsx));
                }
                if rows.len() > MAX_RANGE_ROWS {
                    return Err(OfficeError::resource_limit(
                        Some(FormatKind::Xlsx),
                        format!(
                            "SetCellRange has {} rows, exceeding the {MAX_RANGE_ROWS} row limit",
                            rows.len()
                        ),
                    ));
                }
                let max_width = rows.iter().map(Vec::len).max().unwrap_or(0);
                if max_width > MAX_RANGE_COLS {
                    return Err(OfficeError::resource_limit(
                        Some(FormatKind::Xlsx),
                        format!(
                            "SetCellRange has {max_width} columns, exceeding the {MAX_RANGE_COLS} column limit"
                        ),
                    ));
                }
                let total_cells: usize = rows.iter().map(Vec::len).sum();
                if total_cells > MAX_RANGE_CELLS {
                    return Err(OfficeError::resource_limit(
                        Some(FormatKind::Xlsx),
                        format!(
                            "SetCellRange spans {total_cells} cells, exceeding the {MAX_RANGE_CELLS} cell limit"
                        ),
                    ));
                }
                let end_row = start
                    .row
                    .checked_add((rows.len() - 1) as u32)
                    .filter(|&r| r <= MAX_SHEET_ROW)
                    .ok_or_else(|| {
                        OfficeError::out_of_range(
                            FormatKind::Xlsx,
                            "SetCellRange exceeds maximum worksheet row",
                            1,
                            MAX_SHEET_ROW as usize,
                        )
                    })?;
                let end_col = start
                    .col
                    .checked_add((max_width - 1) as u32)
                    .filter(|&c| c <= MAX_SHEET_COL)
                    .ok_or_else(|| {
                        OfficeError::out_of_range(
                            FormatKind::Xlsx,
                            "SetCellRange exceeds maximum worksheet column",
                            1,
                            MAX_SHEET_COL as usize,
                        )
                    })?;
                let end = CellCoord::new(end_row, end_col)?;

                let plan = load_sheet_plan(&archive, &wb, sheet, limits, &mut plans_by_part)?;
                if plan.parsed.has_formulas {
                    touched_sheet_with_formulas = true;
                }
                if plan.parsed.has_conditional_formatting {
                    touched_conditional_formatting = true;
                }

                let mut before_lines = Vec::new();
                let mut after_lines = Vec::new();
                let mut range_changed = 0usize;

                for (r_off, row_vals) in rows.iter().enumerate() {
                    for (c_off, val) in row_vals.iter().enumerate() {
                        validate_cell_value(val)?;
                        let coord =
                            CellCoord::new(start.row + r_off as u32, start.col + c_off as u32)?;
                        ensure_cell_editable(plan, coord, &mut touched_cells)?;
                        let existing = plan.parsed.cells.get(&coord);
                        let before_cell = format_cell_repr(existing);
                        let after_cell = format_new_repr(val, None);
                        before_lines.push(format!("{}: {}", coord.to_a1(), before_cell));
                        after_lines.push(format!("{}: {}", coord.to_a1(), after_cell));
                        if !existing_matches(existing, val, None) {
                            plan.writes.insert(
                                coord,
                                PlannedCellWrite {
                                    coord,
                                    new_value: val.clone(),
                                    new_formula: None,
                                    explicit_cached_value: false,
                                },
                            );
                            range_changed += 1;
                        }
                    }
                }

                if range_changed > 0 {
                    operations_applied += 1;
                    previews.push(ChangePreview::from_text(
                        Anchor::SheetRange {
                            sheet: plan.desc.name.clone(),
                            start: *start,
                            end,
                        },
                        format!(
                            "Update {range_changed} cell(s) in {}!{}:{}",
                            plan.desc.name,
                            start.to_a1(),
                            end.to_a1()
                        ),
                        before_lines.join("\n"),
                        after_lines.join("\n"),
                    ));
                }
            }
            EditOperation::ReplaceText {
                anchor,
                expected,
                new_text,
            } => {
                let Anchor::SheetCell { sheet, coord } = anchor else {
                    return Err(OfficeError::invalid_operation(
                        "XLSX ReplaceText requires an Anchor::SheetCell target",
                    )
                    .with_format(FormatKind::Xlsx));
                };
                let plan = load_sheet_plan(&archive, &wb, sheet, limits, &mut plans_by_part)?;
                ensure_cell_editable(plan, *coord, &mut touched_cells)?;
                if plan.parsed.has_formulas {
                    touched_sheet_with_formulas = true;
                }
                if plan.parsed.has_conditional_formatting {
                    touched_conditional_formatting = true;
                }

                let existing = plan.parsed.cells.get(coord);
                let current_text = existing.map(|c| c.value.display_text()).unwrap_or_default();
                if let Some(exp) = expected
                    && current_text != *exp
                {
                    return Err(OfficeError::target_not_found(
                        FormatKind::Xlsx,
                        format!(
                            "Expected cell {}!{} to contain '{exp}', found '{current_text}'",
                            plan.desc.name,
                            coord.to_a1()
                        ),
                    ));
                }
                refuse_formula_text_edit(plan, *coord)?;
                let new_val = retype_like(existing.map(|c| &c.value), new_text);
                diagnostics.extend(type_change_warning(plan, *coord, &new_val));
                if !existing_matches(existing, &new_val, None) {
                    plan.writes.insert(
                        *coord,
                        PlannedCellWrite {
                            coord: *coord,
                            new_value: new_val,
                            new_formula: None,
                            explicit_cached_value: false,
                        },
                    );
                    operations_applied += 1;
                    previews.push(ChangePreview::from_text(
                        Anchor::SheetCell {
                            sheet: plan.desc.name.clone(),
                            coord: *coord,
                        },
                        format!("Replace text at {}!{}", plan.desc.name, coord.to_a1()),
                        format_cell_repr(existing),
                        new_text.clone(),
                    ));
                }
            }
            EditOperation::ReplaceSubstring {
                anchor,
                old_text,
                new_text,
            } => {
                let Anchor::SheetCell { sheet, coord } = anchor else {
                    return Err(OfficeError::invalid_operation(
                        "XLSX ReplaceSubstring requires an Anchor::SheetCell target",
                    )
                    .with_format(FormatKind::Xlsx));
                };
                if old_text.is_empty() {
                    return Err(OfficeError::invalid_operation(
                        "ReplaceSubstring old_text cannot be empty",
                    )
                    .with_format(FormatKind::Xlsx));
                }
                let plan = load_sheet_plan(&archive, &wb, sheet, limits, &mut plans_by_part)?;
                ensure_cell_editable(plan, *coord, &mut touched_cells)?;
                if plan.parsed.has_formulas {
                    touched_sheet_with_formulas = true;
                }
                if plan.parsed.has_conditional_formatting {
                    touched_conditional_formatting = true;
                }

                let existing = plan.parsed.cells.get(coord).ok_or_else(|| {
                    OfficeError::target_not_found(
                        FormatKind::Xlsx,
                        format!("Cell {}!{} is empty", plan.desc.name, coord.to_a1()),
                    )
                })?;
                let current_text = existing.value.display_text();
                let count = current_text.matches(old_text.as_str()).count();
                if count == 0 {
                    return Err(OfficeError::target_not_found(
                        FormatKind::Xlsx,
                        format!(
                            "Substring '{old_text}' not found in {}!{}",
                            plan.desc.name,
                            coord.to_a1()
                        ),
                    ));
                }
                if count > 1 {
                    return Err(OfficeError::invalid_operation(format!(
                        "Substring '{old_text}' is ambiguous ({count} occurrences) in {}!{}",
                        plan.desc.name,
                        coord.to_a1()
                    ))
                    .with_format(FormatKind::Xlsx));
                }
                let updated_text = current_text.replacen(old_text.as_str(), new_text, 1);
                refuse_formula_text_edit(plan, *coord)?;
                let new_val = retype_like(Some(&existing.value), &updated_text);
                diagnostics.extend(type_change_warning(plan, *coord, &new_val));
                if !existing_matches(Some(existing), &new_val, None) {
                    plan.writes.insert(
                        *coord,
                        PlannedCellWrite {
                            coord: *coord,
                            new_value: new_val,
                            new_formula: None,
                            explicit_cached_value: false,
                        },
                    );
                    operations_applied += 1;
                    previews.push(ChangePreview::from_text(
                        Anchor::SheetCell {
                            sheet: plan.desc.name.clone(),
                            coord: *coord,
                        },
                        format!("Replace substring in {}!{}", plan.desc.name, coord.to_a1()),
                        format_cell_repr(Some(existing)),
                        updated_text,
                    ));
                }
            }
            other => {
                return Err(OfficeError::unsupported_operation(
                    FormatKind::Xlsx,
                    other.required_capability(),
                    None,
                ));
            }
        }
    }

    // No-op: return original bytes verbatim rather than re-encoding the ZIP container.
    if operations_applied == 0 {
        let part_changes = archive
            .entries()
            .iter()
            .map(|e| {
                let sha = original_parts.get(&e.name).map(|b| hash_bytes(b));
                PartChange {
                    part_path: e.name.clone(),
                    action: PartAction::Preserved,
                    before_sha256: sha.clone(),
                    after_sha256: sha,
                }
            })
            .collect();
        return Ok(EditProposal::build(
            FormatKind::Xlsx,
            target_path.to_path_buf(),
            bytes,
            bytes.to_vec(),
            0,
            Vec::new(),
            part_changes,
        ));
    }

    let mut updated_xml_by_part: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for (part_path, plan) in &plans_by_part {
        if plan.writes.is_empty() {
            continue;
        }
        let patched_xml =
            patch_worksheet_xml(&plan.original_xml, part_path, &plan.writes, &wb.styles)?;
        let patched_bytes = patched_xml.into_bytes();
        archive.replace_entry(part_path, &patched_bytes)?;
        updated_xml_by_part.insert(part_path.clone(), patched_bytes);
    }

    // Formula cells overwritten by plain values must leave the calculation chain:
    // an entry that points at a cell without a formula makes Excel report damage.
    let dropped_formulas: BTreeSet<(String, String)> = plans_by_part
        .values()
        .flat_map(|plan| {
            plan.writes
                .values()
                .filter(|w| {
                    w.new_formula.is_none()
                        && plan.parsed.cell_kinds.get(&w.coord) == Some(&CellFormulaKind::Normal)
                })
                .filter_map(|w| Some((plan.desc.sheet_id.clone()?, w.coord.to_a1())))
        })
        .collect();
    if !dropped_formulas.is_empty()
        && let Some(path) = calc_chain_part(&archive)
    {
        let xml = read_utf8_part(&archive, &path, limits)?;
        if let Some(updated) = drop_calc_chain_entries(&xml, &path, &dropped_formulas)? {
            archive.replace_entry(&path, updated.as_bytes())?;
            updated_xml_by_part.insert(path, updated.into_bytes());
        }
    }

    // Stored results of dependent formulas are now old. Ask the spreadsheet app to
    // recalculate; the flag also lets our own reader warn about stale values.
    let has_formulas = wrote_formula
        || wb.features.has_calc_chain
        || wb
            .sheets
            .iter()
            .filter_map(|s| original_parts.get(&s.part_path))
            .any(|xml| contains_formula_tag(xml));
    if has_formulas {
        let path = resolve_workbook_path(&archive, limits)?;
        let xml = read_utf8_part(&archive, &path, limits)?;
        if let Some(updated) = request_full_recalc(&xml, &path)? {
            archive.replace_entry(&path, updated.as_bytes())?;
            updated_xml_by_part.insert(path, updated.into_bytes());
        }
    }

    let staged_bytes = archive.write_bytes()?;

    let mut part_changes = Vec::with_capacity(archive.entries().len());
    for entry in archive.entries() {
        let before_sha = original_parts.get(&entry.name).map(|b| hash_bytes(b));
        if let Some(after_bytes) = updated_xml_by_part.get(&entry.name) {
            part_changes.push(PartChange {
                part_path: entry.name.clone(),
                action: PartAction::Modified,
                before_sha256: before_sha,
                after_sha256: Some(hash_bytes(after_bytes)),
            });
        } else {
            part_changes.push(PartChange {
                part_path: entry.name.clone(),
                action: PartAction::Preserved,
                before_sha256: before_sha.clone(),
                after_sha256: before_sha,
            });
        }
    }

    // Surface explicit limitation diagnostics whenever formulas or passthrough features apply.
    if wrote_formula {
        diagnostics.push(
            Diagnostic::warning(
                "xlsx_formula_recalculation_unsupported",
                "Formula(s) were written verbatim without running a formula recalculation engine; cached formula values are cleared unless explicitly supplied.",
            )
            .with_suggestion(
                "Open the saved workbook in a spreadsheet engine to recalculate cached formula values",
            ),
        );
    } else if has_formulas || touched_sheet_with_formulas {
        diagnostics.push(
            Diagnostic::warning(
                "xlsx_formula_recalculation_unsupported",
                "Formula results that depend on this change are not recalculated here and stay at their old values. The workbook is marked to recalculate when opened.",
            )
            .with_suggestion(
                "Open and save the workbook in a spreadsheet app before relying on totals. LibreOffice may need a manual hard recalculation (Ctrl+Shift+F9)",
            ),
        );
    }
    if !wb.features.chart_parts.is_empty() || !wb.features.pivot_parts.is_empty() {
        diagnostics.push(Diagnostic::info(
            "xlsx_charts_pivots_passthrough",
            "Charts and/or pivot table parts are preserved byte-identical without refreshing their caches.",
        ));
    }
    if touched_conditional_formatting {
        diagnostics.push(Diagnostic::info(
            "xlsx_conditional_formatting_passthrough",
            "Conditional formatting rules on modified sheet(s) are preserved byte-identical without re-evaluating formatting conditions.",
        ));
    }

    let mut proposal = EditProposal::build(
        FormatKind::Xlsx,
        target_path.to_path_buf(),
        bytes,
        staged_bytes,
        operations_applied,
        previews,
        part_changes,
    );
    proposal.diagnostics = diagnostics;
    Ok(proposal)
}

fn load_sheet_plan<'a>(
    archive: &ZipArchive,
    wb: &ParsedWorkbook,
    sheet_name: &str,
    limits: &crate::office::capability::PackageLimits,
    plans_by_part: &'a mut BTreeMap<String, SheetEditPlan>,
) -> OfficeResult<&'a mut SheetEditPlan> {
    let desc = wb
        .sheets
        .iter()
        .find(|s| s.name == sheet_name)
        .or_else(|| {
            wb.sheets
                .iter()
                .find(|s| s.name.eq_ignore_ascii_case(sheet_name))
        })
        .ok_or_else(|| {
            OfficeError::target_not_found(
                FormatKind::Xlsx,
                format!("Worksheet '{sheet_name}' not found in workbook"),
            )
        })?
        .clone();

    if !plans_by_part.contains_key(&desc.part_path) {
        let original_xml = read_utf8_part(archive, &desc.part_path, limits)?;
        let parsed = parse_worksheet(archive, &desc, wb, limits)?;
        plans_by_part.insert(
            desc.part_path.clone(),
            SheetEditPlan {
                desc: desc.clone(),
                original_xml,
                parsed,
                writes: BTreeMap::new(),
            },
        );
    }
    Ok(plans_by_part
        .get_mut(&desc.part_path)
        .expect("inserted above"))
}

fn ensure_cell_editable(
    plan: &SheetEditPlan,
    coord: CellCoord,
    touched_cells: &mut BTreeSet<(String, CellCoord)>,
) -> OfficeResult<()> {
    if plan.parsed.protected {
        return Err(OfficeError::format_limitation(
            FormatKind::Xlsx,
            sheet_protection_limitation(&plan.desc.name),
        ));
    }
    if matches!(
        plan.parsed.cell_kinds.get(&coord),
        Some(CellFormulaKind::Shared | CellFormulaKind::Array)
    ) {
        return Err(OfficeError::format_limitation(
            FormatKind::Xlsx,
            shared_array_formula_limitation(&plan.desc.name, coord),
        ));
    }
    if let Some((start, end)) = plan.parsed.merged.iter().find(|(start, end)| {
        coord != *start
            && (start.row..=end.row).contains(&coord.row)
            && (start.col..=end.col).contains(&coord.col)
    }) {
        return Err(OfficeError::invalid_operation(format!(
            "Cell {}!{} is hidden inside the merged range {}:{}",
            plan.desc.name,
            coord.to_a1(),
            start.to_a1(),
            end.to_a1()
        ))
        .with_format(FormatKind::Xlsx)
        .with_suggestion(format!("Edit {} instead", start.to_a1())));
    }
    if !touched_cells.insert((plan.desc.part_path.clone(), coord)) {
        return Err(OfficeError::invalid_operation(format!(
            "Overlapping edit targets cell {}!{} more than once in the same batch",
            plan.desc.name,
            coord.to_a1()
        ))
        .with_format(FormatKind::Xlsx));
    }
    Ok(())
}

/// Text edits see only a formula's stored result, so they would silently replace the
/// formula with a constant. That has to be asked for explicitly with `SetCell`.
fn refuse_formula_text_edit(plan: &SheetEditPlan, coord: CellCoord) -> OfficeResult<()> {
    let is_formula = matches!(
        plan.parsed.cell_kinds.get(&coord),
        Some(kind) if *kind != CellFormulaKind::None
    );
    if is_formula {
        return Err(OfficeError::invalid_operation(format!(
            "Cell {}!{} holds a formula; a text edit would replace it with a fixed value",
            plan.desc.name,
            coord.to_a1()
        ))
        .with_format(FormatKind::Xlsx)
        .with_suggestion(
            "Use set_cell with a new formula, or with a value to replace the formula",
        ));
    }
    Ok(())
}

/// Keep a cell's type when its new text still reads as that type, so an edited
/// number stays a number that formulas can use.
fn retype_like(existing: Option<&CellValue>, new_text: &str) -> CellValue {
    let retyped = match existing {
        Some(CellValue::Number(_)) => parse_plain_number(new_text).map(CellValue::Number),
        Some(CellValue::Bool(_)) => match new_text {
            t if t.eq_ignore_ascii_case("true") => Some(CellValue::Bool(true)),
            t if t.eq_ignore_ascii_case("false") => Some(CellValue::Bool(false)),
            _ => None,
        },
        Some(CellValue::DateTime(_)) if is_iso_date(new_text) => {
            Some(CellValue::DateTime(new_text.to_owned()))
        }
        _ => None,
    };
    retyped.unwrap_or_else(|| CellValue::Text(new_text.to_owned()))
}

/// Accept only plain decimal notation. Codes such as `007` stay text.
fn parse_plain_number(text: &str) -> Option<f64> {
    let digits = text.strip_prefix('-').unwrap_or(text);
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, "0"));
    let all_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !all_digits(whole) || !all_digits(fraction) || (whole.len() > 1 && whole.starts_with('0')) {
        return None;
    }
    text.parse::<f64>().ok().filter(|n| n.is_finite())
}

/// `YYYY-MM-DD`, optionally followed by `THH:MM:SS` with a fraction.
fn is_iso_date(text: &str) -> bool {
    let (date, time) = match text.split_once('T') {
        Some((date, time)) => (date, Some(time)),
        None => (text, None),
    };
    let field = |s: &str, len: usize, min: u32, max: u32| {
        s.len() == len
            && s.bytes().all(|b| b.is_ascii_digit())
            && s.parse::<u32>().is_ok_and(|n| (min..=max).contains(&n))
    };
    let mut parts = date.split('-');
    let (Some(y), Some(m), Some(d), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    if !field(y, 4, 1900, 9999) || !field(m, 2, 1, 12) {
        return false;
    }
    let year = y.parse::<u32>().unwrap_or_default();
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    let last_day = match m {
        "02" if leap => 29,
        "02" => 28,
        "04" | "06" | "09" | "11" => 30,
        _ => 31,
    };
    if !field(d, 2, 1, last_day) {
        return false;
    }
    let Some(time) = time else { return true };
    let (clock, fraction) = time.split_once('.').unwrap_or((time, "0"));
    let mut parts = clock.split(':');
    let (Some(h), Some(min), Some(s), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    field(h, 2, 0, 23)
        && field(min, 2, 0, 59)
        && field(s, 2, 0, 59)
        && !fraction.is_empty()
        && fraction.bytes().all(|b| b.is_ascii_digit())
}

fn type_change_warning(
    plan: &SheetEditPlan,
    coord: CellCoord,
    new_value: &CellValue,
) -> Option<Diagnostic> {
    let old_type = match plan.parsed.cells.get(&coord).map(|c| &c.value) {
        Some(CellValue::Number(_)) => "number",
        Some(CellValue::DateTime(_)) => "date",
        Some(CellValue::Bool(_)) => "true/false value",
        _ => return None,
    };
    if !matches!(new_value, CellValue::Text(_)) {
        return None;
    }
    Some(
        Diagnostic::warning(
            "xlsx_cell_type_changed",
            format!(
                "Cell {}!{} changes from a {old_type} to text; formulas may ignore it.",
                plan.desc.name,
                coord.to_a1()
            ),
        )
        .with_anchor(Anchor::SheetCell {
            sheet: plan.desc.name.clone(),
            coord,
        })
        .with_suggestion("Use set_cell with a typed value to keep the cell numeric"),
    )
}

pub(super) fn calc_chain_part(archive: &ZipArchive) -> Option<String> {
    archive
        .entries()
        .iter()
        .find(|entry| entry.name.eq_ignore_ascii_case("xl/calcChain.xml"))
        .map(|entry| entry.name.clone())
}

/// `<f>` in any namespace prefix. False positives only add a recalculation request.
fn contains_formula_tag(xml: &[u8]) -> bool {
    xml.windows(3)
        .any(|w| matches!(w[0], b'<' | b':') && w[1] == b'f' && matches!(w[2], b'>' | b' ' | b'/'))
}

/// Remove the given `(sheetId, A1)` entries. Returns `None` when none are listed.
pub(super) fn drop_calc_chain_entries(
    xml: &str,
    part_name: &str,
    dropped: &BTreeSet<(String, String)>,
) -> OfficeResult<Option<String>> {
    let root = parse_xml(xml, part_name)?;
    let entries: Vec<&XmlNode> = root.children_named("c").collect();
    let mut out = String::with_capacity(xml.len());
    let mut cursor = 0usize;
    let mut kept = 0usize;
    let mut sheet_id = String::new();
    // An entry without `i` belongs to the same sheet as the entry before it, so the
    // id has to move along when the entry that states it is removed.
    let mut id_was_removed = false;
    for entry in &entries {
        let states_id = entry.attr("i").is_some();
        if let Some(id) = entry.attr("i") {
            sheet_id = id.to_owned();
            id_was_removed = false;
        }
        let key = (
            sheet_id.clone(),
            entry.attr("r").unwrap_or_default().to_owned(),
        );
        if dropped.contains(&key) {
            out.push_str(&xml[cursor..entry.span.0]);
            cursor = entry.span.1;
            id_was_removed |= states_id;
            continue;
        }
        kept += 1;
        if id_was_removed {
            let after_name = entry.span.0 + 1 + entry.raw_name.len();
            out.push_str(&xml[cursor..after_name]);
            out.push_str(&format!(" i=\"{}\"", escape_attr(&sheet_id)));
            cursor = after_name;
            id_was_removed = false;
        }
    }
    if kept == entries.len() {
        return Ok(None);
    }
    if kept == 0 {
        return Err(OfficeError::invalid_operation(
            "This edit removes the workbook's last formula, which needs a calculation-chain rebuild",
        )
        .with_format(FormatKind::Xlsx)
        .with_suggestion("Replace the formula in a spreadsheet app instead"));
    }
    out.push_str(&xml[cursor..]);
    Ok(Some(out))
}

/// Set `fullCalcOnLoad="1"` in `workbook.xml`. Returns `None` when already set.
pub(super) fn request_full_recalc(xml: &str, part_name: &str) -> OfficeResult<Option<String>> {
    let root = parse_xml(xml, part_name)?;
    let (at, end, text) = if let Some(calc) = root.child("calcPr") {
        if matches!(calc.attr("fullCalcOnLoad"), Some("1" | "true")) {
            return Ok(None);
        }
        let tag_end = calc.inner_span.map_or(calc.span.1, |(start, _)| start);
        let tag = &xml[calc.span.0..tag_end];
        let name_end = 1 + calc.raw_name.len();
        // Drop an existing `fullCalcOnLoad="0"` first: XML forbids duplicate attributes.
        let mut attrs = tag[name_end..].to_owned();
        if let Some(at) = attrs.find("fullCalcOnLoad")
            && let Some(open) = attrs[at..].find(['"', '\'']).map(|i| at + i)
            && let Some(close) = attrs[open + 1..]
                .find(char::from(attrs.as_bytes()[open]))
                .map(|i| open + 1 + i)
        {
            attrs.replace_range(at..=close, "");
        }
        let updated = format!("{} fullCalcOnLoad=\"1\"{attrs}", &tag[..name_end]);
        (calc.span.0, tag_end, updated)
    } else {
        // Schema order: calcPr follows these elements and precedes everything else.
        let previous = root
            .children
            .iter()
            .rfind(|c| {
                matches!(
                    c.local_name.as_str(),
                    "sheets" | "functionGroups" | "externalReferences" | "definedNames"
                )
            })
            .ok_or_else(|| {
                OfficeError::malformed(
                    FormatKind::Xlsx,
                    format!("Missing <sheets> element in '{part_name}'"),
                )
            })?;
        let prefix = root
            .raw_name
            .rsplit_once(':')
            .map_or_else(String::new, |(p, _)| format!("{p}:"));
        (
            previous.span.1,
            previous.span.1,
            format!("<{prefix}calcPr fullCalcOnLoad=\"1\"/>"),
        )
    };
    Ok(Some(format!("{}{text}{}", &xml[..at], &xml[end..])))
}

fn validate_cell_value(value: &CellValue) -> OfficeResult<()> {
    if let CellValue::Number(n) = value
        && !n.is_finite()
    {
        return Err(
            OfficeError::invalid_operation("Numeric cell value must be finite")
                .with_format(FormatKind::Xlsx),
        );
    }
    Ok(())
}

fn existing_matches(
    existing: Option<&SheetCell>,
    new_val: &CellValue,
    new_formula: Option<&str>,
) -> bool {
    match existing {
        None => new_val.is_empty() && new_formula.is_none(),
        Some(cell) => cell.value == *new_val && cell.formula.as_deref() == new_formula,
    }
}

fn format_cell_repr(cell: Option<&SheetCell>) -> String {
    match cell {
        None => String::new(),
        Some(c) => format_new_repr(&c.value, c.formula.as_deref()),
    }
}

fn format_new_repr(value: &CellValue, formula: Option<&str>) -> String {
    let val_str = value.display_text();
    match (formula, val_str.is_empty()) {
        (Some(f), true) => f.to_owned(),
        (Some(f), false) => format!("{f} (cached: {val_str})"),
        (None, _) => val_str,
    }
}

/// Surgically patch `<sheetData>` (and optionally expand `<dimension ref="..."/>`)
/// inside `xml`, leaving every untouched `<row>`, untouched `<c>`, and all XML
/// outside `<sheetData>` byte-for-byte identical.
fn patch_worksheet_xml(
    xml: &str,
    part_name: &str,
    writes: &BTreeMap<CellCoord, PlannedCellWrite>,
    styles: &StyleTable,
) -> OfficeResult<String> {
    let root = parse_xml(xml, part_name)?;
    let sheet_data = root.child("sheetData").ok_or_else(|| {
        OfficeError::malformed(
            FormatKind::Xlsx,
            format!("Missing <sheetData> element in '{part_name}'"),
        )
    })?;

    // Group writes by 1-based row number.
    let mut writes_by_row: BTreeMap<u32, Vec<&PlannedCellWrite>> = BTreeMap::new();
    for write in writes.values() {
        writes_by_row
            .entry(write.coord.row)
            .or_default()
            .push(write);
    }

    // Build replacement text slices as `(start_byte, end_byte, replacement)` and apply in order.
    let mut replacements: Vec<(usize, usize, String)> = Vec::new();

    // Optional `<dimension ref="..."/>` expansion when new cells fall outside old bounding box.
    if let Some(dim_node) = root.child("dimension")
        && let Some(old_ref) = dim_node.attr("ref")
        && let Ok((old_start, old_end)) = CellCoord::parse_a1_range(old_ref)
    {
        let mut new_start = old_start;
        let mut new_end = old_end;
        for coord in writes.keys() {
            new_start.row = new_start.row.min(coord.row);
            new_start.col = new_start.col.min(coord.col);
            new_end.row = new_end.row.max(coord.row);
            new_end.col = new_end.col.max(coord.col);
        }
        if new_start != old_start || new_end != old_end {
            let new_ref = if new_start == new_end {
                new_start.to_a1()
            } else {
                format!("{}:{}", new_start.to_a1(), new_end.to_a1())
            };
            let old_dim_slice = &xml[dim_node.span.0..dim_node.span.1];
            let needle = format!("ref=\"{old_ref}\"");
            let needle_single = format!("ref='{old_ref}'");
            if let Some(patched_dim) = old_dim_slice
                .contains(&needle)
                .then(|| old_dim_slice.replacen(&needle, &format!("ref=\"{new_ref}\""), 1))
                .or_else(|| {
                    old_dim_slice.contains(&needle_single).then(|| {
                        old_dim_slice.replacen(&needle_single, &format!("ref='{new_ref}'"), 1)
                    })
                })
            {
                replacements.push((dim_node.span.0, dim_node.span.1, patched_dim));
            }
        }
    }

    // Build new `<sheetData>` surgical replacement.
    let new_sheet_data = rebuild_sheet_data(xml, sheet_data, &writes_by_row, part_name, styles)?;
    replacements.push((sheet_data.span.0, sheet_data.span.1, new_sheet_data));

    replacements.sort_by_key(|(s, _, _)| *s);
    let mut out = String::with_capacity(xml.len() + 256);
    let mut cursor = 0usize;
    for (start, end, repl) in replacements {
        out.push_str(&xml[cursor..start]);
        out.push_str(&repl);
        cursor = end;
    }
    out.push_str(&xml[cursor..]);
    Ok(out)
}

fn xml_ns_prefix(raw_name: &str) -> String {
    raw_name
        .rsplit_once(':')
        .map_or_else(String::new, |(p, _)| format!("{p}:"))
}

fn rebuild_sheet_data(
    xml: &str,
    sheet_data: &XmlNode,
    writes_by_row: &BTreeMap<u32, Vec<&PlannedCellWrite>>,
    part_name: &str,
    styles: &StyleTable,
) -> OfficeResult<String> {
    let prefix = xml_ns_prefix(&sheet_data.raw_name);
    // Handle self-closing `<sheetData/>` / `<x:sheetData/>`.
    let Some((inner_start, inner_end)) = sheet_data.inner_span else {
        let self_close = &xml[sheet_data.span.0..sheet_data.span.1];
        let open_prefix = self_close
            .strip_suffix("/>")
            .unwrap_or(self_close)
            .trim_end();
        let mut out = String::from(open_prefix);
        out.push('>');
        for (&row_num, row_writes) in writes_by_row {
            let row_xml = render_new_row(&prefix, row_num, row_writes);
            if !row_xml.is_empty() {
                out.push_str(&row_xml);
            }
        }
        out.push_str(&format!("</{}>", sheet_data.raw_name));
        return Ok(out);
    };

    // Preserve exact `<sheetData ...>` opening tag and `</sheetData>` closing tag.
    let open_tag = &xml[sheet_data.span.0..inner_start];
    let close_tag = &xml[inner_end..sheet_data.span.1];

    let existing_rows: Vec<(u32, &XmlNode)> = {
        let mut list = Vec::new();
        let mut implicit_row = 0u32;
        for row_node in sheet_data.children_named("row") {
            let r = match row_node.attr("r") {
                Some(v) => v.parse::<u32>().map_err(|_| {
                    OfficeError::malformed(
                        FormatKind::Xlsx,
                        format!("Invalid row index '{v}' in '{part_name}'"),
                    )
                })?,
                None => implicit_row.saturating_add(1),
            };
            implicit_row = r;
            list.push((r, row_node));
        }
        list
    };

    let pending_rows: Vec<(u32, &Vec<&PlannedCellWrite>)> =
        writes_by_row.iter().map(|(&r, w)| (r, w)).collect();
    let mut pending_idx = 0usize;

    let mut out = String::with_capacity(sheet_data.span.1 - sheet_data.span.0 + 256);
    out.push_str(open_tag);
    let mut cursor = inner_start;

    for (row_num, row_node) in &existing_rows {
        // Insert any new rows whose row number precedes `row_num`.
        while pending_idx < pending_rows.len() && pending_rows[pending_idx].0 < *row_num {
            let (new_r, new_writes) = pending_rows[pending_idx];
            out.push_str(&xml[cursor..row_node.span.0]);
            cursor = row_node.span.0;
            out.push_str(&render_new_row(&prefix, new_r, new_writes));
            pending_idx += 1;
        }

        if pending_idx < pending_rows.len() && pending_rows[pending_idx].0 == *row_num {
            let (_, row_writes) = pending_rows[pending_idx];
            out.push_str(&xml[cursor..row_node.span.0]);
            let patched_row =
                patch_existing_row(xml, &prefix, *row_num, row_node, row_writes, styles)?;
            out.push_str(&patched_row);
            cursor = row_node.span.1;
            pending_idx += 1;
        }
        // Untouched rows remain untouched between `cursor` and next edit/end!
    }

    // Flush remaining untouched suffix of `<sheetData>` inner XML, then append any rows after last existing row.
    out.push_str(&xml[cursor..inner_end]);
    while pending_idx < pending_rows.len() {
        let (new_r, new_writes) = pending_rows[pending_idx];
        out.push_str(&render_new_row(&prefix, new_r, new_writes));
        pending_idx += 1;
    }

    out.push_str(close_tag);
    Ok(out)
}

fn patch_existing_row(
    xml: &str,
    prefix: &str,
    row_num: u32,
    row_node: &XmlNode,
    writes: &[&PlannedCellWrite],
    styles: &StyleTable,
) -> OfficeResult<String> {
    let mut sorted_writes: Vec<&PlannedCellWrite> = writes.to_vec();
    sorted_writes.sort_by_key(|w| w.coord.col);

    // Self-closing `<row r="N" .../>` -> expand opening tag cleanly.
    let Some((inner_start, inner_end)) = row_node.inner_span else {
        let self_close = &xml[row_node.span.0..row_node.span.1];
        let open_prefix = self_close.strip_suffix("/>").unwrap_or(self_close);
        let mut out = String::from(open_prefix);
        out.push('>');
        for w in &sorted_writes {
            if let Some(cell_xml) = render_cell_xml(prefix, w, None, false) {
                out.push_str(&cell_xml);
            }
        }
        out.push_str(&format!("</{}>", row_node.raw_name));
        return Ok(out);
    };

    let open_tag = &xml[row_node.span.0..inner_start];
    let close_tag = &xml[inner_end..row_node.span.1];

    let mut existing_cells = Vec::new();
    let mut implicit_col = 0u32;
    for cell_node in row_node.children_named("c") {
        let coord = match cell_node.attr("r") {
            Some(a1) => CellCoord::parse_a1(a1)?,
            None => {
                implicit_col = implicit_col.saturating_add(1);
                CellCoord::new(row_num, implicit_col)?
            }
        };
        implicit_col = coord.col;
        existing_cells.push((coord.col, cell_node));
    }

    let mut w_idx = 0usize;
    let mut out = String::with_capacity(row_node.span.1 - row_node.span.0 + 128);
    out.push_str(open_tag);
    let mut cursor = inner_start;

    for (idx, (col, cell_node)) in existing_cells.iter().enumerate() {
        while w_idx < sorted_writes.len() && sorted_writes[w_idx].coord.col < *col {
            out.push_str(&xml[cursor..cell_node.span.0]);
            cursor = cell_node.span.0;
            if let Some(cell_xml) = render_cell_xml(prefix, sorted_writes[w_idx], None, false) {
                out.push_str(&cell_xml);
            }
            w_idx += 1;
        }
        if w_idx < sorted_writes.len() && sorted_writes[w_idx].coord.col == *col {
            out.push_str(&xml[cursor..cell_node.span.0]);
            let preserved_style = cell_node.attr("s").filter(|s| {
                if matches!(sorted_writes[w_idx].new_value, CellValue::Number(_))
                    && let Ok(idx) = s.parse::<usize>()
                    && styles.is_date_style(idx)
                {
                    return false;
                }
                true
            });
            // Keep an explicit `<c r="..."/>` placeholder when any following sibling
            // lacks `r="..."` so clearing this cell never shifts later columns left.
            let following_implicit = existing_cells[idx + 1..]
                .iter()
                .any(|(_, sibling)| sibling.attr("r").is_none());
            if let Some(cell_xml) = render_cell_xml(
                prefix,
                sorted_writes[w_idx],
                preserved_style,
                following_implicit,
            ) {
                out.push_str(&cell_xml);
            }
            cursor = cell_node.span.1;
            w_idx += 1;
        }
    }

    out.push_str(&xml[cursor..inner_end]);
    while w_idx < sorted_writes.len() {
        if let Some(cell_xml) = render_cell_xml(prefix, sorted_writes[w_idx], None, false) {
            out.push_str(&cell_xml);
        }
        w_idx += 1;
    }

    out.push_str(close_tag);
    Ok(out)
}

fn render_new_row(prefix: &str, row_num: u32, writes: &[&PlannedCellWrite]) -> String {
    let mut sorted: Vec<&PlannedCellWrite> = writes.to_vec();
    sorted.sort_by_key(|w| w.coord.col);
    let mut cells_xml = String::new();
    for w in sorted {
        if let Some(c) = render_cell_xml(prefix, w, None, false) {
            cells_xml.push_str(&c);
        }
    }
    if cells_xml.is_empty() {
        return String::new();
    }
    format!("<{prefix}row r=\"{row_num}\">{cells_xml}</{prefix}row>")
}

fn render_cell_xml(
    prefix: &str,
    write: &PlannedCellWrite,
    preserved_style: Option<&str>,
    keep_empty_stub: bool,
) -> Option<String> {
    let a1 = write.coord.to_a1();
    let style_attr = preserved_style
        .map(|s| format!(" s=\"{}\"", escape_attr(s)))
        .unwrap_or_default();

    if let Some(formula) = &write.new_formula {
        let expr = escape_text(strip_formula_prefix(formula));
        if !write.explicit_cached_value || write.new_value.is_empty() {
            return Some(format!(
                "<{prefix}c r=\"{a1}\"{style_attr}><{prefix}f>{expr}</{prefix}f></{prefix}c>"
            ));
        }
        return match &write.new_value {
            CellValue::Empty => Some(format!(
                "<{prefix}c r=\"{a1}\"{style_attr}><{prefix}f>{expr}</{prefix}f></{prefix}c>"
            )),
            CellValue::Number(n) => Some(format!(
                "<{prefix}c r=\"{a1}\"{style_attr}><{prefix}f>{expr}</{prefix}f><{prefix}v>{n}</{prefix}v></{prefix}c>"
            )),
            CellValue::Bool(b) => Some(format!(
                "<{prefix}c r=\"{a1}\"{style_attr} t=\"b\"><{prefix}f>{expr}</{prefix}f><{prefix}v>{}</{prefix}v></{prefix}c>",
                if *b { "1" } else { "0" }
            )),
            CellValue::Error(e) => Some(format!(
                "<{prefix}c r=\"{a1}\"{style_attr} t=\"e\"><{prefix}f>{expr}</{prefix}f><{prefix}v>{}</{prefix}v></{prefix}c>",
                escape_text(e)
            )),
            CellValue::Text(s) => Some(format!(
                "<{prefix}c r=\"{a1}\"{style_attr} t=\"str\"><{prefix}f>{expr}</{prefix}f><{prefix}v>{}</{prefix}v></{prefix}c>",
                escape_text(s)
            )),
            CellValue::DateTime(dt) => Some(format!(
                "<{prefix}c r=\"{a1}\"{style_attr} t=\"d\"><{prefix}f>{expr}</{prefix}f><{prefix}v>{}</{prefix}v></{prefix}c>",
                escape_text(dt)
            )),
        };
    }

    match &write.new_value {
        CellValue::Empty => {
            // Preserve style-only cell stub or implicit-coordinate anchor; otherwise omit.
            (preserved_style.is_some() || keep_empty_stub)
                .then(|| format!("<{prefix}c r=\"{a1}\"{style_attr}/>"))
        }
        CellValue::Text(s) => {
            let needs_space = s.starts_with(char::is_whitespace)
                || s.ends_with(char::is_whitespace)
                || s.contains('\n');
            let space_attr = if needs_space {
                " xml:space=\"preserve\""
            } else {
                ""
            };
            Some(format!(
                "<{prefix}c r=\"{a1}\"{style_attr} t=\"inlineStr\"><{prefix}is><{prefix}t{space_attr}>{}</{prefix}t></{prefix}is></{prefix}c>",
                escape_text(s)
            ))
        }
        CellValue::Number(n) => Some(format!(
            "<{prefix}c r=\"{a1}\"{style_attr}><{prefix}v>{n}</{prefix}v></{prefix}c>"
        )),
        CellValue::Bool(b) => Some(format!(
            "<{prefix}c r=\"{a1}\"{style_attr} t=\"b\"><{prefix}v>{}</{prefix}v></{prefix}c>",
            if *b { "1" } else { "0" }
        )),
        CellValue::Error(e) => Some(format!(
            "<{prefix}c r=\"{a1}\"{style_attr} t=\"e\"><{prefix}v>{}</{prefix}v></{prefix}c>",
            escape_text(e)
        )),
        CellValue::DateTime(dt) => Some(format!(
            "<{prefix}c r=\"{a1}\"{style_attr} t=\"d\"><{prefix}v>{}</{prefix}v></{prefix}c>",
            escape_text(dt)
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::office::backend::DocumentBackend;
    use crate::office::model::{DocumentContent, ReadOptions};
    use crate::office::xlsx::XlsxBackend;

    fn minimal_xlsx(sheet1_xml: &str) -> Vec<u8> {
        let content_types = r#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
</Types>"#;
        let root_rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#;
        let workbook = r#"<?xml version="1.0" encoding="UTF-8"?>
<x:workbook xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <x:sheets><x:sheet name="Data" sheetId="1" r:id="rId1"/></x:sheets>
</x:workbook>"#;
        let wb_rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
</Relationships>"#;
        ZipArchive::build_from_parts([
            ("[Content_Types].xml", content_types.as_bytes(), false),
            ("_rels/.rels", root_rels.as_bytes(), false),
            ("xl/workbook.xml", workbook.as_bytes(), false),
            ("xl/_rels/workbook.xml.rels", wb_rels.as_bytes(), false),
            ("xl/worksheets/sheet1.xml", sheet1_xml.as_bytes(), false),
        ])
        .unwrap()
    }

    #[test]
    fn namespace_prefixed_worksheet_preserves_prefix_and_verifies_roundtrip() {
        let sheet = r#"<?xml version="1.0" encoding="UTF-8"?>
<x:worksheet xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <x:sheetData>
    <x:row r="1"><x:c r="A1"><x:v>10</x:v></x:c></x:row>
  </x:sheetData>
</x:worksheet>"#;
        let orig = minimal_xlsx(sheet);
        let backend = XlsxBackend;
        let batch = EditBatch::new(vec![
            EditOperation::SetCell {
                sheet: "Data".into(),
                coord: CellCoord::parse_a1("A1").unwrap(),
                value: Some(CellValue::Text("Updated".into())),
                formula: None,
            },
            EditOperation::SetCell {
                sheet: "Data".into(),
                coord: CellCoord::parse_a1("B2").unwrap(),
                value: Some(CellValue::Number(42.0)),
                formula: Some("=21*2".into()),
            },
        ]);
        let proposal = backend
            .propose_edit_bytes(&orig, Path::new("ns.xlsx"), &batch)
            .unwrap();
        let updated = proposal.proposed_bytes().unwrap();

        let limits = backend.capabilities().limits;
        let zip = ZipArchive::parse(updated, &limits).unwrap();
        let xml = String::from_utf8(zip.read_entry("xl/worksheets/sheet1.xml", &limits).unwrap())
            .unwrap();
        assert!(xml.contains("<x:c r=\"A1\" t=\"inlineStr\"><x:is><x:t>Updated</x:t></x:is></x:c>"), "{xml}");
        assert!(xml.contains("<x:row r=\"2\"><x:c r=\"B2\"><x:f>21*2</x:f><x:v>42</x:v></x:c></x:row>"), "{xml}");
        assert!(!xml.contains("<row "), "must not emit unprefixed <row>: {xml}");
        assert!(!xml.contains("<c "), "must not emit unprefixed <c>: {xml}");

        let rt = backend.verify_round_trip(&orig, updated, &proposal).unwrap();
        assert!(rt.passed, "round-trip failed: {rt:?}");
    }

    #[test]
    fn self_closing_prefixed_sheet_data_expands_with_prefix() {
        let sheet = r#"<?xml version="1.0" encoding="UTF-8"?>
<x:worksheet xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><x:sheetData/></x:worksheet>"#;
        let orig = minimal_xlsx(sheet);
        let backend = XlsxBackend;
        let proposal = backend
            .propose_edit_bytes(
                &orig,
                Path::new("empty.xlsx"),
                &EditBatch::single(EditOperation::SetCell {
                    sheet: "Data".into(),
                    coord: CellCoord::parse_a1("A1").unwrap(),
                    value: Some(CellValue::Number(7.0)),
                    formula: None,
                }),
            )
            .unwrap();
        let updated = proposal.proposed_bytes().unwrap();
        let limits = backend.capabilities().limits;
        let zip = ZipArchive::parse(updated, &limits).unwrap();
        let xml = String::from_utf8(zip.read_entry("xl/worksheets/sheet1.xml", &limits).unwrap())
            .unwrap();
        assert!(
            xml.contains("<x:sheetData><x:row r=\"1\"><x:c r=\"A1\"><x:v>7</x:v></x:c></x:row></x:sheetData>"),
            "{xml}"
        );
        let rt = backend.verify_round_trip(&orig, updated, &proposal).unwrap();
        assert!(rt.passed, "round-trip failed: {rt:?}");
    }

    #[test]
    fn clearing_implicit_coordinate_cell_emits_placeholder_and_preserves_siblings() {
        let sheet = r#"<?xml version="1.0" encoding="UTF-8"?>
<x:worksheet xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <x:sheetData>
    <x:row r="1"><x:c><x:v>10</x:v></x:c><x:c><x:v>20</x:v></x:c><x:c><x:v>30</x:v></x:c></x:row>
  </x:sheetData>
</x:worksheet>"#;
        let orig = minimal_xlsx(sheet);
        let backend = XlsxBackend;
        let proposal = backend
            .propose_edit_bytes(
                &orig,
                Path::new("implicit.xlsx"),
                &EditBatch::single(EditOperation::SetCell {
                    sheet: "Data".into(),
                    coord: CellCoord::parse_a1("A1").unwrap(),
                    value: Some(CellValue::Empty),
                    formula: None,
                }),
            )
            .unwrap();
        let updated = proposal.proposed_bytes().unwrap();

        let limits = backend.capabilities().limits;
        let zip = ZipArchive::parse(updated, &limits).unwrap();
        let xml = String::from_utf8(zip.read_entry("xl/worksheets/sheet1.xml", &limits).unwrap())
            .unwrap();
        assert!(
            xml.contains("<x:c r=\"A1\"/><x:c><x:v>20</x:v></x:c><x:c><x:v>30</x:v></x:c>"),
            "{xml}"
        );

        let rt = backend.verify_round_trip(&orig, updated, &proposal).unwrap();
        assert!(rt.passed, "round-trip failed: {rt:?}");

        let doc = backend
            .read_bytes(updated, Some(Path::new("implicit.xlsx")), &ReadOptions::default())
            .unwrap();
        let DocumentContent::Workbook { sheets, .. } = doc.content else {
            panic!("expected workbook");
        };
        assert!(sheets[0].cell_a1("A1").unwrap().is_none());
        assert_eq!(
            sheets[0].cell_a1("B1").unwrap().unwrap().value,
            CellValue::Number(20.0)
        );
        assert_eq!(
            sheets[0].cell_a1("C1").unwrap().unwrap().value,
            CellValue::Number(30.0)
        );
    }
}
