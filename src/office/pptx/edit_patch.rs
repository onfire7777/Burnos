//! Reviewable bounded PPTX edit proposals, exact XML slice patching, and
//! OOXML round-trip verification.

use crate::hash_bytes;
use crate::office::backend::{
    DocumentBackend, default_verify_round_trip, validate_batch_capabilities,
};
use crate::office::capability::{
    CapabilityOp, Diagnostic, FormatCapabilities, FormatKind, Limitation, LimitationSeverity,
};
use crate::office::edit::{
    ChangePreview, EditBatch, EditOperation, EditProposal, PartAction, PartChange, RoundTripCheck,
    RoundTripReport,
};
use crate::office::error::{OfficeError, OfficeResult};
use crate::office::model::{Anchor, DocumentContent, ReadOptions, SlideShapeKind};
use crate::office::pptx::model_parse::{
    ParsedShape, extract_paragraph_text, extract_tx_body_paragraphs, find_notes_body_tx_body,
    index_package, parse_slide_shapes,
};
use crate::office::pptx::xml::{
    BytePatch, XmlElement, apply_byte_patches, escape_xml_text, parse_xml, verify_untouched_slices,
};
use crate::office::pptx::zip::ZipPackage;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

const MAX_EDIT_TEXT_BYTES: usize = 256 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum TargetKey {
    SlideShapeWhole {
        slide_index: usize,
        shape_id: String,
    },
    SlideShapeParagraph {
        slide_index: usize,
        shape_id: String,
        paragraph_index: usize,
    },
    SlideTableCell {
        slide_index: usize,
        shape_id: String,
        row: usize,
        col: usize,
    },
    SlideNotes {
        slide_index: usize,
    },
    Metadata {
        key: String,
    },
}

struct PlannedPartPatch {
    part_path: String,
    byte_patch: BytePatch,
}

/// Compute a reviewable [`EditProposal`] for a PPTX archive without touching disk.
pub(crate) fn propose_pptx_edit(
    bytes: &[u8],
    target_path: &Path,
    batch: &EditBatch,
    caps: &FormatCapabilities,
) -> OfficeResult<EditProposal> {
    validate_batch_capabilities(caps, batch)?;
    let pkg = ZipPackage::parse(bytes, &caps.limits)?;
    let index = index_package(&pkg)?;

    let mut claimed_targets: BTreeSet<TargetKey> = BTreeSet::new();
    let mut part_patches: BTreeMap<String, Vec<BytePatch>> = BTreeMap::new();
    let mut previews: Vec<ChangePreview> = Vec::new();
    let mut diagnostics: Vec<Diagnostic> = Vec::new();
    let mut slide_text_changed = false;

    for op in &batch.operations {
        match op {
            EditOperation::ReplaceText {
                anchor,
                expected,
                new_text,
            } => {
                check_text_budget(new_text)?;
                let maybe_patch = plan_replace_on_anchor(
                    &pkg,
                    &index,
                    caps,
                    anchor,
                    expected.as_deref(),
                    None,
                    new_text,
                    &mut claimed_targets,
                    &mut previews,
                    &mut diagnostics,
                    &mut slide_text_changed,
                )?;
                if let Some(pp) = maybe_patch {
                    part_patches
                        .entry(pp.part_path)
                        .or_default()
                        .push(pp.byte_patch);
                }
            }
            EditOperation::ReplaceSubstring {
                anchor,
                old_text,
                new_text,
            } => {
                if old_text.is_empty() {
                    return Err(OfficeError::invalid_operation(
                        "ReplaceSubstring old_text cannot be empty",
                    )
                    .with_format(FormatKind::Pptx));
                }
                check_text_budget(new_text)?;
                let maybe_patch = plan_replace_on_anchor(
                    &pkg,
                    &index,
                    caps,
                    anchor,
                    None,
                    Some(old_text.as_str()),
                    new_text,
                    &mut claimed_targets,
                    &mut previews,
                    &mut diagnostics,
                    &mut slide_text_changed,
                )?;
                if let Some(pp) = maybe_patch {
                    part_patches
                        .entry(pp.part_path)
                        .or_default()
                        .push(pp.byte_patch);
                }
            }
            EditOperation::SetSlideNotes { slide_index, notes } => {
                check_text_budget(notes)?;
                let anchor = Anchor::SlideNotes {
                    slide_index: *slide_index,
                };
                let maybe_patch = plan_replace_on_anchor(
                    &pkg,
                    &index,
                    caps,
                    &anchor,
                    None,
                    None,
                    notes,
                    &mut claimed_targets,
                    &mut previews,
                    &mut diagnostics,
                    &mut slide_text_changed,
                )?;
                if let Some(pp) = maybe_patch {
                    part_patches
                        .entry(pp.part_path)
                        .or_default()
                        .push(pp.byte_patch);
                }
            }
            EditOperation::SetMetadata { key, value } => {
                check_text_budget(value)?;
                let anchor = Anchor::Metadata { key: key.clone() };
                let maybe_patch = plan_replace_on_anchor(
                    &pkg,
                    &index,
                    caps,
                    &anchor,
                    None,
                    None,
                    value,
                    &mut claimed_targets,
                    &mut previews,
                    &mut diagnostics,
                    &mut slide_text_changed,
                )?;
                if let Some(pp) = maybe_patch {
                    part_patches
                        .entry(pp.part_path)
                        .or_default()
                        .push(pp.byte_patch);
                }
            }
            _ => {
                return Err(OfficeError::unsupported_operation(
                    FormatKind::Pptx,
                    op.required_capability(),
                    caps.limitation_by_code("pptx_slide_structure_edit_unsupported")
                        .cloned(),
                ));
            }
        }
    }

    // No-op: return original archive bytes unchanged rather than re-encoding.
    if part_patches.is_empty() {
        let part_changes = pkg
            .entries
            .iter()
            .map(|e| {
                let sha = pkg.part(&e.name).map(hash_bytes);
                PartChange {
                    part_path: e.name.clone(),
                    action: PartAction::Preserved,
                    before_sha256: sha.clone(),
                    after_sha256: sha,
                }
            })
            .collect();
        let mut proposal = EditProposal::build(
            FormatKind::Pptx,
            target_path.to_path_buf(),
            bytes,
            bytes.to_vec(),
            0,
            Vec::new(),
            part_changes,
        );
        proposal.diagnostics = diagnostics;
        return Ok(proposal);
    }

    let mut overrides: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for (part_path, mut patches) in part_patches {
        let orig_xml = pkg.part_utf8(&part_path)?.ok_or_else(|| {
            OfficeError::malformed(
                FormatKind::Pptx,
                format!("Missing XML part '{part_path}' during edit staging"),
            )
        })?;
        let updated_xml = apply_byte_patches(orig_xml, &mut patches)?;
        // Validate updated XML is well-formed before repacking.
        let _ = parse_xml(&updated_xml, &part_path)?;
        overrides.insert(part_path, updated_xml.into_bytes());
    }

    let staged_bytes = pkg.write_with_overrides(&overrides)?;
    let part_changes = pkg
        .entries
        .iter()
        .map(|e| {
            let before_sha = pkg.part(&e.name).map(hash_bytes);
            if let Some(updated_plain) = overrides.get(&e.name) {
                PartChange {
                    part_path: e.name.clone(),
                    action: PartAction::Modified,
                    before_sha256: before_sha,
                    after_sha256: Some(hash_bytes(updated_plain)),
                }
            } else {
                PartChange {
                    part_path: e.name.clone(),
                    action: PartAction::Preserved,
                    before_sha256: before_sha.clone(),
                    after_sha256: before_sha,
                }
            }
        })
        .collect();

    if slide_text_changed && let Some(lim) = caps.limitation_by_code("pptx_relayout_unsupported") {
        diagnostics.push(Diagnostic::from_limitation(lim));
    }

    let mut proposal = EditProposal::build(
        FormatKind::Pptx,
        target_path.to_path_buf(),
        bytes,
        staged_bytes,
        previews.len(),
        previews,
        part_changes,
    );
    proposal.diagnostics = diagnostics;
    Ok(proposal)
}

