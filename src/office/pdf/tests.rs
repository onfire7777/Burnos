use super::*;
use crate::office::capability::{CapabilityOp, LimitationSeverity, SupportLevel};
use crate::office::edit::{EditBatch, EditOperation, InsertPosition};
use crate::office::error::ErrorCode;
use crate::office::model::{Anchor, BlockKind, DocumentContent, ReadOptions};
use crate::office::pdf::flate::{
    FlatePredictorParams, StreamDecodeLimits, decode_ascii_hex, decode_ascii85, decode_flate,
    encode_zlib_fixed,
};
use crate::office::search::{MatchMode, SearchQuery, SearchScope, search_document};
use std::path::Path;

/// Minimal deterministic PDF builder for unit tests (exact byte offsets guaranteed).
struct PdfBuilder {
    objects: Vec<(u32, Vec<u8>)>,
    root_id: u32,
    info_id: Option<u32>,
    encrypt_id: Option<u32>,
    use_xref_stream: bool,
    use_png_up_predictor: bool,
}

impl PdfBuilder {
    fn new() -> Self {
        Self {
            objects: Vec::new(),
            root_id: 1,
            info_id: None,
            encrypt_id: None,
            use_xref_stream: false,
            use_png_up_predictor: false,
        }
    }

    fn add_obj(&mut self, id: u32, body: impl Into<Vec<u8>>) {
        self.objects.push((id, body.into()));
    }

    fn build(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"%PDF-1.7\n");

        let mut offsets: BTreeMap<u32, usize> = BTreeMap::new();
        let mut max_id = 0u32;
        for (id, body) in &self.objects {
            max_id = max_id.max(*id);
            offsets.insert(*id, out.len());
            out.extend_from_slice(format!("{id} 0 obj\n").as_bytes());
            out.extend_from_slice(body);
            out.extend_from_slice(b"\nendobj\n");
        }

        if !self.use_xref_stream {
            let xref_offset = out.len();
            let size = max_id + 1;
            out.extend_from_slice(format!("xref\n0 {size}\n0000000000 65535 f \n").as_bytes());
            for id in 1..size {
                if let Some(&off) = offsets.get(&id) {
                    out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
                } else {
                    out.extend_from_slice(b"0000000000 65535 f \n");
                }
            }
            out.extend_from_slice(
                format!("trailer\n<< /Size {size} /Root {} 0 R", self.root_id).as_bytes(),
            );
            if let Some(info) = self.info_id {
                out.extend_from_slice(format!(" /Info {info} 0 R").as_bytes());
            }
            if let Some(enc) = self.encrypt_id {
                out.extend_from_slice(format!(" /Encrypt {enc} 0 R").as_bytes());
            }
            out.extend_from_slice(format!(" >>\nstartxref\n{xref_offset}\n%%EOF\n").as_bytes());
        } else {
            let xref_id = max_id + 1;
            let xref_offset = out.len();
            offsets.insert(xref_id, xref_offset);
            let size = xref_id + 1;

            let mut raw_rows = Vec::with_capacity(size as usize * 5);
            // Object 0 free
            raw_rows.extend_from_slice(&[0, 0, 0, 0, 0]);
            for id in 1..size {
                if let Some(&off) = offsets.get(&id) {
                    raw_rows.push(1);
                    raw_rows.extend_from_slice(&(off as u32).to_be_bytes());
                } else {
                    raw_rows.extend_from_slice(&[0, 0, 0, 0, 0]);
                }
            }

            let stream_bytes = if self.use_png_up_predictor {
                let mut filtered = Vec::new();
                let mut prev = [0u8; 5];
                for row in raw_rows.as_chunks::<5>().0 {
                    filtered.push(2); // PNG Up filter
                    for i in 0..5 {
                        filtered.push(row[i].wrapping_sub(prev[i]));
                    }
                    prev.copy_from_slice(row);
                }
                encode_zlib_fixed(&filtered)
            } else {
                encode_zlib_fixed(&raw_rows)
            };

            let mut dict = format!(
                "<< /Type /XRef /Size {size} /Root {} 0 R /W [1 4 0] /Filter /FlateDecode /Length {}",
                self.root_id,
                stream_bytes.len()
            );
            if self.use_png_up_predictor {
                dict.push_str(" /DecodeParms << /Predictor 12 /Columns 5 >>");
            }
            if let Some(info) = self.info_id {
                dict.push_str(&format!(" /Info {info} 0 R"));
            }
            dict.push_str(" >>");

            out.extend_from_slice(format!("{xref_id} 0 obj\n{dict}\nstream\n").as_bytes());
            out.extend_from_slice(&stream_bytes);
            out.extend_from_slice(
                format!("\nendstream\nendobj\nstartxref\n{xref_offset}\n%%EOF\n").as_bytes(),
            );
        }

