//! Bounded OOXML Word (`.docx`) reader, surgical XML patcher, and round-trip verifier.

use crate::hash_bytes;
use crate::office::capability::{
    CapabilityOp, Diagnostic, FormatCapabilities, FormatKind, Limitation, LimitationSeverity,
    PackageLimits,
};
use crate::office::docx::xml::{XmlElement, escape_xml_attr, escape_xml_text, parse_xml};
use crate::office::docx::zip::ZipArchive;
use crate::office::edit::{
    ChangePreview, EditBatch, EditOperation, EditProposal, InsertPosition, PartAction, PartChange,
    RoundTripCheck, RoundTripReport,
};
use crate::office::error::{OfficeError, OfficeResult};
use crate::office::model::{
    Anchor, Block, BlockKind, Document, DocumentContent, DocumentMetadata, InlineRun, ReadOptions,
    Section, Table, TableCell, TableRow, clip_preview,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

const DOCUMENT_XML: &str = "word/document.xml";
const DOCUMENT_RELS_XML: &str = "word/_rels/document.xml.rels";
const STYLES_XML: &str = "word/styles.xml";
const CORE_PROPS_XML: &str = "docProps/core.xml";
const APP_PROPS_XML: &str = "docProps/app.xml";

/// Settings that make Word reject or overwrite text typed into a content control.
const CONTROL_LOCKS: &[&str] = &["lock", "dataBinding"];

/// OLE Compound File Binary header (used by encrypted OOXML wrappers and legacy `.doc`).
const OLE_CFB_MAGIC: &[u8] = b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1";

pub(super) fn lim_tracked_changes() -> Limitation {
    Limitation::new(
        "docx_tracked_changes_unsupported",
        "Complex tracked changes",
        LimitationSeverity::Warning,
        "Complex Word tracked changes/revisions (w:ins, w:del, w:moveFrom, w:moveTo) are not merged or rewritten automatically.",
    )
    .affecting([
        CapabilityOp::EditParagraph,
        CapabilityOp::InsertBlock,
        CapabilityOp::DeleteBlock,
        CapabilityOp::EditTableCell,
    ])
    .with_fallback("Accept or reject tracked changes in Word before editing revised blocks")
}

pub(super) fn lim_macros_ole() -> Limitation {
    Limitation::new(
        "docx_macros_ole_unsupported",
        "Embedded macros and OLE objects",
        LimitationSeverity::Blocking,
        "VBA macros (word/vbaProject.bin) and embedded OLE objects (word/embeddings, w:object) are not executed or edited.",
    )
    .affecting([CapabilityOp::ProposeEdit, CapabilityOp::ApplyEdit])
    .with_fallback("Remove macros/OLE objects or inspect the document in read-only mode")
}

pub(super) fn lim_drawingml_passthrough() -> Limitation {
    Limitation::new(
        "docx_drawingml_passthrough",
        "Advanced DrawingML and layout objects",
        LimitationSeverity::Info,
        "DrawingML shapes, charts, fields, and media parts are preserved untouched on round trip; direct text edits on blocks containing them are refused to avoid asset loss.",
    )
    .affecting([
        CapabilityOp::PreserveUntouchedParts,
        CapabilityOp::EditParagraph,
    ])
    .with_fallback("Edit plain text paragraphs/cells or insert a new adjacent paragraph")
}

pub(super) fn lim_encrypted() -> Limitation {
    Limitation::new(
        "docx_encrypted_unsupported",
        "Encrypted OOXML package",
        LimitationSeverity::Blocking,
        "Password-protected or encrypted DOCX files are not supported.",
    )
    .affecting([
        CapabilityOp::ReadMetadata,
        CapabilityOp::ReadStructure,
        CapabilityOp::Search,
        CapabilityOp::ProposeEdit,
        CapabilityOp::ApplyEdit,
    ])
    .with_fallback("Save an unencrypted copy of the document before reading or editing")
}

pub(super) fn lim_headers_footers_passthrough() -> Limitation {
    Limitation::new(
        "docx_headers_footers_passthrough",
        "Headers, footers, footnotes, and comments",
        LimitationSeverity::Info,
        "Headers, footers, footnotes, comments, themes, and media parts are preserved byte-identical on round trip; bounded edits target word/document.xml and docProps/core.xml.",
    )
    .affecting([CapabilityOp::PreserveUntouchedParts])
}

pub(super) fn lim_content_controls() -> Limitation {
    Limitation::new(
        "docx_content_controls_bounded",
        "Content controls",
        LimitationSeverity::Warning,
        "Text inside content controls is read and can be edited in place. Locked or data-bound controls refuse edits, and blocks cannot be inserted or deleted inside a control.",
    )
    .affecting([
        CapabilityOp::EditParagraph,
        CapabilityOp::EditTableCell,
        CapabilityOp::InsertBlock,
        CapabilityOp::DeleteBlock,
    ])
    .with_fallback("Edit the control in a word processor")
}

pub(super) fn lim_inline_structure() -> Limitation {
    Limitation::new(
        "docx_inline_structure_rewrite_unsupported",
        "Edits that would rebuild linked or nested content",
        LimitationSeverity::Warning,
        "Text edits change only the affected text runs. An edit is refused when it would have to rebuild a paragraph or cell that holds links, bookmarks, comments, notes, or nested tables.",
    )
    .affecting([CapabilityOp::EditParagraph, CapabilityOp::EditTableCell])
    .with_fallback("Edit one paragraph at a time without adding or removing line breaks")
}

#[derive(Clone, Copy, Debug, Default)]
struct BlockFlags {
    has_tracked_changes: bool,
    has_ole: bool,
    has_drawing_or_field: bool,
    has_sect_pr: bool,
    /// The block sits inside a block-level content control (`<w:sdt>`).
    in_content_control: bool,
    /// A content control around or inside the block is locked or data-bound.
    has_locked_control: bool,
}

/// One source node behind a stretch of extracted text.
#[derive(Clone, Debug)]
struct TextSegment {
    /// Byte range inside the paragraph's extracted text.
    start: usize,
    end: usize,
    /// Byte span of the `<w:t>` (or tab, break, hyphen) element in the XML part.
    span: (usize, usize),
    /// Namespace prefix including the colon, for example `w:`.
    prefix: String,
    /// `false` for elements that stand for one character (tab, break, hyphen).
    is_text: bool,
    r_pr_span: Option<(usize, usize)>,
}

/// A paragraph inside a table cell, addressed within the cell's joined text.
#[derive(Clone, Debug)]
struct CellParagraph {
    start: usize,
    end: usize,
    segments: Vec<TextSegment>,
}

/// The smallest replaced range between two versions of a text.
struct TextChange<'a> {
    start: usize,
    end: usize,
    insert: &'a str,
}

#[derive(Clone, Debug)]
struct ParsedCell {
    row: usize,
    col: usize,
    block_index: usize,
    span: (usize, usize),
    open_tag_end: usize,
    tc_pr_span: Option<(usize, usize)>,
    first_p_pr_span: Option<(usize, usize)>,
    first_r_pr_span: Option<(usize, usize)>,
    text: String,
    paragraphs: Vec<CellParagraph>,
    /// Only plain paragraphs and runs, so the cell can be rebuilt without loss.
    is_plain: bool,
    flags: BlockFlags,
}

#[derive(Clone, Debug)]
struct ParsedBodyBlock {
    block: Block,
    span: (usize, usize),
    open_tag_end: usize,
    p_pr_span: Option<(usize, usize)>,
    first_r_pr_span: Option<(usize, usize)>,
    segments: Vec<TextSegment>,
    is_plain: bool,
    flags: BlockFlags,
    cells: Vec<ParsedCell>,
}

struct ParsedDocx {
    archive: ZipArchive,
    doc_xml: String,
    body_inner_span: (usize, usize),
    trailing_sect_pr_start: Option<usize>,
    blocks: Vec<ParsedBodyBlock>,
    sections: Vec<Section>,
    metadata: DocumentMetadata,
    diagnostics: Vec<Diagnostic>,
    has_vba_macros: bool,
    has_embeddings: bool,
    /// Some body text could not be extracted; diagnostics say where.
    has_unread_text: bool,
}

struct XmlPatch {
    start: usize,
    end: usize,
    order: usize,
    replacement: String,
    preview: ChangePreview,
    diagnostics: Vec<Diagnostic>,
}

pub(super) fn read_docx(
    bytes: &[u8],
    path: Option<&Path>,
    options: &ReadOptions,
    caps: FormatCapabilities,
) -> OfficeResult<Document> {
    let parsed = parse_docx(bytes, &caps.limits)?;
    let mut diagnostics = parsed.diagnostics;
    let mut truncated = parsed.has_unread_text;
    let total_blocks = parsed.blocks.len();
    let mut blocks: Vec<Block> = parsed.blocks.into_iter().map(|pb| pb.block).collect();
    let mut sections = parsed.sections;

    if let Some(limit) = options.max_items
        && blocks.len() > limit
    {
        blocks.truncate(limit);
        sections.retain(|s| s.block_range.0 < limit);
        for s in &mut sections {
            s.block_range.1 = s.block_range.1.min(limit);
        }
        truncated = true;
        diagnostics.push(Diagnostic::warning(
            "read_truncated_items",
            format!(
                "Returned first {limit} of {total_blocks} DOCX blocks per ReadOptions::max_items"
            ),
        ));
    }

    if let Some(max_chars) = options.max_chars_per_unit {
        let mut clipped_any = false;
        for block in &mut blocks {
            if !block.text.is_empty() {
                let (clipped, did_clip) = clip_preview(&block.text, max_chars);
                if did_clip {
                    block.text = clipped;
                    clipped_any = true;
                }
            }
            if let Some(table) = &mut block.table {
                for row in &mut table.rows {
                    for cell in &mut row.cells {
                        let (clipped, did_clip) = clip_preview(&cell.text, max_chars);
                        if did_clip {
                            cell.text = clipped;
                            clipped_any = true;
                        }
                    }
                }
            }
        }
        if clipped_any {
            truncated = true;
            diagnostics.push(Diagnostic::warning(
                "read_truncated_text",
                format!(
                    "One or more DOCX paragraphs or table cells were clipped to {max_chars} chars"
                ),
            ));
        }
    }

    Ok(Document {
        format: FormatKind::Docx,
        path: path.map(Path::to_path_buf),
        metadata: parsed.metadata,
        content: DocumentContent::Flow { blocks, sections },
        truncated,
        diagnostics,
        capabilities: caps,
    })
}