#[allow(clippy::too_many_arguments)]
fn plan_replace_on_anchor(
    pkg: &ZipPackage,
    index: &crate::office::pptx::model_parse::PptxPackageIndex,
    caps: &FormatCapabilities,
    anchor: &Anchor,
    expected: Option<&str>,
    substring_old: Option<&str>,
    new_text: &str,
    claimed: &mut BTreeSet<TargetKey>,
    previews: &mut Vec<ChangePreview>,
    diagnostics: &mut Vec<Diagnostic>,
    slide_text_changed: &mut bool,
) -> OfficeResult<Option<PlannedPartPatch>> {
    match anchor {
        Anchor::SlideShape {
            slide_index,
            shape_id,
            paragraph_index,
        } => {
            let slide_ref = get_slide_ref(index, *slide_index)?;
            claim_shape_target(claimed, *slide_index, shape_id, *paragraph_index)?;
            let slide_xml = pkg.part_utf8(&slide_ref.slide_part)?.ok_or_else(|| {
                OfficeError::malformed(
                    FormatKind::Pptx,
                    format!("Missing slide part '{}'", slide_ref.slide_part),
                )
            })?;
            let slide_root = parse_xml(slide_xml, &slide_ref.slide_part)?;
            let (parsed_shapes, _) = parse_slide_shapes(&slide_root, *slide_index);
            let ps = parsed_shapes
                .iter()
                .find(|s| s.shape.id == *shape_id)
                .ok_or_else(|| {
                    OfficeError::target_not_found(
                        FormatKind::Pptx,
                        format!("Shape '{shape_id}' not found on slide {slide_index}"),
                    )
                })?;

            validate_editable_text_shape(ps, caps)?;
            let tx_span = ps.tx_body_span.ok_or_else(|| {
                OfficeError::format_limitation(
                    FormatKind::Pptx,
                    limitation_or_default(
                        caps,
                        "pptx_slide_structure_edit_unsupported",
                        "Shape has no editable text body",
                    ),
                )
            })?;

            let tx_body = find_element_by_span(&slide_root, tx_span).ok_or_else(|| {
                OfficeError::malformed(FormatKind::Pptx, "Failed to relocate <txBody> span")
            })?;

            if let Some(p_idx) = *paragraph_index {
                if p_idx >= ps.shape.paragraphs.len() {
                    let max_idx = ps.shape.paragraphs.len().saturating_sub(1);
                    return Err(OfficeError::out_of_range(
                        FormatKind::Pptx,
                        format!(
                            "Paragraph index {p_idx} out of range for shape '{shape_id}' on slide {slide_index}"
                        ),
                        0,
                        max_idx,
                    ));
                }
                let p_el = tx_body.children_named("p").nth(p_idx).ok_or_else(|| {
                    OfficeError::malformed(FormatKind::Pptx, "Failed to relocate paragraph element")
                })?;
                let before = extract_paragraph_text(p_el);
                let after = compute_replacement_text(
                    &before,
                    expected,
                    substring_old,
                    new_text,
                    anchor,
                )?;
                if before == after {
                    return Ok(None);
                }
                if after.contains('\n') {
                    return Err(OfficeError::invalid_operation(
                        "Single-paragraph edit cannot contain newlines; target the whole shape without paragraph_index to replace multiple paragraphs",
                    )
                    .with_format(FormatKind::Pptx));
                }
                let (byte_patch, merged_runs) =
                    build_paragraph_patch(slide_xml, p_el, substring_old, new_text, &after)?;
                if merged_runs {
                    diagnostics.push(
                        Diagnostic::info(
                            "pptx_runs_consolidated",
                            "Consolidated multiple styled text runs into the first run's formatting.",
                        )
                        .with_anchor(anchor.clone()),
                    );
                }
                *slide_text_changed = true;
                previews.push(ChangePreview::from_text(
                    anchor.clone(),
                    format!("Update slide {} shape '{shape_id}' paragraph {p_idx}", slide_index + 1),
                    before,
                    after,
                ));
                Ok(Some(PlannedPartPatch {
                    part_path: slide_ref.slide_part.clone(),
                    byte_patch,
                }))
            } else {
                let before = ps.shape.paragraphs.join("\n");
                let after = compute_replacement_text(
                    &before,
                    expected,
                    substring_old,
                    new_text,
                    anchor,
                )?;
                if before == after {
                    return Ok(None);
                }
                let (byte_patch, merged_runs) =
                    build_tx_body_patch(slide_xml, tx_body, substring_old, new_text, &after)?;
                if merged_runs {
                    diagnostics.push(
                        Diagnostic::info(
                            "pptx_runs_consolidated",
                            "Consolidated multiple styled text runs into each paragraph's leading run formatting.",
                        )
                        .with_anchor(anchor.clone()),
                    );
                }
                *slide_text_changed = true;
                previews.push(ChangePreview::from_text(
                    anchor.clone(),
                    format!("Update slide {} shape '{shape_id}'", slide_index + 1),
                    before,
                    after,
                ));
                Ok(Some(PlannedPartPatch {
                    part_path: slide_ref.slide_part.clone(),
                    byte_patch,
                }))
            }
        }
        Anchor::SlideTableCell {
            slide_index,
            shape_id,
            row,
            col,
        } => {
            let slide_ref = get_slide_ref(index, *slide_index)?;
            let key = TargetKey::SlideTableCell {
                slide_index: *slide_index,
                shape_id: shape_id.clone(),
                row: *row,
                col: *col,
            };
            if !claimed.insert(key) {
                return Err(OfficeError::invalid_operation(format!(
                    "Overlapping edit operations on {}",
                    anchor.canonical()
                ))
                .with_format(FormatKind::Pptx));
            }
            let slide_xml = pkg.part_utf8(&slide_ref.slide_part)?.ok_or_else(|| {
                OfficeError::malformed(
                    FormatKind::Pptx,
                    format!("Missing slide part '{}'", slide_ref.slide_part),
                )
            })?;
            let slide_root = parse_xml(slide_xml, &slide_ref.slide_part)?;
            let (parsed_shapes, _) = parse_slide_shapes(&slide_root, *slide_index);
            let ps = parsed_shapes
                .iter()
                .find(|s| s.shape.id == *shape_id)
                .ok_or_else(|| {
                    OfficeError::target_not_found(
                        FormatKind::Pptx,
                        format!("Table shape '{shape_id}' not found on slide {slide_index}"),
                    )
                })?;
            let table = ps.shape.table.as_ref().ok_or_else(|| {
                OfficeError::invalid_operation(format!(
                    "Shape '{shape_id}' on slide {slide_index} is not a table"
                ))
                .with_format(FormatKind::Pptx)
            })?;
            if *row >= table.rows.len() {
                return Err(OfficeError::out_of_range(
                    FormatKind::Pptx,
                    format!("Row {row} out of range for table '{shape_id}'"),
                    0,
                    table.rows.len().saturating_sub(1),
                ));
            }
            if *col >= table.rows[*row].cells.len() {
                return Err(OfficeError::out_of_range(
                    FormatKind::Pptx,
                    format!("Column {col} out of range for table '{shape_id}' row {row}"),
                    0,
                    table.rows[*row].cells.len().saturating_sub(1),
                ));
            }
            let tx_span = ps
                .cell_tx_body_spans
                .get(&(*row, *col))
                .copied()
                .ok_or_else(|| {
                    OfficeError::format_limitation(
                        FormatKind::Pptx,
                        limitation_or_default(
                            caps,
                            "pptx_slide_structure_edit_unsupported",
                            "Table cell has no editable <a:txBody>",
                        ),
                    )
                })?;
            let tx_body = find_element_by_span(&slide_root, tx_span).ok_or_else(|| {
                OfficeError::malformed(FormatKind::Pptx, "Failed to relocate cell <a:txBody>")
            })?;
            let before = table.rows[*row].cells[*col].text.clone();
            let after = compute_replacement_text(
                &before,
                expected,
                substring_old,
                new_text,
                anchor,
            )?;
            if before == after {
                return Ok(None);
            }
            let (byte_patch, _) =
                build_tx_body_patch(slide_xml, tx_body, substring_old, new_text, &after)?;
            *slide_text_changed = true;
            previews.push(ChangePreview::from_text(
                anchor.clone(),
                format!(
                    "Update slide {} table '{shape_id}' cell r{row}c{col}",
                    slide_index + 1
                ),
                before,
                after,
            ));
            Ok(Some(PlannedPartPatch {
                part_path: slide_ref.slide_part.clone(),
                byte_patch,
            }))
        }
        Anchor::SlideNotes { slide_index } => {
            let slide_ref = get_slide_ref(index, *slide_index)?;
            if !claimed.insert(TargetKey::SlideNotes {
                slide_index: *slide_index,
            }) {
                return Err(OfficeError::invalid_operation(format!(
                    "Overlapping edit operations on {}",
                    anchor.canonical()
                ))
                .with_format(FormatKind::Pptx));
            }
            let notes_part = slide_ref.notes_part.as_ref().ok_or_else(|| {
                OfficeError::format_limitation(
                    FormatKind::Pptx,
                    limitation_or_default(
                        caps,
                        "pptx_slide_structure_edit_unsupported",
                        format!(
                            "Slide {} has no linked notesSlide part; creating new notes parts is not supported.",
                            slide_index + 1
                        ),
                    ),
                )
            })?;
            let notes_xml = pkg.part_utf8(notes_part)?.ok_or_else(|| {
                OfficeError::malformed(
                    FormatKind::Pptx,
                    format!("Missing linked notes part '{notes_part}'"),
                )
            })?;
            let notes_root = parse_xml(notes_xml, notes_part)?;
            let tx_body = find_notes_body_tx_body(&notes_root).ok_or_else(|| {
                OfficeError::format_limitation(
                    FormatKind::Pptx,
                    limitation_or_default(
                        caps,
                        "pptx_slide_structure_edit_unsupported",
                        format!(
                            "Slide {} notes part has no editable notes body placeholder.",
                            slide_index + 1
                        ),
                    ),
                )
            })?;
            let (paras, _) = extract_tx_body_paragraphs(tx_body);
            let before = paras.join("\n");
            let after = compute_replacement_text(
                &before,
                expected,
                substring_old,
                new_text,
                anchor,
            )?;
            if before == after {
                return Ok(None);
            }
            let (byte_patch, _) =
                build_tx_body_patch(notes_xml, tx_body, substring_old, new_text, &after)?;
            previews.push(ChangePreview::from_text(
                anchor.clone(),
                format!("Update slide {} speaker notes", slide_index + 1),
                before,
                after,
            ));
            Ok(Some(PlannedPartPatch {
                part_path: notes_part.clone(),
                byte_patch,
            }))
        }
        Anchor::Metadata { key } => {
            let norm_key = key.trim().to_ascii_lowercase();
            let xml_local = match norm_key.as_str() {
                "title" => "title",
                "author" => "creator",
                "subject" => "subject",
                "description" => "description",
                "language" => "language",
                _ => {
                    return Err(OfficeError::target_not_found(
                        FormatKind::Pptx,
                        format!(
                            "Unsupported PPTX core metadata key '{key}' (supported: title, author, subject, description, language)"
                        ),
                    ));
                }
            };
            if !claimed.insert(TargetKey::Metadata {
                key: norm_key.clone(),
            }) {
                return Err(OfficeError::invalid_operation(format!(
                    "Overlapping edit operations on metadata:{norm_key}"
                ))
                .with_format(FormatKind::Pptx));
            }
            let core_part = index.core_props_part.as_ref().ok_or_else(|| {
                OfficeError::format_limitation(
                    FormatKind::Pptx,
                    limitation_or_default(
                        caps,
                        "pptx_slide_structure_edit_unsupported",
                        "Presentation has no docProps/core.xml metadata part to update.",
                    ),
                )
            })?;
            let core_xml = pkg.part_utf8(core_part)?.ok_or_else(|| {
                OfficeError::malformed(
                    FormatKind::Pptx,
                    format!("Missing metadata part '{core_part}'"),
                )
            })?;
            let core_root = parse_xml(core_xml, core_part)?;
            let target_el = core_root.find_child(xml_local).ok_or_else(|| {
                OfficeError::target_not_found(
                    FormatKind::Pptx,
                    format!("Metadata element '{xml_local}' not present in '{core_part}'"),
                )
            })?;
            let before = target_el.direct_text();
            let after = compute_replacement_text(
                &before,
                expected,
                substring_old,
                new_text,
                anchor,
            )?;
            if before == after {
                return Ok(None);
            }
            let escaped = escape_xml_text(&after)?;
            let replacement = if let Some((inner_start, inner_end)) = target_el.inner_span() {
                let mut s = String::new();
                s.push_str(&core_xml[target_el.span.0..inner_start]);
                s.push_str(&escaped);
                s.push_str(&core_xml[inner_end..target_el.span.1]);
                s
            } else {
                // Expand self-closing <dc:title/> -> <dc:title>...</dc:title>.
                let open = core_xml[target_el.span.0..target_el.span.1]
                    .strip_suffix("/>")
                    .unwrap_or(&core_xml[target_el.span.0..target_el.span.1]);
                format!("{open}>{escaped}</{}>", target_el.raw_name)
            };
            previews.push(ChangePreview::from_text(
                anchor.clone(),
                format!("Update presentation metadata '{norm_key}'"),
                before,
                after,
            ));
            Ok(Some(PlannedPartPatch {
                part_path: core_part.clone(),
                byte_patch: BytePatch {
                    start: target_el.span.0,
                    end: target_el.span.1,
                    replacement,
                },
            }))
        }
        Anchor::Slide { .. } => Err(OfficeError::invalid_operation(
            "Target a specific SlideShape, SlideTableCell, or SlideNotes anchor rather than a whole Slide",
        )
        .with_format(FormatKind::Pptx)),
        _ => Err(OfficeError::unsupported_operation(
            FormatKind::Pptx,
            CapabilityOp::EditSlideText,
            None,
        )),
    }
}

