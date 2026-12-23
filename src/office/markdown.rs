//! Local Markdown (`.md`, `.markdown`) backend with span-preserving round-trip edits.
//!
//! Preserves untouched source slices, line endings (`\r\n` vs `\n`), optional UTF-8 BOM,
//! YAML frontmatter, raw HTML passthrough blocks, headings, lists, code fences, blockquotes,
//! and GFM pipe tables.

mod parser;

use self::parser::{
    ParsedBlock, ParsedMarkdown, escape_table_cell, frontmatter_metadata, normalize_line_endings,
    parse_markdown,
};
use crate::hash_bytes;
use crate::office::backend::{
    DocumentBackend, default_verify_round_trip, validate_batch_capabilities,
};
use crate::office::capability::{
    CapabilityOp, Diagnostic, FormatCapabilities, FormatKind, Limitation, LimitationSeverity,
    SupportLevel,
};
use crate::office::edit::{
    ChangePreview, EditBatch, EditOperation, EditProposal, InsertPosition, RoundTripCheck,
    RoundTripReport,
};
use crate::office::error::{OfficeError, OfficeResult};
use crate::office::model::{
    Anchor, BlockKind, Document, DocumentContent, DocumentMetadata, ReadOptions, clip_preview,
};
use std::path::Path;

const DELETE_BLOCK_SUMMARY: &str = "Delete block ";
const INSERT_BLOCK_SUMMARY: &str = "Insert ";

/// Local Markdown (`.md`, `.markdown`) backend.
#[derive(Clone, Copy, Debug, Default)]
pub struct MarkdownBackend;

/// Factory wired into [`crate::office::OfficeRegistry::with_builtins`].
pub fn backend() -> Box<dyn DocumentBackend> {
    Box::new(MarkdownBackend)
}

fn lim_raw_html_passthrough() -> Limitation {
    Limitation::new(
        "markdown_raw_html_passthrough",
        "Embedded raw HTML",
        LimitationSeverity::Info,
        "Raw embedded HTML blocks are preserved verbatim rather than parsed as rich DOM.",
    )
    .affecting([CapabilityOp::ReadStructure, CapabilityOp::EditParagraph])
    .with_fallback("Use line-range replacement or edit outside raw HTML passthrough blocks")
}

fn lim_complex_tables() -> Limitation {
    Limitation::new(
        "markdown_table_cell_single_line",
        "Single-line GFM table cells",
        LimitationSeverity::Warning,
        "GFM pipe-table cell edits require single-line cell text; multi-line breaks inside pipe cells are refused.",
    )
    .affecting([CapabilityOp::EditTableCell])
    .with_fallback("Use single-line cell content or <br> markup inside the cell")
}

fn lim_frontmatter_scalar() -> Limitation {
    Limitation::new(
        "markdown_frontmatter_scalar_only",
        "YAML frontmatter scalar metadata",
        LimitationSeverity::Warning,
        "Metadata edits target single-line YAML frontmatter `key: value` scalars; nested YAML maps or lists are preserved untouched.",
    )
    .affecting([CapabilityOp::EditMetadata])
    .with_fallback("Edit complex nested YAML frontmatter via LineRange replacement")
}

struct SpanPatch {
    start: usize,
    end: usize,
    order: usize,
    replacement: String,
    preview: ChangePreview,
}

impl DocumentBackend for MarkdownBackend {
    fn format(&self) -> FormatKind {
        FormatKind::Markdown
    }

    fn capabilities(&self) -> FormatCapabilities {
        FormatCapabilities::new(FormatKind::Markdown, "burnos-office-markdown", "0.2.0")
            .with_op(CapabilityOp::ReadMetadata, SupportLevel::Supported)
            .with_op(CapabilityOp::ReadStructure, SupportLevel::Supported)
            .with_op(CapabilityOp::Search, SupportLevel::Supported)
            .with_op(CapabilityOp::ProposeEdit, SupportLevel::Supported)
            .with_op(CapabilityOp::ApplyEdit, SupportLevel::Supported)
            .with_op(CapabilityOp::RoundTripVerify, SupportLevel::Supported)
            .with_op(CapabilityOp::EditParagraph, SupportLevel::Supported)
            .with_op(CapabilityOp::InsertBlock, SupportLevel::Supported)
            .with_op(CapabilityOp::DeleteBlock, SupportLevel::Supported)
            .with_op(CapabilityOp::EditTableCell, SupportLevel::Supported)
            .with_op(CapabilityOp::EditMetadata, SupportLevel::Bounded)
            .with_op(
                CapabilityOp::PreserveUntouchedParts,
                SupportLevel::Supported,
            )
            .with_limitation(lim_raw_html_passthrough())
            .with_limitation(lim_complex_tables())
            .with_limitation(lim_frontmatter_scalar())
    }

