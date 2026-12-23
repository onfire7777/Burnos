//! OOXML workbook, relationship, shared-string, style, comment, and worksheet parser.

use crate::hash_bytes;
use crate::office::capability::{
    CapabilityOp, Diagnostic, FormatCapabilities, FormatKind, Limitation, LimitationSeverity,
    PackageLimits,
};
use crate::office::error::{OfficeError, OfficeResult};
use crate::office::model::{
    Anchor, CellCoord, CellValue, Document, DocumentContent, DocumentMetadata, ReadOptions, Sheet,
    SheetCell, clip_preview,
};
use crate::office::xlsx::xml::{XmlNode, parse_xml};
use crate::office::xlsx::zip::ZipArchive;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Hard upper bound on populated cells extracted per read to guard memory.
const MAX_CELLS_PER_READ: usize = 200_000;

/// Metadata for a single worksheet resolved from `xl/workbook.xml` + rels.
#[derive(Clone, Debug)]
pub(super) struct SheetDescriptor {
    pub(super) name: String,
    pub(super) index: usize,
    pub(super) part_path: String,
    /// `sheetId` from `workbook.xml`, which `calcChain.xml` entries refer to.
    pub(super) sheet_id: Option<String>,
}

/// Workbook-level structural features and limitations detected during inspection.
#[derive(Clone, Debug, Default)]
pub(super) struct WorkbookFeatures {
    pub(super) has_macros: bool,
    pub(super) macro_parts: Vec<String>,
    pub(super) chart_parts: Vec<String>,
    pub(super) pivot_parts: Vec<String>,
    pub(super) drawing_parts: Vec<String>,
    pub(super) has_calc_chain: bool,
    pub(super) has_workbook_protection: bool,
    pub(super) has_external_links: bool,
    pub(super) date1904: bool,
    pub(super) active_sheet: Option<String>,
    /// The workbook asks to be recalculated when opened, so stored results may be old.
    pub(super) recalc_on_load: bool,
}

/// Resolved number-format lookup derived from `xl/styles.xml`.
#[derive(Clone, Debug, Default)]
pub(super) struct StyleTable {
    /// Indexed by cell `s="..."` attribute (`cellXfs` index).
    xf_num_fmt_ids: Vec<u32>,
    /// Custom `numFmtId -> formatCode` map.
    custom_formats: BTreeMap<u32, String>,
}

impl StyleTable {
    pub(super) fn format_code_for_style(&self, style_idx: usize) -> Option<String> {
        let num_fmt_id = *self.xf_num_fmt_ids.get(style_idx)?;
        if let Some(custom) = self.custom_formats.get(&num_fmt_id) {
            return Some(custom.clone());
        }
        builtin_num_fmt(num_fmt_id).map(str::to_owned)
    }

    pub(super) fn is_date_style(&self, style_idx: usize) -> bool {
        let Some(&num_fmt_id) = self.xf_num_fmt_ids.get(style_idx) else {
            return false;
        };
        if matches!(num_fmt_id, 14..=22 | 45..=47) {
            return true;
        }
        if let Some(code) = self.custom_formats.get(&num_fmt_id) {
            return format_code_is_datetime(code);
        }
        false
    }
}

/// Parsed workbook structure shared between reading, editing, and verification.
#[derive(Clone, Debug)]
pub(super) struct ParsedWorkbook {
    pub(super) metadata: DocumentMetadata,
    pub(super) sheets: Vec<SheetDescriptor>,
    pub(super) shared_strings: Vec<String>,
    pub(super) styles: StyleTable,
    pub(super) features: WorkbookFeatures,
    pub(super) workbook_diagnostics: Vec<Diagnostic>,
}

