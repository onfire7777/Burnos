//! Local PDF (`.pdf`) backend (`t_8f462837`).
//!
//! Provides pure-Rust, zero-external-dependency PDF parsing, metadata and
//! page-addressed text extraction, uniform search across pages and metadata,
//! explicit limitation/diagnostic reporting, and bounded lossless ISO 32000-1
//! incremental updates (document `/Info` metadata and non-destructive page text
//! annotations) with mandatory round-trip verification.
//!
//! # Documented PDF Limitations
//!
//! - **Scanned / image-only PDFs** (`pdf_scanned_ocr_required`): pages lacking
//!   an embedded text layer return `has_extractable_text = false` with an
//!   anchored warning diagnostic rather than fabricating text.
//! - **Encrypted / password-protected PDFs** (`pdf_encrypted_unsupported`):
//!   explicitly refused with `ErrorCode::FormatLimitation`.
//! - **Complex glyph / CJK encodings** (`pdf_complex_glyph_encoding`): Type0 /
//!   CIDFont or symbolic subset fonts lacking `/ToUnicode` CMaps emit explicit
//!   page-anchored warning diagnostics.
//! - **Arbitrary content-stream / paragraph reflow editing**
//!   (`pdf_reflow_edit_unsupported`): refused with `ErrorCode::UnsupportedOperation`
//!   so PDF layout is never silently corrupted.
//! - **Digitally signed PDFs** (`pdf_signed_edit_unsupported`): edits are
//!   refused with `ErrorCode::FormatLimitation` to keep signatures intact.
//! - **Unsupported stream filters** (`pdf_unsupported_stream_filter`): legacy
//!   filters (e.g., `/LZWDecode`) are reported via page-anchored diagnostics.

mod content;
mod edit;
mod encoding;
mod flate;
mod parser;

#[cfg(test)]
mod tests;

use crate::hash_bytes;
use crate::office::backend::DocumentBackend;
use crate::office::capability::{
    CapabilityOp, Diagnostic, FormatCapabilities, FormatKind, Limitation, LimitationSeverity,
    SupportLevel,
};
use crate::office::edit::{EditBatch, EditProposal, RoundTripReport};
use crate::office::error::{OfficeError, OfficeResult};
use crate::office::model::{
    Anchor, Block, BlockKind, Document, DocumentContent, DocumentMetadata, Page, ReadOptions,
    clip_preview,
};
use crate::office::pdf::content::extract_page;
use crate::office::pdf::edit::{format_annotation_line, propose_pdf_edit, verify_pdf_round_trip};
use crate::office::pdf::parser::PdfDocument;
use std::collections::BTreeMap;
use std::path::Path;

/// Pure-Rust local PDF (`.pdf`) backend.
#[derive(Clone, Copy, Debug, Default)]
pub struct PdfBackend;

/// Factory wired into [`crate::office::OfficeRegistry::with_builtins`].
pub fn backend() -> Box<dyn DocumentBackend> {
    Box::new(PdfBackend)
}

pub(crate) fn pdf_scanned_limitation() -> Limitation {
    Limitation::new(
        "pdf_scanned_ocr_required",
        "Scanned / image-only PDFs",
        LimitationSeverity::Warning,
        "Scanned pages without an embedded text layer yield no extracted text without OCR.",
    )
    .affecting([CapabilityOp::ReadStructure, CapabilityOp::Search])
    .with_fallback("Run OCR separately or request a text-based source document")
}

pub(crate) fn pdf_encrypted_limitation() -> Limitation {
    Limitation::new(
        "pdf_encrypted_unsupported",
        "Encrypted / password-protected PDFs",
        LimitationSeverity::Blocking,
        "Encrypted PDFs are explicitly rejected rather than returning garbled or partial output.",
    )
    .affecting([
        CapabilityOp::ReadMetadata,
        CapabilityOp::ReadStructure,
        CapabilityOp::Search,
        CapabilityOp::ProposeEdit,
        CapabilityOp::ApplyEdit,
    ])
    .with_fallback("Decrypt the PDF into an unprotected copy before reading or annotating")
}

pub(crate) fn pdf_complex_glyph_limitation() -> Limitation {
    Limitation::new(
        "pdf_complex_glyph_encoding",
        "Complex glyph and CJK encodings",
        LimitationSeverity::Warning,
        "PDFs with custom subset fonts lacking ToUnicode CMaps or complex CJK/CID encodings may extract partial text.",
    )
    .affecting([CapabilityOp::ReadStructure, CapabilityOp::Search])
    .with_fallback("Inspect the source document or run OCR on pages flagged with glyph-encoding warnings")
}