    fn read_bytes(
        &self,
        bytes: &[u8],
        path: Option<&Path>,
        options: &ReadOptions,
    ) -> OfficeResult<Document> {
        let caps = self.capabilities();
        let source = decode_utf8(bytes)?;
        let parsed = parse_markdown(source);

        let mut metadata = DocumentMetadata {
            file_size_bytes: bytes.len() as u64,
            sha256: hash_bytes(bytes),
            word_count: Some(count_body_words(source, &parsed)),
            ..DocumentMetadata::default()
        };

        if let Some(fm) = &parsed.frontmatter {
            let meta = frontmatter_metadata(fm);
            metadata.title = meta.title;
            metadata.author = meta.author;
            metadata.subject = meta.subject;
            metadata.description = meta.description;
            metadata.created = meta.created;
            metadata.modified = meta.modified;
            metadata.language = meta.language;
            metadata.custom = meta.custom;
        }
        if metadata.title.is_none() {
            metadata.title = parsed.blocks.iter().find_map(|pb| match pb.block.kind {
                BlockKind::Heading { level: 1 } => Some(pb.block.text.clone()),
                _ => None,
            });
        }

        let mut diagnostics = Vec::new();
        let mut truncated = false;
        let total_blocks = parsed.blocks.len();
        let mut blocks: Vec<_> = parsed.blocks.into_iter().map(|pb| pb.block).collect();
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
                    "Returned first {limit} of {total_blocks} Markdown blocks per ReadOptions::max_items"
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
                        "One or more Markdown blocks or table cells were clipped to {max_chars} chars"
                    ),
                ));
            }
        }

        Ok(Document {
            format: FormatKind::Markdown,
            path: path.map(Path::to_path_buf),
            metadata,
            content: DocumentContent::Flow { blocks, sections },
            truncated,
            diagnostics,
            capabilities: caps,
        })
    }

    fn propose_edit_bytes(
        &self,
        bytes: &[u8],
        target_path: &Path,
        batch: &EditBatch,
    ) -> OfficeResult<EditProposal> {
        let caps = self.capabilities();
        validate_batch_capabilities(&caps, batch)?;

        let source = decode_utf8(bytes)?;
        let parsed = parse_markdown(source);
        let mut patches = Vec::new();

        for (order, op) in batch.operations.iter().enumerate() {
            if let Some(patch) = plan_operation(source, &parsed, op, order)? {
                patches.push(patch);
            }
        }

        // No-op: return original bytes identically with 0 applied operations.
        if patches.is_empty() {
            return Ok(EditProposal::build(
                FormatKind::Markdown,
                target_path.to_path_buf(),
                bytes,
                bytes.to_vec(),
                0,
                Vec::new(),
                Vec::new(),
            ));
        }

        // Validate non-overlapping spans (zero-width insertions at identical offset are ordered by `order`).
        let mut sorted_indices: Vec<usize> = (0..patches.len()).collect();
        sorted_indices.sort_by_key(|&i| (patches[i].start, patches[i].end, patches[i].order));
        for pair in sorted_indices.windows(2) {
            let a = &patches[pair[0]];
            let b = &patches[pair[1]];
            if a.end > b.start || (a.start == b.start && a.end == b.end && a.start != a.end) {
                return Err(OfficeError::invalid_operation(
                    "EditBatch contains overlapping edits targeting the same Markdown span",
                )
                .with_format(FormatKind::Markdown));
            }
        }

        // Preserve caller-visible preview order, apply byte patches in reverse offset order.
        let previews: Vec<ChangePreview> = patches.iter().map(|p| p.preview.clone()).collect();
        let mut updated = source.to_owned();
        for &idx in sorted_indices.iter().rev() {
            let p = &patches[idx];
            updated.replace_range(p.start..p.end, &p.replacement);
        }

        if updated.as_bytes() == bytes {
            return Ok(EditProposal::build(
                FormatKind::Markdown,
                target_path.to_path_buf(),
                bytes,
                bytes.to_vec(),
                0,
                Vec::new(),
                Vec::new(),
            ));
        }

        Ok(EditProposal::build(
            FormatKind::Markdown,
            target_path.to_path_buf(),
            bytes,
            updated.into_bytes(),
            previews.len(),
            previews,
            Vec::new(),
        ))
    }

    fn verify_round_trip(
        &self,
        original_bytes: &[u8],
        updated_bytes: &[u8],
        proposal: &EditProposal,
    ) -> OfficeResult<RoundTripReport> {
        let mut report = default_verify_round_trip(self, original_bytes, updated_bytes, proposal)?;

        let orig_str = match decode_utf8(original_bytes) {
            Ok(s) => s,
            Err(err) => {
                report
                    .checks
                    .push(RoundTripCheck::fail("original_utf8_valid", err.message));
                report.passed = false;
                return Ok(report);
            }
        };
        let upd_str = match decode_utf8(updated_bytes) {
            Ok(s) => s,
            Err(err) => {
                report
                    .checks
                    .push(RoundTripCheck::fail("updated_utf8_valid", err.message));
                report.passed = false;
                return Ok(report);
            }
        };

        report.checks.push(RoundTripCheck::pass(
            "utf8_valid",
            "Updated Markdown is valid UTF-8",
        ));

        // Check UTF-8 BOM preservation.
        let bom_ok = orig_str.starts_with('\u{FEFF}') == upd_str.starts_with('\u{FEFF}');
        report.checks.push(if bom_ok {
            RoundTripCheck::pass(
                "bom_preserved",
                "UTF-8 BOM state preserved across round trip",
            )
        } else {
            RoundTripCheck::fail("bom_preserved", "UTF-8 BOM state changed unexpectedly")
        });

        // Check line-ending convention preservation when original had newlines.
        let orig_has_crlf = orig_str.contains("\r\n");
        let orig_has_lf_only = !orig_has_crlf && orig_str.contains('\n');
        let eol_ok = if orig_has_crlf {
            !upd_str
                .as_bytes()
                .windows(2)
                .any(|w| w[1] == b'\n' && w[0] != b'\r')
                && !upd_str.starts_with('\n')
        } else if orig_has_lf_only {
            !upd_str.contains("\r\n")
        } else {
            true
        };
        report.checks.push(if eol_ok {
            RoundTripCheck::pass(
                "line_ending_preserved",
                "Line-ending convention preserved across round trip",
            )
        } else {
            RoundTripCheck::fail(
                "line_ending_preserved",
                "Line-ending convention drifted between CRLF and LF",
            )
        });

        // Verify untouched blocks remain identical across in-place and structural edits.
        let orig_parsed = parse_markdown(orig_str);
        let upd_parsed = parse_markdown(upd_str);
        let has_structural_change = proposal.changes.iter().any(|ch| {
            ch.summary.starts_with(DELETE_BLOCK_SUMMARY)
                || (ch.summary.starts_with(INSERT_BLOCK_SUMMARY) && ch.summary.ends_with(" block"))
        });
        if !proposal.changes.is_empty()
            && (has_structural_change || orig_parsed.blocks.len() == upd_parsed.blocks.len())
        {
            let mut touched_blocks = std::collections::BTreeSet::new();
            let mut touched_all = false;
            for ch in &proposal.changes {
                if ch.summary.starts_with(INSERT_BLOCK_SUMMARY) && ch.summary.ends_with(" block") {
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
                    Anchor::TableCell { table_index, .. } => {
                        if let Some(pb) = orig_parsed.blocks.iter().find(|pb| {
                            pb.block
                                .table
                                .as_ref()
                                .is_some_and(|t| t.index == *table_index)
                        }) && let Anchor::Block { index, .. } = pb.block.anchor
                        {
                            touched_blocks.insert(index);
                        }
                    }
                    Anchor::Metadata { .. } => {}
                    _ => touched_all = true,
                }
            }
            if !touched_all {
                let mut checked = 0usize;
                let mut preserved = 0usize;
                if has_structural_change {
                    let mut upd_cursor = 0usize;
                    for (idx, ob) in orig_parsed.blocks.iter().enumerate() {
                        if touched_blocks.contains(&idx) {
                            continue;
                        }
                        checked += 1;
                        let orig_raw = &orig_str[ob.full_span.0..ob.full_span.1];
                        if let Some(rel) = upd_parsed.blocks[upd_cursor..]
                            .iter()
                            .position(|ub| &upd_str[ub.full_span.0..ub.full_span.1] == orig_raw)
                        {
                            preserved += 1;
                            upd_cursor += rel + 1;
                        }
                    }
                } else {
                    for (idx, (ob, ub)) in orig_parsed
                        .blocks
                        .iter()
                        .zip(upd_parsed.blocks.iter())
                        .enumerate()
                    {
                        if touched_blocks.contains(&idx) {
                            continue;
                        }
                        checked += 1;
                        let orig_raw = &orig_str[ob.full_span.0..ob.full_span.1];
                        let upd_raw = &upd_str[ub.full_span.0..ub.full_span.1];
                        if orig_raw == upd_raw {
                            preserved += 1;
                        }
                    }
                }
                report.untouched_parts_checked = checked;
                report.untouched_parts_preserved = preserved;
                report.checks.push(if checked == preserved {
                    RoundTripCheck::pass(
                        "untouched_blocks_preserved",
                        format!("All {checked} untouched Markdown block(s) remained byte-identical"),
                    )
                } else {
                    RoundTripCheck::fail(
                        "untouched_blocks_preserved",
                        format!("Only {preserved}/{checked} untouched Markdown blocks remained byte-identical"),
                    )
                });
            }
        }

        report.passed = report.checks.iter().all(|c| c.passed);
        Ok(report)
    }
}