/// Raw parsed worksheet metadata (before applying `ReadOptions` filtering).
#[derive(Clone, Debug)]
pub(super) struct ParsedSheet {
    pub(super) cells: BTreeMap<CellCoord, SheetCell>,
    pub(super) cell_kinds: BTreeMap<CellCoord, CellFormulaKind>,
    pub(super) used_range: Option<(CellCoord, CellCoord)>,
    pub(super) total_rows: Option<u32>,
    pub(super) total_cols: Option<u32>,
    pub(super) protected: bool,
    pub(super) has_conditional_formatting: bool,
    pub(super) has_formulas: bool,
    /// Merged ranges as `(top-left, bottom-right)`.
    pub(super) merged: Vec<(CellCoord, CellCoord)>,
    pub(super) diagnostics: Vec<Diagnostic>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CellFormulaKind {
    None,
    Normal,
    Shared,
    Array,
}

/// Parse the workbook package metadata, sheet index, shared strings, styles, and
/// feature inventory from `archive`.
pub(super) fn parse_workbook_shell(
    bytes: &[u8],
    archive: &ZipArchive,
    limits: &PackageLimits,
) -> OfficeResult<ParsedWorkbook> {
    let mut features = WorkbookFeatures::default();
    let mut workbook_diagnostics = Vec::new();

    // Inventory package-level parts to surface explicit passthrough / blocking features.
    for entry in archive.entries() {
        let lower = entry.name.to_ascii_lowercase();
        if lower.ends_with("vbaproject.bin") || lower.contains("/vbaproject") {
            features.has_macros = true;
            features.macro_parts.push(entry.name.clone());
        } else if lower.starts_with("xl/charts/") && lower.ends_with(".xml") {
            features.chart_parts.push(entry.name.clone());
        } else if (lower.starts_with("xl/pivottables/") || lower.starts_with("xl/pivotcache/"))
            && lower.ends_with(".xml")
        {
            features.pivot_parts.push(entry.name.clone());
        } else if lower.starts_with("xl/drawings/") && lower.ends_with(".xml") {
            features.drawing_parts.push(entry.name.clone());
        } else if lower == "xl/calcchain.xml" {
            features.has_calc_chain = true;
        }
    }

    // Check [Content_Types].xml for macro-enabled workbook markers.
    if archive.contains("[Content_Types].xml") {
        let ct_xml = read_utf8_part(archive, "[Content_Types].xml", limits)?;
        if ct_xml.contains("sheet.macroEnabled.main+xml")
            || ct_xml.contains("application/vnd.ms-office.vbaProject")
        {
            features.has_macros = true;
        }
    }

    let workbook_path = resolve_workbook_path(archive, limits)?;
    let wb_xml = read_utf8_part(archive, &workbook_path, limits)?;
    let wb_root = parse_xml(&wb_xml, &workbook_path)?;
    if wb_root.local_name != "workbook" {
        return Err(OfficeError::malformed(
            FormatKind::Xlsx,
            format!("Expected <workbook> root element in '{workbook_path}'"),
        ));
    }

    if let Some(wb_pr) = wb_root.child("workbookPr")
        && matches!(wb_pr.attr("date1904"), Some("1" | "true" | "TRUE"))
    {
        features.date1904 = true;
    }
    features.recalc_on_load = wb_root
        .child("calcPr")
        .and_then(|pr| pr.attr("fullCalcOnLoad"))
        .is_some_and(|v| matches!(v, "1" | "true"));
    if wb_root.child("workbookProtection").is_some() {
        features.has_workbook_protection = true;
        workbook_diagnostics.push(Diagnostic::info(
            "xlsx_workbook_protection_present",
            "Workbook declares workbook-level protection; workbook structure is preserved untouched.",
        ));
    }
    if wb_root.child("externalReferences").is_some() {
        features.has_external_links = true;
        workbook_diagnostics.push(Diagnostic::info(
            "xlsx_external_links_passthrough",
            "Workbook references external workbooks; external link parts are preserved untouched without fetching remote data.",
        ));
    }

    let active_tab_index = wb_root
        .child("bookViews")
        .and_then(|bv| bv.child("workbookView"))
        .and_then(|v| v.attr("activeTab"))
        .and_then(|s| s.parse::<usize>().ok());

    let wb_rels_path = rels_path_for_part(&workbook_path);
    let wb_rels = if archive.contains(&wb_rels_path) {
        parse_relationships(archive, &wb_rels_path, &workbook_path, limits)?
    } else {
        BTreeMap::new()
    };

    let sheets_node = wb_root.child("sheets").ok_or_else(|| {
        OfficeError::malformed(
            FormatKind::Xlsx,
            format!("Missing <sheets> element in '{workbook_path}'"),
        )
    })?;

    let mut sheets = Vec::new();
    let mut seen_names = BTreeSet::new();
    for sheet_el in sheets_node.children_named("sheet") {
        let name = sheet_el
            .attr("name")
            .ok_or_else(|| {
                OfficeError::malformed(FormatKind::Xlsx, "Worksheet entry missing 'name' attribute")
            })?
            .to_owned();
        if !seen_names.insert(name.to_ascii_lowercase()) {
            return Err(OfficeError::malformed(
                FormatKind::Xlsx,
                format!("Duplicate worksheet name '{name}' in workbook"),
            ));
        }
        let rid = sheet_el
            .attr("r:id")
            .or_else(|| sheet_el.attr("id"))
            .ok_or_else(|| {
                OfficeError::malformed(
                    FormatKind::Xlsx,
                    format!("Worksheet '{name}' missing relationship id"),
                )
            })?;
        let rel = wb_rels.get(rid).ok_or_else(|| {
            OfficeError::malformed(
                FormatKind::Xlsx,
                format!("Worksheet '{name}' references unknown relationship '{rid}'"),
            )
        })?;
        if !archive.contains(&rel.target) {
            return Err(OfficeError::malformed(
                FormatKind::Xlsx,
                format!(
                    "Worksheet '{name}' target '{}' is missing from archive",
                    rel.target
                ),
            ));
        }
        let index = sheets.len();
        sheets.push(SheetDescriptor {
            name,
            index,
            part_path: rel.target.clone(),
            sheet_id: sheet_el.attr("sheetId").map(str::to_owned),
        });
    }

    features.active_sheet = active_tab_index
        .and_then(|idx| sheets.get(idx))
        .or_else(|| sheets.first())
        .map(|s| s.name.clone());

    // Locate sharedStrings and styles via relationships first, then standard paths.
    let shared_strings_path = wb_rels
        .values()
        .find(|r| r.rel_type.ends_with("/sharedStrings"))
        .map(|r| r.target.clone())
        .or_else(|| {
            archive
                .contains("xl/sharedStrings.xml")
                .then(|| "xl/sharedStrings.xml".to_owned())
        });
    let shared_strings = match shared_strings_path {
        Some(ref path) if archive.contains(path) => parse_shared_strings(archive, path, limits)?,
        _ => Vec::new(),
    };

    let styles_path = wb_rels
        .values()
        .find(|r| r.rel_type.ends_with("/styles"))
        .map(|r| r.target.clone())
        .or_else(|| {
            archive
                .contains("xl/styles.xml")
                .then(|| "xl/styles.xml".to_owned())
        });
    let styles = match styles_path {
        Some(ref path) if archive.contains(path) => parse_styles(archive, path, limits)?,
        _ => StyleTable::default(),
    };

    let mut metadata = parse_metadata(archive, limits)?;
    metadata.file_size_bytes = bytes.len() as u64;
    metadata.sha256 = hash_bytes(bytes);
    metadata.sheet_count = Some(sheets.len());

    // Emit explicit workbook-level limitation diagnostics.
    if features.has_macros {
        workbook_diagnostics.push(
            Diagnostic::warning(
                "xlsx_macros_unsupported",
                format!(
                    "Workbook contains VBA macros ({}); macros are ignored on read and edits are blocked.",
                    if features.macro_parts.is_empty() {
                        "macro-enabled workbook".to_owned()
                    } else {
                        features.macro_parts.join(", ")
                    }
                ),
            )
            .with_suggestion(
                "Save a macro-free .xlsx copy before proposing edits; VBA projects are never executed or rewritten",
            ),
        );
    }
    if !features.chart_parts.is_empty() || !features.pivot_parts.is_empty() {
        let mut parts = Vec::new();
        if !features.chart_parts.is_empty() {
            parts.push(format!("{} chart(s)", features.chart_parts.len()));
        }
        if !features.pivot_parts.is_empty() {
            parts.push(format!("{} pivot part(s)", features.pivot_parts.len()));
        }
        workbook_diagnostics.push(Diagnostic::info(
            "xlsx_charts_pivots_passthrough",
            format!(
                "Workbook contains {}; these XML parts are preserved untouched rather than edited.",
                parts.join(" and ")
            ),
        ));
    }
    if !features.drawing_parts.is_empty() {
        workbook_diagnostics.push(Diagnostic::info(
            "xlsx_drawings_passthrough",
            format!(
                "Workbook contains {} drawing part(s); drawing XML is preserved untouched on round trip.",
                features.drawing_parts.len()
            ),
        ));
    }

    Ok(ParsedWorkbook {
        metadata,
        sheets,
        shared_strings,
        styles,
        features,
        workbook_diagnostics,
    })
}

/// Read a complete [`Document`] from `bytes` honoring `options` and `limits`.
pub(super) fn read_xlsx_document(
    bytes: &[u8],
    path: Option<&Path>,
    options: &ReadOptions,
    capabilities: FormatCapabilities,
) -> OfficeResult<Document> {
    let limits = capabilities.limits.clone();
    if let Some((start, end)) = options.cell_range
        && (start.row > end.row || start.col > end.col)
    {
        return Err(OfficeError::invalid_operation(format!(
            "Invalid cell_range: start {} is after end {}",
            start.to_a1(),
            end.to_a1()
        ))
        .with_format(FormatKind::Xlsx));
    }

    let archive = ZipArchive::parse(bytes, &limits)?;
    // Validate total uncompressed bounds across the whole archive up front so
    // zip bombs hidden in unvisited entries are still rejected deterministically.
    let _ = archive.inflate_all(&limits)?;

    let wb = parse_workbook_shell(bytes, &archive, &limits)?;
    let selected_sheets: Vec<&SheetDescriptor> = match &options.sheet {
        Some(want) => {
            let found = wb
                .sheets
                .iter()
                .find(|s| s.name == *want)
                .or_else(|| wb.sheets.iter().find(|s| s.name.eq_ignore_ascii_case(want)))
                .ok_or_else(|| {
                    OfficeError::target_not_found(
                        FormatKind::Xlsx,
                        format!("Worksheet '{want}' not found in workbook"),
                    )
                })?;
            vec![found]
        }
        None => wb.sheets.iter().collect(),
    };

    let mut out_sheets = Vec::with_capacity(selected_sheets.len());
    let mut diagnostics = wb.workbook_diagnostics.clone();
    let mut any_truncated = false;
    let mut any_formula = false;

    for desc in selected_sheets {
        let parsed = parse_worksheet(&archive, desc, &wb, &limits)?;
        diagnostics.extend(parsed.diagnostics);
        if parsed.has_formulas {
            any_formula = true;
        }

        let mut filtered_cells = BTreeMap::new();
        let mut sheet_truncated = false;
        let max_cells = options
            .max_items
            .map_or(MAX_CELLS_PER_READ, |n| n.min(MAX_CELLS_PER_READ));
        let mut dropped_by_limit = 0usize;
        let mut clipped_units = 0usize;

        for (coord, mut cell) in parsed.cells {
            if let Some((start, end)) = options.cell_range
                && (coord.row < start.row
                    || coord.row > end.row
                    || coord.col < start.col
                    || coord.col > end.col)
            {
                continue;
            }
            if filtered_cells.len() >= max_cells {
                sheet_truncated = true;
                dropped_by_limit += 1;
                continue;
            }
            if !options.include_formulas {
                cell.formula = None;
            }
            if let Some(max_chars) = options.max_chars_per_unit {
                if let CellValue::Text(ref text) = cell.value {
                    let (clipped, was_clipped) = clip_preview(text, max_chars);
                    if was_clipped {
                        cell.value = CellValue::Text(clipped);
                        clipped_units += 1;
                        sheet_truncated = true;
                    }
                }
                if let Some(ref formula) = cell.formula {
                    let (clipped, was_clipped) = clip_preview(formula, max_chars);
                    if was_clipped {
                        cell.formula = Some(clipped);
                        clipped_units += 1;
                        sheet_truncated = true;
                    }
                }
                if let Some(ref comment) = cell.comment {
                    let (clipped, was_clipped) = clip_preview(comment, max_chars);
                    if was_clipped {
                        cell.comment = Some(clipped);
                        clipped_units += 1;
                        sheet_truncated = true;
                    }
                }
            }
            filtered_cells.insert(coord, cell);
        }

        if dropped_by_limit > 0 {
            diagnostics.push(
                Diagnostic::info(
                    "xlsx_read_truncated",
                    format!(
                        "Sheet '{}' truncated to {max_cells} cell(s) ({dropped_by_limit} additional cell(s) omitted).",
                        desc.name
                    ),
                )
                .with_anchor(Anchor::Sheet {
                    sheet: desc.name.clone(),
                }),
            );
        }
        if clipped_units > 0 {
            diagnostics.push(
                Diagnostic::info(
                    "xlsx_unit_preview_clipped",
                    format!(
                        "Clipped {clipped_units} text/formula/comment value(s) in sheet '{}' to max_chars_per_unit.",
                        desc.name
                    ),
                )
                .with_anchor(Anchor::Sheet {
                    sheet: desc.name.clone(),
                }),
            );
        }
        if sheet_truncated {
            any_truncated = true;
        }

        out_sheets.push(Sheet {
            name: desc.name.clone(),
            index: desc.index,
            cells: filtered_cells,
            used_range: parsed.used_range,
            truncated: sheet_truncated,
            total_rows: parsed.total_rows,
            total_cols: parsed.total_cols,
            source_part: Some(desc.part_path.clone()),
        });
    }

    if any_formula {
        diagnostics.push(
            Diagnostic::info(
                "xlsx_formula_recalculation_unsupported",
                "Workbook contains stored formulas; formulas and cached values are returned verbatim without executing a recalculation engine.",
            )
            .with_suggestion(
                "Open the workbook in a spreadsheet engine if freshly evaluated formula results are required",
            ),
        );
    }

    if any_formula && wb.features.recalc_on_load {
        diagnostics.push(
            Diagnostic::warning(
                "xlsx_cached_values_may_be_stale",
                "This workbook is marked for recalculation when opened, so stored formula results may be out of date. Do not report them as current.",
            )
            .with_suggestion("Recalculate and save the workbook in a spreadsheet app, then read it again"),
        );
    }

    Ok(Document {
        format: FormatKind::Xlsx,
        path: path.map(Path::to_path_buf),
        metadata: wb.metadata,
        content: DocumentContent::Workbook {
            sheets: out_sheets,
            active_sheet: wb.features.active_sheet,
        },
        truncated: any_truncated,
        diagnostics,
        capabilities,
    })
}

/// Parse one worksheet XML part plus its optional comments part.
pub(super) fn parse_worksheet(
    archive: &ZipArchive,
    desc: &SheetDescriptor,
    wb: &ParsedWorkbook,
    limits: &PackageLimits,
) -> OfficeResult<ParsedSheet> {
    let xml = read_utf8_part(archive, &desc.part_path, limits)?;
    let root = parse_xml(&xml, &desc.part_path)?;
    if root.local_name != "worksheet" {
        return Err(OfficeError::malformed(
            FormatKind::Xlsx,
            format!("Expected <worksheet> root element in '{}'", desc.part_path),
        ));
    }

    let mut diagnostics = Vec::new();
    let protected = root.child("sheetProtection").is_some();
    if protected {
        diagnostics.push(
            Diagnostic::info(
                "xlsx_sheet_protection_unsupported",
                format!(
                    "Sheet '{}' declares worksheet protection; read is allowed, but editing protected sheets is blocked.",
                    desc.name
                ),
            )
            .with_anchor(Anchor::Sheet {
                sheet: desc.name.clone(),
            }),
        );
    }

    let has_conditional_formatting = root.child("conditionalFormatting").is_some()
        || root.has_descendant("conditionalFormattings");
    if has_conditional_formatting {
        diagnostics.push(
            Diagnostic::info(
                "xlsx_conditional_formatting_passthrough",
                format!(
                    "Sheet '{}' contains conditional formatting rules; conditional formatting XML is preserved untouched on round trip.",
                    desc.name
                ),
            )
            .with_anchor(Anchor::Sheet {
                sheet: desc.name.clone(),
            }),
        );
    }

    let merged = root
        .child("mergeCells")
        .into_iter()
        .flat_map(|node| node.children_named("mergeCell"))
        .filter_map(|node| node.attr("ref"))
        .filter_map(|range| CellCoord::parse_a1_range(range).ok())
        .collect();

    // Load optional worksheet comments via worksheet rels.
    let comments = load_sheet_comments(archive, &desc.part_path, limits)?;

    let mut cells = BTreeMap::new();
    let mut cell_kinds = BTreeMap::new();
    let mut min_coord: Option<CellCoord> = None;
    let mut max_coord: Option<CellCoord> = None;
    let mut has_formulas = false;
    let mut shared_formula_slave_count = 0usize;

    if let Some(sheet_data) = root.child("sheetData") {
        let mut implicit_row = 0u32;
        for row_node in sheet_data.children_named("row") {
            let row_num = match row_node.attr("r") {
                Some(r) => r.parse::<u32>().map_err(|_| {
                    OfficeError::malformed(
                        FormatKind::Xlsx,
                        format!("Invalid row index '{r}' in '{}'", desc.part_path),
                    )
                })?,
                None => implicit_row.saturating_add(1),
            };
            implicit_row = row_num;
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

                let style_idx = cell_node.attr("s").and_then(|s| s.parse::<usize>().ok());
                let number_format = style_idx.and_then(|idx| wb.styles.format_code_for_style(idx));
                let is_date = style_idx.is_some_and(|idx| wb.styles.is_date_style(idx));

                let (formula, f_kind) = match cell_node.child("f") {
                    Some(f_node) => {
                        has_formulas = true;
                        let f_type = f_node.attr("t").unwrap_or("normal");
                        let raw_formula = f_node.text.trim();
                        let kind = match f_type {
                            "shared" => CellFormulaKind::Shared,
                            "array" => CellFormulaKind::Array,
                            _ => CellFormulaKind::Normal,
                        };
                        if f_type == "shared" && raw_formula.is_empty() {
                            shared_formula_slave_count += 1;
                            (None, kind)
                        } else if raw_formula.is_empty() {
                            (None, kind)
                        } else {
                            (Some(normalize_formula_display(raw_formula)), kind)
                        }
                    }
                    None => (None, CellFormulaKind::None),
                };

                let cell_type = cell_node.attr("t").unwrap_or("n");
                let value = parse_cell_value(
                    cell_node,
                    cell_type,
                    is_date,
                    wb.features.date1904,
                    &wb.shared_strings,
                    &desc.part_path,
                )?;
                let comment = comments.get(&coord).cloned();

                cell_kinds.insert(coord, f_kind);
                if value.is_empty() && formula.is_none() && comment.is_none() {
                    continue;
                }

                update_bounds(&mut min_coord, &mut max_coord, coord);
                cells.insert(
                    coord,
                    SheetCell {
                        coord,
                        value,
                        formula,
                        number_format,
                        comment,
                    },
                );
            }
        }
    }