        out
    }
}

fn stream_obj(dict_entries: &str, data: &[u8]) -> Vec<u8> {
    let mut v = format!("<< {dict_entries} /Length {} >>\nstream\n", data.len()).into_bytes();
    v.extend_from_slice(data);
    v.extend_from_slice(b"\nendstream");
    v
}

#[test]
fn flate_ascii_hex_ascii85_and_bomb_protection() {
    let limits = StreamDecodeLimits {
        max_output_bytes: 1024 * 1024,
        max_compression_ratio: 200,
        ratio_floor_bytes: 1024,
    };

    // Round-trip zlib + fixed Huffman + RLE
    let sample = b"BurnOS pure Rust PDF FlateDecode stream! AAAAAAAAAAAAAAAAAAAA 12345";
    let compressed = encode_zlib_fixed(sample);
    let inflated = decode_flate(&compressed, None, limits).unwrap();
    assert_eq!(inflated, sample);

    // PNG Up predictor round-trip
    let rows = vec![10u8, 20, 30, 15, 25, 35, 16, 26, 36];
    let mut filtered = Vec::new();
    let mut prev = [0u8; 3];
    for row in rows.as_chunks::<3>().0 {
        filtered.push(2); // Up
        for i in 0..3 {
            filtered.push(row[i].wrapping_sub(prev[i]));
        }
        prev.copy_from_slice(row);
    }
    let comp_pred = encode_zlib_fixed(&filtered);
    let decoded_pred = decode_flate(
        &comp_pred,
        Some(FlatePredictorParams {
            predictor: 12,
            colors: 1,
            bits_per_component: 8,
            columns: 3,
        }),
        limits,
    )
    .unwrap();
    assert_eq!(decoded_pred, rows);

    // ASCIIHexDecode
    let hex_out = decode_ascii_hex(b"42 75 72 6E 4F 53>", limits).unwrap();
    assert_eq!(hex_out, b"BurnOS");

    // ASCII85Decode ("BurnOS" + 'z' zero shortcut)
    let a85_out = decode_ascii85(b"6?R<d:K%~>", limits).unwrap();
    assert_eq!(a85_out, b"BurnOS");
    let a85_z = decode_ascii85(b"z~>", limits).unwrap();
    assert_eq!(a85_z, &[0, 0, 0, 0]);

    // Decompression bomb rejected during inflation before hitting max_output_bytes.
    let bomb_plain = vec![b'A'; 400_000];
    let bomb_compressed = encode_zlib_fixed(&bomb_plain);
    // Fixed-Huffman RLE encodes 258 bytes in 13 bits (~158:1).
    let tight_ratio_limits = StreamDecodeLimits {
        max_output_bytes: 1024 * 1024,
        max_compression_ratio: 100,
        ratio_floor_bytes: 1024,
    };
    let err = decode_flate(&bomb_compressed, None, tight_ratio_limits).unwrap_err();
    assert_eq!(err.code, ErrorCode::ResourceLimit);

    // Hard output byte ceiling rejected cleanly too.
    let tight_size_limits = StreamDecodeLimits {
        max_output_bytes: 10_000,
        max_compression_ratio: 200,
        ratio_floor_bytes: 1024 * 1024,
    };
    let size_err = decode_flate(&bomb_compressed, None, tight_size_limits).unwrap_err();
    assert_eq!(size_err.code, ErrorCode::ResourceLimit);
}