fn decode_utf8(bytes: &[u8]) -> OfficeResult<&str> {
    std::str::from_utf8(bytes).map_err(|e| {
        OfficeError::malformed(
            FormatKind::Markdown,
            format!("Markdown file is not valid UTF-8: {e}"),
        )
    })
}

fn count_body_words(source: &str, parsed: &ParsedMarkdown) -> usize {
    let start = parsed
        .frontmatter
        .as_ref()
        .map_or(parsed.body_start, |fm| fm.full_span.1);
    source[start..].split_whitespace().count()
}

fn plan_operation(
    source: &str,
    parsed: &ParsedMarkdown,
    op: &EditOperation,
    order: usize,
) -> OfficeResult<Option<SpanPatch>> {
    match op {
        EditOperation::ReplaceText {
            anchor,
            expected,
            new_text,
        } => plan_replace_text(source, parsed, anchor, expected.as_deref(), new_text, order),
        EditOperation::ReplaceSubstring {
            anchor,
            old_text,
            new_text,
        } => plan_replace_substring(source, parsed, anchor, old_text, new_text, order),
        EditOperation::InsertBlock {
            position,
            kind,
            text,
            ..
        } => plan_insert_block(source, parsed, position, kind, text, order),
        EditOperation::DeleteBlock { anchor, expected } => {
            plan_delete_block(source, parsed, anchor, expected.as_deref(), order)
        }
        EditOperation::SetMetadata { key, value } => {
            plan_set_metadata(source, parsed, key, value, order)
        }
        _ => Err(OfficeError::unsupported_operation(
            FormatKind::Markdown,
            op.required_capability(),
            None,
        )),
    }
}