pub(super) fn propose_docx_edit(
    bytes: &[u8],
    target_path: &Path,
    batch: &EditBatch,
    limits: &PackageLimits,
) -> OfficeResult<EditProposal> {
    let parsed = parse_docx(bytes, limits)?;

    if parsed.has_vba_macros {
        return Err(OfficeError::format_limitation(
            FormatKind::Docx,
            lim_macros_ole(),
        ));
    }

    let mut doc_patches: Vec<XmlPatch> = Vec::new();
    let mut core_patches: Vec<XmlPatch> = Vec::new();
    let core_xml = parsed
        .archive
        .get(CORE_PROPS_XML)
        .map(|m| decode_xml_utf8(CORE_PROPS_XML, &m.uncompressed))
        .transpose()?;
    let core_root = core_xml.map(parse_xml).transpose()?;

    for (order, op) in batch.operations.iter().enumerate() {
        match op {
            EditOperation::ReplaceText {
                anchor: Anchor::Metadata { key },
                expected,
                new_text,
            } => {
                if let Some(exp) = expected {
                    let current = current_metadata_value(&parsed.metadata, key).unwrap_or_default();
                    if current != *exp {
                        return Err(OfficeError::invalid_operation(format!(
                            "Expected metadata '{key}' to equal {:?}, found {:?}",
                            exp, current
                        ))
                        .with_format(FormatKind::Docx));
                    }
                }
                if let Some(p) =
                    plan_core_metadata_patch(core_xml, core_root.as_ref(), key, new_text, order)?
                {
                    core_patches.push(p);
                }
            }
            EditOperation::SetMetadata { key, value } => {
                if let Some(p) =
                    plan_core_metadata_patch(core_xml, core_root.as_ref(), key, value, order)?
                {
                    core_patches.push(p);
                }
            }
            EditOperation::ReplaceText {
                anchor,
                expected,
                new_text,
            } => {
                if let Some(p) =
                    plan_body_replace_text(&parsed, anchor, expected.as_deref(), new_text, order)?
                {
                    doc_patches.push(p);
                }
            }
            EditOperation::ReplaceSubstring {
                anchor,
                old_text,
                new_text,
            } => {
                if let Some(p) =
                    plan_body_replace_substring(&parsed, anchor, old_text, new_text, order)?
                {
                    doc_patches.push(p);
                }
            }
            EditOperation::InsertBlock {
                position,
                kind,
                text,
                style,
            } => {
                doc_patches.push(plan_body_insert_block(
                    &parsed,
                    position,
                    kind,
                    text,
                    style.as_deref(),
                    order,
                )?);
            }
            EditOperation::DeleteBlock { anchor, expected } => {
                doc_patches.push(plan_body_delete_block(
                    &parsed,
                    anchor,
                    expected.as_deref(),
                    order,
                )?);
            }
            _ => {
                return Err(OfficeError::unsupported_operation(
                    FormatKind::Docx,
                    op.required_capability(),
                    None,
                ));
            }
        }
    }

    if doc_patches.is_empty() && core_patches.is_empty() {
        return Ok(EditProposal::build(
            FormatKind::Docx,
            target_path.to_path_buf(),
            bytes,
            bytes.to_vec(),
            0,
            Vec::new(),
            Vec::new(),
        ));
    }

    // Collect previews in original operation order.
    let mut ordered_previews: Vec<(usize, ChangePreview)> = Vec::new();
    let mut replacements: BTreeMap<String, Vec<u8>> = BTreeMap::new();

    if !doc_patches.is_empty() {
        for p in &doc_patches {
            ordered_previews.push((p.order, p.preview.clone()));
        }
        let updated_doc = apply_xml_patches(&parsed.doc_xml, &doc_patches)?;
        // Validate updated XML immediately before packaging.
        parse_xml(&updated_doc)?;
        if updated_doc != parsed.doc_xml {
            replacements.insert(DOCUMENT_XML.to_owned(), updated_doc.into_bytes());
        }
    }

    if !core_patches.is_empty() {
        let orig_core = core_xml.expect("checked in planner");
        for p in &core_patches {
            ordered_previews.push((p.order, p.preview.clone()));
        }
        let updated_core = apply_xml_patches(orig_core, &core_patches)?;
        parse_xml(&updated_core)?;
        if updated_core != orig_core {
            replacements.insert(CORE_PROPS_XML.to_owned(), updated_core.into_bytes());
        }
    }

    if replacements.is_empty() {
        return Ok(EditProposal::build(
            FormatKind::Docx,
            target_path.to_path_buf(),
            bytes,
            bytes.to_vec(),
            0,
            Vec::new(),
            Vec::new(),
        ));
    }

    let patch_diagnostics: Vec<Diagnostic> = doc_patches
        .iter()
        .flat_map(|p| p.diagnostics.iter().cloned())
        .collect();
    ordered_previews.sort_by_key(|(order, _)| *order);
    let previews: Vec<ChangePreview> = ordered_previews.into_iter().map(|(_, p)| p).collect();

    let updated_zip = parsed.archive.write_with_replacements(&replacements)?;

    // Build complete archive part accountability inventory.
    let mut part_changes = Vec::with_capacity(parsed.archive.members.len());
    for member in &parsed.archive.members {
        let before_sha = hash_bytes(&member.uncompressed);
        if let Some(new_bytes) = replacements.get(&member.name) {
            let after_sha = hash_bytes(new_bytes);
            part_changes.push(PartChange {
                part_path: member.name.clone(),
                action: PartAction::Modified,
                before_sha256: Some(before_sha),
                after_sha256: Some(after_sha),
            });
        } else {
            part_changes.push(PartChange {
                part_path: member.name.clone(),
                action: PartAction::Preserved,
                before_sha256: Some(before_sha.clone()),
                after_sha256: Some(before_sha),
            });
        }
    }

    let mut proposal = EditProposal::build(
        FormatKind::Docx,
        target_path.to_path_buf(),
        bytes,
        updated_zip,
        previews.len(),
        previews,
        part_changes,
    );
    proposal.diagnostics.extend(patch_diagnostics);

    if parsed.has_embeddings {
        proposal.diagnostics.push(Diagnostic::warning(
            "docx_macros_ole_unsupported",
            "Package contains embedded OLE parts under word/embeddings/; those parts were preserved untouched.",
        ));
    }

    Ok(proposal)
}

