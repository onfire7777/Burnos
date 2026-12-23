//! Bounded, lossless PDF incremental-update writer and round-trip verifier.
//!
//! Only explicitly safe, non-reflow operations are permitted:
//! - Document `/Info` metadata updates (`SetMetadata`, or `ReplaceText`/`ReplaceSubstring`
//!   targeting `Anchor::Metadata { key }`).
//! - Non-destructive `/Type /Annot /Subtype /Text` page notes (`AddPageAnnotation`).
//!
//! Every edit appends an ISO 32000-1 §7.5.6 incremental update without altering
//! a single byte of the original PDF stream, guaranteeing zero silent layout corruption.

use crate::office::backend::{
    DocumentBackend, default_verify_round_trip, validate_batch_capabilities,
};
use crate::office::capability::{Diagnostic, FormatCapabilities, FormatKind};
use crate::office::edit::{
    ChangePreview, EditBatch, EditOperation, EditProposal, RoundTripCheck, RoundTripReport,
};
use crate::office::error::{OfficeError, OfficeResult};
use crate::office::model::{Anchor, DocumentContent, ReadOptions};
use crate::office::pdf::content::{ExtractedAnnotation, extract_page_annotations};
use crate::office::pdf::encoding::{decode_pdf_text_string, encode_pdf_text_string};
use crate::office::pdf::parser::{PdfDocument, PdfObj, PdfPageNode, XrefFormat, serialize_pdf_obj};
use crate::office::pdf::{pdf_encrypted_limitation, pdf_signed_edit_limitation};
use std::collections::BTreeMap;
use std::path::Path;

/// Maximum UTF-8 byte length for a single metadata value or page annotation note.
const MAX_TEXT_FIELD_BYTES: usize = 16_384;