#[test]
fn pdf15_xref_stream_with_png_predictor_objstm_and_flate_contents() {
    let mut b = PdfBuilder::new();
    b.use_xref_stream = true;
    b.use_png_up_predictor = true;
    b.info_id = Some(6);

    b.add_obj(1, b"<< /Type /Catalog /Pages 2 0 R /Lang (en-US) >>");
    b.add_obj(
        2,
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 612 792] >>",
    );
    b.add_obj(
        3,
        b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>",
    );
    b.add_obj(
        4,
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>",
    );
    let content = b"BT /F1 12 Tf 72 720 Td (Compressed XRef Stream Page) Tj ET";
    let comp = encode_zlib_fixed(content);
    b.add_obj(5, stream_obj("/Filter /FlateDecode", &comp));
    b.add_obj(6, b"<< /Title (PDF 1.5 Spec) /Author (Ada) >>");

    let pdf_bytes = b.build();
    let backend = PdfBackend;
    let doc = backend
        .read_bytes(
            &pdf_bytes,
            Some(Path::new("spec15.pdf")),
            &ReadOptions::default(),
        )
        .unwrap();
    assert_eq!(doc.metadata.title.as_deref(), Some("PDF 1.5 Spec"));
    assert_eq!(doc.metadata.author.as_deref(), Some("Ada"));
    assert_eq!(doc.metadata.language.as_deref(), Some("en-US"));
    assert_eq!(doc.metadata.page_count, Some(1));

    let DocumentContent::Pages { pages } = &doc.content else {
        panic!("expected Pages content");
    };
    assert!(pages[0].has_extractable_text);
    assert!(pages[0].text.contains("Compressed XRef Stream Page"));

    // Incremental update on top of an XRef-stream PDF must preserve prefix and verify round-trip!
    let batch = EditBatch::new(vec![
        EditOperation::SetMetadata {
            key: "title".into(),
            value: "PDF 1.5 Spec — Reviewed".into(),
        },
        EditOperation::AddPageAnnotation {
            page_number: 1,
            text: "Verified XRef stream incremental update".into(),
            author: Some("Reviewer".into()),
        },
    ]);
    let proposal = backend
        .propose_edit_bytes(&pdf_bytes, Path::new("spec15.pdf"), &batch)
        .unwrap();
    let updated = proposal.proposed_bytes().unwrap();
    assert!(updated.starts_with(&pdf_bytes));

    let rt = backend
        .verify_round_trip(&pdf_bytes, updated, &proposal)
        .unwrap();
    assert!(rt.passed, "round-trip failed: {rt:?}");
    assert_eq!(rt.untouched_parts_checked, rt.untouched_parts_preserved);
    assert!(rt.untouched_parts_checked >= 2);

    let reparsed = backend
        .read_bytes(
            updated,
            Some(Path::new("spec15.pdf")),
            &ReadOptions::default(),
        )
        .unwrap();
    assert_eq!(
        reparsed.metadata.title.as_deref(),
        Some("PDF 1.5 Spec — Reviewed")
    );
    assert_eq!(reparsed.metadata.author.as_deref(), Some("Ada"));
}