    if shared_formula_slave_count > 0 {
        diagnostics.push(
            Diagnostic::warning(
                "xlsx_shared_formula_expansion_unsupported",
                format!(
                    "Sheet '{}' contains {shared_formula_slave_count} shared-formula follower cell(s) whose relative formula text is inherited from a master cell rather than expanded.",
                    desc.name
                ),
            )
            .with_anchor(Anchor::Sheet {
                sheet: desc.name.clone(),
            }),
        );
    }

    // Fall back to <dimension ref="..."/> if present and wider than populated cells.
    if let Some(dim_ref) = root.child("dimension").and_then(|d| d.attr("ref"))
        && let Ok((dim_start, dim_end)) = CellCoord::parse_a1_range(dim_ref)
        && min_coord.is_none()
        && !cells.is_empty()
    {
        min_coord = Some(dim_start);
        max_coord = Some(dim_end);
    }

    let used_range = match (min_coord, max_coord) {
        (Some(min), Some(max)) => Some((min, max)),
        _ => None,
    };
    let total_rows = used_range.map(|(_, max)| max.row);
    let total_cols = used_range.map(|(_, max)| max.col);

    Ok(ParsedSheet {
        cells,
        cell_kinds,
        used_range,
        total_rows,
        total_cols,
        protected,
        has_conditional_formatting,
        has_formulas,
        merged,
        diagnostics,
    })
}