/// Verify PPTX round-trip fidelity:
/// 1. Core hash, no-op identity, and clean re-parse checks.
/// 2. Complete ZIP member inventory & ordering preservation.
/// 3. Byte-identical uncompressed contents for every untouched archive member
///    (layouts, themes, masters, media, relationships, untouched slides/notes).
/// 4. Well-formed XML and byte-identical untouched XML slices inside every modified part.
/// 5. Content read-back check confirming every targeted anchor reflects `change.after`
///    and every untouched slide/shape/table/note remains identical.
pub(crate) fn verify_pptx_round_trip<B: DocumentBackend + ?Sized>(
    backend: &B,
    original_bytes: &[u8],
    updated_bytes: &[u8],
    proposal: &EditProposal,
) -> OfficeResult<RoundTripReport> {
    let mut report = default_verify_round_trip(backend, original_bytes, updated_bytes, proposal)?;
    let limits = backend.capabilities().limits;

    let orig_pkg = match ZipPackage::parse(original_bytes, &limits) {
        Ok(p) => p,
        Err(err) => {
            report.passed = false;
            report.checks.push(RoundTripCheck::fail(
                "zip_parse_original",
                format!("Failed to parse original PPTX package: {err}"),
            ));
            return Ok(report);
        }
    };
    let upd_pkg = match ZipPackage::parse(updated_bytes, &limits) {
        Ok(p) => p,
        Err(err) => {
            report.passed = false;
            report.checks.push(RoundTripCheck::fail(
                "zip_parse_updated",
                format!("Failed to parse updated PPTX package: {err}"),
            ));
            return Ok(report);
        }
    };

    // 1. Complete archive part inventory check.
    let orig_names = orig_pkg.part_names();
    let upd_names = upd_pkg.part_names();
    let inventory_ok = orig_names == upd_names;
    report.checks.push(if inventory_ok {
        RoundTripCheck::pass(
            "zip_part_inventory_preserved",
            format!(
                "Preserved all {} archive member(s) in order",
                orig_names.len()
            ),
        )
    } else {
        RoundTripCheck::fail(
            "zip_part_inventory_preserved",
            format!(
                "Archive part inventory changed ({} -> {} parts)",
                orig_names.len(),
                upd_names.len()
            ),
        )
    });

    // 2. Untouched archive members byte-identical check.
    let modified_parts: BTreeSet<&str> = proposal
        .part_changes
        .iter()
        .filter(|p| p.action != PartAction::Preserved)
        .map(|p| p.part_path.as_str())
        .collect();

    let mut untouched_checked = 0usize;
    let mut untouched_preserved = 0usize;
    let mut mismatched_parts = Vec::new();
    for name in &orig_names {
        if modified_parts.contains(name) {
            continue;
        }
        untouched_checked += 1;
        if orig_pkg.part(name) == upd_pkg.part(name) {
            untouched_preserved += 1;
        } else {
            mismatched_parts.push((*name).to_owned());
        }
    }
    report.untouched_parts_checked = untouched_checked;
    report.untouched_parts_preserved = untouched_preserved;
    report.checks.push(if mismatched_parts.is_empty() {
        RoundTripCheck::pass(
            "untouched_parts_byte_identical",
            format!(
                "Verified {untouched_preserved}/{untouched_checked} untouched PPTX part(s) byte-identical"
            ),
        )
    } else {
        RoundTripCheck::fail(
            "untouched_parts_byte_identical",
            format!(
                "Untouched PPTX part(s) changed unexpectedly: {}",
                mismatched_parts.join(", ")
            ),
        )
    });

    // 3. Modified XML parts: well-formedness & byte-identical untouched XML slices.
    let slice_res = verify_modified_xml_slices(&orig_pkg, &upd_pkg, &modified_parts, proposal);
    match slice_res {
        Ok(checked_count) => {
            report.checks.push(RoundTripCheck::pass(
                "modified_xml_untouched_slices_preserved",
                format!(
                    "Verified untouched XML slices byte-identical across {checked_count} modified part(s)"
                ),
            ));
        }
        Err(reason) => {
            report.checks.push(RoundTripCheck::fail(
                "modified_xml_untouched_slices_preserved",
                reason,
            ));
        }
    }

    // 4. Semantic read-back check across modified & untouched anchors.
    match verify_semantic_readback(backend, original_bytes, updated_bytes, proposal) {
        Ok(summary) => {
            report.checks.push(RoundTripCheck::pass(
                "reparse_content_matches_proposal",
                summary,
            ));
        }
        Err(reason) => {
            report.checks.push(RoundTripCheck::fail(
                "reparse_content_matches_proposal",
                reason,
            ));
        }
    }

    report.passed = report.checks.iter().all(|c| c.passed);
    Ok(report)
}

