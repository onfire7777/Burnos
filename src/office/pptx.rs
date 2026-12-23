//! Local OOXML presentation (`.pptx`) backend (`t_c5b82129`).
//!
//! Pure-Rust, zero-additional-dependency PPTX reader, search integration,
//! bounded reviewable edit proposal engine, and round-trip verifier.
//!
//! Supported scope:
//! - Reading presentation slide order (`<p:sldIdLst>`), slide titles, text shapes
//!   (including grouped shapes), tables, speaker notes, layout names, and core metadata.
//! - Full-text and scoped search across slides, tables, speaker notes, and metadata
//!   returning 0-based slide indexes, durable shape/table/note anchors, and snippets.
//! - Bounded reviewable edits (unified diff/preview + atomic apply) for slide text
//!   shapes, individual paragraphs, table cells, speaker notes, and core metadata
//!   while preserving untouched ZIP parts (themes, layouts, masters, media, SmartArt,
//!   charts, animations) and untouched XML slices byte-for-byte.
//!
//! Explicit documented limitations (also advertised in [`PptxBackend::capabilities`]):
//! - `pptx_smartart_charts_animations_unsupported`: SmartArt diagrams, embedded charts,
//!   and animation/transition timelines are preserved untouched rather than edited.
//! - `pptx_relayout_unsupported`: Text edits preserve existing shape geometry (`<p:spPr>`)
//!   without computing font-metric reflow or overflow adjustments.
//! - `pptx_embedded_media_edit_unsupported`: Modifying embedded audio, video, or image
//!   binaries inside slide decks is refused.
//! - `pptx_slide_structure_edit_unsupported`: Adding, deleting, or reordering slides, or
//!   creating new shapes, tables, or `notesSlide` parts is not supported.
//! - `pptx_encrypted_unsupported`: Encrypted or password-protected PPTX packages cannot
//!   be read or edited.

mod deflate;
mod edit_patch;
mod model_parse;
mod xml;
mod zip;

use crate::office::backend::DocumentBackend;
use crate::office::capability::{
    CapabilityOp, FormatCapabilities, FormatKind, Limitation, LimitationSeverity, SupportLevel,
};
use crate::office::edit::{EditBatch, EditProposal, RoundTripReport};
use crate::office::error::OfficeResult;
use crate::office::model::{Document, ReadOptions};
use std::path::Path;

/// Local OOXML presentation (`.pptx`) backend.
#[derive(Clone, Copy, Debug, Default)]
pub struct PptxBackend;

/// Factory wired into [`crate::office::OfficeRegistry::with_builtins`].
pub fn backend() -> Box<dyn DocumentBackend> {
    Box::new(PptxBackend)
}

impl DocumentBackend for PptxBackend {
    fn format(&self) -> FormatKind {
        FormatKind::Pptx
    }