fn update_bounds(min: &mut Option<CellCoord>, max: &mut Option<CellCoord>, c: CellCoord) {
    *min = Some(match *min {
        Some(cur) => CellCoord {
            row: cur.row.min(c.row),
            col: cur.col.min(c.col),
        },
        None => c,
    });
    *max = Some(match *max {
        Some(cur) => CellCoord {
            row: cur.row.max(c.row),
            col: cur.col.max(c.col),
        },
        None => c,
    });
}

fn parse_cell_value(
    cell_node: &XmlNode,
    cell_type: &str,
    is_date_style: bool,
    date1904: bool,
    shared_strings: &[String],
    part_name: &str,
) -> OfficeResult<CellValue> {
    match cell_type {
        "s" => {
            let Some(v_node) = cell_node.child("v") else {
                return Ok(CellValue::Empty);
            };
            let idx = v_node.text.trim().parse::<usize>().map_err(|_| {
                OfficeError::malformed(
                    FormatKind::Xlsx,
                    format!(
                        "Invalid shared string index '{}' in '{part_name}'",
                        v_node.text.trim()
                    ),
                )
            })?;
            let text = shared_strings.get(idx).ok_or_else(|| {
                OfficeError::malformed(
                    FormatKind::Xlsx,
                    format!(
                        "Shared string index {idx} out of bounds (table len {}) in '{part_name}'",
                        shared_strings.len()
                    ),
                )
            })?;
            Ok(CellValue::Text(text.clone()))
        }
        "inlineStr" => {
            let Some(is_node) = cell_node.child("is") else {
                return Ok(CellValue::Empty);
            };
            Ok(CellValue::Text(collect_ooxml_text(is_node)))
        }
        "str" => match cell_node.child("v") {
            Some(v_node) => Ok(CellValue::Text(v_node.text.clone())),
            None => Ok(CellValue::Empty),
        },
        "b" => {
            let Some(v_node) = cell_node.child("v") else {
                return Ok(CellValue::Empty);
            };
            match v_node.text.trim() {
                "1" | "true" | "TRUE" => Ok(CellValue::Bool(true)),
                "0" | "false" | "FALSE" => Ok(CellValue::Bool(false)),
                other => Err(OfficeError::malformed(
                    FormatKind::Xlsx,
                    format!("Invalid boolean cell value '{other}' in '{part_name}'"),
                )),
            }
        }
        "e" => match cell_node.child("v") {
            Some(v_node) => Ok(CellValue::Error(v_node.text.trim().to_owned())),
            None => Ok(CellValue::Empty),
        },
        "d" => match cell_node.child("v") {
            Some(v_node) => Ok(CellValue::DateTime(v_node.text.trim().to_owned())),
            None => Ok(CellValue::Empty),
        },
        _ => {
            let Some(v_node) = cell_node.child("v") else {
                return Ok(CellValue::Empty);
            };
            let raw = v_node.text.trim();
            if raw.is_empty() {
                return Ok(CellValue::Empty);
            }
            let num = raw.parse::<f64>().map_err(|_| {
                OfficeError::malformed(
                    FormatKind::Xlsx,
                    format!("Invalid numeric cell value '{raw}' in '{part_name}'"),
                )
            })?;
            if !num.is_finite() {
                return Err(OfficeError::malformed(
                    FormatKind::Xlsx,
                    format!("Non-finite numeric cell value '{raw}' in '{part_name}'"),
                ));
            }
            if is_date_style && let Some(iso) = excel_serial_to_iso(num, date1904) {
                return Ok(CellValue::DateTime(iso));
            }
            Ok(CellValue::Number(num))
        }
    }
}