pub(super) fn verify_docx_round_trip(
    original_bytes: &[u8],
    updated_bytes: &[u8],
    proposal: &EditProposal,
    limits: &PackageLimits,
    report: &mut RoundTripReport,
) -> OfficeResult<()> {
    let orig_zip = match ZipArchive::parse(original_bytes, limits) {
        Ok(z) => z,
        Err(err) => {
            report.checks.push(RoundTripCheck::fail(
                "original_zip_valid",
                format!("Failed to parse original DOCX ZIP: {err}"),
            ));
            report.passed = false;
            return Ok(());
        }
    };
    let upd_zip = match ZipArchive::parse(updated_bytes, limits) {
        Ok(z) => z,
        Err(err) => {
            report.checks.push(RoundTripCheck::fail(
                "updated_zip_valid",
                format!("Failed to parse updated DOCX ZIP: {err}"),
            ));
            report.passed = false;
            return Ok(());
        }
    };

    // 1. Complete archive part inventory must match.
    let orig_names: Vec<&str> = orig_zip.members.iter().map(|m| m.name.as_str()).collect();
    let upd_names: Vec<&str> = upd_zip.members.iter().map(|m| m.name.as_str()).collect();
    let inventory_ok = orig_names == upd_names;
    report.checks.push(if inventory_ok {
        RoundTripCheck::pass(
            "part_inventory_matches",
            format!(
                "Complete OOXML part inventory matched ({} parts)",
                orig_names.len()
            ),
        )
    } else {
        RoundTripCheck::fail(
            "part_inventory_matches",
            format!(
                "OOXML part inventory mismatch: original has {} parts, updated has {} parts",
                orig_names.len(),
                upd_names.len()
            ),
        )
    });

    let modified_set: BTreeSet<&str> = proposal
        .part_changes
        .iter()
        .filter(|pc| pc.action != PartAction::Preserved)
        .map(|pc| pc.part_path.as_str())
        .collect();

    // 2. Every untouched ZIP member must remain byte-identical (uncompressed AND raw compressed + CRC).
    let mut untouched_checked = 0usize;
    let mut untouched_preserved = 0usize;
    let mut altered_untouched = Vec::new();
    for orig_m in &orig_zip.members {
        if modified_set.contains(orig_m.name.as_str()) {
            continue;
        }
        untouched_checked += 1;
        if let Some(upd_m) = upd_zip.get(&orig_m.name)
            && orig_m.uncompressed == upd_m.uncompressed
            && orig_m.raw_compressed == upd_m.raw_compressed
            && orig_m.crc32 == upd_m.crc32
        {
            untouched_preserved += 1;
        } else {
            altered_untouched.push(orig_m.name.clone());
        }
    }
    report.untouched_parts_checked = untouched_checked;
    report.untouched_parts_preserved = untouched_preserved;
    report.checks.push(if altered_untouched.is_empty() {
        RoundTripCheck::pass(
            "untouched_parts_byte_identical",
            format!(
                "All {untouched_preserved}/{untouched_checked} untouched OOXML archive part(s) remained byte-identical"
            ),
        )
    } else {
        RoundTripCheck::fail(
            "untouched_parts_byte_identical",
            format!(
                "Untouched OOXML part(s) changed unexpectedly: {}",
                altered_untouched.join(", ")
            ),
        )
    });

    // 3. Every modified XML part must be valid UTF-8 and well-formed XML.
    let mut xml_ok = true;
    for part_name in &modified_set {
        let Some(upd_m) = upd_zip.get(part_name) else {
            xml_ok = false;
            report.checks.push(RoundTripCheck::fail(
                "modified_xml_well_formed",
                format!("Modified part '{part_name}' missing from updated archive"),
            ));
            continue;
        };
        if part_name.ends_with(".xml") || part_name.ends_with(".rels") {
            match decode_xml_utf8(part_name, &upd_m.uncompressed).and_then(parse_xml) {
                Ok(_) => {}
                Err(err) => {
                    xml_ok = false;
                    report.checks.push(RoundTripCheck::fail(
                        "modified_xml_well_formed",
                        format!("Modified XML part '{part_name}' failed validation: {err}"),
                    ));
                }
            }
        }
    }
    if xml_ok && !modified_set.is_empty() {
        report.checks.push(RoundTripCheck::pass(
            "modified_xml_well_formed",
            format!(
                "All {} modified XML part(s) parsed cleanly",
                modified_set.len()
            ),
        ));
    }

    // 4. Verify untouched XML slices inside `word/document.xml` (including `<w:sectPr>` and untouched sibling blocks).
    if modified_set.contains(DOCUMENT_XML)
        && let (Some(om), Some(um)) = (orig_zip.get(DOCUMENT_XML), upd_zip.get(DOCUMENT_XML))
        && let (Ok(osrc), Ok(usrc)) = (
            decode_xml_utf8(DOCUMENT_XML, &om.uncompressed),
            decode_xml_utf8(DOCUMENT_XML, &um.uncompressed),
        )
        && let (Ok(oroot), Ok(uroot)) = (parse_xml(osrc), parse_xml(usrc))
        && let (Some(obody), Some(ubody)) = (oroot.child_local("body"), uroot.child_local("body"))
    {
        // Check trailing <w:sectPr> preservation.
        let orig_sect = obody
            .child_local("sectPr")
            .map(|el| &osrc[el.span.0..el.span.1]);
        let upd_sect = ubody
            .child_local("sectPr")
            .map(|el| &usrc[el.span.0..el.span.1]);
        let sect_ok = orig_sect == upd_sect;
        report.checks.push(if sect_ok {
            RoundTripCheck::pass(
                "sect_pr_preserved",
                "Document section properties (<w:sectPr>) preserved byte-identical",
            )
        } else {
            RoundTripCheck::fail(
                "sect_pr_preserved",
                "Document section properties (<w:sectPr>) were modified or lost",
            )
        });

        // For pure in-place edits (same block count), verify every untouched body child XML slice is byte-identical.
        let orig_blocks: Vec<&XmlElement> = collect_body_blocks(obody)
            .into_iter()
            .map(|b| b.element)
            .collect();
        let upd_blocks: Vec<&XmlElement> = collect_body_blocks(ubody)
            .into_iter()
            .map(|b| b.element)
            .collect();

        // A text edit may never remove links, bookmarks, comments, notes, or nested
        // tables, not even inside the block it targets. Only a deleted block may.
        let mut deleted_indices = BTreeSet::new();
        let mut invalid_delete = false;
        for ch in &proposal.changes {
            if ch.summary.starts_with(DELETE_SUMMARY) {
                match &ch.anchor {
                    Anchor::Block { index, .. } if *index < orig_blocks.len() => {
                        if !deleted_indices.insert(*index) {
                            invalid_delete = true;
                        }
                    }
                    _ => invalid_delete = true,
                }
            }
        }
        let deleted: Vec<&XmlElement> = deleted_indices
            .iter()
            .filter_map(|&idx| orig_blocks.get(idx).copied())
            .collect();
        let mut lost: Vec<String> = Vec::new();
        if invalid_delete {
            lost.push("duplicate or out-of-range DeleteBlock anchor".to_owned());
        }
        for name in PROTECTED_STRUCTURE {
            let removed: usize = deleted.iter().map(|el| count_elements(el, name)).sum();
            let total_before = count_elements(obody, name);
            let after = count_elements(ubody, name);
            match total_before.checked_sub(removed) {
                Some(before) if before != after => {
                    lost.push(format!("{name} {before} -> {after}"));
                }
                None => {
                    lost.push(format!(
                        "{name} removed {removed} exceeds original {total_before}"
                    ));
                }
                Some(_) => {}
            }
        }
        report.checks.push(if lost.is_empty() {
            RoundTripCheck::pass(
                "inline_structure_preserved",
                "Links, bookmarks, comments, notes, fields, and nested tables are all still present",
            )
        } else {
            RoundTripCheck::fail(
                "inline_structure_preserved",
                format!("Edit changed document structure: {}", lost.join(", ")),
            )
        });
        let has_structural_change = proposal.changes.iter().any(|ch| {
            ch.summary.starts_with(DELETE_SUMMARY) || ch.summary.starts_with(INSERT_SUMMARY)
        });
        let mut touched_blocks = BTreeSet::new();
        let mut known_scope = true;
        for ch in &proposal.changes {
            if ch.summary.starts_with(INSERT_SUMMARY) {
                // InsertBlock adds a new sibling element without modifying existing blocks.
                continue;
            }
            match &ch.anchor {
                Anchor::Block { index, .. } => {
                    touched_blocks.insert(*index);
                }
                Anchor::TableCell {
                    block_index: Some(bi),
                    ..
                } => {
                    touched_blocks.insert(*bi);
                }
                Anchor::Metadata { .. } => {}
                _ => known_scope = false,
            }
        }
        if known_scope && !has_structural_change && orig_blocks.len() == upd_blocks.len() {
            let mut slice_checked = 0usize;
            let mut slice_ok = 0usize;
            for (idx, (ob, ub)) in orig_blocks.iter().zip(upd_blocks.iter()).enumerate() {
                if touched_blocks.contains(&idx) {
                    continue;
                }
                slice_checked += 1;
                if osrc[ob.span.0..ob.span.1] == usrc[ub.span.0..ub.span.1] {
                    slice_ok += 1;
                }
            }
            report.checks.push(if slice_checked == slice_ok {
                RoundTripCheck::pass(
                    "untouched_xml_slices_preserved",
                    format!(
                        "All {slice_ok}/{slice_checked} untouched XML body element(s) in word/document.xml remained byte-identical"
                    ),
                )
            } else {
                RoundTripCheck::fail(
                    "untouched_xml_slices_preserved",
                    format!(
                        "Only {slice_ok}/{slice_checked} untouched XML body element(s) remained byte-identical"
                    ),
                )
            });
        } else if known_scope && has_structural_change {
            let mut slice_checked = 0usize;
            let mut slice_ok = 0usize;
            let mut upd_cursor = 0usize;
            for (idx, ob) in orig_blocks.iter().enumerate() {
                if touched_blocks.contains(&idx) {
                    continue;
                }
                slice_checked += 1;
                let expected_slice = &osrc[ob.span.0..ob.span.1];
                if let Some(rel) = upd_blocks[upd_cursor..]
                    .iter()
                    .position(|ub| &usrc[ub.span.0..ub.span.1] == expected_slice)
                {
                    slice_ok += 1;
                    upd_cursor += rel + 1;
                }
            }
            report.checks.push(if slice_checked == slice_ok {
                RoundTripCheck::pass(
                    "untouched_xml_slices_preserved",
                    format!(
                        "All {slice_ok}/{slice_checked} untouched XML body element(s) in word/document.xml remained byte-identical in order"
                    ),
                )
            } else {
                RoundTripCheck::fail(
                    "untouched_xml_slices_preserved",
                    format!(
                        "Only {slice_ok}/{slice_checked} untouched XML body element(s) remained byte-identical in order"
                    ),
                )
            });
        }
    }

    report.passed = report.checks.iter().all(|c| c.passed);
    Ok(())
}

fn parse_docx(bytes: &[u8], limits: &PackageLimits) -> OfficeResult<ParsedDocx> {
    if bytes.starts_with(OLE_CFB_MAGIC) {
        return Err(OfficeError::format_limitation(
            FormatKind::Docx,
            lim_encrypted(),
        ));
    }

    let archive = ZipArchive::parse(bytes, limits)?;
    let doc_member = archive.get(DOCUMENT_XML).ok_or_else(|| {
        OfficeError::malformed(
            FormatKind::Docx,
            "DOCX package is missing required part 'word/document.xml'",
        )
    })?;

    let mut diagnostics = Vec::new();
    let has_vba_macros = archive.members.iter().any(|m| {
        let lower = m.name.to_ascii_lowercase();
        lower == "word/vbaproject.bin" || lower.ends_with("/vbaproject.bin")
    });
    let has_embeddings = archive.members.iter().any(|m| {
        let lower = m.name.to_ascii_lowercase();
        lower.starts_with("word/embeddings/")
    });
    if has_vba_macros {
        diagnostics.push(
            Diagnostic::warning(
                "docx_macros_ole_unsupported",
                "Package contains VBA macros (word/vbaProject.bin); read-only inspection is allowed, but edits are refused.",
            )
            .with_suggestion("Remove VBA macros or edit an unmacroed .docx copy"),
        );
    }
    if has_embeddings {
        diagnostics.push(Diagnostic::warning(
            "docx_macros_ole_unsupported",
            "Package contains embedded OLE objects under word/embeddings/; embedded objects are preserved untouched.",
        ));
    }

    // Parse optional style heading map (`word/styles.xml`) and hyperlink rels (`word/_rels/document.xml.rels`).
    let style_headings = parse_styles_map(&archive);
    let rels_map = parse_rels_map(&archive);

    // Parse optional metadata (`docProps/core.xml` and `docProps/app.xml`).
    let mut metadata = DocumentMetadata {
        file_size_bytes: bytes.len() as u64,
        sha256: hash_bytes(bytes),
        ..DocumentMetadata::default()
    };
    parse_core_props(&archive, &mut metadata);
    parse_app_props(&archive, &mut metadata);

    // Parse `word/document.xml`.
    let doc_xml = decode_xml_utf8(DOCUMENT_XML, &doc_member.uncompressed)?.to_owned();
    let root = parse_xml(&doc_xml)?;
    let body = root.child_local("body").ok_or_else(|| {
        OfficeError::malformed(FormatKind::Docx, "word/document.xml is missing <w:body>")
    })?;
    let body_inner_span = body.inner_span.ok_or_else(|| {
        OfficeError::malformed(FormatKind::Docx, "word/document.xml <w:body> is empty")
    })?;
    let trailing_sect_pr_start = body.child_local("sectPr").map(|el| el.span.0);

    let mut blocks = Vec::new();
    let mut table_count = 0usize;
    let mut counted_words = 0usize;

    let mut unread_nodes = 0usize;
    for body_block in collect_body_blocks(body) {
        let child = body_block.element;
        let block_index = blocks.len();
        let mut parsed_block = if child.local_name == "p" {
            parse_paragraph(
                &doc_xml,
                child,
                block_index,
                &style_headings,
                &rels_map,
                &mut diagnostics,
            )
        } else {
            let table_index = table_count;
            table_count += 1;
            parse_table(&doc_xml, child, block_index, table_index, &mut diagnostics)
        };
        parsed_block.flags.in_content_control = body_block.in_control;
        parsed_block.flags.has_locked_control |= body_block.locked;
        for cell in &mut parsed_block.cells {
            cell.flags.in_content_control = body_block.in_control;
            cell.flags.has_locked_control |= body_block.locked;
            counted_words += cell.text.split_whitespace().count();
        }
        counted_words += parsed_block.block.text.split_whitespace().count();

        // Never drop text silently: compare the text nodes present with those extracted.
        let extracted = parsed_block
            .segments
            .iter()
            .chain(
                parsed_block
                    .cells
                    .iter()
                    .flat_map(|c| c.paragraphs.iter().flat_map(|p| &p.segments)),
            )
            .filter(|seg| seg.is_text)
            .count();
        let missing = count_text_nodes(child).saturating_sub(extracted);
        if missing > 0 {
            unread_nodes += missing;
            diagnostics.push(unread_text_diagnostic(
                missing,
                Some(parsed_block.block.anchor.clone()),
            ));
        }
        blocks.push(parsed_block);
    }
    let outside_blocks = count_text_nodes(body).saturating_sub(
        collect_body_blocks(body)
            .iter()
            .map(|b| count_text_nodes(b.element))
            .sum(),
    );
    if outside_blocks > 0 {
        unread_nodes += outside_blocks;
        diagnostics.push(unread_text_diagnostic(outside_blocks, None));
    }

    if metadata.word_count.is_none() {
        metadata.word_count = Some(counted_words);
    }
    if metadata.title.is_none() {
        metadata.title = blocks.iter().find_map(|pb| match pb.block.kind {
            BlockKind::Heading { level: 1 } if !pb.block.text.is_empty() => {
                Some(pb.block.text.clone())
            }
            _ => None,
        });
    }

    let sections = build_sections(&blocks);

    Ok(ParsedDocx {
        archive,
        doc_xml,
        body_inner_span,
        trailing_sect_pr_start,
        blocks,
        sections,
        metadata,
        diagnostics,
        has_vba_macros,
        has_embeddings,
        has_unread_text: unread_nodes > 0,
    })
}