    fn capabilities(&self) -> FormatCapabilities {
        FormatCapabilities::new(FormatKind::Pptx, "burnos-office-pptx", "0.1.0")
            .with_read_only(false)
            .with_op(CapabilityOp::ReadMetadata, SupportLevel::Supported)
            .with_op(CapabilityOp::ReadStructure, SupportLevel::Bounded)
            .with_op(CapabilityOp::Search, SupportLevel::Supported)
            .with_op(CapabilityOp::ProposeEdit, SupportLevel::Bounded)
            .with_op(CapabilityOp::ApplyEdit, SupportLevel::Bounded)
            .with_op(CapabilityOp::RoundTripVerify, SupportLevel::Supported)
            .with_op(CapabilityOp::PreserveUntouchedParts, SupportLevel::Supported)
            .with_op(CapabilityOp::EditSlideText, SupportLevel::Bounded)
            .with_op(CapabilityOp::EditTableCell, SupportLevel::Bounded)
            .with_op(CapabilityOp::EditSpeakerNotes, SupportLevel::Bounded)
            .with_op(CapabilityOp::EditMetadata, SupportLevel::Bounded)
            .with_limitation(
                Limitation::new(
                    "pptx_smartart_charts_animations_unsupported",
                    "SmartArt, charts, and animations",
                    LimitationSeverity::Info,
                    "SmartArt diagrams, embedded charts, and animation timelines are preserved untouched rather than edited.",
                )
                .affecting([CapabilityOp::PreserveUntouchedParts, CapabilityOp::EditSlideText])
                .with_fallback("Edit SmartArt, chart data, or animations in PowerPoint/LibreOffice"),
            )
            .with_limitation(
                Limitation::new(
                    "pptx_relayout_unsupported",
                    "Slide geometry and text re-layout",
                    LimitationSeverity::Warning,
                    "Text edits preserve existing shape geometry without computing font-metric reflow or overflow adjustments.",
                )
                .affecting([CapabilityOp::EditSlideText, CapabilityOp::EditTableCell])
                .with_fallback("Keep replacement text concise or verify visual fit in a slide viewer"),
            )
            .with_limitation(
                Limitation::new(
                    "pptx_embedded_media_edit_unsupported",
                    "Embedded media edits",
                    LimitationSeverity::Blocking,
                    "Modifying embedded audio, video, or image binaries inside slide decks is not supported.",
                )
                .affecting([CapabilityOp::ProposeEdit, CapabilityOp::EditSlideText])
                .with_fallback("Replace embedded media assets in PowerPoint/LibreOffice"),
            )
            .with_limitation(
                Limitation::new(
                    "pptx_slide_structure_edit_unsupported",
                    "Slide/shape structure changes",
                    LimitationSeverity::Blocking,
                    "Adding, deleting, or reordering slides, or creating new shapes, tables, or notesSlide parts is not supported.",
                )
                .affecting([
                    CapabilityOp::InsertBlock,
                    CapabilityOp::DeleteBlock,
                    CapabilityOp::EditSpeakerNotes,
                ])
                .with_fallback("Add slides, shapes, or empty notes containers in PowerPoint/LibreOffice before editing text"),
            )
            .with_limitation(
                Limitation::new(
                    "pptx_encrypted_unsupported",
                    "Encrypted PPTX packages",
                    LimitationSeverity::Blocking,
                    "Encrypted or password-protected PPTX packages cannot be read or edited.",
                )
                .affecting([
                    CapabilityOp::ReadMetadata,
                    CapabilityOp::ReadStructure,
                    CapabilityOp::Search,
                    CapabilityOp::ProposeEdit,
                    CapabilityOp::ApplyEdit,
                ])
                .with_fallback("Decrypt or remove password protection before opening"),
            )
    }

    fn sniff(&self, bytes: &[u8]) -> bool {
        bytes.starts_with(b"PK\x03\x04") && contains_ascii(bytes, b"ppt/presentation.xml")
    }

    fn read_bytes(
        &self,
        bytes: &[u8],
        path: Option<&Path>,
        options: &ReadOptions,
    ) -> OfficeResult<Document> {
        model_parse::read_pptx_document(bytes, path, options, self.capabilities())
    }

    fn propose_edit_bytes(
        &self,
        bytes: &[u8],
        target_path: &Path,
        batch: &EditBatch,
    ) -> OfficeResult<EditProposal> {
        edit_patch::propose_pptx_edit(bytes, target_path, batch, &self.capabilities())
    }

    fn verify_round_trip(
        &self,
        original_bytes: &[u8],
        updated_bytes: &[u8],
        proposal: &EditProposal,
    ) -> OfficeResult<RoundTripReport> {
        edit_patch::verify_pptx_round_trip(self, original_bytes, updated_bytes, proposal)
    }
}