/// Normalize a stored OOXML `<f>` expression to BurnOS's display convention (`=...`).
pub(super) fn normalize_formula_display(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with('=') {
        trimmed.to_owned()
    } else {
        format!("={trimmed}")
    }
}

/// Strip a single leading `=` when serializing back into OOXML `<f>...</f>`.
pub(super) fn strip_formula_prefix(formula: &str) -> &str {
    let trimmed = formula.trim();
    trimmed.strip_prefix('=').unwrap_or(trimmed).trim()
}

/// Collect OOXML `<t>` text inside `<si>`, `<is>`, or `<text>` elements while
/// ignoring `<rPh>` phonetic runs and pretty-printed structural whitespace.
pub(super) fn collect_ooxml_text(node: &XmlNode) -> String {
    let mut out = String::new();
    collect_ooxml_text_rec(node, &mut out);
    out
}

fn collect_ooxml_text_rec(node: &XmlNode, out: &mut String) {
    if node.local_name == "rPh" {
        return;
    }
    if node.local_name == "t" {
        out.push_str(&node.text);
        return;
    }
    for child in &node.children {
        collect_ooxml_text_rec(child, out);
    }
}

#[derive(Clone, Debug)]
struct Relationship {
    rel_type: String,
    target: String,
}

pub(super) fn resolve_workbook_path(
    archive: &ZipArchive,
    limits: &PackageLimits,
) -> OfficeResult<String> {
    if archive.contains("_rels/.rels") {
        let root_rels = parse_relationships(archive, "_rels/.rels", "", limits)?;
        if let Some(rel) = root_rels
            .values()
            .find(|r| r.rel_type.ends_with("/officeDocument"))
        {
            if archive.contains(&rel.target) {
                return Ok(rel.target.clone());
            }
            return Err(OfficeError::malformed(
                FormatKind::Xlsx,
                format!(
                    "Root relationship officeDocument target '{}' is missing from archive",
                    rel.target
                ),
            ));
        }
    }
    if archive.contains("xl/workbook.xml") {
        return Ok("xl/workbook.xml".to_owned());
    }
    Err(OfficeError::malformed(
        FormatKind::Xlsx,
        "Archive is missing xl/workbook.xml and root officeDocument relationship",
    ))
}