fn verify_modified_xml_slices(
    orig_pkg: &ZipPackage,
    upd_pkg: &ZipPackage,
    modified_parts: &BTreeSet<&str>,
    proposal: &EditProposal,
) -> Result<usize, String> {
    if modified_parts.is_empty() {
        return Ok(0);
    }
    let orig_index = index_package(orig_pkg).map_err(|e| e.to_string())?;
    let upd_index = index_package(upd_pkg).map_err(|e| e.to_string())?;

    // Map each modified part to the set of anchors edited inside it.
    let mut anchors_by_part: BTreeMap<String, Vec<&Anchor>> = BTreeMap::new();
    for change in &proposal.changes {
        let part = match &change.anchor {
            Anchor::SlideShape { slide_index, .. } | Anchor::SlideTableCell { slide_index, .. } => {
                orig_index
                    .slides
                    .get(*slide_index)
                    .map(|s| s.slide_part.clone())
            }
            Anchor::SlideNotes { slide_index } => orig_index
                .slides
                .get(*slide_index)
                .and_then(|s| s.notes_part.clone()),
            Anchor::Metadata { .. } => orig_index.core_props_part.clone(),
            _ => None,
        };
        if let Some(p) = part {
            anchors_by_part.entry(p).or_default().push(&change.anchor);
        }
    }

    let mut checked = 0usize;
    for part in modified_parts {
        let orig_xml = orig_pkg
            .part_utf8(part)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("Original part '{part}' missing"))?;
        let upd_xml = upd_pkg
            .part_utf8(part)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("Updated part '{part}' missing"))?;
        let orig_root = parse_xml(orig_xml, part).map_err(|e| e.to_string())?;
        let upd_root = parse_xml(upd_xml, part).map_err(|e| e.to_string())?;

        let Some(anchors) = anchors_by_part.get(*part) else {
            return Err(format!(
                "Part '{part}' was modified without a matching ChangePreview anchor"
            ));
        };

        let mut orig_spans = Vec::new();
        let mut upd_spans = Vec::new();

        for anchor in anchors {
            let os = locate_anchor_xml_span(&orig_index, &orig_root, anchor)
                .ok_or_else(|| format!("Cannot locate original span for {anchor} in '{part}'"))?;
            let us = locate_anchor_xml_span(&upd_index, &upd_root, anchor)
                .ok_or_else(|| format!("Cannot locate updated span for {anchor} in '{part}'"))?;
            orig_spans.push(os);
            upd_spans.push(us);
        }

        orig_spans.sort_unstable();
        orig_spans.dedup();
        upd_spans.sort_unstable();
        upd_spans.dedup();

        if !verify_untouched_slices(orig_xml, upd_xml, &orig_spans, &upd_spans) {
            return Err(format!(
                "Untouched XML bytes outside edited text bodies were altered in '{part}'"
            ));
        }
        checked += 1;
    }

    Ok(checked)
}