fn contains_ascii(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

#[cfg(test)]
mod unit_tests {
    use super::deflate::{DeflateError, crc32, deflate_compress, inflate_bounded};
    use super::xml::{BytePatch, apply_byte_patches, escape_xml_text, parse_xml, unescape_xml};
    use super::zip::{ZipPackage, build_deterministic_zip};
    use crate::office::capability::PackageLimits;
    use crate::office::error::ErrorCode;

    #[test]
    fn crc32_matches_standard_check_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0x0000_0000);
    }

    #[test]
    fn deflate_roundtrips_edge_cases_and_enforces_streaming_limit() {
        let cases: Vec<Vec<u8>> = vec![
            Vec::new(),
            b"a".to_vec(),
            b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_vec(),
            (0..=255u8).cycle().take(4096).collect(),
            b"<p:sld><p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>Hello BurnOS PPTX!</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>".repeat(40),
        ];
        for plain in cases {
            let compressed = deflate_compress(&plain);
            let inflated = inflate_bounded(&compressed, plain.len() + 16, plain.len()).unwrap();
            assert_eq!(inflated, plain);
        }

        // Verify streaming cap halts before full inflation.
        let bomb_plain = vec![b'A'; 65_536];
        let bomb_comp = deflate_compress(&bomb_plain);
        assert!(
            bomb_comp.len() < 512,
            "repeated bytes should compress tightly"
        );
        let err = inflate_bounded(&bomb_comp, 1024, 1024).unwrap_err();
        assert_eq!(err, DeflateError::OutputLimitExceeded { limit: 1024 });
    }

    #[test]
    fn inflater_decodes_external_png_dynamic_huffman_zlib_stream() {
        // Encode a 64x64 non-trivial image via `png` crate (which uses real flate2/fdeflate)
        // and extract its IDAT zlib stream to verify our RFC 1951 dynamic-Huffman decoder.
        let mut png_bytes = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png_bytes, 64, 64);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().unwrap();
            let mut pixels = Vec::with_capacity(64 * 64 * 4);
            for y in 0..64u8 {
                for x in 0..64u8 {
                    pixels.extend_from_slice(&[x.wrapping_mul(3), y.wrapping_mul(5), x ^ y, 255]);
                }
            }
            writer.write_image_data(&pixels).unwrap();
        }
        // Gather concatenated IDAT payloads.
        let mut zlib_data = Vec::new();
        let mut pos = 8; // skip 8-byte PNG signature
        while pos + 8 <= png_bytes.len() {
            let len = u32::from_be_bytes(png_bytes[pos..pos + 4].try_into().unwrap()) as usize;
            let kind = &png_bytes[pos + 4..pos + 8];
            if kind == b"IDAT" {
                zlib_data.extend_from_slice(&png_bytes[pos + 8..pos + 8 + len]);
            }
            pos += 12 + len;
        }
        assert!(zlib_data.len() > 6);
        // Strip 2-byte zlib header and 4-byte Adler32 trailer -> raw RFC 1951 DEFLATE.
        let raw_deflate = &zlib_data[2..zlib_data.len() - 4];
        let expected_raw_len = 64 * (1 + 64 * 4); // 64 scanlines with 1 filter byte each
        let inflated = inflate_bounded(raw_deflate, expected_raw_len + 64, expected_raw_len)
            .expect("must decode external flate2/fdeflate stream cleanly");
        assert_eq!(inflated.len(), expected_raw_len);
    }

    #[test]
    fn zip_rejects_duplicate_and_unsafe_entries_and_preserves_untouched_bytes() {
        let zip_bytes = build_deterministic_zip(&[
            ("[Content_Types].xml", b"<Types/>", true),
            ("ppt/media/image1.bin", &[1, 2, 3, 4, 5, 6, 7, 8], false),
        ]);
        let pkg = ZipPackage::parse(&zip_bytes, &PackageLimits::default()).unwrap();
        assert_eq!(pkg.part("[Content_Types].xml").unwrap(), b"<Types/>");
        assert_eq!(
            pkg.part("ppt/media/image1.bin").unwrap(),
            &[1, 2, 3, 4, 5, 6, 7, 8]
        );

        // Case-insensitive duplicate member name must be rejected.
        let dup_zip = build_deterministic_zip(&[
            ("ppt/slides/slide1.xml", b"<a/>", false),
            ("ppt/slides/Slide1.xml", b"<b/>", false),
        ]);
        let err = ZipPackage::parse(&dup_zip, &PackageLimits::default()).unwrap_err();
        assert_eq!(err.code, ErrorCode::MalformedDocument);
    }

    #[test]
    fn xml_parser_rejects_doctype_and_patches_exact_byte_slices() {
        let xxe = r#"<?xml version="1.0"?><!DOCTYPE foo [<!ENTITY xxe "bad">]><root/>"#;
        assert_eq!(
            parse_xml(xxe, "test.xml").unwrap_err().code,
            ErrorCode::MalformedDocument
        );

        let xml = r#"<?xml version="1.0"?><p:sld><a:t>Alpha &amp; Beta</a:t></p:sld>"#;
        let root = parse_xml(xml, "slide1.xml").unwrap();
        let t_el = root.find_child("t").unwrap();
        assert_eq!(t_el.direct_text(), "Alpha & Beta");
        assert_eq!(unescape_xml("A &#x41; &#66; &lt;&gt;").unwrap(), "A A B <>");
        assert_eq!(
            escape_xml_text("1 < 2 & 3 > 0").unwrap(),
            "1 &lt; 2 &amp; 3 &gt; 0"
        );
        assert!(escape_xml_text("bad\0nul").is_err());

        let mut patches = vec![BytePatch {
            start: t_el.span.0,
            end: t_el.span.1,
            replacement: "<a:t>Gamma</a:t>".into(),
        }];
        let patched = apply_byte_patches(xml, &mut patches).unwrap();
        assert_eq!(
            patched,
            r#"<?xml version="1.0"?><p:sld><a:t>Gamma</a:t></p:sld>"#
        );
    }
}