/// Propose a bounded, lossless incremental PDF update without touching disk.
pub(crate) fn propose_pdf_edit(
    caps: &FormatCapabilities,
    original_bytes: &[u8],
    target_path: &Path,
    batch: &EditBatch,
) -> OfficeResult<EditProposal> {
    // 1. Reject unsupported operations first (e.g., paragraph reflow edits) with explicit limitation.
    validate_batch_capabilities(caps, batch)?;

    // 2. Parse the PDF and enforce blocking edit limitations (encrypted, digitally signed).
    let mut doc = PdfDocument::parse(original_bytes, caps.limits.clone())?;
    if doc.is_encrypted() {
        return Err(OfficeError::format_limitation(
            FormatKind::Pdf,
            pdf_encrypted_limitation(),
        ));
    }
    if doc.has_digital_signature()? {
        return Err(OfficeError::format_limitation(
            FormatKind::Pdf,
            pdf_signed_edit_limitation(),
        ));
    }

    let pages = doc.collect_pages()?;
    let page_count = pages.len();

    // Load current `/Info` dictionary (preserving raw entries for untouched keys).
    let existing_info_ref = doc.trailer.get("Info").and_then(PdfObj::as_ref);
    let mut info_dict: BTreeMap<String, PdfObj> = if let Some((info_num, _)) = existing_info_ref
        && let Some(obj) = doc.get_object(info_num)?
        && let Some(d) = obj.as_dict()
    {
        d.clone()
    } else {
        BTreeMap::new()
    };

    // Track logical metadata view, per-page pending annotations, and human-readable previews.
    let mut info_modified = false;
    let mut pending_annots: BTreeMap<usize, Vec<(String, Option<String>)>> = BTreeMap::new();
    let mut previews: Vec<ChangePreview> = Vec::new();
    let mut applied_ops = 0usize;

    for op in &batch.operations {
        match op {
            EditOperation::SetMetadata { key, value } => {
                let pdf_key = normalize_metadata_key(key)?;
                validate_text_field("Metadata value", value, true)?;
                let before = current_info_string(&mut doc, &info_dict, &pdf_key)?;
                if before == *value {
                    continue;
                }
                info_dict.insert(pdf_key.clone(), PdfObj::Str(encode_pdf_string_bytes(value)));
                info_modified = true;
                applied_ops += 1;
                previews.push(ChangePreview::from_text(
                    Anchor::Metadata { key: key.clone() },
                    format!("Set metadata '{key}'"),
                    before,
                    value.clone(),
                ));
            }
            EditOperation::ReplaceText {
                anchor: Anchor::Metadata { key },
                expected,
                new_text,
            } => {
                let pdf_key = normalize_metadata_key(key)?;
                validate_text_field("Metadata value", new_text, true)?;
                let before = current_info_string(&mut doc, &info_dict, &pdf_key)?;
                if let Some(exp) = expected
                    && before != *exp
                {
                    return Err(OfficeError::target_not_found(
                        FormatKind::Pdf,
                        format!(
                            "Metadata '{key}' expected '{exp}', but current value is '{before}'"
                        ),
                    ));
                }
                if before == *new_text {
                    continue;
                }
                info_dict.insert(
                    pdf_key.clone(),
                    PdfObj::Str(encode_pdf_string_bytes(new_text)),
                );
                info_modified = true;
                applied_ops += 1;
                previews.push(ChangePreview::from_text(
                    Anchor::Metadata { key: key.clone() },
                    format!("Replace metadata '{key}'"),
                    before,
                    new_text.clone(),
                ));
            }
            EditOperation::ReplaceSubstring {
                anchor: Anchor::Metadata { key },
                old_text,
                new_text,
            } => {
                if old_text.is_empty() {
                    return Err(OfficeError::invalid_operation(
                        "ReplaceSubstring old_text cannot be empty",
                    )
                    .with_format(FormatKind::Pdf));
                }
                let pdf_key = normalize_metadata_key(key)?;
                let before = current_info_string(&mut doc, &info_dict, &pdf_key)?;
                let matches = before.matches(old_text).count();
                if matches != 1 {
                    return Err(OfficeError::target_not_found(
                        FormatKind::Pdf,
                        format!(
                            "Metadata '{key}' expected 1 occurrence of '{old_text}', found {matches}"
                        ),
                    ));
                }
                let after = before.replacen(old_text, new_text, 1);
                validate_text_field("Metadata value", &after, true)?;
                if before == after {
                    continue;
                }
                info_dict.insert(
                    pdf_key.clone(),
                    PdfObj::Str(encode_pdf_string_bytes(&after)),
                );
                info_modified = true;
                applied_ops += 1;
                previews.push(ChangePreview::from_text(
                    Anchor::Metadata { key: key.clone() },
                    format!("Update metadata '{key}'"),
                    before,
                    after,
                ));
            }
            EditOperation::AddPageAnnotation {
                page_number,
                text,
                author,
            } => {
                if *page_number == 0 || *page_number > page_count {
                    return Err(OfficeError::out_of_range(
                        FormatKind::Pdf,
                        format!("Page {page_number} is out of bounds for {page_count}-page PDF"),
                        1,
                        page_count.max(1),
                    ));
                }
                validate_text_field("Annotation text", text, false)?;
                if let Some(a) = author {
                    validate_text_field("Annotation author", a, true)?;
                }
                let existing = extract_page_annotations(&mut doc, &pages[*page_number - 1].dict)?;
                let prior_pending = pending_annots.entry(*page_number).or_default();
                let before_text = format_annotations_preview(&existing, prior_pending);
                prior_pending.push((text.clone(), author.clone()));
                let after_text = format_annotations_preview(&existing, prior_pending);
                applied_ops += 1;
                previews.push(ChangePreview::from_text(
                    Anchor::Page {
                        page_number: *page_number,
                    },
                    format!("Add text annotation on page {page_number}"),
                    before_text,
                    after_text,
                ));
            }
            other => {
                return Err(OfficeError::unsupported_operation(
                    FormatKind::Pdf,
                    other.required_capability(),
                    caps.limitations_for(other.required_capability())
                        .first()
                        .copied()
                        .cloned(),
                ));
            }
        }
    }

    // No-op: preserve original bytes byte-identically without writing an incremental update.
    if applied_ops == 0 {
        return Ok(EditProposal::build(
            FormatKind::Pdf,
            target_path.to_path_buf(),
            original_bytes,
            original_bytes.to_vec(),
            0,
            Vec::new(),
            Vec::new(),
        ));
    }

    // Build incremental update objects cleanly.
    let updated_bytes = append_incremental_update(
        &mut doc,
        original_bytes,
        &pages,
        existing_info_ref,
        info_modified.then_some(info_dict),
        &pending_annots,
    )?;

    let mut proposal = EditProposal::build(
        FormatKind::Pdf,
        target_path.to_path_buf(),
        original_bytes,
        updated_bytes,
        applied_ops,
        previews,
        Vec::new(),
    );
    proposal.diagnostics.push(Diagnostic::info(
        "pdf_incremental_update",
        "Applied as an ISO 32000-1 lossless incremental update; all original PDF bytes remain untouched.",
    ));
    Ok(proposal)
}