fn locate_anchor_xml_span(
    _index: &crate::office::pptx::model_parse::PptxPackageIndex,
    root: &XmlElement,
    anchor: &Anchor,
) -> Option<(usize, usize)> {
    match anchor {
        Anchor::SlideShape {
            slide_index,
            shape_id,
            paragraph_index,
        } => {
            let (shapes, _) = parse_slide_shapes(root, *slide_index);
            let shape = shapes.into_iter().find(|s| s.shape.id == *shape_id)?;
            match paragraph_index {
                Some(p_idx) => shape.paragraph_spans.get(*p_idx).copied(),
                None => shape.tx_body_span,
            }
        }
        Anchor::SlideTableCell {
            slide_index,
            shape_id,
            row,
            col,
        } => {
            let (shapes, _) = parse_slide_shapes(root, *slide_index);
            shapes
                .into_iter()
                .find(|s| s.shape.id == *shape_id)
                .and_then(|s| s.cell_tx_body_spans.get(&(*row, *col)).copied())
        }
        Anchor::SlideNotes { .. } => find_notes_body_tx_body(root).map(|tb| tb.span),
        Anchor::Metadata { key } => {
            let local = match key.trim().to_ascii_lowercase().as_str() {
                "title" => "title",
                "author" => "creator",
                "subject" => "subject",
                "description" => "description",
                "language" => "language",
                _ => return None,
            };
            root.find_child(local).map(|e| e.span)
        }
        _ => None,
    }
}