#[test]
fn tounicode_cmap_and_unmapped_type0_cjk_limitation() {
    let mut b = PdfBuilder::new();
    b.add_obj(1, b"<< /Type /Catalog /Pages 2 0 R >>");
    b.add_obj(
        2,
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 612 792] >>",
    );
    b.add_obj(
        3,
        b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 4 0 R /F2 6 0 R >> >> /Contents 8 0 R >>",
    );
    // Font F1 with ToUnicode CMap mapping <0001><0002> -> "Hi" and <0003> -> CJK "日" (U+65E5).
    b.add_obj(
        4,
        b"<< /Type /Font /Subtype /Type0 /BaseFont /SubsetWithCMap /Encoding /Identity-H /ToUnicode 5 0 R >>",
    );
    let cmap = b"begincodespacerange\n<0000> <FFFF>\nendcodespacerange\nbeginbfchar\n<0001> <0048>\n<0002> <0069>\n<0003> <65E5>\nendbfchar\n";
    b.add_obj(5, stream_obj("", cmap));
    // Font F2: Type0 CIDFont with Japan1 ordering and NO ToUnicode CMap.
    b.add_obj(
        6,
        b"<< /Type /Font /Subtype /Type0 /BaseFont /KozMinPro /Encoding /Identity-H /DescendantFonts [7 0 R] >>",
    );
    b.add_obj(
        7,
        b"<< /Type /Font /Subtype /CIDFontType0 /CIDSystemInfo << /Registry (Adobe) /Ordering (Japan1) /Supplement 6 >> >>",
    );
    let content = b"BT /F1 12 Tf 72 720 Td <000100020003> Tj /F2 12 Tf 0 -20 Td <12345678> Tj ET";
    b.add_obj(8, stream_obj("", content));

    let pdf_bytes = b.build();
    let backend = PdfBackend;
    let doc = backend
        .read_bytes(
            &pdf_bytes,
            Some(Path::new("cjk.pdf")),
            &ReadOptions::default(),
        )
        .unwrap();

    let DocumentContent::Pages { pages } = &doc.content else {
        panic!("expected Pages");
    };
    assert!(pages[0].text.contains("Hi日"));
    assert!(
        doc.diagnostics
            .iter()
            .any(|d| d.code == "pdf_complex_glyph_encoding"
                && d.severity == LimitationSeverity::Warning
                && d.anchor == Some(Anchor::Page { page_number: 1 })
                && d.message.contains("Japan1")),
        "expected complex glyph diagnostic, got {:?}",
        doc.diagnostics
    );

    // Search finds Unicode CJK text extracted via ToUnicode CMap.
    let report = search_document(
        &doc,
        &SearchQuery::substring("日").with_scope(SearchScope::Pages {
            start_page: Some(1),
            end_page: Some(1),
        }),
    )
    .unwrap();
    assert_eq!(report.total_matches, 1);
    assert_eq!(
        report.matches[0]
            .context
            .get("page_number")
            .map(String::as_str),
        Some("1")
    );
}