/// Verify PDF round-trip invariants on top of [`default_verify_round_trip`].
pub(crate) fn verify_pdf_round_trip<B: DocumentBackend + ?Sized>(
    backend: &B,
    original_bytes: &[u8],
    updated_bytes: &[u8],
    proposal: &EditProposal,
) -> OfficeResult<RoundTripReport> {
    let mut report = default_verify_round_trip(backend, original_bytes, updated_bytes, proposal)?;

    // 1. Lossless incremental-update invariant: original byte prefix is 100% untouched.
    let prefix_ok = updated_bytes.starts_with(original_bytes);
    report.checks.push(if prefix_ok {
        RoundTripCheck::pass(
            "original_prefix_preserved",
            format!(
                "All {} original PDF bytes preserved verbatim at start of output",
                original_bytes.len()
            ),
        )
    } else {
        RoundTripCheck::fail(
            "original_prefix_preserved",
            "Updated PDF altered bytes inside the original PDF prefix",
        )
    });

    // 2. Compare parsed original vs updated documents for page count, page body text, and edits.
    let orig_doc = backend.read_bytes(
        original_bytes,
        Some(&proposal.target_path),
        &ReadOptions::default(),
    );
    let new_doc = backend.read_bytes(
        updated_bytes,
        Some(&proposal.target_path),
        &ReadOptions::default(),
    );

    let mut checked = 1usize; // original byte prefix
    let mut preserved = usize::from(prefix_ok);

    match (orig_doc, new_doc) {
        (Ok(before), Ok(after)) => {
            let count_ok = before.metadata.page_count == after.metadata.page_count;
            report.checks.push(if count_ok {
                RoundTripCheck::pass(
                    "page_count_preserved",
                    format!(
                        "Page count preserved ({})",
                        after.metadata.page_count.unwrap_or(0)
                    ),
                )
            } else {
                RoundTripCheck::fail(
                    "page_count_preserved",
                    format!(
                        "Page count changed from {:?} to {:?}",
                        before.metadata.page_count, after.metadata.page_count
                    ),
                )
            });

            if let (
                DocumentContent::Pages { pages: orig_pages },
                DocumentContent::Pages { pages: new_pages },
            ) = (&before.content, &after.content)
            {
                let mut all_pages_preserved = orig_pages.len() == new_pages.len();
                for (op, np) in orig_pages.iter().zip(new_pages.iter()) {
                    checked += 1;
                    if op.page_number == np.page_number
                        && op.text == np.text
                        && op.has_extractable_text == np.has_extractable_text
                    {
                        preserved += 1;
                    } else {
                        all_pages_preserved = false;
                    }
                }
                report.checks.push(if all_pages_preserved {
                    RoundTripCheck::pass(
                        "page_text_preserved",
                        format!(
                            "Extracted content-stream text identical across all {} page(s)",
                            orig_pages.len()
                        ),
                    )
                } else {
                    RoundTripCheck::fail(
                        "page_text_preserved",
                        "One or more pages changed extracted content-stream text during incremental edit",
                    )
                });
            }

            // 3. Verify every proposed metadata and annotation change reads back accurately.
            let mut readback_ok = true;
            let mut mismatch_detail = String::new();
            for change in &proposal.changes {
                match &change.anchor {
                    Anchor::Metadata { key } => {
                        let actual =
                            read_doc_metadata_key(&after.metadata, key).unwrap_or_default();
                        if actual != change.after {
                            readback_ok = false;
                            mismatch_detail = format!(
                                "Metadata '{key}' read back as {actual:?}, expected {:?}",
                                change.after
                            );
                            break;
                        }
                    }
                    Anchor::Page { page_number } => {
                        if let DocumentContent::Pages { pages } = &after.content {
                            let found_page = pages.iter().find(|p| p.page_number == *page_number);
                            let annot_lines: Vec<String> = found_page
                                .map(|p| {
                                    p.blocks
                                        .iter()
                                        .filter(|b| b.style.as_deref() == Some("pdf_annotation"))
                                        .map(|b| b.text.clone())
                                        .collect()
                                })
                                .unwrap_or_default();
                            // Extract the newly appended annotation entry (which may span multiple lines).
                            let expected_entry = if change.before.is_empty() {
                                change.after.as_str()
                            } else if let Some(rest) = change.after.strip_prefix(&change.before) {
                                rest.strip_prefix('\n').unwrap_or(rest)
                            } else {
                                change.after.as_str()
                            };
                            if !expected_entry.is_empty()
                                && !annot_lines.iter().any(|entry| entry == expected_entry)
                            {
                                readback_ok = false;
                                mismatch_detail = format!(
                                    "Added annotation on page {page_number} did not read back: expected {expected_entry:?}"
                                );
                                break;
                            }
                        }
                    }
                    _ => {}
                }
            }
            report.checks.push(if readback_ok {
                RoundTripCheck::pass(
                    "changes_verified",
                    format!(
                        "Verified read-back of all {} proposed change(s)",
                        proposal.changes.len()
                    ),
                )
            } else {
                RoundTripCheck::fail("changes_verified", mismatch_detail)
            });
        }
        (Err(e), _) => {
            report.checks.push(RoundTripCheck::fail(
                "original_parse_succeeds",
                format!("Failed to parse original PDF for comparison: {e}"),
            ));
        }
        (_, Err(e)) => {
            report.checks.push(RoundTripCheck::fail(
                "updated_parse_succeeds",
                format!("Failed to parse updated PDF for comparison: {e}"),
            ));
        }
    }

    report.untouched_parts_checked = checked;
    report.untouched_parts_preserved = preserved;
    report.passed = report.checks.iter().all(|c| c.passed);
    Ok(report)
}