/// Preview summary prefix of a block deletion; the verifier uses it to tell a
/// requested removal from an accidental one.
const DELETE_SUMMARY: &str = "Delete DOCX block";
const INSERT_SUMMARY: &str = "Insert DOCX ";

/// Elements a text edit must leave in place.
const PROTECTED_STRUCTURE: &[&str] = &[
    "hyperlink",
    "bookmarkStart",
    "bookmarkEnd",
    "commentRangeStart",
    "commentRangeEnd",
    "commentReference",
    "footnoteReference",
    "endnoteReference",
    "tbl",
    "sdt",
    "fldSimple",
    "fldChar",
    "drawing",
    "object",
    "sym",
    "oMath",
];

fn count_elements(el: &XmlElement, local: &str) -> usize {
    el.child_elements()
        .map(|child| usize::from(child.local_name == local) + count_elements(child, local))
        .sum()
}

struct BodyBlock<'a> {
    element: &'a XmlElement,
    in_control: bool,
    locked: bool,
}

/// Paragraphs and tables in reading order, including those inside block-level
/// content controls. The reader and the verifier share this so indexes agree.
fn collect_body_blocks(body: &XmlElement) -> Vec<BodyBlock<'_>> {
    fn walk<'a>(
        container: &'a XmlElement,
        in_control: bool,
        locked: bool,
        out: &mut Vec<BodyBlock<'a>>,
    ) {
        for child in container.child_elements() {
            match child.local_name.as_str() {
                "p" | "tbl" => out.push(BodyBlock {
                    element: child,
                    in_control,
                    locked,
                }),
                "sdt" => {
                    let locked = locked
                        || child
                            .child_local("sdtPr")
                            .is_some_and(|pr| pr.has_descendant_local(CONTROL_LOCKS));
                    if let Some(content) = child.child_local("sdtContent") {
                        walk(content, true, locked, out);
                    }
                }
                "customXml" => walk(child, true, locked, out),
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    walk(body, false, false, &mut out);
    out
}

/// Count text nodes, skipping drawings, which carry their own diagnostic.
fn count_text_nodes(el: &XmlElement) -> usize {
    el.child_elements()
        .map(|child| match child.local_name.as_str() {
            "drawing" | "pict" | "AlternateContent" | "object" | "moveFrom" => 0,
            "t" => 1,
            _ => count_text_nodes(child),
        })
        .sum()
}

fn unread_text_diagnostic(count: usize, anchor: Option<Anchor>) -> Diagnostic {
    let place = anchor
        .as_ref()
        .map_or_else(|| "the document body".to_owned(), Anchor::canonical);
    let diagnostic = Diagnostic::warning(
        "docx_text_not_extracted",
        format!(
            "{count} text node(s) in {place} were not extracted (for example a nested table, equation, or unsupported field). This read is incomplete."
        ),
    );
    match anchor {
        Some(anchor) => diagnostic.with_anchor(anchor),
        None => diagnostic,
    }
}

fn decode_xml_utf8<'a>(part: &str, bytes: &'a [u8]) -> OfficeResult<&'a str> {
    std::str::from_utf8(bytes).map_err(|e| {
        OfficeError::malformed(
            FormatKind::Docx,
            format!("OOXML part '{part}' is not valid UTF-8: {e}"),
        )
    })
}

fn parse_styles_map(archive: &ZipArchive) -> BTreeMap<String, u8> {
    let mut map = BTreeMap::new();
    let Some(member) = archive.get(STYLES_XML) else {
        return map;
    };
    let Ok(xml_str) = std::str::from_utf8(&member.uncompressed) else {
        return map;
    };
    let Ok(root) = parse_xml(xml_str) else {
        return map;
    };
    for style in root.children_local("style") {
        let Some(style_id) = style.attr("styleId") else {
            continue;
        };
        // Prefer explicit <w:pPr>/<w:outlineLvl w:val="0"/> (0-based -> level 1..=6).
        let outline_lvl = style
            .child_local("pPr")
            .and_then(|ppr| ppr.child_local("outlineLvl"))
            .and_then(|ol| ol.attr("val"))
            .and_then(|v| v.parse::<u8>().ok())
            .filter(|&lvl| lvl < 6)
            .map(|lvl| lvl + 1);
        let name_lvl = style
            .child_local("name")
            .and_then(|n| n.attr("val"))
            .and_then(heading_level_from_style_name);
        if let Some(level) = outline_lvl
            .or(name_lvl)
            .or_else(|| heading_level_from_style_name(style_id))
        {
            map.insert(style_id.to_owned(), level);
        }
    }
    map
}

fn heading_level_from_style_name(name: &str) -> Option<u8> {
    let lower = name.trim().to_ascii_lowercase();
    let rest = lower
        .strip_prefix("heading ")
        .or_else(|| lower.strip_prefix("heading"))?;
    let level: u8 = rest.trim().parse().ok()?;
    (1..=6).contains(&level).then_some(level)
}

fn parse_rels_map(archive: &ZipArchive) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let Some(member) = archive.get(DOCUMENT_RELS_XML) else {
        return map;
    };
    let Ok(xml_str) = std::str::from_utf8(&member.uncompressed) else {
        return map;
    };
    let Ok(root) = parse_xml(xml_str) else {
        return map;
    };
    for rel in root.children_local("Relationship") {
        if let (Some(id), Some(target)) = (rel.attr("Id"), rel.attr("Target")) {
            map.insert(id.to_owned(), target.to_owned());
        }
    }
    map
}

fn parse_core_props(archive: &ZipArchive, meta: &mut DocumentMetadata) {
    let Some(member) = archive.get(CORE_PROPS_XML) else {
        return;
    };
    let Ok(xml_str) = std::str::from_utf8(&member.uncompressed) else {
        return;
    };
    let Ok(root) = parse_xml(xml_str) else {
        return;
    };
    for child in root.child_elements() {
        let val = child.text_content().trim().to_owned();
        if val.is_empty() {
            continue;
        }
        match child.local_name.as_str() {
            "title" => meta.title = Some(val),
            "creator" => meta.author = Some(val),
            "subject" => meta.subject = Some(val),
            "description" => meta.description = Some(val),
            "created" => meta.created = Some(val),
            "modified" => meta.modified = Some(val),
            "language" => meta.language = Some(val),
            "keywords" | "category" | "lastModifiedBy" | "revision" => {
                meta.custom.insert(child.local_name.clone(), val);
            }
            _ => {}
        }
    }
}

fn parse_app_props(archive: &ZipArchive, meta: &mut DocumentMetadata) {
    let Some(member) = archive.get(APP_PROPS_XML) else {
        return;
    };
    let Ok(xml_str) = std::str::from_utf8(&member.uncompressed) else {
        return;
    };
    let Ok(root) = parse_xml(xml_str) else {
        return;
    };
    for child in root.child_elements() {
        let val = child.text_content().trim().to_owned();
        if val.is_empty() {
            continue;
        }
        match child.local_name.as_str() {
            "Pages" => {
                if let Ok(n) = val.parse::<usize>() {
                    meta.page_count = Some(n);
                }
            }
            "Words" => {
                if let Ok(n) = val.parse::<usize>() {
                    meta.word_count = Some(n);
                }
            }
            "Application" => {
                meta.custom.insert("application".to_owned(), val);
            }
            _ => {}
        }
    }
}

fn inspect_block_flags(el: &XmlElement) -> BlockFlags {
    BlockFlags {
        has_tracked_changes: el.has_descendant_local(&["ins", "del", "moveFrom", "moveTo"]),
        has_ole: el.has_descendant_local(&["object", "OLEObject", "oleObject"]),
        has_drawing_or_field: el.has_descendant_local(&[
            "drawing",
            "pict",
            "AlternateContent",
            "fldChar",
            "fldSimple",
        ]),
        has_sect_pr: el
            .child_local("pPr")
            .and_then(|ppr| ppr.child_local("sectPr"))
            .is_some(),
        in_content_control: false,
        has_locked_control: el.has_descendant_local(CONTROL_LOCKS),
    }
}

/// True when rebuilding `p` from its text and first run style loses nothing else.
fn is_plain_paragraph(p: &XmlElement) -> bool {
    p.child_elements()
        .all(|child| match child.local_name.as_str() {
            "pPr" | "proofErr" => true,
            "r" => child.child_elements().all(|rc| {
                matches!(
                    rc.local_name.as_str(),
                    "rPr" | "t" | "tab" | "br" | "cr" | "lastRenderedPageBreak"
                )
            }),
            _ => false,
        })
}

/// Style to use when a paragraph has to be rebuilt: its first run's own properties.
/// A later run's style must not spread over text that never had it.
fn leading_run_style(segments: &[TextSegment], p: &XmlElement) -> Option<(usize, usize)> {
    match segments.first() {
        Some(seg) => seg.r_pr_span,
        None => p
            .child_local("r")
            .and_then(|r| r.child_local("rPr"))
            .map(|pr| pr.span),
    }
}