pub(crate) fn pdf_reflow_edit_limitation() -> Limitation {
    Limitation::new(
        "pdf_reflow_edit_unsupported",
        "Arbitrary PDF content-stream reflow editing",
        LimitationSeverity::Blocking,
        "In-place PDF paragraph and content-stream reflow editing is intentionally unsupported in pure Rust to prevent silent layout corruption.",
    )
    .affecting([
        CapabilityOp::EditParagraph,
        CapabilityOp::InsertBlock,
        CapabilityOp::DeleteBlock,
        CapabilityOp::EditTableCell,
    ])
    .with_fallback(
        "Edit the source DOCX/Markdown document, or use bounded incremental metadata (set_metadata) or text annotation (add_page_annotation) operations",
    )
}

pub(crate) fn pdf_signed_edit_limitation() -> Limitation {
    Limitation::new(
        "pdf_signed_edit_unsupported",
        "Digitally signed PDFs",
        LimitationSeverity::Blocking,
        "Digitally signed PDFs are not modified so existing cryptographic signatures remain valid.",
    )
    .affecting([
        CapabilityOp::ProposeEdit,
        CapabilityOp::ApplyEdit,
        CapabilityOp::EditMetadata,
        CapabilityOp::AddPdfAnnotation,
    ])
    .with_fallback("Keep the signed PDF read-only or work from an unsigned copy")
}

pub(crate) fn pdf_unsupported_filter_limitation() -> Limitation {
    Limitation::new(
        "pdf_unsupported_stream_filter",
        "Legacy / specialized PDF stream filters",
        LimitationSeverity::Warning,
        "Only uncompressed, FlateDecode, ASCIIHexDecode, and ASCII85Decode streams are decoded; legacy filters (such as LZWDecode) are skipped with diagnostics.",
    )
    .affecting([CapabilityOp::ReadStructure, CapabilityOp::Search])
    .with_fallback("Re-save the PDF with standard FlateDecode compression")
}

impl DocumentBackend for PdfBackend {
    fn format(&self) -> FormatKind {
        FormatKind::Pdf
    }

    fn capabilities(&self) -> FormatCapabilities {
        FormatCapabilities::new(FormatKind::Pdf, "burnos-office-pdf", "0.1.0")
            .with_read_only(false)
            .with_op(CapabilityOp::ReadMetadata, SupportLevel::Supported)
            .with_op(CapabilityOp::ReadStructure, SupportLevel::Bounded)
            .with_op(CapabilityOp::Search, SupportLevel::Supported)
            .with_op(CapabilityOp::ProposeEdit, SupportLevel::Bounded)
            .with_op(CapabilityOp::ApplyEdit, SupportLevel::Bounded)
            .with_op(CapabilityOp::RoundTripVerify, SupportLevel::Supported)
            .with_op(CapabilityOp::EditMetadata, SupportLevel::Bounded)
            .with_op(CapabilityOp::AddPdfAnnotation, SupportLevel::Bounded)
            .with_op(
                CapabilityOp::PreserveUntouchedParts,
                SupportLevel::Supported,
            )
            .with_op(CapabilityOp::EditParagraph, SupportLevel::Unsupported)
            .with_op(CapabilityOp::InsertBlock, SupportLevel::Unsupported)
            .with_op(CapabilityOp::DeleteBlock, SupportLevel::Unsupported)
            .with_op(CapabilityOp::EditTableCell, SupportLevel::Unsupported)
            .with_limitation(pdf_scanned_limitation())
            .with_limitation(pdf_encrypted_limitation())
            .with_limitation(pdf_complex_glyph_limitation())
            .with_limitation(pdf_reflow_edit_limitation())
            .with_limitation(pdf_signed_edit_limitation())
            .with_limitation(pdf_unsupported_filter_limitation())
    }

    fn sniff(&self, bytes: &[u8]) -> bool {
        bytes.starts_with(b"%PDF-")
    }