fn append_incremental_update(
    doc: &mut PdfDocument<'_>,
    original_bytes: &[u8],
    pages: &[PdfPageNode],
    existing_info_ref: Option<(u32, u16)>,
    updated_info: Option<BTreeMap<String, PdfObj>>,
    pending_annots: &BTreeMap<usize, Vec<(String, Option<String>)>>,
) -> OfficeResult<Vec<u8>> {
    let mut out = original_bytes.to_vec();
    if !out.ends_with(b"\n") {
        out.push(b'\n');
    }

    let mut next_obj = doc.next_object_number();
    let mut new_objects: Vec<(u32, u16, Vec<u8>)> = Vec::new();

    // 1. `/Info` dictionary object.
    let final_info_ref = if let Some(info_dict) = updated_info {
        let (obj_num, gen_num) = existing_info_ref.unwrap_or_else(|| {
            let n = next_obj;
            next_obj += 1;
            (n, 0)
        });
        let mut body = Vec::new();
        serialize_pdf_obj(&PdfObj::Dict(info_dict), &mut body);
        new_objects.push((obj_num, gen_num, body));
        Some((obj_num, gen_num))
    } else {
        existing_info_ref
    };

    // 2. Page annotations + updated `/Annots` arrays or page dictionaries.
    for (&page_number, notes) in pending_annots {
        let page = &pages[page_number - 1];
        if page.obj_id.0 == 0 {
            return Err(OfficeError::malformed(
                FormatKind::Pdf,
                format!("Page {page_number} lacks an indirect object identifier"),
            ));
        }

        // Resolve existing `/Annots` array entries (and remember if `/Annots` was indirect).
        let (annots_indirect_id, mut annot_items) = match page.dict.get("Annots") {
            Some(PdfObj::Ref(n, g)) => {
                let items = match doc.get_object(*n)? {
                    Some(PdfObj::Array(arr)) => arr,
                    _ => Vec::new(),
                };
                (Some((*n, *g)), items)
            }
            Some(PdfObj::Array(arr)) => (None, arr.clone()),
            _ => (None, Vec::new()),
        };

        let existing_count = annot_items.len();
        let media = page
            .crop_box
            .or(page.media_box)
            .unwrap_or([0.0, 0.0, 612.0, 792.0]);
        let min_x = media[0].min(media[2]);
        let max_y = media[1].max(media[3]);
        let min_y = media[1].min(media[3]);

        for (idx, (text, author)) in notes.iter().enumerate() {
            let annot_obj_num = next_obj;
            next_obj += 1;

            let offset = ((existing_count + idx) % 10) as f64;
            let x1 = min_x + 36.0 + offset * 28.0;
            let y2 = (max_y - 36.0 - offset * 28.0).max(min_y + 24.0);
            let y1 = (y2 - 24.0).max(min_y);
            let x2 = x1 + 24.0;

            let mut annot_body = format!(
                "<< /Type /Annot /Subtype /Text /Rect [{x1:.1} {y1:.1} {x2:.1} {y2:.1}] /Contents {} /Name /Comment /F 4 /P {} {} R",
                encode_pdf_text_string(text),
                page.obj_id.0,
                page.obj_id.1
            );
            if let Some(a) = author
                && !a.is_empty()
            {
                annot_body.push_str(&format!(" /T {}", encode_pdf_text_string(a)));
            }
            annot_body.push_str(" >>");
            new_objects.push((annot_obj_num, 0, annot_body.into_bytes()));
            annot_items.push(PdfObj::Ref(annot_obj_num, 0));
        }

        if let Some((arr_num, arr_gen)) = annots_indirect_id {
            // Update only the indirect `/Annots` array object, leaving the page dict untouched!
            let mut body = Vec::new();
            serialize_pdf_obj(&PdfObj::Array(annot_items), &mut body);
            new_objects.push((arr_num, arr_gen, body));
        } else {
            // Rewrite the page dictionary preserving all other entries verbatim.
            let mut updated_page_dict = page.dict.clone();
            updated_page_dict.insert("Annots".to_owned(), PdfObj::Array(annot_items));
            let mut body = Vec::new();
            serialize_pdf_obj(&PdfObj::Dict(updated_page_dict), &mut body);
            new_objects.push((page.obj_id.0, page.obj_id.1, body));
        }
    }

    // Write each indirect object and capture its byte offset relative to `header_offset`.
    let mut written_xref: Vec<(u32, u16, usize)> = Vec::with_capacity(new_objects.len());
    for (obj_num, gen_num, body) in new_objects {
        let rel_offset = out.len().saturating_sub(doc.header_offset);
        written_xref.push((obj_num, gen_num, rel_offset));
        out.extend_from_slice(format!("{obj_num} {gen_num} obj\n").as_bytes());
        out.extend_from_slice(&body);
        out.extend_from_slice(b"\nendobj\n");
    }

    let prev_startxref = doc.startxref.saturating_sub(doc.header_offset);
    let root_obj = doc
        .trailer
        .get("Root")
        .cloned()
        .ok_or_else(|| OfficeError::malformed(FormatKind::Pdf, "Trailer missing /Root"))?;

    match doc.xref_format {
        XrefFormat::ClassicTable => {
            let xref_offset = out.len().saturating_sub(doc.header_offset);
            written_xref.sort_by_key(|&(n, _, _)| n);
            out.extend_from_slice(b"xref\n");
            for &(obj_num, gen_num, offset) in &written_xref {
                out.extend_from_slice(
                    format!("{obj_num} 1\n{offset:010} {gen_num:05} n \n").as_bytes(),
                );
            }
            let mut trailer_dict = BTreeMap::new();
            trailer_dict.insert("Size".to_owned(), PdfObj::Int(i64::from(next_obj)));
            trailer_dict.insert("Root".to_owned(), root_obj);
            trailer_dict.insert("Prev".to_owned(), PdfObj::Int(prev_startxref as i64));
            if let Some((n, g)) = final_info_ref {
                trailer_dict.insert("Info".to_owned(), PdfObj::Ref(n, g));
            }
            if let Some(id) = doc.trailer.get("ID").cloned() {
                trailer_dict.insert("ID".to_owned(), id);
            }
            out.extend_from_slice(b"trailer\n");
            serialize_pdf_obj(&PdfObj::Dict(trailer_dict), &mut out);
            out.extend_from_slice(format!("\nstartxref\n{xref_offset}\n%%EOF\n").as_bytes());
        }
        XrefFormat::XrefStream => {
            // ISO 32000-1 §7.5.8: incremental update after an XRef stream uses an XRef stream.
            let xref_obj_num = next_obj;
            next_obj += 1;
            let xref_offset = out.len().saturating_sub(doc.header_offset);
            written_xref.push((xref_obj_num, 0, xref_offset));
            written_xref.sort_by_key(|&(n, _, _)| n);

            let mut index_arr = Vec::with_capacity(written_xref.len() * 2);
            let mut stream_data = Vec::with_capacity(written_xref.len() * 7);
            for &(obj_num, gen_num, offset) in &written_xref {
                index_arr.push(PdfObj::Int(i64::from(obj_num)));
                index_arr.push(PdfObj::Int(1));
                stream_data.push(1u8); // type 1 = uncompressed in-use object
                stream_data.extend_from_slice(&(offset as u32).to_be_bytes());
                stream_data.extend_from_slice(&gen_num.to_be_bytes());
            }

            let mut xref_dict = BTreeMap::new();
            xref_dict.insert("Type".to_owned(), PdfObj::Name("XRef".to_owned()));
            xref_dict.insert("Size".to_owned(), PdfObj::Int(i64::from(next_obj)));
            xref_dict.insert("Root".to_owned(), root_obj);
            xref_dict.insert("Prev".to_owned(), PdfObj::Int(prev_startxref as i64));
            if let Some((n, g)) = final_info_ref {
                xref_dict.insert("Info".to_owned(), PdfObj::Ref(n, g));
            }
            if let Some(id) = doc.trailer.get("ID").cloned() {
                xref_dict.insert("ID".to_owned(), id);
            }
            xref_dict.insert(
                "W".to_owned(),
                PdfObj::Array(vec![PdfObj::Int(1), PdfObj::Int(4), PdfObj::Int(2)]),
            );
            xref_dict.insert("Index".to_owned(), PdfObj::Array(index_arr));
            xref_dict.insert("Length".to_owned(), PdfObj::Int(stream_data.len() as i64));

            out.extend_from_slice(format!("{xref_obj_num} 0 obj\n").as_bytes());
            serialize_pdf_obj(&PdfObj::Dict(xref_dict), &mut out);
            out.extend_from_slice(b"\nstream\n");
            out.extend_from_slice(&stream_data);
            out.extend_from_slice(b"\nendstream\nendobj\n");
            out.extend_from_slice(format!("startxref\n{xref_offset}\n%%EOF\n").as_bytes());
        }
    }

    Ok(out)
}