fn parse_paragraph(
    _doc_xml: &str,
    p: &XmlElement,
    block_index: usize,
    style_headings: &BTreeMap<String, u8>,
    rels_map: &BTreeMap<String, String>,
    diagnostics: &mut Vec<Diagnostic>,
) -> ParsedBodyBlock {
    let flags = inspect_block_flags(p);
    let para_id = p.attr("paraId").map(str::to_owned);
    let anchor = Anchor::Block {
        index: block_index,
        id: para_id,
    };

    let p_pr = p.child_local("pPr");
    let p_pr_span = p_pr.map(|el| el.span);
    let style = p_pr
        .and_then(|pr| pr.child_local("pStyle"))
        .and_then(|st| st.attr("val"))
        .map(str::to_owned);

    let outline_lvl = p_pr
        .and_then(|pr| pr.child_local("outlineLvl"))
        .and_then(|ol| ol.attr("val"))
        .and_then(|v| v.parse::<u8>().ok())
        .filter(|&lvl| lvl < 6)
        .map(|lvl| lvl + 1);

    let heading_level = outline_lvl.or_else(|| {
        style.as_deref().and_then(|s| {
            style_headings
                .get(s)
                .copied()
                .or_else(|| heading_level_from_style_name(s))
        })
    });

    let num_pr = p_pr.and_then(|pr| pr.child_local("numPr"));

    let mut runs = Vec::new();
    let mut text = String::new();
    let mut segments = Vec::new();
    extract_paragraph_runs(p, rels_map, None, &mut runs, &mut text, &mut segments);
    let first_r_pr_span = leading_run_style(&segments, p);

    if flags.has_tracked_changes {
        diagnostics.push(
            Diagnostic::warning(
                "docx_tracked_changes_unsupported",
                format!(
                    "Block {} contains tracked changes (w:ins/w:del); read-only text shown and direct edits are refused.",
                    anchor.canonical()
                ),
            )
            .with_anchor(anchor.clone()),
        );
    }
    if flags.has_ole {
        diagnostics.push(
            Diagnostic::warning(
                "docx_macros_ole_unsupported",
                format!(
                    "Block {} contains an embedded OLE object; preserved untouched on round trip.",
                    anchor.canonical()
                ),
            )
            .with_anchor(anchor.clone()),
        );
    }
    if flags.has_drawing_or_field {
        diagnostics.push(
            Diagnostic::info(
                "docx_drawingml_passthrough",
                format!(
                    "Block {} contains DrawingML, field, or layout markup preserved untouched on round trip.",
                    anchor.canonical()
                ),
            )
            .with_anchor(anchor.clone()),
        );
    }

    let kind = if let Some(level) = heading_level {
        BlockKind::Heading { level }
    } else if let Some(npr) = num_pr {
        let depth = npr
            .child_local("ilvl")
            .and_then(|i| i.attr("val"))
            .and_then(|v| v.parse::<u8>().ok())
            .unwrap_or(0);
        let ordered = style
            .as_deref()
            .is_some_and(|s| s.to_ascii_lowercase().contains("number"));
        BlockKind::ListItem {
            ordered,
            depth,
            marker: None,
        }
    } else if text.is_empty() && flags.has_drawing_or_field {
        BlockKind::RawPassthrough {
            tag: "w:drawing".to_owned(),
        }
    } else {
        BlockKind::Paragraph
    };

    let open_tag_end = p.inner_span.map_or(p.span.1, |(start, _)| start);

    ParsedBodyBlock {
        block: Block {
            anchor,
            kind,
            text,
            runs,
            table: None,
            style,
            line_span: None,
            source_part: Some(DOCUMENT_XML.to_owned()),
        },
        span: p.span,
        open_tag_end,
        p_pr_span,
        first_r_pr_span,
        segments,
        is_plain: is_plain_paragraph(p),
        flags,
        cells: Vec::new(),
    }
}

fn extract_paragraph_runs(
    container: &XmlElement,
    rels_map: &BTreeMap<String, String>,
    link: Option<&str>,
    runs: &mut Vec<InlineRun>,
    full_text: &mut String,
    segments: &mut Vec<TextSegment>,
) {
    for child in container.child_elements() {
        match child.local_name.as_str() {
            "r" => {
                let r_pr = child.child_local("rPr");
                let bold = r_pr.is_some_and(|pr| has_bool_prop(pr, "b"));
                let italic = r_pr.is_some_and(|pr| has_bool_prop(pr, "i"));
                let underline = r_pr.is_some_and(|pr| {
                    pr.child_local("u")
                        .is_some_and(|u| u.attr("val") != Some("none"))
                });
                let strikethrough = r_pr.is_some_and(|pr| has_bool_prop(pr, "strike"));

                let mut run_text = String::new();
                for rc in child.child_elements() {
                    let start = full_text.len() + run_text.len();
                    let is_text = rc.local_name == "t";
                    match rc.local_name.as_str() {
                        "t" => run_text.push_str(&rc.text_content()),
                        "tab" => run_text.push('\t'),
                        "br" | "cr" => run_text.push('\n'),
                        "noBreakHyphen" => run_text.push('-'),
                        _ => continue,
                    }
                    segments.push(TextSegment {
                        start,
                        end: full_text.len() + run_text.len(),
                        span: rc.span,
                        prefix: rc
                            .name
                            .rsplit_once(':')
                            .map_or_else(String::new, |(p, _)| format!("{p}:")),
                        is_text,
                        r_pr_span: r_pr.map(|pr| pr.span),
                    });
                }
                if !run_text.is_empty() {
                    full_text.push_str(&run_text);
                    runs.push(InlineRun {
                        text: run_text,
                        bold,
                        italic,
                        underline,
                        strikethrough,
                        code: false,
                        link: link.map(str::to_owned),
                    });
                }
            }
            "hyperlink" => {
                let target = child
                    .attr("id")
                    .and_then(|rid| rels_map.get(rid))
                    .map(String::as_str);
                extract_paragraph_runs(child, rels_map, target, runs, full_text, segments);
            }
            "ins" | "moveTo" | "smartTag" | "sdt" | "sdtContent" | "customXml" | "dir" | "bdo"
            | "fldSimple" => {
                // Include inserted revision text on read while flagging tracked changes.
                extract_paragraph_runs(child, rels_map, link, runs, full_text, segments);
            }
            "del" => {
                // Omit deleted revision text from accepted-view text extraction.
            }
            _ => {}
        }
    }
}

fn has_bool_prop(r_pr: &XmlElement, prop: &str) -> bool {
    let Some(el) = r_pr.child_local(prop) else {
        return false;
    };
    !matches!(el.attr("val"), Some("0" | "false" | "off"))
}

fn parse_table(
    _doc_xml: &str,
    tbl: &XmlElement,
    block_index: usize,
    table_index: usize,
    diagnostics: &mut Vec<Diagnostic>,
) -> ParsedBodyBlock {
    let mut rows = Vec::new();
    let mut parsed_cells = Vec::new();
    let mut headers = Vec::new();

    for (r_idx, tr) in tbl.children_local("tr").enumerate() {
        let is_header_row = r_idx == 0
            && tr
                .child_local("trPr")
                .and_then(|pr| pr.child_local("tblHeader"))
                .is_some();
        let mut row_cells = Vec::new();
        for (c_idx, tc) in tr.children_local("tc").enumerate() {
            let tc_pr = tc.child_local("tcPr");
            let col_span = tc_pr
                .and_then(|pr| pr.child_local("gridSpan"))
                .and_then(|gs| gs.attr("val"))
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(1);

            let cell_flags = inspect_block_flags(tc);
            let mut cell_text = String::new();
            let mut paragraphs: Vec<CellParagraph> = Vec::new();
            let mut first_p_pr_span = None;
            let mut first_r_pr_span = None;
            let empty_rels = BTreeMap::new();
            for p in tc.children_local("p") {
                if first_p_pr_span.is_none() {
                    first_p_pr_span = p.child_local("pPr").map(|el| el.span);
                }
                let mut runs = Vec::new();
                let mut p_text = String::new();
                let mut segments = Vec::new();
                extract_paragraph_runs(p, &empty_rels, None, &mut runs, &mut p_text, &mut segments);
                if paragraphs.is_empty() {
                    first_r_pr_span = leading_run_style(&segments, p);
                } else {
                    cell_text.push('\n');
                }
                let start = cell_text.len();
                cell_text.push_str(&p_text);
                paragraphs.push(CellParagraph {
                    start,
                    end: cell_text.len(),
                    segments,
                });
            }
            let is_plain = tc.child_elements().all(|child| {
                child.local_name == "tcPr" || (child.local_name == "p" && is_plain_paragraph(child))
            });
            let anchor = Anchor::TableCell {
                table_index,
                row: r_idx,
                col: c_idx,
                block_index: Some(block_index),
            };

            if cell_flags.has_tracked_changes {
                diagnostics.push(
                    Diagnostic::warning(
                        "docx_tracked_changes_unsupported",
                        format!(
                            "Table cell {} contains tracked changes; edits to this cell are refused.",
                            anchor.canonical()
                        ),
                    )
                    .with_anchor(anchor.clone()),
                );
            }
            if cell_flags.has_ole {
                diagnostics.push(
                    Diagnostic::warning(
                        "docx_macros_ole_unsupported",
                        format!(
                            "Table cell {} contains an embedded OLE object.",
                            anchor.canonical()
                        ),
                    )
                    .with_anchor(anchor.clone()),
                );
            }

            if is_header_row {
                headers.push(cell_text.clone());
            }

            row_cells.push(TableCell {
                anchor,
                text: cell_text.clone(),
                col_span,
                row_span: 1,
            });
            parsed_cells.push(ParsedCell {
                row: r_idx,
                col: c_idx,
                block_index,
                span: tc.span,
                open_tag_end: tc.inner_span.map_or(tc.span.1, |(s, _)| s),
                tc_pr_span: tc_pr.map(|el| el.span),
                first_p_pr_span,
                first_r_pr_span,
                text: cell_text,
                paragraphs,
                is_plain,
                flags: cell_flags,
            });
        }
        rows.push(TableRow { cells: row_cells });
    }

    let open_tag_end = tbl.inner_span.map_or(tbl.span.1, |(s, _)| s);
    ParsedBodyBlock {
        block: Block {
            anchor: Anchor::Block {
                index: block_index,
                id: None,
            },
            kind: BlockKind::Table,
            text: String::new(),
            runs: Vec::new(),
            table: Some(Table {
                index: table_index,
                headers,
                rows,
            }),
            style: None,
            line_span: None,
            source_part: Some(DOCUMENT_XML.to_owned()),
        },
        span: tbl.span,
        open_tag_end,
        p_pr_span: None,
        first_r_pr_span: None,
        segments: Vec::new(),
        is_plain: false,
        flags: inspect_block_flags(tbl),
        cells: parsed_cells,
    }
}

fn build_sections(blocks: &[ParsedBodyBlock]) -> Vec<Section> {
    if blocks.is_empty() {
        return Vec::new();
    }
    let mut headings = Vec::new();
    for (idx, pb) in blocks.iter().enumerate() {
        if let BlockKind::Heading { level } = pb.block.kind {
            headings.push((idx, level, pb.block.text.clone()));
        }
    }
    let mut sections = Vec::new();
    if headings.is_empty() {
        sections.push(Section {
            index: 0,
            heading: None,
            level: None,
            block_range: (0, blocks.len()),
        });
        return sections;
    }
    if headings[0].0 > 0 {
        sections.push(Section {
            index: sections.len(),
            heading: None,
            level: None,
            block_range: (0, headings[0].0),
        });
    }
    for (i, &(start, level, ref title)) in headings.iter().enumerate() {
        let end = headings
            .get(i + 1)
            .map_or(blocks.len(), |&(next, _, _)| next);
        sections.push(Section {
            index: sections.len(),
            heading: Some(title.clone()),
            level: Some(level),
            block_range: (start, end),
        });
    }
    sections
}