fn rels_path_for_part(part_path: &str) -> String {
    match part_path.rsplit_once('/') {
        Some((dir, file)) => format!("{dir}/_rels/{file}.rels"),
        None => format!("_rels/{part_path}.rels"),
    }
}

fn parse_relationships(
    archive: &ZipArchive,
    rels_part: &str,
    owner_part: &str,
    limits: &PackageLimits,
) -> OfficeResult<BTreeMap<String, Relationship>> {
    let xml = read_utf8_part(archive, rels_part, limits)?;
    let root = parse_xml(&xml, rels_part)?;
    let base_dir = owner_part.rsplit_once('/').map_or("", |(dir, _)| dir);
    let mut map = BTreeMap::new();
    for rel in root.children_named("Relationship") {
        let Some(id) = rel.attr("Id") else {
            continue;
        };
        let Some(target) = rel.attr("Target") else {
            continue;
        };
        let target_mode = rel.attr("TargetMode").unwrap_or("Internal");
        if target_mode.eq_ignore_ascii_case("External") {
            continue;
        }
        let normalized = resolve_part_target(base_dir, target)?;
        let rel_type = rel.attr("Type").unwrap_or("").to_owned();
        map.insert(
            id.to_owned(),
            Relationship {
                rel_type,
                target: normalized,
            },
        );
    }
    Ok(map)
}