fn find_block<'a>(
    parsed: &'a ParsedMarkdown,
    index: usize,
    id: Option<&str>,
) -> OfficeResult<&'a ParsedBlock> {
    if parsed.blocks.is_empty() {
        return Err(OfficeError::target_not_found(
            FormatKind::Markdown,
            format!("Document has no blocks; cannot address block:{index}"),
        ));
    }
    let pb = parsed.blocks.get(index).ok_or_else(|| {
        OfficeError::out_of_range(
            FormatKind::Markdown,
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
            FormatKind::Markdown,
            format!("Block {index} does not match expected id '{want_id}'"),
        ));
    }
    Ok(pb)
}

fn find_table_cell(
    parsed: &ParsedMarkdown,
    table_index: usize,
    row: usize,
    col: usize,
) -> OfficeResult<&parser::ParsedCellSpan> {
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
                FormatKind::Markdown,
                format!("Table {table_index} not found"),
            )
        })?;

    table_block
        .cell_spans
        .iter()
        .find(|c| c.row == row && c.col == col)
        .ok_or_else(|| {
            OfficeError::target_not_found(
                FormatKind::Markdown,
                format!("Table cell table:{table_index}/r{row}c{col} not found"),
            )
        })
}

fn apply_eol(text: &str, eol: &str) -> String {
    let normalized = normalize_line_endings(text);
    if eol == "\r\n" {
        normalized.replace('\n', "\r\n")
    } else {
        normalized
    }
}

fn format_block_replacement(
    pb: &ParsedBlock,
    new_text: &str,
    eol: &str,
) -> OfficeResult<(usize, usize, String)> {
    match &pb.block.kind {
        BlockKind::Heading { .. } => {
            if new_text.contains('\n') || new_text.contains('\r') {
                return Err(OfficeError::invalid_operation(
                    "Heading text cannot contain line breaks",
                )
                .with_format(FormatKind::Markdown));
            }
            Ok((pb.content_span.0, pb.content_span.1, new_text.to_owned()))
        }
        BlockKind::Paragraph => Ok((
            pb.content_span.0,
            pb.content_span.1,
            apply_eol(new_text, eol),
        )),
        BlockKind::CodeBlock { .. } => Ok((
            pb.content_span.0,
            pb.content_span.1,
            apply_eol(new_text, eol),
        )),
        BlockKind::ListItem { .. } => {
            let cont_prefix = pb.line_prefix.as_deref().unwrap_or("  ");
            let normalized = normalize_line_endings(new_text);
            let formatted = normalized
                .split('\n')
                .enumerate()
                .map(|(i, line)| {
                    if i == 0 {
                        line.to_owned()
                    } else {
                        format!("{cont_prefix}{line}")
                    }
                })
                .collect::<Vec<_>>()
                .join(eol);
            Ok((pb.content_span.0, pb.content_span.1, formatted))
        }
        BlockKind::BlockQuote => {
            let prefix = pb.line_prefix.as_deref().unwrap_or("> ");
            let normalized = normalize_line_endings(new_text);
            let formatted = normalized
                .split('\n')
                .map(|line| format!("{prefix}{line}"))
                .collect::<Vec<_>>()
                .join(eol);
            Ok((pb.full_span.0, pb.full_span.1, formatted))
        }
        BlockKind::RawPassthrough { .. } => Err(OfficeError::format_limitation(
            FormatKind::Markdown,
            lim_raw_html_passthrough(),
        )),
        BlockKind::Table => Err(OfficeError::invalid_operation(
            "Target individual cells with Anchor::TableCell instead of replacing a whole Table block",
        )
        .with_format(FormatKind::Markdown)),
        BlockKind::ThematicBreak | BlockKind::ImagePlaceholder { .. } => {
            Err(OfficeError::invalid_operation(format!(
                "Cannot replace text directly on {:?} block",
                pb.block.kind
            ))
            .with_format(FormatKind::Markdown))
        }
    }
}