fn normalize_metadata_key(key: &str) -> OfficeResult<String> {
    let trimmed = key.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return Err(OfficeError::invalid_operation(
            "PDF metadata key must be 1..=64 ASCII characters",
        )
        .with_format(FormatKind::Pdf));
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(OfficeError::invalid_operation(format!(
            "Invalid PDF metadata key '{key}': use only ASCII letters, digits, '_' or '-'"
        ))
        .with_format(FormatKind::Pdf));
    }
    Ok(match trimmed.to_ascii_lowercase().as_str() {
        "title" => "Title".to_owned(),
        "author" => "Author".to_owned(),
        "subject" => "Subject".to_owned(),
        "description" => "Description".to_owned(),
        "keywords" => "Keywords".to_owned(),
        "creator" => "Creator".to_owned(),
        "producer" => "Producer".to_owned(),
        "created" | "creationdate" => "CreationDate".to_owned(),
        "modified" | "moddate" => "ModDate".to_owned(),
        _ => trimmed.to_owned(),
    })
}

fn validate_text_field(label: &str, value: &str, allow_empty: bool) -> OfficeResult<()> {
    if !allow_empty && value.trim().is_empty() {
        return Err(
            OfficeError::invalid_operation(format!("{label} cannot be empty"))
                .with_format(FormatKind::Pdf),
        );
    }
    if value.len() > MAX_TEXT_FIELD_BYTES {
        return Err(OfficeError::resource_limit(
            Some(FormatKind::Pdf),
            format!(
                "{label} is {} bytes, exceeding limit {MAX_TEXT_FIELD_BYTES}",
                value.len()
            ),
        ));
    }
    if value.contains('\0') {
        return Err(
            OfficeError::invalid_operation(format!("{label} cannot contain NUL bytes"))
                .with_format(FormatKind::Pdf),
        );
    }
    Ok(())
}