    fn read_bytes(
        &self,
        bytes: &[u8],
        path: Option<&Path>,
        options: &ReadOptions,
    ) -> OfficeResult<Document> {
        let caps = self.capabilities();
        if (bytes.len() as u64) > caps.limits.max_file_bytes {
            return Err(OfficeError::resource_limit(
                Some(FormatKind::Pdf),
                format!(
                    "PDF payload is {} bytes, exceeding limit {}",
                    bytes.len(),
                    caps.limits.max_file_bytes
                ),
            ));
        }

        if let Some((start, end)) = options.page_range
            && (start == 0 || end == 0 || start > end)
        {
            return Err(OfficeError::invalid_operation(
                "PDF page_range must be a 1-based inclusive ascending range (start >= 1, start <= end)",
            )
            .with_format(FormatKind::Pdf));
        }

        let mut pdf = PdfDocument::parse(bytes, caps.limits.clone())?;
        if pdf.is_encrypted() {
            return Err(OfficeError::format_limitation(
                FormatKind::Pdf,
                pdf_encrypted_limitation(),
            ));
        }

        let mut diagnostics = Vec::new();
        if pdf.has_digital_signature()? {
            diagnostics.push(Diagnostic::info(
                "pdf_signed_edit_unsupported",
                "PDF contains a digital signature; read and search are available, while incremental edits are disabled to preserve signature integrity.",
            ));
        }

        let info_map = pdf.read_info_dict()?;
        let (root_lang, xmp) = pdf.read_xmp_and_lang()?;
        let page_nodes = pdf.collect_pages()?;
        let total_pages = page_nodes.len();

        let (start_idx, mut end_idx) = if let Some((start, end)) = options.page_range {
            if total_pages == 0 || start > total_pages {
                return Err(OfficeError::out_of_range(
                    FormatKind::Pdf,
                    format!(
                        "Requested page range {start}..={end} exceeds document page count ({total_pages})"
                    ),
                    1,
                    total_pages.max(1),
                ));
            }
            if end > total_pages {
                diagnostics.push(Diagnostic::info(
                    "pdf_page_range_clamped",
                    format!(
                        "Requested page_range end {end} clamped to document page count {total_pages}."
                    ),
                ));
            }
            (start - 1, end.min(total_pages))
        } else {
            (0, total_pages)
        };

        let mut truncated = false;
        if let Some(max_items) = options.max_items
            && end_idx.saturating_sub(start_idx) > max_items
        {
            end_idx = start_idx + max_items;
            truncated = true;
            diagnostics.push(Diagnostic::info(
                "pdf_read_truncated",
                format!("Returned {max_items} of {total_pages} page(s) due to max_items limit."),
            ));
        }

        let mut pages = Vec::with_capacity(end_idx.saturating_sub(start_idx));
        let mut word_count = 0usize;

        for (idx, page_node) in page_nodes.iter().enumerate().take(end_idx).skip(start_idx) {
            let page_number = idx + 1;
            let extracted = extract_page(&mut pdf, page_node)?;
            let has_extractable_text = !extracted.content_text.trim().is_empty();
            word_count =
                word_count.saturating_add(extracted.content_text.split_whitespace().count());

            let (width_pt, height_pt) = page_dimensions(page_node);

            let mut blocks = Vec::new();
            for raw_block in &extracted.text_blocks {
                let block_index = blocks.len();
                let (text, clipped) = maybe_clip(raw_block, options.max_chars_per_unit);
                if clipped {
                    truncated = true;
                }
                blocks.push(Block {
                    anchor: Anchor::PageBlock {
                        page_number,
                        block_index,
                    },
                    kind: BlockKind::Paragraph,
                    text,
                    runs: Vec::new(),
                    table: None,
                    style: None,
                    line_span: None,
                    source_part: Some(format!("page:{page_number}")),
                });
            }

            for ann in &extracted.annotations {
                let block_index = blocks.len();
                let formatted = format_annotation_line(ann.author.as_deref(), &ann.contents);
                let (text, clipped) = maybe_clip(&formatted, options.max_chars_per_unit);
                if clipped {
                    truncated = true;
                }
                blocks.push(Block {
                    anchor: Anchor::PageBlock {
                        page_number,
                        block_index,
                    },
                    kind: BlockKind::BlockQuote,
                    text,
                    runs: Vec::new(),
                    table: None,
                    style: Some("pdf_annotation".to_owned()),
                    line_span: None,
                    source_part: Some(format!("annot:{}", ann.subtype)),
                });
            }

            let (page_text, page_clipped) =
                maybe_clip(&extracted.content_text, options.max_chars_per_unit);
            if page_clipped {
                truncated = true;
            }

            // Emit explicit page-anchored limitation diagnostics.
            for filter in &extracted.unsupported_filters {
                diagnostics.push(
                    Diagnostic::warning(
                        "pdf_unsupported_stream_filter",
                        format!(
                            "Page {page_number} uses unsupported PDF stream filter '/{filter}' and could not be decoded."
                        ),
                    )
                    .with_anchor(Anchor::Page { page_number })
                    .with_suggestion("Re-save the PDF with standard FlateDecode compression"),
                );
            }

            for reason in &extracted.complex_encoding_reasons {
                diagnostics.push(
                    Diagnostic::warning(
                        "pdf_complex_glyph_encoding",
                        format!(
                            "Page {page_number}: {reason}. Extracted text may be partial or incomplete."
                        ),
                    )
                    .with_anchor(Anchor::Page { page_number })
                    .with_suggestion(
                        "Inspect the source document or run OCR on this page",
                    ),
                );
            }
            if extracted.complex_encoding_reasons.is_empty() && extracted.unmapped_glyphs > 0 {
                diagnostics.push(
                    Diagnostic::warning(
                        "pdf_complex_glyph_encoding",
                        format!(
                            "Page {page_number} contained {} unmapped glyph code(s); extracted text may be partial.",
                            extracted.unmapped_glyphs
                        ),
                    )
                    .with_anchor(Anchor::Page { page_number })
                    .with_suggestion(
                        "Inspect the source document or run OCR on this page",
                    ),
                );
            }

            if !has_extractable_text
                && extracted.complex_encoding_reasons.is_empty()
                && extracted.unmapped_glyphs == 0
                && extracted.unsupported_filters.is_empty()
            {
                let msg = if extracted.has_images {
                    format!(
                        "Page {page_number} contains image content with no extractable text layer; OCR is required to read it."
                    )
                } else {
                    format!("Page {page_number} has no extractable text layer.")
                };
                diagnostics.push(
                    Diagnostic::warning("pdf_scanned_ocr_required", msg)
                        .with_anchor(Anchor::Page { page_number })
                        .with_suggestion(
                            "Run OCR separately or request a text-based source document",
                        ),
                );
            }

            pages.push(Page {
                page_number,
                text: page_text,
                blocks,
                has_extractable_text,
                width_pt,
                height_pt,
            });
        }

        if truncated && !diagnostics.iter().any(|d| d.code == "pdf_read_truncated") {
            diagnostics.push(Diagnostic::info(
                "pdf_read_truncated",
                "One or more PDF text units were clipped due to max_chars_per_unit.",
            ));
        }

        let metadata =
            build_document_metadata(bytes, total_pages, word_count, info_map, root_lang, xmp);

        Ok(Document {
            format: FormatKind::Pdf,
            path: path.map(Path::to_path_buf),
            metadata,
            content: DocumentContent::Pages { pages },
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
        propose_pdf_edit(&self.capabilities(), bytes, target_path, batch)
    }

    fn verify_round_trip(
        &self,
        original_bytes: &[u8],
        updated_bytes: &[u8],
        proposal: &EditProposal,
    ) -> OfficeResult<RoundTripReport> {
        verify_pdf_round_trip(self, original_bytes, updated_bytes, proposal)
    }
}

fn page_dimensions(node: &parser::PdfPageNode) -> (Option<f32>, Option<f32>) {
    let Some(rect) = node.crop_box.or(node.media_box) else {
        return (None, None);
    };
    let w = (rect[2] - rect[0]).abs() as f32;
    let h = (rect[3] - rect[1]).abs() as f32;
    let rot = node.rotate.rem_euclid(360);
    if rot == 90 || rot == 270 {
        (Some(h), Some(w))
    } else {
        (Some(w), Some(h))
    }
}

fn maybe_clip(text: &str, max_chars: Option<usize>) -> (String, bool) {
    match max_chars {
        Some(limit) => clip_preview(text, limit),
        None => (text.to_owned(), false),
    }
}

fn build_document_metadata(
    bytes: &[u8],
    page_count: usize,
    word_count: usize,
    info: BTreeMap<String, String>,
    root_lang: Option<String>,
    xmp: parser::XmpMetadata,
) -> DocumentMetadata {
    let mut title = None;
    let mut author = None;
    let mut subject = None;
    let mut description = None;
    let mut created = None;
    let mut modified = None;
    let mut custom = BTreeMap::new();

    for (k, v) in info {
        if v.is_empty() {
            continue;
        }
        match k.as_str() {
            "Title" => title = Some(v),
            "Author" => author = Some(v),
            "Subject" => subject = Some(v),
            "Description" => description = Some(v),
            "CreationDate" => created = Some(v),
            "ModDate" => modified = Some(v),
            "Keywords" => {
                custom.insert("keywords".to_owned(), v);
            }
            "Creator" => {
                custom.insert("creator".to_owned(), v);
            }
            "Producer" => {
                custom.insert("producer".to_owned(), v);
            }
            other => {
                custom.insert(other.to_owned(), v);
            }
        }
    }

    DocumentMetadata {
        title: title.or(xmp.title),
        author: author.or(xmp.author),
        subject,
        description: description.or(xmp.description),
        created: created.or(xmp.created),
        modified: modified.or(xmp.modified),
        language: root_lang.or(xmp.language),
        file_size_bytes: bytes.len() as u64,
        sha256: hash_bytes(bytes),
        encrypted: false,
        page_count: Some(page_count),
        slide_count: None,
        sheet_count: None,
        word_count: Some(word_count),
        custom,
    }
}