fn plan_replace_text(
    source: &str,
    parsed: &ParsedMarkdown,
    anchor: &Anchor,
    expected: Option<&str>,
    new_text: &str,
    order: usize,
) -> OfficeResult<Option<SpanPatch>> {
    match anchor {
        Anchor::Block { index, id } => {
            let pb = find_block(parsed, *index, id.as_deref())?;
            if let Some(exp) = expected
                && pb.block.text != normalize_line_endings(exp)
            {
                return Err(OfficeError::invalid_operation(format!(
                    "Expected text mismatch at {}: expected {:?}, found {:?}",
                    anchor.canonical(),
                    exp,
                    pb.block.text
                ))
                .with_format(FormatKind::Markdown));
            }
            let normalized_new = normalize_line_endings(new_text);
            if pb.block.text == normalized_new {
                return Ok(None);
            }
            let (start, end, replacement) = format_block_replacement(pb, new_text, parsed.eol)?;
            let preview = ChangePreview::from_text(
                anchor.clone(),
                format!("Replace text in {}", anchor.canonical()),
                pb.block.text.clone(),
                normalized_new,
            );
            Ok(Some(SpanPatch {
                start,
                end,
                order,
                replacement,
                preview,
            }))
        }
        Anchor::TableCell {
            table_index,
            row,
            col,
            ..
        } => {
            if new_text.contains('\n') || new_text.contains('\r') {
                return Err(OfficeError::format_limitation(
                    FormatKind::Markdown,
                    lim_complex_tables(),
                ));
            }
            let cell = find_table_cell(parsed, *table_index, *row, *col)?;
            if let Some(exp) = expected
                && cell.text != exp
            {
                return Err(OfficeError::invalid_operation(format!(
                    "Expected text mismatch at {}: expected {:?}, found {:?}",
                    anchor.canonical(),
                    exp,
                    cell.text
                ))
                .with_format(FormatKind::Markdown));
            }
            if cell.text == new_text {
                return Ok(None);
            }
            let escaped = escape_table_cell(new_text);
            let (start, end, replacement) = if cell.content_span.0 == cell.content_span.1 {
                // Previously empty cell: wrap cleanly with single spaces inside pipes.
                (cell.inner_span.0, cell.inner_span.1, format!(" {escaped} "))
            } else {
                (cell.content_span.0, cell.content_span.1, escaped)
            };
            let preview = ChangePreview::from_text(
                Anchor::TableCell {
                    table_index: *table_index,
                    row: *row,
                    col: *col,
                    block_index: Some(cell.block_index),
                },
                format!("Update table cell {}", anchor.canonical()),
                cell.text.clone(),
                new_text.to_owned(),
            );
            Ok(Some(SpanPatch {
                start,
                end,
                order,
                replacement,
                preview,
            }))
        }
        Anchor::LineRange {
            start_line,
            end_line,
        } => {
            let (start, end) = resolve_line_range(parsed, *start_line, *end_line)?;
            let before = normalize_line_endings(&source[start..end]);
            if let Some(exp) = expected
                && before != normalize_line_endings(exp)
            {
                return Err(OfficeError::invalid_operation(format!(
                    "Expected text mismatch at {}",
                    anchor.canonical()
                ))
                .with_format(FormatKind::Markdown));
            }
            let normalized_new = normalize_line_endings(new_text);
            if before == normalized_new {
                return Ok(None);
            }
            let replacement = apply_eol(new_text, parsed.eol);
            let preview = ChangePreview::from_text(
                anchor.clone(),
                format!("Replace lines {}", anchor.canonical()),
                before,
                normalized_new,
            );
            Ok(Some(SpanPatch {
                start,
                end,
                order,
                replacement,
                preview,
            }))
        }
        Anchor::Metadata { key } => {
            if let Some(exp) = expected {
                let current = current_frontmatter_value(parsed, key).unwrap_or_default();
                if current != exp {
                    return Err(OfficeError::invalid_operation(format!(
                        "Expected metadata '{key}' to equal {:?}, found {:?}",
                        exp, current
                    ))
                    .with_format(FormatKind::Markdown));
                }
            }
            plan_set_metadata(source, parsed, key, new_text, order)
        }
        _ => Err(OfficeError::invalid_operation(format!(
            "Unsupported anchor {} for Markdown ReplaceText",
            anchor.canonical()
        ))
        .with_format(FormatKind::Markdown)),
    }
}