fn current_info_string(
    doc: &mut PdfDocument<'_>,
    info_dict: &BTreeMap<String, PdfObj>,
    pdf_key: &str,
) -> OfficeResult<String> {
    let Some(val) = info_dict.get(pdf_key).cloned() else {
        return Ok(String::new());
    };
    let Some(resolved) = doc.resolve(&val)? else {
        return Ok(String::new());
    };
    Ok(resolved
        .as_bytes()
        .map(decode_pdf_text_string)
        .unwrap_or_default())
}

fn encode_pdf_string_bytes(text: &str) -> Vec<u8> {
    if text
        .bytes()
        .all(|b| (0x20..=0x7e).contains(&b) || matches!(b, b'\n' | b'\r' | b'\t'))
    {
        text.as_bytes().to_vec()
    } else {
        let mut bytes = Vec::with_capacity(2 + text.len() * 2);
        bytes.extend_from_slice(&[0xfe, 0xff]);
        for unit in text.encode_utf16() {
            bytes.extend_from_slice(&unit.to_be_bytes());
        }
        bytes
    }
}

fn format_annotations_preview(
    existing: &[ExtractedAnnotation],
    pending: &[(String, Option<String>)],
) -> String {
    let mut lines = Vec::new();
    for ann in existing {
        lines.push(format_annotation_line(ann.author.as_deref(), &ann.contents));
    }
    for (text, author) in pending {
        lines.push(format_annotation_line(author.as_deref(), text));
    }
    lines.join("\n")
}

pub(crate) fn format_annotation_line(author: Option<&str>, text: &str) -> String {
    match author {
        Some(a) if !a.trim().is_empty() => format!("[Note by {a}] {text}"),
        _ => format!("[Note] {text}"),
    }
}

fn read_doc_metadata_key(
    meta: &crate::office::model::DocumentMetadata,
    key: &str,
) -> Option<String> {
    match key.trim().to_ascii_lowercase().as_str() {
        "title" => meta.title.clone(),
        "author" => meta.author.clone(),
        "subject" => meta.subject.clone(),
        "description" => meta.description.clone(),
        "created" | "creationdate" => meta.created.clone(),
        "modified" | "moddate" => meta.modified.clone(),
        "language" => meta.language.clone(),
        "keywords" => meta.custom.get("keywords").cloned(),
        "creator" => meta.custom.get("creator").cloned(),
        "producer" => meta.custom.get("producer").cloned(),
        _ => meta.custom.get(key.trim()).cloned(),
    }
}