#[test]
fn unsupported_filter_form_xobject_and_reflow_edit_rejection() {
    let mut b = PdfBuilder::new();
    b.add_obj(1, b"<< /Type /Catalog /Pages 2 0 R >>");
    b.add_obj(
        2,
        b"<< /Type /Pages /Kids [3 0 R 7 0 R] /Count 2 /MediaBox [0 0 612 792] >>",
    );
    // Page 1 invokes a Form XObject that prints text.
    b.add_obj(
        3,
        b"<< /Type /Page /Parent 2 0 R /Resources << /XObject << /Fm1 5 0 R >> >> /Contents 4 0 R >>",
    );
    b.add_obj(4, stream_obj("", b"q /Fm1 Do Q"));
    b.add_obj(
        5,
        stream_obj(
            "/Type /XObject /Subtype /Form /Resources << /Font << /F1 6 0 R >> >>",
            b"BT /F1 12 Tf 72 700 Td (Form XObject Banner) Tj ET",
        ),
    );
    b.add_obj(6, b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>");
    // Page 2 uses unsupported /LZWDecode filter.
    b.add_obj(7, b"<< /Type /Page /Parent 2 0 R /Contents 8 0 R >>");
    b.add_obj(8, stream_obj("/Filter /LZWDecode", b"\x80\x00\x01"));

    let pdf_bytes = b.build();
    let backend = PdfBackend;
    let doc = backend
        .read_bytes(
            &pdf_bytes,
            Some(Path::new("mixed.pdf")),
            &ReadOptions::default(),
        )
        .unwrap();
    let DocumentContent::Pages { pages } = &doc.content else {
        panic!("expected Pages");
    };
    assert_eq!(pages.len(), 2);
    assert!(pages[0].text.contains("Form XObject Banner"));
    assert!(!pages[1].has_extractable_text);
    assert!(
        doc.diagnostics.iter().any(|d| {
            d.code == "pdf_unsupported_stream_filter"
                && d.anchor == Some(Anchor::Page { page_number: 2 })
                && d.message.contains("LZWDecode")
        }),
        "expected unsupported filter diagnostic, got {:?}",
        doc.diagnostics
    );

    // Unsupported reflow edits fail cleanly with pdf_reflow_edit_unsupported.
    for op in [
        EditOperation::ReplaceText {
            anchor: Anchor::Page { page_number: 1 },
            expected: None,
            new_text: "Reflow".into(),
        },
        EditOperation::InsertBlock {
            position: InsertPosition::End,
            kind: BlockKind::Paragraph,
            text: "Inserted".into(),
            style: None,
        },
        EditOperation::DeleteBlock {
            anchor: Anchor::PageBlock {
                page_number: 1,
                block_index: 0,
            },
            expected: None,
        },
    ] {
        let err = backend
            .propose_edit_bytes(&pdf_bytes, Path::new("mixed.pdf"), &EditBatch::single(op))
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::UnsupportedOperation);
        assert_eq!(
            err.limitation.as_ref().map(|l| l.code.as_str()),
            Some("pdf_reflow_edit_unsupported")
        );
        assert!(err.suggestion.is_some());
    }

    // Capabilities reflect bounded lossless edit model accurately.
    let caps = backend.capabilities();
    assert!(caps.implemented);
    assert!(!caps.read_only);
    assert_eq!(
        caps.support(CapabilityOp::ReadMetadata),
        SupportLevel::Supported
    );
    assert_eq!(caps.support(CapabilityOp::Search), SupportLevel::Supported);
    assert_eq!(
        caps.support(CapabilityOp::EditMetadata),
        SupportLevel::Bounded
    );
    assert_eq!(
        caps.support(CapabilityOp::AddPdfAnnotation),
        SupportLevel::Bounded
    );
    assert_eq!(
        caps.support(CapabilityOp::EditParagraph),
        SupportLevel::Unsupported
    );

    // Regex search on extracted Form XObject text works cleanly.
    let rx = search_document(
        &doc,
        &SearchQuery::substring(r"XObject\s+Banner").with_mode(MatchMode::Regex),
    )
    .unwrap();
    assert_eq!(rx.total_matches, 1);
}

#[test]
fn encrypted_and_malformed_pdfs_fail_cleanly() {
    let mut b = PdfBuilder::new();
    b.encrypt_id = Some(4);
    b.add_obj(1, b"<< /Type /Catalog /Pages 2 0 R >>");
    b.add_obj(2, b"<< /Type /Pages /Kids [] /Count 0 >>");
    b.add_obj(4, b"<< /Filter /Standard /V 2 /R 3 /Length 128 >>");
    let encrypted = b.build();

    let backend = PdfBackend;
    let err = backend
        .read_bytes(
            &encrypted,
            Some(Path::new("secret.pdf")),
            &ReadOptions::default(),
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::FormatLimitation);
    assert_eq!(
        err.limitation.as_ref().map(|l| l.code.as_str()),
        Some("pdf_encrypted_unsupported")
    );

    let edit_err = backend
        .propose_edit_bytes(
            &encrypted,
            Path::new("secret.pdf"),
            &EditBatch::single(EditOperation::SetMetadata {
                key: "title".into(),
                value: "Nope".into(),
            }),
        )
        .unwrap_err();
    assert_eq!(edit_err.code, ErrorCode::FormatLimitation);
    assert_eq!(
        edit_err.limitation.as_ref().map(|l| l.code.as_str()),
        Some("pdf_encrypted_unsupported")
    );

    for malformed in [
        b"not a pdf at all".as_slice(),
        b"%PDF-1.7\nwithout startxref\n",
        b"%PDF-1.7\nstartxref\n999999\n%%EOF\n",
    ] {
        let err = backend
            .read_bytes(
                malformed,
                Some(Path::new("bad.pdf")),
                &ReadOptions::default(),
            )
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::MalformedDocument);
    }
}