fn plan_replace_substring(
    source: &str,
    parsed: &ParsedMarkdown,
    anchor: &Anchor,
    old_text: &str,
    new_text: &str,
    order: usize,
) -> OfficeResult<Option<SpanPatch>> {
    if old_text.is_empty() {
        return Err(
            OfficeError::invalid_operation("ReplaceSubstring old_text cannot be empty")
                .with_format(FormatKind::Markdown),
        );
    }

    match anchor {
        Anchor::Document => {
            let body = &source[parsed.body_start..];
            let old_norm = apply_eol(old_text, parsed.eol);
            let count = body.matches(&old_norm).count();
            if count == 0 {
                return Err(OfficeError::target_not_found(
                    FormatKind::Markdown,
                    format!("Substring {:?} not found in document", old_text),
                ));
            }
            if count > 1 {
                return Err(OfficeError::invalid_operation(format!(
                    "Substring {:?} matched {count} times in document; specify a narrower anchor",
                    old_text
                ))
                .with_format(FormatKind::Markdown));
            }
            let old_normalized = normalize_line_endings(old_text);
            let new_normalized = normalize_line_endings(new_text);
            if old_normalized == new_normalized {
                return Ok(None);
            }
            let rel_pos = body.find(&old_norm).expect("verified single match");
            let start = parsed.body_start + rel_pos;
            let end = start + old_norm.len();
            let replacement = apply_eol(new_text, parsed.eol);
            let preview = ChangePreview::from_text(
                Anchor::Document,
                "Replace unique substring in document",
                old_normalized,
                new_normalized,
            );
            Ok(Some(SpanPatch {
                start,
                end,
                order,
                replacement,
                preview,
            }))
        }
        Anchor::Block { index, id } => {
            let pb = find_block(parsed, *index, id.as_deref())?;
            let old_norm = normalize_line_endings(old_text);
            let count = pb.block.text.matches(&old_norm).count();
            if count == 0 {
                return Err(OfficeError::target_not_found(
                    FormatKind::Markdown,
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
                .with_format(FormatKind::Markdown));
            }
            let new_norm = normalize_line_endings(new_text);
            if old_norm == new_norm {
                return Ok(None);
            }
            let updated_text = pb.block.text.replacen(&old_norm, &new_norm, 1);
            let (start, end, replacement) =
                format_block_replacement(pb, &updated_text, parsed.eol)?;
            let preview = ChangePreview::from_text(
                anchor.clone(),
                format!("Replace substring in {}", anchor.canonical()),
                pb.block.text.clone(),
                updated_text,
            );
            Ok(Some(SpanPatch {
                start,
                end,
                order,
                replacement,
                preview,
            }))
        }
        Anchor::TableCell {
            table_index,
            row,
            col,
            ..
        } => {
            if new_text.contains('\n') || new_text.contains('\r') {
                return Err(OfficeError::format_limitation(
                    FormatKind::Markdown,
                    lim_complex_tables(),
                ));
            }
            let cell = find_table_cell(parsed, *table_index, *row, *col)?;
            let count = cell.text.matches(old_text).count();
            if count == 0 {
                return Err(OfficeError::target_not_found(
                    FormatKind::Markdown,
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
                .with_format(FormatKind::Markdown));
            }
            if old_text == new_text {
                return Ok(None);
            }
            let updated_text = cell.text.replacen(old_text, new_text, 1);
            let escaped = escape_table_cell(&updated_text);
            let (start, end, replacement) = if cell.content_span.0 == cell.content_span.1 {
                (cell.inner_span.0, cell.inner_span.1, format!(" {escaped} "))
            } else {
                (cell.content_span.0, cell.content_span.1, escaped)
            };
            let preview = ChangePreview::from_text(
                Anchor::TableCell {
                    table_index: *table_index,
                    row: *row,
                    col: *col,
                    block_index: Some(cell.block_index),
                },
                format!("Replace substring in {}", anchor.canonical()),
                cell.text.clone(),
                updated_text,
            );
            Ok(Some(SpanPatch {
                start,
                end,
                order,
                replacement,
                preview,
            }))
        }
        Anchor::LineRange {
            start_line,
            end_line,
        } => {
            let (start, end) = resolve_line_range(parsed, *start_line, *end_line)?;
            let before = normalize_line_endings(&source[start..end]);
            let old_norm = normalize_line_endings(old_text);
            let count = before.matches(&old_norm).count();
            if count == 0 {
                return Err(OfficeError::target_not_found(
                    FormatKind::Markdown,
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
                .with_format(FormatKind::Markdown));
            }
            let new_norm = normalize_line_endings(new_text);
            if old_norm == new_norm {
                return Ok(None);
            }
            let updated = before.replacen(&old_norm, &new_norm, 1);
            let replacement = apply_eol(&updated, parsed.eol);
            let preview = ChangePreview::from_text(
                anchor.clone(),
                format!("Replace substring in {}", anchor.canonical()),
                before,
                updated,
            );
            Ok(Some(SpanPatch {
                start,
                end,
                order,
                replacement,
                preview,
            }))
        }
        _ => Err(OfficeError::invalid_operation(format!(
            "Unsupported anchor {} for Markdown ReplaceSubstring",
            anchor.canonical()
        ))
        .with_format(FormatKind::Markdown)),
    }
}

fn plan_insert_block(
    source: &str,
    parsed: &ParsedMarkdown,
    position: &InsertPosition,
    kind: &BlockKind,
    text: &str,
    order: usize,
) -> OfficeResult<Option<SpanPatch>> {
    let rendered = render_new_block(kind, text, parsed.eol)?;
    let eol = parsed.eol;

    let (insert_at, replacement, anchor_label) = match position {
        InsertPosition::Start => {
            let base = parsed
                .frontmatter
                .as_ref()
                .map_or(parsed.body_start, |fm| fm.full_span.1);
            let after_slice = &source[base..];
            let rep = if after_slice.trim().is_empty() {
                format!("{rendered}{eol}")
            } else if after_slice.starts_with(eol) {
                format!("{eol}{rendered}{eol}")
            } else {
                format!("{rendered}{eol}{eol}")
            };
            (base, rep, Anchor::Document)
        }
        InsertPosition::End => {
            let end = source.len();
            let rep = if source[parsed.body_start..].trim().is_empty()
                || source.ends_with(&format!("{eol}{eol}"))
            {
                format!("{rendered}{eol}")
            } else if source.ends_with(eol) {
                format!("{eol}{rendered}{eol}")
            } else {
                format!("{eol}{eol}{rendered}{eol}")
            };
            (end, rep, Anchor::Document)
        }
        InsertPosition::Before(anchor) => {
            let target = resolve_insert_target_block(parsed, anchor, false)?;
            let at = target.full_span.0;
            let rep = format!("{rendered}{eol}{eol}");
            (at, rep, anchor.clone())
        }
        InsertPosition::After(anchor) => {
            let target = resolve_insert_target_block(parsed, anchor, true)?;
            let at = target.full_span.1;
            let rep = format!("{eol}{eol}{rendered}");
            (at, rep, anchor.clone())
        }
    };

    let preview = ChangePreview::from_text(
        anchor_label,
        format!("{INSERT_BLOCK_SUMMARY}{:?} block", kind),
        String::new(),
        normalize_line_endings(&rendered),
    );

    Ok(Some(SpanPatch {
        start: insert_at,
        end: insert_at,
        order,
        replacement,
        preview,
    }))
}

fn resolve_insert_target_block<'a>(
    parsed: &'a ParsedMarkdown,
    anchor: &Anchor,
    end_of_section: bool,
) -> OfficeResult<&'a ParsedBlock> {
    match anchor {
        Anchor::Block { index, id } => find_block(parsed, *index, id.as_deref()),
        Anchor::Section { index, .. } => {
            let section = parsed.sections.get(*index).ok_or_else(|| {
                OfficeError::target_not_found(
                    FormatKind::Markdown,
                    format!("Section {index} not found"),
                )
            })?;
            let block_idx = if end_of_section {
                section.block_range.1.saturating_sub(1)
            } else {
                section.block_range.0
            };
            find_block(parsed, block_idx, None)
        }
        _ => Err(OfficeError::invalid_operation(format!(
            "Unsupported InsertBlock position anchor {}",
            anchor.canonical()
        ))
        .with_format(FormatKind::Markdown)),
    }
}

fn render_new_block(kind: &BlockKind, text: &str, eol: &str) -> OfficeResult<String> {
    let normalized = normalize_line_endings(text);
    match kind {
        BlockKind::Heading { level } => {
            if !(1..=6).contains(level) {
                return Err(OfficeError::out_of_range(
                    FormatKind::Markdown,
                    format!("Heading level {level} must be 1..=6"),
                    1,
                    6,
                ));
            }
            if normalized.contains('\n') {
                return Err(OfficeError::invalid_operation(
                    "Heading text cannot contain line breaks",
                )
                .with_format(FormatKind::Markdown));
            }
            Ok(format!("{} {}", "#".repeat(*level as usize), normalized))
        }
        BlockKind::Paragraph => Ok(apply_eol(&normalized, eol)),
        BlockKind::ListItem {
            ordered,
            depth,
            marker,
        } => {
            let indent = "  ".repeat(*depth as usize);
            let m = marker
                .as_deref()
                .unwrap_or(if *ordered { "1." } else { "-" });
            let cont = " ".repeat(indent.len() + m.len() + 1);
            let rendered = normalized
                .split('\n')
                .enumerate()
                .map(|(i, line)| {
                    if i == 0 {
                        format!("{indent}{m} {line}")
                    } else {
                        format!("{cont}{line}")
                    }
                })
                .collect::<Vec<_>>()
                .join(eol);
            Ok(rendered)
        }
        BlockKind::CodeBlock { language } => {
            let lang = language.as_deref().unwrap_or("");
            Ok(format!(
                "```{lang}{eol}{}{eol}```",
                apply_eol(&normalized, eol)
            ))
        }
        BlockKind::BlockQuote => Ok(normalized
            .split('\n')
            .map(|l| format!("> {l}"))
            .collect::<Vec<_>>()
            .join(eol)),
        BlockKind::ThematicBreak => Ok("---".to_owned()),
        _ => Err(OfficeError::invalid_operation(format!(
            "InsertBlock does not support inserting {:?} blocks directly",
            kind
        ))
        .with_format(FormatKind::Markdown)),
    }
}

fn plan_delete_block(
    source: &str,
    parsed: &ParsedMarkdown,
    anchor: &Anchor,
    expected: Option<&str>,
    order: usize,
) -> OfficeResult<Option<SpanPatch>> {
    let Anchor::Block { index, id } = anchor else {
        return Err(OfficeError::invalid_operation(format!(
            "DeleteBlock requires Anchor::Block, got {}",
            anchor.canonical()
        ))
        .with_format(FormatKind::Markdown));
    };
    let pb = find_block(parsed, *index, id.as_deref())?;
    if let Some(exp) = expected
        && pb.block.text != normalize_line_endings(exp)
    {
        return Err(OfficeError::invalid_operation(format!(
            "Expected text mismatch when deleting {}",
            anchor.canonical()
        ))
        .with_format(FormatKind::Markdown));
    }

    let (mut start, mut end) = pb.full_span;
    let eol = parsed.eol;
    // Consume one trailing EOL (and one blank separating line if present), or one leading blank line.
    if source[end..].starts_with(eol) {
        end += eol.len();
        if source[end..].starts_with(eol) {
            end += eol.len();
        }
    } else if start >= eol.len() && source[..start].ends_with(eol) {
        start -= eol.len();
        if start >= eol.len() && source[..start].ends_with(eol) {
            start -= eol.len();
        }
    }

    let before = normalize_line_endings(&source[pb.full_span.0..pb.full_span.1]);
    let preview = ChangePreview::from_text(
        anchor.clone(),
        format!("{DELETE_BLOCK_SUMMARY}{}", anchor.canonical()),
        before,
        String::new(),
    );

    Ok(Some(SpanPatch {
        start,
        end,
        order,
        replacement: String::new(),
        preview,
    }))
}

fn current_frontmatter_value(parsed: &ParsedMarkdown, key: &str) -> Option<String> {
    let fm = parsed.frontmatter.as_ref()?;
    fm.entries
        .iter()
        .find(|e| e.key.eq_ignore_ascii_case(key))
        .map(|e| e.value.clone())
}

fn format_yaml_scalar(value: &str) -> String {
    let needs_quotes = value.is_empty()
        || value.starts_with([
            ' ', '\t', '-', '?', ':', '[', ']', '{', '}', '#', '&', '*', '!', '|', '>', '\'', '"',
            '%', '@', '`',
        ])
        || value.ends_with([' ', '\t'])
        || value.contains(": ")
        || value.contains(" #");
    if needs_quotes {
        let escaped = value.replace('\\', r"\\").replace('"', r#"\""#);
        format!("\"{escaped}\"")
    } else {
        value.to_owned()
    }
}

fn plan_set_metadata(
    source: &str,
    parsed: &ParsedMarkdown,
    key: &str,
    value: &str,
    order: usize,
) -> OfficeResult<Option<SpanPatch>> {
    let key_trimmed = key.trim();
    if key_trimmed.is_empty()
        || !key_trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        return Err(OfficeError::invalid_operation(format!(
            "Invalid Markdown frontmatter key {:?}",
            key
        ))
        .with_format(FormatKind::Markdown));
    }
    if value.contains('\n') || value.contains('\r') {
        return Err(OfficeError::format_limitation(
            FormatKind::Markdown,
            lim_frontmatter_scalar(),
        ));
    }

    let formatted_val = format_yaml_scalar(value);
    let new_line = format!("{key_trimmed}: {formatted_val}");
    let anchor = Anchor::Metadata {
        key: key_trimmed.to_owned(),
    };

    if let Some(fm) = &parsed.frontmatter {
        if let Some(existing) = fm
            .entries
            .iter()
            .find(|e| e.key.eq_ignore_ascii_case(key_trimmed))
        {
            if !existing.is_simple_scalar {
                return Err(OfficeError::format_limitation(
                    FormatKind::Markdown,
                    lim_frontmatter_scalar(),
                ));
            }
            if existing.value == value {
                return Ok(None);
            }
            let before = source[existing.line_span.0..existing.line_span.1].to_owned();
            let preview = ChangePreview::from_text(
                anchor,
                format!("Update frontmatter metadata '{key_trimmed}'"),
                before,
                new_line.clone(),
            );
            return Ok(Some(SpanPatch {
                start: existing.line_span.0,
                end: existing.line_span.1,
                order,
                replacement: new_line,
                preview,
            }));
        }

        let eol = parsed.eol;
        let replacement = format!("{new_line}{eol}");
        let preview = ChangePreview::from_text(
            anchor,
            format!("Add frontmatter metadata '{key_trimmed}'"),
            String::new(),
            new_line,
        );
        return Ok(Some(SpanPatch {
            start: fm.closing_line_start,
            end: fm.closing_line_start,
            order,
            replacement,
            preview,
        }));
    }

    let eol = parsed.eol;
    let sep = if source[parsed.body_start..].is_empty() {
        ""
    } else {
        eol
    };
    let replacement = format!("---{eol}{new_line}{eol}---{eol}{sep}");
    let preview = ChangePreview::from_text(
        anchor,
        format!("Create frontmatter metadata '{key_trimmed}'"),
        String::new(),
        new_line,
    );
    Ok(Some(SpanPatch {
        start: parsed.body_start,
        end: parsed.body_start,
        order,
        replacement,
        preview,
    }))
}

fn resolve_line_range(
    parsed: &ParsedMarkdown,
    start_line: usize,
    end_line: usize,
) -> OfficeResult<(usize, usize)> {
    let total = parsed.line_spans.len();
    if total == 0 {
        return Err(OfficeError::target_not_found(
            FormatKind::Markdown,
            "Document is empty; no lines available",
        ));
    }
    if start_line == 0 || end_line < start_line || end_line > total {
        return Err(OfficeError::out_of_range(
            FormatKind::Markdown,
            format!("Line range {start_line}..={end_line} is out of bounds (1..={total})"),
            1,
            total,
        ));
    }
    Ok((
        parsed.line_spans[start_line - 1].0,
        parsed.line_spans[end_line - 1].1,
    ))
}