fn check_editable_flags(flags: BlockFlags) -> OfficeResult<()> {
    if flags.has_ole {
        return Err(OfficeError::format_limitation(
            FormatKind::Docx,
            lim_macros_ole(),
        ));
    }
    if flags.has_tracked_changes {
        return Err(OfficeError::format_limitation(
            FormatKind::Docx,
            lim_tracked_changes(),
        ));
    }
    if flags.has_drawing_or_field {
        return Err(OfficeError::format_limitation(
            FormatKind::Docx,
            lim_drawingml_passthrough(),
        ));
    }
    if flags.has_locked_control {
        return Err(OfficeError::format_limitation(
            FormatKind::Docx,
            lim_content_controls(),
        ));
    }
    Ok(())
}

/// Content controls may require at least one block and may forbid more than one,
/// so blocks are only added or removed outside them.
fn check_block_structure_editable(flags: BlockFlags) -> OfficeResult<()> {
    if flags.in_content_control {
        return Err(OfficeError::format_limitation(
            FormatKind::Docx,
            lim_content_controls(),
        ));
    }
    Ok(())
}

fn find_block<'a>(
    parsed: &'a ParsedDocx,
    index: usize,
    id: Option<&str>,
) -> OfficeResult<&'a ParsedBodyBlock> {
    if parsed.blocks.is_empty() {
        return Err(OfficeError::target_not_found(
            FormatKind::Docx,
            format!("DOCX body has no blocks; cannot address block:{index}"),
        ));
    }
    let pb = parsed.blocks.get(index).ok_or_else(|| {
        OfficeError::out_of_range(
            FormatKind::Docx,
            format!(
                "Block index {index} is out of bounds (0..={})",
                parsed.blocks.len() - 1
            ),
            0,
            parsed.blocks.len() - 1,
        )
    })?;
    if let Some(want_id) = id
        && let Anchor::Block { id: actual_id, .. } = &pb.block.anchor
        && actual_id.as_deref() != Some(want_id)
    {
        return Err(OfficeError::target_not_found(
            FormatKind::Docx,
            format!("Block {index} does not match expected id '{want_id}'"),
        ));
    }
    Ok(pb)
}

fn find_table_cell(
    parsed: &ParsedDocx,
    table_index: usize,
    row: usize,
    col: usize,
) -> OfficeResult<&ParsedCell> {
    let table_block = parsed
        .blocks
        .iter()
        .find(|pb| {
            pb.block
                .table
                .as_ref()
                .is_some_and(|t| t.index == table_index)
        })
        .ok_or_else(|| {
            OfficeError::target_not_found(
                FormatKind::Docx,
                format!("Table {table_index} not found"),
            )
        })?;
    table_block
        .cells
        .iter()
        .find(|c| c.row == row && c.col == col)
        .ok_or_else(|| {
            OfficeError::target_not_found(
                FormatKind::Docx,
                format!("Table cell table:{table_index}/r{row}c{col} not found"),
            )
        })
}

fn render_run_xml(r_pr_xml: Option<&str>, text: &str) -> String {
    let mut out = String::from("<w:r>");
    if let Some(rpr) = r_pr_xml {
        out.push_str(rpr);
    }
    let normalized = text.replace("\r\n", "\n");
    for (line_idx, line) in normalized.split('\n').enumerate() {
        if line_idx > 0 {
            out.push_str("<w:br/>");
        }
        for (tab_idx, segment) in line.split('\t').enumerate() {
            if tab_idx > 0 {
                out.push_str("<w:tab/>");
            }
            if !segment.is_empty() || (line_idx == 0 && tab_idx == 0 && normalized.is_empty()) {
                let needs_preserve =
                    segment.starts_with(' ') || segment.ends_with(' ') || segment.contains("  ");
                if needs_preserve {
                    out.push_str("<w:t xml:space=\"preserve\">");
                } else {
                    out.push_str("<w:t>");
                }
                out.push_str(&escape_xml_text(segment));
                out.push_str("</w:t>");
            }
        }
    }
    out.push_str("</w:r>");
    out
}

fn render_updated_paragraph(doc_xml: &str, pb: &ParsedBodyBlock, new_text: &str) -> String {
    let open_tag = &doc_xml[pb.span.0..pb.open_tag_end];
    let is_self_closing = open_tag.ends_with("/>");
    let open_clean = if is_self_closing {
        format!("{}>", &open_tag[..open_tag.len() - 2])
    } else {
        open_tag.to_owned()
    };
    let p_pr = pb.p_pr_span.map(|(s, e)| &doc_xml[s..e]).unwrap_or("");
    let r_pr = pb.first_r_pr_span.map(|(s, e)| &doc_xml[s..e]);
    let run_xml = if new_text.is_empty() {
        String::new()
    } else {
        render_run_xml(r_pr, new_text)
    };
    format!("{open_clean}{p_pr}{run_xml}</w:p>")
}

fn render_updated_cell(doc_xml: &str, cell: &ParsedCell, new_text: &str) -> String {
    let open_tag = &doc_xml[cell.span.0..cell.open_tag_end];
    let is_self_closing = open_tag.ends_with("/>");
    let open_clean = if is_self_closing {
        format!("{}>", &open_tag[..open_tag.len() - 2])
    } else {
        open_tag.to_owned()
    };
    let tc_pr = cell.tc_pr_span.map(|(s, e)| &doc_xml[s..e]).unwrap_or("");
    let p_pr = cell
        .first_p_pr_span
        .map(|(s, e)| &doc_xml[s..e])
        .unwrap_or("");
    let r_pr = cell.first_r_pr_span.map(|(s, e)| &doc_xml[s..e]);

    let normalized = new_text.replace("\r\n", "\n");
    let mut paragraphs = String::new();
    for line in normalized.split('\n') {
        paragraphs.push_str("<w:p>");
        paragraphs.push_str(p_pr);
        if !line.is_empty() {
            paragraphs.push_str(&render_run_xml(r_pr, line));
        }
        paragraphs.push_str("</w:p>");
    }
    format!("{open_clean}{tc_pr}{paragraphs}</w:tc>")
}

impl<'a> TextChange<'a> {
    /// Replace `old[start..end]` with `insert`, trimming text both sides share so
    /// unchanged words keep their own formatting.
    fn new(old: &str, start: usize, end: usize, insert: &'a str) -> Self {
        let before = &old[start..end];
        let prefix: usize = before
            .chars()
            .zip(insert.chars())
            .take_while(|(a, b)| a == b)
            .map(|(a, _)| a.len_utf8())
            .sum();
        let suffix: usize = before[prefix..]
            .chars()
            .rev()
            .zip(insert[prefix..].chars().rev())
            .take_while(|(a, b)| a == b)
            .map(|(a, _)| a.len_utf8())
            .sum();
        Self {
            start: start + prefix,
            end: end - suffix,
            insert: &insert[prefix..insert.len() - suffix],
        }
    }
}

/// Render text as `<w:t>` nodes, with line breaks and tabs as their own elements.
fn render_text_nodes(prefix: &str, text: &str) -> String {
    let mut out = String::new();
    for (line_idx, line) in text.split('\n').enumerate() {
        if line_idx > 0 {
            out.push_str(&format!("<{prefix}br/>"));
        }
        for (tab_idx, part) in line.split('\t').enumerate() {
            if tab_idx > 0 {
                out.push_str(&format!("<{prefix}tab/>"));
            }
            if !part.is_empty() {
                out.push_str(&format!(
                    "<{prefix}t xml:space=\"preserve\">{}</{prefix}t>",
                    escape_xml_text(part)
                ));
            }
        }
    }
    out
}

/// Apply `change` to the text nodes it touches and return `xml[span]` rewritten.
///
/// `base` is where the paragraph starts inside the text that `change` addresses.
/// Everything else in the paragraph stays byte-identical. Returns the new XML and
/// how many text nodes changed, or `None` when no text node can hold the new text.
fn splice_text(
    xml: &str,
    span: (usize, usize),
    segments: &[TextSegment],
    old: &str,
    base: usize,
    change: &TextChange<'_>,
) -> Option<(String, usize)> {
    let (start, end) = (change.start - base, change.end - base);
    let overlaps = |seg: &TextSegment| seg.start < end && seg.end > start;
    let host = segments
        .iter()
        .position(|seg| seg.is_text && overlaps(seg))
        .or_else(|| {
            segments
                .iter()
                .position(|seg| seg.is_text && seg.start < start && seg.end == start)
        })
        .or_else(|| {
            segments
                .iter()
                .position(|seg| seg.is_text && (seg.start..=seg.end).contains(&start))
        })
        .or_else(|| {
            segments
                .iter()
                .position(|seg| seg.is_text && seg.start == end)
        });
    if host.is_none() && !change.insert.is_empty() {
        return None;
    }

    let mut out = String::with_capacity(span.1 - span.0 + change.insert.len());
    let mut cursor = span.0;
    let mut touched_text = 0usize;
    for (idx, seg) in segments.iter().enumerate() {
        let is_host = host == Some(idx);
        if !is_host && !overlaps(seg) {
            continue;
        }
        out.push_str(&xml[cursor..seg.span.0]);
        cursor = seg.span.1;
        if !seg.is_text {
            continue;
        }
        touched_text += 1;
        let text = &old[base + seg.start..base + seg.end];
        let keep_head = start.clamp(seg.start, seg.end) - seg.start;
        let keep_tail = end.clamp(seg.start, seg.end) - seg.start;
        let mut updated = text[..keep_head].to_owned();
        if is_host {
            updated.push_str(change.insert);
        }
        updated.push_str(&text[keep_tail..]);
        out.push_str(&render_text_nodes(&seg.prefix, &updated));
    }
    out.push_str(&xml[cursor..span.1]);
    Some((out, touched_text))
}

fn runs_merged_diagnostic(anchor: &Anchor, touched: usize) -> Vec<Diagnostic> {
    if touched < 2 {
        return Vec::new();
    }
    vec![
        Diagnostic::info(
            "docx_runs_consolidated",
            format!(
                "The replaced text crossed {touched} differently formatted runs; the new text uses the first run's formatting."
            ),
        )
        .with_anchor(anchor.clone()),
    ]
}