fn resolve_part_target(base_dir: &str, target: &str) -> OfficeResult<String> {
    if target.contains('\\') || target.contains(':') || target.chars().any(char::is_control) {
        return Err(OfficeError::resource_limit(
            Some(FormatKind::Xlsx),
            format!("Unsafe OOXML relationship target '{target}'"),
        ));
    }
    let mut stack: Vec<&str> = Vec::new();
    let combined = if let Some(stripped) = target.strip_prefix('/') {
        stripped.to_owned()
    } else if base_dir.is_empty() {
        target.to_owned()
    } else {
        format!("{base_dir}/{target}")
    };
    for comp in combined.split('/') {
        match comp {
            "" | "." => continue,
            ".." => {
                if stack.pop().is_none() {
                    return Err(OfficeError::resource_limit(
                        Some(FormatKind::Xlsx),
                        format!("Relationship target '{target}' escapes package root"),
                    ));
                }
            }
            part => stack.push(part),
        }
    }
    let resolved = stack.join("/");
    PackageLimits::validate_archive_entry_name(&resolved)
        .map_err(|e| e.with_format(FormatKind::Xlsx))?;
    Ok(resolved)
}

fn parse_shared_strings(
    archive: &ZipArchive,
    part_path: &str,
    limits: &PackageLimits,
) -> OfficeResult<Vec<String>> {
    let xml = read_utf8_part(archive, part_path, limits)?;
    let root = parse_xml(&xml, part_path)?;
    if root.local_name != "sst" {
        return Err(OfficeError::malformed(
            FormatKind::Xlsx,
            format!("Expected <sst> root element in '{part_path}'"),
        ));
    }
    let mut strings = Vec::new();
    for si in root.children_named("si") {
        strings.push(collect_ooxml_text(si));
    }
    Ok(strings)
}

fn parse_styles(
    archive: &ZipArchive,
    part_path: &str,
    limits: &PackageLimits,
) -> OfficeResult<StyleTable> {
    let xml = read_utf8_part(archive, part_path, limits)?;
    let root = parse_xml(&xml, part_path)?;
    let mut table = StyleTable::default();

    if let Some(num_fmts) = root.child("numFmts") {
        for nf in num_fmts.children_named("numFmt") {
            if let (Some(id_str), Some(code)) = (nf.attr("numFmtId"), nf.attr("formatCode"))
                && let Ok(id) = id_str.parse::<u32>()
            {
                table.custom_formats.insert(id, code.to_owned());
            }
        }
    }
    if let Some(cell_xfs) = root.child("cellXfs") {
        for xf in cell_xfs.children_named("xf") {
            let id = xf
                .attr("numFmtId")
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0);
            table.xf_num_fmt_ids.push(id);
        }
    }
    Ok(table)
}

fn load_sheet_comments(
    archive: &ZipArchive,
    sheet_part: &str,
    limits: &PackageLimits,
) -> OfficeResult<BTreeMap<CellCoord, String>> {
    let rels_part = rels_path_for_part(sheet_part);
    if !archive.contains(&rels_part) {
        return Ok(BTreeMap::new());
    }
    let rels = parse_relationships(archive, &rels_part, sheet_part, limits)?;
    let Some(comment_rel) = rels.values().find(|r| r.rel_type.ends_with("/comments")) else {
        return Ok(BTreeMap::new());
    };
    if !archive.contains(&comment_rel.target) {
        return Ok(BTreeMap::new());
    }
    let xml = read_utf8_part(archive, &comment_rel.target, limits)?;
    let root = parse_xml(&xml, &comment_rel.target)?;
    let mut out = BTreeMap::new();
    if let Some(list) = root.child("commentList") {
        for comment in list.children_named("comment") {
            if let (Some(a1), Some(text_node)) = (comment.attr("ref"), comment.child("text"))
                && let Ok(coord) = CellCoord::parse_a1(a1)
            {
                let text = collect_ooxml_text(text_node);
                if !text.is_empty() {
                    out.insert(coord, text);
                }
            }
        }
    }
    Ok(out)
}

fn parse_metadata(archive: &ZipArchive, limits: &PackageLimits) -> OfficeResult<DocumentMetadata> {
    let mut meta = DocumentMetadata::default();
    if archive.contains("docProps/core.xml") {
        let xml = read_utf8_part(archive, "docProps/core.xml", limits)?;
        let root = parse_xml(&xml, "docProps/core.xml")?;
        meta.title = child_non_empty(&root, "title");
        meta.author = child_non_empty(&root, "creator");
        meta.subject = child_non_empty(&root, "subject");
        meta.description = child_non_empty(&root, "description");
        meta.created = child_non_empty(&root, "created");
        meta.modified = child_non_empty(&root, "modified");
        meta.language = child_non_empty(&root, "language");
    }
    if archive.contains("docProps/app.xml") {
        let xml = read_utf8_part(archive, "docProps/app.xml", limits)?;
        if let Ok(root) = parse_xml(&xml, "docProps/app.xml") {
            if let Some(app) = child_non_empty(&root, "Application") {
                meta.custom.insert("application".into(), app);
            }
            if let Some(company) = child_non_empty(&root, "Company") {
                meta.custom.insert("company".into(), company);
            }
        }
    }
    Ok(meta)
}