#[test]
fn pdf15_compressed_object_stream_objstm_resolution() {
    // Build a PDF 1.5+ file where /Pages (2) and /Info (6) live inside compressed /ObjStm (7).
    let mut out = Vec::new();
    out.extend_from_slice(b"%PDF-1.5\n");

    let mut offsets: BTreeMap<u32, usize> = BTreeMap::new();
    let mut push_obj = |id: u32, body: &[u8]| {
        offsets.insert(id, out.len());
        out.extend_from_slice(format!("{id} 0 obj\n").as_bytes());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    };

    push_obj(1, b"<< /Type /Catalog /Pages 2 0 R >>");
    push_obj(
        3,
        b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>",
    );
    push_obj(
        4,
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>",
    );
    push_obj(
        5,
        &stream_obj("", b"BT /F1 12 Tf 72 720 Td (Inside ObjStm PDF) Tj ET"),
    );

    let obj2_body = b"<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 612 792] >>";
    let obj6_body = b"<< /Title (Compressed ObjStm Title) /Author (Grace) >>";
    let header = format!("2 0 6 {} ", obj2_body.len() + 1);
    let mut objstm_plain = header.as_bytes().to_vec();
    objstm_plain.extend_from_slice(obj2_body);
    objstm_plain.push(b'\n');
    objstm_plain.extend_from_slice(obj6_body);
    let objstm_comp = encode_zlib_fixed(&objstm_plain);
    push_obj(
        7,
        &stream_obj(
            &format!(
                "/Type /ObjStm /N 2 /First {} /Filter /FlateDecode",
                header.len()
            ),
            &objstm_comp,
        ),
    );

    // XRef stream (object 8) encoding objects 0..=8 with /W [1 4 2].
    let xref_id = 8u32;
    let xref_offset = out.len();
    let mut rows = Vec::new();
    let push_row = |rows: &mut Vec<u8>, typ: u8, f1: u32, f2: u16| {
        rows.push(typ);
        rows.extend_from_slice(&f1.to_be_bytes());
        rows.extend_from_slice(&f2.to_be_bytes());
    };
    push_row(&mut rows, 0, 0, 65535); // 0 free
    push_row(&mut rows, 1, offsets[&1] as u32, 0); // 1 catalog
    push_row(&mut rows, 2, 7, 0); // 2 compressed in ObjStm 7 index 0
    push_row(&mut rows, 1, offsets[&3] as u32, 0); // 3 page
    push_row(&mut rows, 1, offsets[&4] as u32, 0); // 4 font
    push_row(&mut rows, 1, offsets[&5] as u32, 0); // 5 content
    push_row(&mut rows, 2, 7, 1); // 6 info compressed in ObjStm 7 index 1
    push_row(&mut rows, 1, offsets[&7] as u32, 0); // 7 objstm
    push_row(&mut rows, 1, xref_offset as u32, 0); // 8 xref stream

    let xref_comp = encode_zlib_fixed(&rows);
    let xref_dict = format!(
        "<< /Type /XRef /Size 9 /Root 1 0 R /Info 6 0 R /W [1 4 2] /Filter /FlateDecode /Length {} >>",
        xref_comp.len()
    );
    out.extend_from_slice(format!("{xref_id} 0 obj\n{xref_dict}\nstream\n").as_bytes());
    out.extend_from_slice(&xref_comp);
    out.extend_from_slice(
        format!("\nendstream\nendobj\nstartxref\n{xref_offset}\n%%EOF\n").as_bytes(),
    );

    let backend = PdfBackend;
    let doc = backend
        .read_bytes(&out, Some(Path::new("objstm.pdf")), &ReadOptions::default())
        .unwrap();
    assert_eq!(
        doc.metadata.title.as_deref(),
        Some("Compressed ObjStm Title")
    );
    assert_eq!(doc.metadata.author.as_deref(), Some("Grace"));
    let DocumentContent::Pages { pages } = &doc.content else {
        panic!("expected Pages");
    };
    assert!(pages[0].text.contains("Inside ObjStm PDF"));
}