/// Rewrite one paragraph block. Falls back to a full rebuild only when nothing
/// besides text would be lost.
fn rewrite_paragraph(
    parsed: &ParsedDocx,
    pb: &ParsedBodyBlock,
    change: &TextChange<'_>,
    updated_text: &str,
) -> OfficeResult<(String, Vec<Diagnostic>)> {
    if let Some((xml, touched)) = splice_text(
        &parsed.doc_xml,
        pb.span,
        &pb.segments,
        &pb.block.text,
        0,
        change,
    ) {
        return Ok((xml, runs_merged_diagnostic(&pb.block.anchor, touched)));
    }
    if pb.is_plain {
        return Ok((
            render_updated_paragraph(&parsed.doc_xml, pb, updated_text),
            Vec::new(),
        ));
    }
    Err(OfficeError::format_limitation(
        FormatKind::Docx,
        lim_inline_structure(),
    ))
}

/// Rewrite one table cell, changing a single paragraph in place when possible.
fn rewrite_cell(
    parsed: &ParsedDocx,
    cell: &ParsedCell,
    anchor: &Anchor,
    change: &TextChange<'_>,
    updated_text: &str,
) -> OfficeResult<(String, Vec<Diagnostic>)> {
    if !change.insert.contains('\n')
        && let Some(para) = cell
            .paragraphs
            .iter()
            .find(|p| p.start <= change.start && change.end <= p.end)
        && let Some((xml, touched)) = splice_text(
            &parsed.doc_xml,
            cell.span,
            &para.segments,
            &cell.text,
            para.start,
            change,
        )
    {
        return Ok((xml, runs_merged_diagnostic(anchor, touched)));
    }
    if cell.is_plain {
        return Ok((
            render_updated_cell(&parsed.doc_xml, cell, updated_text),
            Vec::new(),
        ));
    }
    Err(OfficeError::format_limitation(
        FormatKind::Docx,
        lim_inline_structure(),
    ))
}

fn plan_body_replace_text(
    parsed: &ParsedDocx,
    anchor: &Anchor,
    expected: Option<&str>,
    new_text: &str,
    order: usize,
) -> OfficeResult<Option<XmlPatch>> {
    match anchor {
        Anchor::Block { index, id } => {
            let pb = find_block(parsed, *index, id.as_deref())?;
            if pb.block.kind == BlockKind::Table {
                return Err(OfficeError::invalid_operation(
                    "Use Anchor::TableCell to edit individual DOCX table cells",
                )
                .with_format(FormatKind::Docx));
            }
            check_editable_flags(pb.flags)?;
            if let Some(exp) = expected
                && pb.block.text != exp
            {
                return Err(OfficeError::invalid_operation(format!(
                    "Expected text mismatch at {}: expected {:?}, found {:?}",
                    anchor.canonical(),
                    exp,
                    pb.block.text
                ))
                .with_format(FormatKind::Docx));
            }
            let normalized_new = new_text.replace("\r\n", "\n");
            if pb.block.text == normalized_new {
                return Ok(None);
            }
            let change = TextChange::new(&pb.block.text, 0, pb.block.text.len(), &normalized_new);
            let (replacement, diagnostics) =
                rewrite_paragraph(parsed, pb, &change, &normalized_new)?;
            let preview = ChangePreview::from_text(
                pb.block.anchor.clone(),
                format!("Update text in {}", pb.block.anchor.canonical()),
                pb.block.text.clone(),
                normalized_new,
            );
            Ok(Some(XmlPatch {
                start: pb.span.0,
                end: pb.span.1,
                order,
                replacement,
                preview,
                diagnostics,
            }))
        }
        Anchor::TableCell {
            table_index,
            row,
            col,
            ..
        } => {
            let cell = find_table_cell(parsed, *table_index, *row, *col)?;
            check_editable_flags(cell.flags)?;
            if let Some(exp) = expected
                && cell.text != exp
            {
                return Err(OfficeError::invalid_operation(format!(
                    "Expected text mismatch at {}: expected {:?}, found {:?}",
                    anchor.canonical(),
                    exp,
                    cell.text
                ))
                .with_format(FormatKind::Docx));
            }
            let normalized_new = new_text.replace("\r\n", "\n");
            if cell.text == normalized_new {
                return Ok(None);
            }
            let resolved_anchor = Anchor::TableCell {
                table_index: *table_index,
                row: *row,
                col: *col,
                block_index: Some(cell.block_index),
            };
            let change = TextChange::new(&cell.text, 0, cell.text.len(), &normalized_new);
            let (replacement, diagnostics) =
                rewrite_cell(parsed, cell, &resolved_anchor, &change, &normalized_new)?;
            let preview = ChangePreview::from_text(
                resolved_anchor,
                format!("Update DOCX table cell {}", anchor.canonical()),
                cell.text.clone(),
                normalized_new,
            );
            Ok(Some(XmlPatch {
                start: cell.span.0,
                end: cell.span.1,
                order,
                replacement,
                preview,
                diagnostics,
            }))
        }
        _ => Err(OfficeError::invalid_operation(format!(
            "Unsupported anchor {} for DOCX ReplaceText",
            anchor.canonical()
        ))
        .with_format(FormatKind::Docx)),
    }
}

fn plan_body_replace_substring(
    parsed: &ParsedDocx,
    anchor: &Anchor,
    old_text: &str,
    new_text: &str,
    order: usize,
) -> OfficeResult<Option<XmlPatch>> {
    if old_text.is_empty() {
        return Err(
            OfficeError::invalid_operation("ReplaceSubstring old_text cannot be empty")
                .with_format(FormatKind::Docx),
        );
    }

    match anchor {
        Anchor::Block { index, id } => {
            let pb = find_block(parsed, *index, id.as_deref())?;
            if pb.block.kind == BlockKind::Table {
                return Err(OfficeError::invalid_operation(
                    "Use Anchor::TableCell to edit substrings in DOCX table cells",
                )
                .with_format(FormatKind::Docx));
            }
            check_editable_flags(pb.flags)?;
            let count = pb.block.text.matches(old_text).count();
            if count == 0 {
                return Err(OfficeError::target_not_found(
                    FormatKind::Docx,
                    format!(
                        "Substring {:?} not found in {}",
                        old_text,
                        anchor.canonical()
                    ),
                ));
            }
            if count > 1 {
                return Err(OfficeError::invalid_operation(format!(
                    "Substring {:?} matched {count} times in {}",
                    old_text,
                    anchor.canonical()
                ))
                .with_format(FormatKind::Docx));
            }
            let normalized_new = new_text.replace("\r\n", "\n");
            if old_text == normalized_new {
                return Ok(None);
            }
            let updated_text = pb.block.text.replacen(old_text, &normalized_new, 1);
            let at = pb.block.text.find(old_text).unwrap_or_default();
            let change = TextChange::new(&pb.block.text, at, at + old_text.len(), &normalized_new);
            let (replacement, diagnostics) = rewrite_paragraph(parsed, pb, &change, &updated_text)?;
            let preview = ChangePreview::from_text(
                pb.block.anchor.clone(),
                format!("Replace substring in {}", pb.block.anchor.canonical()),
                pb.block.text.clone(),
                updated_text,
            );
            Ok(Some(XmlPatch {
                start: pb.span.0,
                end: pb.span.1,
                order,
                replacement,
                preview,
                diagnostics,
            }))
        }
        Anchor::TableCell {
            table_index,
            row,
            col,
            ..
        } => {
            let cell = find_table_cell(parsed, *table_index, *row, *col)?;
            check_editable_flags(cell.flags)?;
            let count = cell.text.matches(old_text).count();
            if count == 0 {
                return Err(OfficeError::target_not_found(
                    FormatKind::Docx,
                    format!(
                        "Substring {:?} not found in {}",
                        old_text,
                        anchor.canonical()
                    ),
                ));
            }
            if count > 1 {
                return Err(OfficeError::invalid_operation(format!(
                    "Substring {:?} matched {count} times in {}",
                    old_text,
                    anchor.canonical()
                ))
                .with_format(FormatKind::Docx));
            }
            let normalized_new = new_text.replace("\r\n", "\n");
            if old_text == normalized_new {
                return Ok(None);
            }
            let updated_text = cell.text.replacen(old_text, &normalized_new, 1);
            let resolved_anchor = Anchor::TableCell {
                table_index: *table_index,
                row: *row,
                col: *col,
                block_index: Some(cell.block_index),
            };
            let at = cell.text.find(old_text).unwrap_or_default();
            let change = TextChange::new(&cell.text, at, at + old_text.len(), &normalized_new);
            let (replacement, diagnostics) =
                rewrite_cell(parsed, cell, &resolved_anchor, &change, &updated_text)?;
            let preview = ChangePreview::from_text(
                resolved_anchor,
                format!("Replace substring in {}", anchor.canonical()),
                cell.text.clone(),
                updated_text,
            );
            Ok(Some(XmlPatch {
                start: cell.span.0,
                end: cell.span.1,
                order,
                replacement,
                preview,
                diagnostics,
            }))
        }
        _ => Err(OfficeError::invalid_operation(format!(
            "Unsupported anchor {} for DOCX ReplaceSubstring",
            anchor.canonical()
        ))
        .with_format(FormatKind::Docx)),
    }
}

fn plan_body_insert_block(
    parsed: &ParsedDocx,
    position: &InsertPosition,
    kind: &BlockKind,
    text: &str,
    style: Option<&str>,
    order: usize,
) -> OfficeResult<XmlPatch> {
    let p_pr_xml = match kind {
        BlockKind::Heading { level } => {
            if !(1..=6).contains(level) {
                return Err(OfficeError::out_of_range(
                    FormatKind::Docx,
                    format!("Heading level {level} must be 1..=6"),
                    1,
                    6,
                ));
            }
            let st = style
                .map(str::to_owned)
                .unwrap_or_else(|| format!("Heading{level}"));
            format!(
                "<w:pPr><w:pStyle w:val=\"{}\"/></w:pPr>",
                escape_xml_attr(&st)
            )
        }
        BlockKind::Paragraph => match style {
            Some(st) => format!(
                "<w:pPr><w:pStyle w:val=\"{}\"/></w:pPr>",
                escape_xml_attr(st)
            ),
            None => String::new(),
        },
        BlockKind::ListItem { depth, .. } => {
            let st = style.unwrap_or("ListParagraph");
            format!(
                "<w:pPr><w:pStyle w:val=\"{}\"/><w:numPr><w:ilvl w:val=\"{depth}\"/><w:numId w:val=\"1\"/></w:numPr></w:pPr>",
                escape_xml_attr(st)
            )
        }
        _ => {
            return Err(OfficeError::invalid_operation(format!(
                "DOCX InsertBlock supports Paragraph, Heading, and ListItem, not {:?}",
                kind
            ))
            .with_format(FormatKind::Docx));
        }
    };

    let normalized = text.replace("\r\n", "\n");
    let run_xml = if normalized.is_empty() {
        String::new()
    } else {
        render_run_xml(None, &normalized)
    };
    let inserted_xml = format!("<w:p>{p_pr_xml}{run_xml}</w:p>");

    let (insert_at, anchor_label) = match position {
        InsertPosition::Start => (parsed.body_inner_span.0, Anchor::Document),
        InsertPosition::End => (
            parsed
                .trailing_sect_pr_start
                .unwrap_or(parsed.body_inner_span.1),
            Anchor::Document,
        ),
        InsertPosition::Before(anchor) => {
            let pb = resolve_insert_target(parsed, anchor, false)?;
            check_block_structure_editable(pb.flags)?;
            (pb.span.0, anchor.clone())
        }
        InsertPosition::After(anchor) => {
            let pb = resolve_insert_target(parsed, anchor, true)?;
            check_block_structure_editable(pb.flags)?;
            (pb.span.1, anchor.clone())
        }
    };

    let preview = ChangePreview::from_text(
        anchor_label,
        format!("{INSERT_SUMMARY}{:?} block", kind),
        String::new(),
        normalized,
    );

    Ok(XmlPatch {
        start: insert_at,
        end: insert_at,
        order,
        replacement: inserted_xml,
        preview,
        diagnostics: Vec::new(),
    })
}