fn verify_semantic_readback<B: DocumentBackend + ?Sized>(
    backend: &B,
    original_bytes: &[u8],
    updated_bytes: &[u8],
    proposal: &EditProposal,
) -> Result<String, String> {
    let before_doc = backend
        .read_bytes(
            original_bytes,
            Some(&proposal.target_path),
            &ReadOptions::default(),
        )
        .map_err(|e| format!("Failed to read original document: {e}"))?;
    let after_doc = backend
        .read_bytes(
            updated_bytes,
            Some(&proposal.target_path),
            &ReadOptions::default(),
        )
        .map_err(|e| format!("Failed to read updated document: {e}"))?;

    let (
        DocumentContent::Presentation {
            slides: before_slides,
        },
        DocumentContent::Presentation {
            slides: after_slides,
        },
    ) = (&before_doc.content, &after_doc.content)
    else {
        return Err("Expected Presentation document content".to_owned());
    };
    if before_slides.len() != after_slides.len() {
        return Err(format!(
            "Slide count changed ({} -> {})",
            before_slides.len(),
            after_slides.len()
        ));
    }

    let mut expected_overrides: BTreeMap<Anchor, &str> = BTreeMap::new();
    let mut edited_shapes: BTreeSet<(usize, String)> = BTreeSet::new();
    for change in &proposal.changes {
        expected_overrides.insert(change.anchor.clone(), change.after.as_str());
        if let Anchor::SlideShape {
            slide_index,
            shape_id,
            ..
        } = &change.anchor
        {
            edited_shapes.insert((*slide_index, shape_id.clone()));
        }
    }

    for (b_slide, a_slide) in before_slides.iter().zip(after_slides.iter()) {
        if b_slide.shapes.len() != a_slide.shapes.len() {
            return Err(format!("Shape count changed on slide {}", b_slide.index));
        }
        for (b_sh, a_sh) in b_slide.shapes.iter().zip(a_slide.shapes.iter()) {
            if b_sh.id != a_sh.id || b_sh.kind != a_sh.kind {
                return Err(format!(
                    "Shape identity/kind changed on slide {} ('{}' vs '{}')",
                    b_slide.index, b_sh.id, a_sh.id
                ));
            }
            if let (Some(b_tbl), Some(a_tbl)) = (&b_sh.table, &a_sh.table) {
                if b_tbl.rows.len() != a_tbl.rows.len() {
                    return Err(format!("Table row count changed on shape '{}'", b_sh.id));
                }
                for (r_idx, (b_row, a_row)) in b_tbl.rows.iter().zip(a_tbl.rows.iter()).enumerate()
                {
                    if b_row.cells.len() != a_row.cells.len() {
                        return Err(format!("Table column count changed on shape '{}'", b_sh.id));
                    }
                    for (c_idx, (b_cell, a_cell)) in
                        b_row.cells.iter().zip(a_row.cells.iter()).enumerate()
                    {
                        let cell_anchor = Anchor::SlideTableCell {
                            slide_index: b_slide.index,
                            shape_id: b_sh.id.clone(),
                            row: r_idx,
                            col: c_idx,
                        };
                        let want = expected_overrides
                            .get(&cell_anchor)
                            .copied()
                            .unwrap_or(b_cell.text.as_str());
                        if a_cell.text != want {
                            return Err(format!(
                                "Read-back mismatch at {}: expected {:?}, got {:?}",
                                cell_anchor.canonical(),
                                want,
                                a_cell.text
                            ));
                        }
                    }
                }
            } else {
                let whole_anchor = Anchor::SlideShape {
                    slide_index: b_slide.index,
                    shape_id: b_sh.id.clone(),
                    paragraph_index: None,
                };
                if let Some(&want_whole) = expected_overrides.get(&whole_anchor) {
                    let got = a_sh.paragraphs.join("\n");
                    if got != want_whole {
                        return Err(format!(
                            "Read-back mismatch at {}: expected {:?}, got {:?}",
                            whole_anchor.canonical(),
                            want_whole,
                            got
                        ));
                    }
                } else if edited_shapes.contains(&(b_slide.index, b_sh.id.clone())) {
                    if b_sh.paragraphs.len() != a_sh.paragraphs.len() {
                        return Err(format!(
                            "Paragraph count changed unexpectedly on shape '{}'",
                            b_sh.id
                        ));
                    }
                    for (p_idx, (bp, ap)) in b_sh
                        .paragraphs
                        .iter()
                        .zip(a_sh.paragraphs.iter())
                        .enumerate()
                    {
                        let p_anchor = Anchor::SlideShape {
                            slide_index: b_slide.index,
                            shape_id: b_sh.id.clone(),
                            paragraph_index: Some(p_idx),
                        };
                        let want = expected_overrides
                            .get(&p_anchor)
                            .copied()
                            .unwrap_or(bp.as_str());
                        if ap != want {
                            return Err(format!(
                                "Read-back mismatch at {}: expected {:?}, got {:?}",
                                p_anchor.canonical(),
                                want,
                                ap
                            ));
                        }
                    }
                } else if b_sh.paragraphs != a_sh.paragraphs {
                    return Err(format!(
                        "Untouched shape '{}' on slide {} changed text",
                        b_sh.id, b_slide.index
                    ));
                }
            }
        }

        let notes_anchor = Anchor::SlideNotes {
            slide_index: b_slide.index,
        };
        let got_notes = a_slide.notes.as_deref().unwrap_or("");
        let want_notes = expected_overrides
            .get(&notes_anchor)
            .copied()
            .unwrap_or(b_slide.notes.as_deref().unwrap_or(""));
        if got_notes != want_notes {
            return Err(format!(
                "Read-back mismatch at {}: expected {:?}, got {:?}",
                notes_anchor.canonical(),
                want_notes,
                got_notes
            ));
        }
    }

    for (anchor, &want) in &expected_overrides {
        if let Anchor::Metadata { key } = anchor {
            let got = match key.trim().to_ascii_lowercase().as_str() {
                "title" => after_doc.metadata.title.as_deref().unwrap_or(""),
                "author" => after_doc.metadata.author.as_deref().unwrap_or(""),
                "subject" => after_doc.metadata.subject.as_deref().unwrap_or(""),
                "description" => after_doc.metadata.description.as_deref().unwrap_or(""),
                "language" => after_doc.metadata.language.as_deref().unwrap_or(""),
                _ => "",
            };
            if got != want.trim() {
                return Err(format!(
                    "Metadata read-back mismatch for '{key}': expected {:?}, got {:?}",
                    want.trim(),
                    got
                ));
            }
        }
    }

    Ok(format!(
        "Verified {} slide(s) and {} edited anchor(s) on read-back",
        after_slides.len(),
        expected_overrides.len()
    ))
}

fn check_text_budget(text: &str) -> OfficeResult<()> {
    if text.len() > MAX_EDIT_TEXT_BYTES {
        return Err(OfficeError::resource_limit(
            Some(FormatKind::Pptx),
            format!(
                "Edit text payload ({} bytes) exceeds limit of {MAX_EDIT_TEXT_BYTES} bytes",
                text.len()
            ),
        ));
    }
    Ok(())
}

fn get_slide_ref(
    index: &crate::office::pptx::model_parse::PptxPackageIndex,
    slide_index: usize,
) -> OfficeResult<&crate::office::pptx::model_parse::SlideRef> {
    index.slides.get(slide_index).ok_or_else(|| {
        let max_idx = index.slides.len().saturating_sub(1);
        OfficeError::out_of_range(
            FormatKind::Pptx,
            format!("Slide index {slide_index} is out of range"),
            0,
            max_idx,
        )
    })
}