fn child_non_empty(root: &XmlNode, local_name: &str) -> Option<String> {
    let text = root.child(local_name)?.collect_text(false);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

pub(super) fn read_utf8_part(
    archive: &ZipArchive,
    part_path: &str,
    limits: &PackageLimits,
) -> OfficeResult<String> {
    let raw = archive.read_entry(part_path, limits)?;
    String::from_utf8(raw).map_err(|_| {
        OfficeError::malformed(
            FormatKind::Xlsx,
            format!("OOXML part '{part_path}' is not valid UTF-8"),
        )
    })
}

fn builtin_num_fmt(id: u32) -> Option<&'static str> {
    match id {
        0 => Some("General"),
        1 => Some("0"),
        2 => Some("0.00"),
        3 => Some("#,##0"),
        4 => Some("#,##0.00"),
        9 => Some("0%"),
        10 => Some("0.00%"),
        11 => Some("0.00E+00"),
        14 => Some("yyyy-mm-dd"),
        15 => Some("d-mmm-yy"),
        16 => Some("d-mmm"),
        17 => Some("mmm-yy"),
        18 => Some("h:mm AM/PM"),
        19 => Some("h:mm:ss AM/PM"),
        20 => Some("h:mm"),
        21 => Some("h:mm:ss"),
        22 => Some("yyyy-mm-dd hh:mm"),
        45 => Some("mm:ss"),
        46 => Some("[h]:mm:ss"),
        47 => Some("mmss.0"),
        49 => Some("@"),
        _ => None,
    }
}

fn format_code_is_datetime(code: &str) -> bool {
    // Strip quoted literals and bracketed locale/color tokens before checking date/time letters.
    let mut in_quotes = false;
    let mut in_brackets = false;
    let mut escaped = false;
    let mut cleaned = String::new();
    for ch in code.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '"' => in_quotes = !in_quotes,
            '[' if !in_quotes => in_brackets = true,
            ']' if !in_quotes => in_brackets = false,
            _ if !in_quotes && !in_brackets => cleaned.push(ch.to_ascii_lowercase()),
            _ => {}
        }
    }
    let has_date_token =
        cleaned.contains("yy") || cleaned.contains("dd") || cleaned.contains("mmm");
    let has_time_token = cleaned.contains("hh")
        || cleaned.contains("h:m")
        || cleaned.contains("m:s")
        || cleaned.contains("am/pm");
    has_date_token || has_time_token
}

fn excel_serial_to_iso(serial: f64, date1904: bool) -> Option<String> {
    if !serial.is_finite() || serial < 0.0 || serial > 2_958_466.0 {
        return None;
    }
    let whole_days = serial.floor() as i64;
    let frac = serial - serial.floor();
    let mut secs = (frac * 86_400.0).round() as i64;
    let mut extra_day = 0i64;
    if secs >= 86_400 {
        secs -= 86_400;
        extra_day = 1;
    }

    // Excel's 1900 date system includes the non-existent 1900-02-29 at serial 60.
    if !date1904 && whole_days == 60 {
        return if secs > 0 {
            let h = secs / 3600;
            let m = (secs % 3600) / 60;
            let s = secs % 60;
            Some(format!("1900-02-29T{h:02}:{m:02}:{s:02}"))
        } else {
            Some("1900-02-29".to_owned())
        };
    }

    // Unix epoch (1970-01-01) is 25_569 in the 1900 system (post-Feb 29, 1900)
    // and 24_107 in the 1904 system.
    let days_since_unix = if date1904 {
        whole_days - 24_107 + extra_day
    } else if whole_days < 60 {
        whole_days - 25_568 + extra_day
    } else {
        whole_days - 25_569 + extra_day
    };

    let (year, month, day) = civil_from_days(days_since_unix);
    if secs > 0 {
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        let s = secs % 60;
        Some(format!(
            "{year:04}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}"
        ))
    } else {
        Some(format!("{year:04}-{month:02}-{day:02}"))
    }
}

/// Howard Hinnant's exact civil calendar conversion from days since 1970-01-01.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

/// Build the blocking limitation error for macro-enabled workbooks on edit.
pub(super) fn macros_blocking_limitation() -> Limitation {
    Limitation::new(
        "xlsx_macros_unsupported",
        "Macros (XLSM)",
        LimitationSeverity::Blocking,
        "Macro-enabled workbooks (.xlsm) and VBA projects are not executed or edited.",
    )
    .affecting([CapabilityOp::ProposeEdit, CapabilityOp::ApplyEdit])
    .with_fallback("Save a macro-free .xlsx copy before proposing edits")
}

/// Build the blocking limitation error for protected worksheets on edit.
pub(super) fn sheet_protection_limitation(sheet: &str) -> Limitation {
    Limitation::new(
        "xlsx_sheet_protection_unsupported",
        "Protected worksheets",
        LimitationSeverity::Blocking,
        format!("Worksheet '{sheet}' is protected (<sheetProtection>) and cannot be edited without removing protection."),
    )
    .affecting([CapabilityOp::EditSheetCell, CapabilityOp::EditSheetFormula])
    .with_fallback("Unprotect the worksheet in a spreadsheet application before editing")
}

/// Build the blocking limitation error for editing a cell belonging to a shared/array formula.
pub(super) fn shared_array_formula_limitation(sheet: &str, coord: CellCoord) -> Limitation {
    Limitation::new(
        "xlsx_shared_or_array_formula_edit_unsupported",
        "Shared and array formulas",
        LimitationSeverity::Blocking,
        format!(
            "Cell {sheet}!{} participates in a shared or array formula; editing it in place would corrupt sibling formula cells.",
            coord.to_a1()
        ),
    )
    .affecting([CapabilityOp::EditSheetCell, CapabilityOp::EditSheetFormula])
    .with_fallback("Convert the shared/array formula to standard cell formulas before editing")
}