fn resolve_insert_target<'a>(
    parsed: &'a ParsedDocx,
    anchor: &Anchor,
    end_of_section: bool,
) -> OfficeResult<&'a ParsedBodyBlock> {
    match anchor {
        Anchor::Block { index, id } => find_block(parsed, *index, id.as_deref()),
        Anchor::Section { index, .. } => {
            let sec = parsed.sections.get(*index).ok_or_else(|| {
                OfficeError::target_not_found(
                    FormatKind::Docx,
                    format!("Section {index} not found"),
                )
            })?;
            let bi = if end_of_section {
                sec.block_range.1.saturating_sub(1)
            } else {
                sec.block_range.0
            };
            find_block(parsed, bi, None)
        }
        _ => Err(OfficeError::invalid_operation(format!(
            "Unsupported DOCX InsertBlock anchor {}",
            anchor.canonical()
        ))
        .with_format(FormatKind::Docx)),
    }
}

fn plan_body_delete_block(
    parsed: &ParsedDocx,
    anchor: &Anchor,
    expected: Option<&str>,
    order: usize,
) -> OfficeResult<XmlPatch> {
    let Anchor::Block { index, id } = anchor else {
        return Err(OfficeError::invalid_operation(format!(
            "DeleteBlock requires Anchor::Block, got {}",
            anchor.canonical()
        ))
        .with_format(FormatKind::Docx));
    };
    let pb = find_block(parsed, *index, id.as_deref())?;
    check_editable_flags(pb.flags)?;
    check_block_structure_editable(pb.flags)?;
    if pb.flags.has_sect_pr {
        return Err(OfficeError::format_limitation(
            FormatKind::Docx,
            lim_drawingml_passthrough(),
        ));
    }
    if pb.block.kind == BlockKind::Table {
        return Err(OfficeError::invalid_operation(
            "Bounded DOCX DeleteBlock removes paragraphs/headings/list items, not whole tables",
        )
        .with_format(FormatKind::Docx));
    }
    if let Some(exp) = expected
        && pb.block.text != exp
    {
        return Err(OfficeError::invalid_operation(format!(
            "Expected text mismatch when deleting {}",
            anchor.canonical()
        ))
        .with_format(FormatKind::Docx));
    }

    let preview = ChangePreview::from_text(
        pb.block.anchor.clone(),
        format!("{DELETE_SUMMARY} {}", pb.block.anchor.canonical()),
        pb.block.text.clone(),
        String::new(),
    );

    Ok(XmlPatch {
        start: pb.span.0,
        end: pb.span.1,
        order,
        replacement: String::new(),
        preview,
        diagnostics: Vec::new(),
    })
}

fn current_metadata_value(meta: &DocumentMetadata, key: &str) -> Option<String> {
    match key.to_ascii_lowercase().as_str() {
        "title" => meta.title.clone(),
        "author" | "creator" => meta.author.clone(),
        "subject" => meta.subject.clone(),
        "description" => meta.description.clone(),
        "language" => meta.language.clone(),
        _ => meta.custom.get(key).cloned(),
    }
}

fn plan_core_metadata_patch(
    core_xml: Option<&str>,
    core_root: Option<&XmlElement>,
    key: &str,
    value: &str,
    order: usize,
) -> OfficeResult<Option<XmlPatch>> {
    let (xml, root) = match (core_xml, core_root) {
        (Some(x), Some(r)) => (x, r),
        _ => {
            return Err(OfficeError::target_not_found(
                FormatKind::Docx,
                "DOCX package does not contain docProps/core.xml for metadata edits",
            ));
        }
    };

    let (qname, local) = match key.to_ascii_lowercase().as_str() {
        "title" => ("dc:title", "title"),
        "author" | "creator" => ("dc:creator", "creator"),
        "subject" => ("dc:subject", "subject"),
        "description" => ("dc:description", "description"),
        "language" => ("dc:language", "language"),
        _ => {
            return Err(OfficeError::invalid_operation(format!(
                "Unsupported DOCX core metadata key '{key}'; supported keys: title, author, subject, description, language"
            ))
            .with_format(FormatKind::Docx));
        }
    };

    let escaped = escape_xml_text(value);
    let anchor = Anchor::Metadata {
        key: key.to_ascii_lowercase(),
    };

    if let Some(existing) = root.child_local(local) {
        let before = existing.text_content();
        if before == value {
            return Ok(None);
        }
        let open_end = existing.inner_span.map_or(existing.span.1, |(s, _)| s);
        let replacement = if existing.inner_span.is_some() {
            let open_tag = &xml[existing.span.0..open_end];
            format!("{open_tag}{escaped}</{}>", existing.name)
        } else {
            format!("<{qname}>{escaped}</{qname}>")
        };
        let preview = ChangePreview::from_text(
            anchor,
            format!("Update DOCX metadata '{key}'"),
            before,
            value.to_owned(),
        );
        return Ok(Some(XmlPatch {
            start: existing.span.0,
            end: existing.span.1,
            order,
            replacement,
            preview,
            diagnostics: Vec::new(),
        }));
    }

    let (_, close_start) = root.inner_span.ok_or_else(|| {
        OfficeError::malformed(FormatKind::Docx, "docProps/core.xml root is self-closing")
    })?;
    let replacement = format!("<{qname}>{escaped}</{qname}>");
    let preview = ChangePreview::from_text(
        anchor,
        format!("Add DOCX metadata '{key}'"),
        String::new(),
        value.to_owned(),
    );
    Ok(Some(XmlPatch {
        start: close_start,
        end: close_start,
        order,
        replacement,
        preview,
        diagnostics: Vec::new(),
    }))
}

fn apply_xml_patches(xml: &str, patches: &[XmlPatch]) -> OfficeResult<String> {
    let mut indices: Vec<usize> = (0..patches.len()).collect();
    indices.sort_by_key(|&i| (patches[i].start, patches[i].end, patches[i].order));
    for pair in indices.windows(2) {
        let a = &patches[pair[0]];
        let b = &patches[pair[1]];
        if a.end > b.start || (a.start == b.start && a.end == b.end && a.start != a.end) {
            return Err(OfficeError::invalid_operation(
                "EditBatch contains overlapping edits targeting the same DOCX XML element",
            )
            .with_format(FormatKind::Docx));
        }
    }
    let mut updated = xml.to_owned();
    for &idx in indices.iter().rev() {
        let p = &patches[idx];
        updated.replace_range(p.start..p.end, &p.replacement);
    }
    Ok(updated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::office::docx::zip::ZipArchive;

    #[test]
    fn zip_roundtrip_preserves_untouched_member_raw_bytes() {
        let doc_xml = br#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>Hello</w:t></w:r></w:p><w:sectPr/></w:body></w:document>"#;
        let styles_xml = b"<w:styles><w:style w:styleId=\"Normal\"/></w:styles>";
        let archive_bytes = ZipArchive::build_entries(&[
            ("word/document.xml", doc_xml, true),
            ("word/styles.xml", styles_xml, true),
        ]);
        let parsed = ZipArchive::parse(&archive_bytes, &PackageLimits::default()).unwrap();
        let orig_styles_raw = parsed
            .get("word/styles.xml")
            .unwrap()
            .raw_compressed
            .clone();

        let mut repl = BTreeMap::new();
        repl.insert(
            "word/document.xml".to_owned(),
            doc_xml.to_vec().into_iter().collect(),
        );
        let rebuilt = parsed.write_with_replacements(&repl).unwrap();
        let reparsed = ZipArchive::parse(&rebuilt, &PackageLimits::default()).unwrap();
        assert_eq!(
            reparsed.get("word/styles.xml").unwrap().raw_compressed,
            orig_styles_raw
        );
        assert_eq!(
            reparsed.get("word/styles.xml").unwrap().uncompressed,
            styles_xml
        );
    }

    #[test]
    fn docx_rejects_xxe_duplicate_entries_and_path_traversal() {
        // 1. XXE <!DOCTYPE rejected.
        let xxe_xml = br#"<?xml version="1.0"?><!DOCTYPE foo [<!ENTITY xxe SYSTEM "file:///etc/passwd">]><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>&xxe;</w:t></w:r></w:p></w:body></w:document>"#;
        let xxe_zip = ZipArchive::build_entries(&[("word/document.xml", xxe_xml, false)]);
        let err = parse_docx(&xxe_zip, &PackageLimits::default())
            .err()
            .expect("XXE must be rejected");
        assert_eq!(err.code, crate::office::ErrorCode::MalformedDocument);

        // 2. Duplicate ZIP entry names rejected.
        let ok_xml = br#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body/></w:document>"#;
        let dup_zip = ZipArchive::build_entries(&[
            ("word/document.xml", ok_xml, false),
            ("word/document.xml", ok_xml, false),
        ]);
        let err = ZipArchive::parse(&dup_zip, &PackageLimits::default())
            .err()
            .expect("duplicate ZIP entry must fail");
        assert_eq!(err.code, crate::office::ErrorCode::MalformedDocument);

        // 3. Path traversal ZIP entry name rejected.
        let trav_zip = ZipArchive::build_entries(&[("../escape.xml", ok_xml, false)]);
        let err = ZipArchive::parse(&trav_zip, &PackageLimits::default())
            .err()
            .expect("path traversal ZIP entry must fail");
        assert_eq!(err.code, crate::office::ErrorCode::ResourceLimit);
    }
}