fn claim_shape_target(
    claimed: &mut BTreeSet<TargetKey>,
    slide_index: usize,
    shape_id: &str,
    paragraph_index: Option<usize>,
) -> OfficeResult<()> {
    let whole_key = TargetKey::SlideShapeWhole {
        slide_index,
        shape_id: shape_id.to_owned(),
    };
    match paragraph_index {
        None => {
            let has_para = claimed.iter().any(|k| {
                matches!(
                    k,
                    TargetKey::SlideShapeParagraph {
                        slide_index: s,
                        shape_id: id,
                        ..
                    } if *s == slide_index && id == shape_id
                )
            });
            if has_para || !claimed.insert(whole_key) {
                return Err(OfficeError::invalid_operation(format!(
                    "Overlapping edit operations on slide:{slide_index}/shape:{shape_id}"
                ))
                .with_format(FormatKind::Pptx));
            }
        }
        Some(p_idx) => {
            if claimed.contains(&whole_key)
                || !claimed.insert(TargetKey::SlideShapeParagraph {
                    slide_index,
                    shape_id: shape_id.to_owned(),
                    paragraph_index: p_idx,
                })
            {
                return Err(OfficeError::invalid_operation(format!(
                    "Overlapping edit operations on slide:{slide_index}/shape:{shape_id}/p:{p_idx}"
                ))
                .with_format(FormatKind::Pptx));
            }
        }
    }
    Ok(())
}

fn validate_editable_text_shape(ps: &ParsedShape, caps: &FormatCapabilities) -> OfficeResult<()> {
    match &ps.shape.kind {
        SlideShapeKind::Title
        | SlideShapeKind::Subtitle
        | SlideShapeKind::Body
        | SlideShapeKind::TextBox => Ok(()),
        SlideShapeKind::Table => Err(OfficeError::invalid_operation(format!(
            "Shape '{}' is a table; address individual cells with Anchor::SlideTableCell",
            ps.shape.id
        ))
        .with_format(FormatKind::Pptx)),
        SlideShapeKind::ImagePlaceholder => Err(OfficeError::format_limitation(
            FormatKind::Pptx,
            limitation_or_default(
                caps,
                "pptx_embedded_media_edit_unsupported",
                format!(
                    "Shape '{}' is an embedded image/media placeholder and cannot be edited.",
                    ps.shape.id
                ),
            ),
        )),
        SlideShapeKind::ChartPlaceholder | SlideShapeKind::SmartArtPlaceholder => {
            Err(OfficeError::format_limitation(
                FormatKind::Pptx,
                limitation_or_default(
                    caps,
                    "pptx_smartart_charts_animations_unsupported",
                    format!(
                        "Shape '{}' is a SmartArt or chart object and cannot be edited.",
                        ps.shape.id
                    ),
                ),
            ))
        }
        SlideShapeKind::Other { name } => Err(OfficeError::format_limitation(
            FormatKind::Pptx,
            limitation_or_default(
                caps,
                "pptx_slide_structure_edit_unsupported",
                format!(
                    "Shape '{}' ({name}) has no editable text body.",
                    ps.shape.id
                ),
            ),
        )),
    }
}

fn limitation_or_default(
    caps: &FormatCapabilities,
    code: &str,
    fallback_msg: impl Into<String>,
) -> Limitation {
    caps.limitation_by_code(code)
        .cloned()
        .unwrap_or_else(|| Limitation::new(code, code, LimitationSeverity::Blocking, fallback_msg))
}

fn compute_replacement_text(
    before: &str,
    expected: Option<&str>,
    substring_old: Option<&str>,
    new_text: &str,
    anchor: &Anchor,
) -> OfficeResult<String> {
    if let Some(exp) = expected
        && before != exp
    {
        return Err(OfficeError::invalid_operation(format!(
            "Expected text mismatch at {}: expected {:?}, found {:?}",
            anchor.canonical(),
            exp,
            before
        ))
        .with_format(FormatKind::Pptx));
    }
    if let Some(old_sub) = substring_old {
        let count = before.matches(old_sub).count();
        if count == 0 {
            return Err(OfficeError::target_not_found(
                FormatKind::Pptx,
                format!(
                    "Substring {:?} not found at {}",
                    old_sub,
                    anchor.canonical()
                ),
            ));
        }
        if count > 1 {
            return Err(OfficeError::invalid_operation(format!(
                "Ambiguous substring {:?} matched {count} times at {}",
                old_sub,
                anchor.canonical()
            ))
            .with_format(FormatKind::Pptx));
        }
        Ok(before.replacen(old_sub, new_text, 1))
    } else {
        Ok(new_text.to_owned())
    }
}

fn find_element_by_span(root: &XmlElement, span: (usize, usize)) -> Option<&XmlElement> {
    if root.span == span {
        return Some(root);
    }
    if span.0 < root.span.0 || span.1 > root.span.1 {
        return None;
    }
    for child in root.child_elements() {
        if let Some(found) = find_element_by_span(child, span) {
            return Some(found);
        }
    }
    None
}

fn xml_prefix(raw_name: &str) -> &str {
    raw_name.rsplit_once(':').map_or("", |(prefix, _)| prefix)
}

fn qname(prefix: &str, local: &str) -> String {
    if prefix.is_empty() {
        local.to_owned()
    } else {
        format!("{prefix}:{local}")
    }
}

fn render_text_tag(prefix: &str, text: &str) -> OfficeResult<String> {
    let escaped = escape_xml_text(text)?;
    let tag = qname(prefix, "t");
    let needs_space = text.starts_with(char::is_whitespace) || text.ends_with(char::is_whitespace);
    if needs_space {
        Ok(format!("<{tag} xml:space=\"preserve\">{escaped}</{tag}>"))
    } else {
        Ok(format!("<{tag}>{escaped}</{tag}>"))
    }
}

fn render_paragraph_with_style(
    xml: &str,
    p_el: &XmlElement,
    new_text: &str,
) -> OfficeResult<(String, bool)> {
    let prefix = xml_prefix(&p_el.raw_name);
    let p_tag = &p_el.raw_name;
    let p_open = if p_el.close_tag_start.is_some() {
        xml[p_el.span.0..p_el.open_tag_end].to_owned()
    } else {
        let trimmed = xml[p_el.span.0..p_el.span.1]
            .strip_suffix("/>")
            .unwrap_or(&xml[p_el.span.0..p_el.span.1]);
        format!("{trimmed}>")
    };

    let ppr_xml = p_el
        .find_child("pPr")
        .map(|el| &xml[el.span.0..el.span.1])
        .unwrap_or("");
    let end_rpr_xml = p_el
        .find_child("endParaRPr")
        .map(|el| &xml[el.span.0..el.span.1])
        .unwrap_or("");

    let runs: Vec<&XmlElement> = p_el.children_named("r").collect();
    let has_extra_text_nodes = runs.len() > 1
        || p_el
            .child_elements()
            .any(|c| matches!(c.local_name.as_str(), "fld" | "br" | "tab"));

    let mut out = String::new();
    out.push_str(&p_open);
    out.push_str(ppr_xml);

    if !new_text.is_empty() {
        let r_tag = qname(prefix, "r");
        let r_open = runs
            .first()
            .filter(|r| r.close_tag_start.is_some())
            .map(|r| xml[r.span.0..r.open_tag_end].to_owned())
            .unwrap_or_else(|| format!("<{r_tag}>"));
        let rpr_xml = runs
            .first()
            .and_then(|r| r.find_child("rPr"))
            .map(|rpr| &xml[rpr.span.0..rpr.span.1])
            .unwrap_or("");
        let t_xml = render_text_tag(prefix, new_text)?;
        out.push_str(&r_open);
        out.push_str(rpr_xml);
        out.push_str(&t_xml);
        out.push_str("</");
        out.push_str(&r_tag);
        out.push('>');
    }

    out.push_str(end_rpr_xml);
    out.push_str("</");
    out.push_str(p_tag);
    out.push('>');
    Ok((out, has_extra_text_nodes))
}

fn build_paragraph_patch(
    xml: &str,
    p_el: &XmlElement,
    substring_old: Option<&str>,
    substring_new: &str,
    full_after: &str,
) -> OfficeResult<(BytePatch, bool)> {
    // Fast path: if ReplaceSubstring matches wholly within a single <a:t>, patch ONLY that <a:t>
    // so sibling runs and their distinct formatting stay untouched byte-for-byte.
    if let Some(old_sub) = substring_old {
        let mut candidate: Option<(&XmlElement, String)> = None;
        let mut match_count = 0usize;
        for r_el in p_el.children_named("r") {
            for t_el in r_el.children_named("t") {
                let t_text = t_el.direct_text();
                let c = t_text.matches(old_sub).count();
                if c > 0 {
                    match_count += c;
                    if c == 1 && match_count == 1 {
                        candidate = Some((t_el, t_text.replacen(old_sub, substring_new, 1)));
                    }
                }
            }
        }
        if match_count == 1
            && let Some((t_el, updated_run_text)) = candidate
        {
            let prefix = xml_prefix(&t_el.raw_name);
            let replacement = render_text_tag(prefix, &updated_run_text)?;
            return Ok((
                BytePatch {
                    start: t_el.span.0,
                    end: t_el.span.1,
                    replacement,
                },
                false,
            ));
        }
    }

    let (replacement, merged_runs) = render_paragraph_with_style(xml, p_el, full_after)?;
    Ok((
        BytePatch {
            start: p_el.span.0,
            end: p_el.span.1,
            replacement,
        },
        merged_runs,
    ))
}

fn build_tx_body_patch(
    xml: &str,
    tx_body: &XmlElement,
    substring_old: Option<&str>,
    substring_new: &str,
    full_after: &str,
) -> OfficeResult<(BytePatch, bool)> {
    let existing_ps: Vec<&XmlElement> = tx_body.children_named("p").collect();
    let new_paras: Vec<&str> = full_after.split('\n').collect();

    // Fast path: if ReplaceSubstring doesn't add/remove lines and changes only one paragraph,
    // patch only that paragraph (which itself preserves sibling runs when possible).
    if let Some(old_sub) = substring_old
        && !old_sub.contains('\n')
        && !substring_new.contains('\n')
        && existing_ps.len() == new_paras.len()
    {
        let mut changed_idx = None;
        let mut changed_count = 0usize;
        for (i, p_el) in existing_ps.iter().enumerate() {
            if extract_paragraph_text(p_el) != new_paras[i] {
                changed_idx = Some(i);
                changed_count += 1;
            }
        }
        if changed_count == 1
            && let Some(idx) = changed_idx
        {
            return build_paragraph_patch(
                xml,
                existing_ps[idx],
                Some(old_sub),
                substring_new,
                new_paras[idx],
            );
        }
    }

    let prefix = existing_ps
        .first()
        .map(|p| xml_prefix(&p.raw_name))
        .unwrap_or("a");
    let p_tag = qname(prefix, "p");
    let r_tag = qname(prefix, "r");

    // Extract style template from the last existing paragraph for any appended paragraphs.
    let template_ppr = existing_ps
        .last()
        .and_then(|p| p.find_child("pPr"))
        .map(|el| &xml[el.span.0..el.span.1])
        .unwrap_or("");
    let template_rpr = existing_ps
        .last()
        .and_then(|p| p.find_child("r"))
        .and_then(|r| r.find_child("rPr"))
        .map(|el| &xml[el.span.0..el.span.1])
        .unwrap_or("");
    let template_end_rpr = existing_ps
        .last()
        .and_then(|p| p.find_child("endParaRPr"))
        .map(|el| &xml[el.span.0..el.span.1])
        .unwrap_or("");

    let Some(close_start) = tx_body.close_tag_start else {
        return Err(OfficeError::malformed(
            FormatKind::Pptx,
            "Unexpected self-closing <txBody>",
        ));
    };

    // Preserve everything in <txBody> before the first <a:p> (e.g. <a:bodyPr>, <a:lstStyle>)
    // and after the last <a:p> verbatim.
    let replace_start = existing_ps
        .first()
        .map_or(close_start, |first| first.span.0);
    let replace_end = existing_ps.last().map_or(close_start, |last| last.span.1);

    let mut out = String::new();
    let mut merged_any = false;
    for (idx, para_text) in new_paras.iter().enumerate() {
        if idx < existing_ps.len() {
            let p_el = existing_ps[idx];
            if extract_paragraph_text(p_el) == *para_text {
                // Keep untouched paragraph verbatim!
                out.push_str(&xml[p_el.span.0..p_el.span.1]);
            } else {
                let (rendered, merged) = render_paragraph_with_style(xml, p_el, para_text)?;
                merged_any |= merged;
                out.push_str(&rendered);
            }
        } else {
            out.push('<');
            out.push_str(&p_tag);
            out.push('>');
            out.push_str(template_ppr);
            if !para_text.is_empty() {
                out.push('<');
                out.push_str(&r_tag);
                out.push('>');
                out.push_str(template_rpr);
                out.push_str(&render_text_tag(prefix, para_text)?);
                out.push_str("</");
                out.push_str(&r_tag);
                out.push('>');
            }
            out.push_str(template_end_rpr);
            out.push_str("</");
            out.push_str(&p_tag);
            out.push('>');
        }
    }

    Ok((
        BytePatch {
            start: replace_start,
            end: replace_end,
            replacement: out,
        },
        merged_any,
    ))
}
