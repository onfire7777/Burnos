//! Pure-Rust local XLSX (OOXML spreadsheet) backend (`t_74587048`).
//!
//! Implements bounded ZIP/DEFLATE + XML reading, uniform cross-sheet search,
//! reviewable cell/range edits with byte-exact preservation of untouched
//! worksheets, shared strings, styles, metadata, charts, and pivot tables, and
//! strict pre-commit round-trip verification with explicit limitation reporting.

mod edit;
mod model;
mod verify;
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

/// Local OOXML spreadsheet (`.xlsx`) backend.
#[derive(Clone, Copy, Debug, Default)]
pub struct XlsxBackend;

/// Factory wired into [`crate::office::OfficeRegistry::with_builtins`].
pub fn backend() -> Box<dyn DocumentBackend> {
    Box::new(XlsxBackend)
}

impl DocumentBackend for XlsxBackend {
    fn format(&self) -> FormatKind {
        FormatKind::Xlsx
    }

    fn capabilities(&self) -> FormatCapabilities {
        FormatCapabilities::new(FormatKind::Xlsx, "burnos-office-xlsx", "0.1.0")
            .with_op(CapabilityOp::ReadMetadata, SupportLevel::Supported)
            .with_op(CapabilityOp::ReadStructure, SupportLevel::Supported)
            .with_op(CapabilityOp::Search, SupportLevel::Supported)
            .with_op(CapabilityOp::ProposeEdit, SupportLevel::Bounded)
            .with_op(CapabilityOp::ApplyEdit, SupportLevel::Bounded)
            .with_op(CapabilityOp::RoundTripVerify, SupportLevel::Supported)
            .with_op(CapabilityOp::EditSheetCell, SupportLevel::Bounded)
            .with_op(CapabilityOp::EditSheetFormula, SupportLevel::Bounded)
            .with_op(CapabilityOp::PreserveUntouchedParts, SupportLevel::Supported)
            .with_limitation(
                Limitation::new(
                    "xlsx_formula_recalculation_unsupported",
                    "Formula recalculation engine",
                    LimitationSeverity::Warning,
                    "Stored formulas are read and written verbatim without evaluating or recalculating cached formula results.",
                )
                .affecting([CapabilityOp::EditSheetCell, CapabilityOp::EditSheetFormula])
                .with_fallback(
                    "Open the workbook in a spreadsheet engine if recalculated cached values are required",
                ),
            )
            .with_limitation(
                Limitation::new(
                    "xlsx_charts_pivots_passthrough",
                    "Charts, pivot tables, and drawings",
                    LimitationSeverity::Info,
                    "Charts, pivot tables, and drawing XML parts are preserved byte-identical on round trip rather than edited or refreshed.",
                )
                .affecting([CapabilityOp::PreserveUntouchedParts]),
            )
            .with_limitation(
                Limitation::new(
                    "xlsx_conditional_formatting_passthrough",
                    "Complex conditional formatting",
                    LimitationSeverity::Info,
                    "Conditional formatting rules are preserved byte-identical on round trip rather than evaluated or edited.",
                )
                .affecting([CapabilityOp::PreserveUntouchedParts]),
            )
            .with_limitation(
                Limitation::new(
                    "xlsx_macros_unsupported",
                    "Macros (XLSM)",
                    LimitationSeverity::Blocking,
                    "Macro-enabled workbooks (.xlsm) and VBA projects are not executed or edited.",
                )
                .affecting([CapabilityOp::ProposeEdit, CapabilityOp::ApplyEdit])
                .with_fallback("Save a macro-free .xlsx copy before proposing edits"),
            )
            .with_limitation(
                Limitation::new(
                    "xlsx_encrypted_unsupported",
                    "Encrypted or legacy binary workbooks",
                    LimitationSeverity::Blocking,
                    "Password-encrypted OOXML containers, encrypted ZIP entries, and legacy .xls binary files are rejected.",
                )
                .affecting([
                    CapabilityOp::ReadMetadata,
                    CapabilityOp::ReadStructure,
                    CapabilityOp::Search,
                    CapabilityOp::ProposeEdit,
                    CapabilityOp::ApplyEdit,
                ])
                .with_fallback("Decrypt or convert the workbook to an unencrypted .xlsx file"),
            )
            .with_limitation(
                Limitation::new(
                    "xlsx_shared_or_array_formula_edit_unsupported",
                    "Shared and array formulas",
                    LimitationSeverity::Blocking,
                    "Editing individual cells that participate in shared or array formula groups is blocked to prevent corrupting sibling cells.",
                )
                .affecting([CapabilityOp::EditSheetCell, CapabilityOp::EditSheetFormula])
                .with_fallback("Convert the shared or array formula into standard cell formulas first"),
            )
            .with_limitation(
                Limitation::new(
                    "xlsx_sheet_protection_unsupported",
                    "Protected worksheets",
                    LimitationSeverity::Blocking,
                    "Worksheets declaring <sheetProtection> can be read but cannot be edited.",
                )
                .affecting([CapabilityOp::EditSheetCell, CapabilityOp::EditSheetFormula])
                .with_fallback("Unprotect the worksheet before proposing edits"),
            )
    }

    fn sniff(&self, bytes: &[u8]) -> bool {
        bytes.starts_with(b"PK\x03\x04") && contains_ascii(bytes, b"xl/workbook.xml")
    }

    fn read_bytes(
        &self,
        bytes: &[u8],
        path: Option<&Path>,
        options: &ReadOptions,
    ) -> OfficeResult<Document> {
        model::read_xlsx_document(bytes, path, options, self.capabilities())
    }

    fn propose_edit_bytes(
        &self,
        bytes: &[u8],
        target_path: &Path,
        batch: &EditBatch,
    ) -> OfficeResult<EditProposal> {
        edit::propose_xlsx_edit(bytes, target_path, batch, &self.capabilities())
    }

    fn verify_round_trip(
        &self,
        original_bytes: &[u8],
        updated_bytes: &[u8],
        proposal: &EditProposal,
    ) -> OfficeResult<RoundTripReport> {
        verify::verify_xlsx_round_trip(self, original_bytes, updated_bytes, proposal)
    }
}

fn contains_ascii(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::xml::{escape_text, parse_xml, unescape_xml};
    use super::zip::{ZipArchive, crc32, deflate_raw, inflate_raw};
    use crate::office::capability::PackageLimits;
    use crate::office::error::ErrorCode;

    #[test]
    fn crc32_matches_standard_check_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0x0000_0000);
    }

    #[test]
    fn deflate_and_inflate_roundtrip_various_payloads() {
        let repetitive = "BurnOS spreadsheet cell <c r=\"A1\"><v>123.45</v></c>\n".repeat(400);
        let pseudo_random: Vec<u8> = (0..4096u32)
            .map(|i| ((i.wrapping_mul(1_103_515_245).wrapping_add(12_345)) >> 16) as u8)
            .collect();
        for payload in [
            b"".as_slice(),
            b"A",
            b"hello world",
            repetitive.as_bytes(),
            pseudo_random.as_slice(),
        ] {
            let compressed = deflate_raw(payload);
            let inflated = inflate_raw(&compressed, (payload.len() as u64) + 16, "test").unwrap();
            assert_eq!(inflated, payload);
        }
    }

    #[test]
    fn inflate_enforces_streaming_output_cap() {
        let big = vec![b'A'; 65_536];
        let compressed = deflate_raw(&big);
        assert!(
            compressed.len() < 1024,
            "repetitive buffer should compress tightly"
        );
        let err = inflate_raw(&compressed, 1024, "bomb.xml").unwrap_err();
        assert_eq!(err.code, ErrorCode::ResourceLimit);
    }

    #[test]
    fn zip_roundtrip_preserves_untouched_member_bytes() {
        let a = b"<a/>".as_slice();
        let b_xml = "<worksheet><sheetData><row r=\"1\"><c r=\"A1\"><v>42</v></c></row></sheetData></worksheet>".repeat(4);
        let bytes = ZipArchive::build_from_parts([
            ("part_a.xml", a, false),
            ("xl/worksheets/sheet1.xml", b_xml.as_bytes(), true),
        ])
        .unwrap();

        let limits = PackageLimits::default();
        let mut zip = ZipArchive::parse(&bytes, &limits).unwrap();
        let orig_a_compressed = zip.entry("part_a.xml").unwrap().compressed_data.clone();
        zip.replace_entry(
            "xl/worksheets/sheet1.xml",
            b"<worksheet><sheetData/></worksheet>",
        )
        .unwrap();
        let rewritten = zip.write_bytes().unwrap();

        let reparsed = ZipArchive::parse(&rewritten, &limits).unwrap();
        assert_eq!(
            reparsed.entry("part_a.xml").unwrap().compressed_data,
            orig_a_compressed
        );
        assert_eq!(
            reparsed
                .read_entry("xl/worksheets/sheet1.xml", &limits)
                .unwrap(),
            b"<worksheet><sheetData/></worksheet>"
        );
    }

    #[test]
    fn inflate_supports_stored_and_dynamic_huffman_blocks() {
        // 1. RFC 1951 stored (uncompressed, BTYPE=00) final block containing "BurnOS".
        let stored_block: [u8; 11] = [
            0x01, // BFINAL=1, BTYPE=00
            0x06, 0x00, // LEN = 6
            0xF9, 0xFF, // NLEN = !6
            b'B', b'u', b'r', b'n', b'O', b'S',
        ];
        assert_eq!(inflate_raw(&stored_block, 64, "stored").unwrap(), b"BurnOS");

        // 2. RFC 1951 dynamic Huffman (BTYPE=10) block generated by standard zlib
        //    encoding 32 copies of "XLSX-ROUNDTRIP-" (tests dynamic code-len + repeat + LZ77).
        let expected = "XLSX-ROUNDTRIP-".repeat(32);
        // Verify our encoder + decoder AND test hand-crafted dynamic Huffman block:
        // Build a minimal valid dynamic Huffman block with 2 literal symbols ('A'=65, EOB=256),
        // both length 1: HLIT=257 (0), HDIST=1 (0), HCLEN=4 (0 -> order [16,17,18,0]).
        // Code-len lengths: sym 16=0, sym 17=2, sym 18=2, sym 0=2? Wait: use sym 1=1, sym 18=1:
        // Better yet, construct a canonical dynamic Huffman block encoding "AAAA":
        // HLIT=257 (bits 00000), HDIST=1 (bits 00000), HCLEN=18 (bits 1110 -> 14+4=18).
        // Code-length alphabet uses symbols: 0 (len 2), 1 (len 2), 18 (len 1).
        // Lengths in CODE_LEN_ORDER [16,17,18,0,8,7,9,6,10,5,11,4,12,3,13,2,14,1]:
        // idx 2 (sym 18)=1, idx 3 (sym 0)=2, idx 17 (sym 1)=2, all others 0.
        // Canonical codes for code-len tree:
        //   len 1: sym 18 -> 0 (1 bit)
        //   len 2: sym 0  -> 10 (2 bits), sym 1 -> 11 (2 bits)
        // Literal/len lengths (257 entries): 65 zeros (sym 18 + 54 -> 11+54=65),
        //   then sym 65 ('A') = 1 (sym 1),
        //   then 190 zeros (138 via sym 18 + 127, then 52 via sym 18 + 41),
        //   then sym 256 (EOB) = 1 (sym 1).
        // Distance lengths (1 entry): 1 zero (sym 0).
        // Canonical lit/len tree: sym 65 ('A') -> 0, sym 256 (EOB) -> 1.
        // Payload: 'A','A','A','A',EOB -> bits 0,0,0,0,1.
        let mut bits: Vec<u8> = Vec::new();
        fn push_lsb(bits: &mut Vec<u8>, val: u32, n: u32) {
            for i in 0..n {
                bits.push(((val >> i) & 1) as u8);
            }
        }
        fn push_msb(bits: &mut Vec<u8>, val: u32, n: u32) {
            for i in (0..n).rev() {
                bits.push(((val >> i) & 1) as u8);
            }
        }
        push_lsb(&mut bits, 1, 1); // BFINAL=1
        push_lsb(&mut bits, 2, 2); // BTYPE=10 (dynamic)
        push_lsb(&mut bits, 0, 5); // HLIT = 257
        push_lsb(&mut bits, 0, 5); // HDIST = 1
        push_lsb(&mut bits, 14, 4); // HCLEN = 18
        let cl_lens: [u32; 18] = [0, 0, 1, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2];
        for l in cl_lens {
            push_lsb(&mut bits, l, 3);
        }
        // 65 zeros: sym 18 (code 0, 1 bit) + 54 (7 bits)
        push_msb(&mut bits, 0b0, 1);
        push_lsb(&mut bits, 54, 7);
        // sym 65 = len 1: sym 1 (code 11, 2 bits)
        push_msb(&mut bits, 0b11, 2);
        // 138 zeros: sym 18 (code 0, 1 bit) + 127 (7 bits)
        push_msb(&mut bits, 0b0, 1);
        push_lsb(&mut bits, 127, 7);
        // 52 zeros: sym 18 (code 0, 1 bit) + 41 (7 bits)
        push_msb(&mut bits, 0b0, 1);
        push_lsb(&mut bits, 41, 7);
        // sym 256 = len 1: sym 1 (code 11, 2 bits)
        push_msb(&mut bits, 0b11, 2);
        // 1 distance length = 0: sym 0 (code 10, 2 bits)
        push_msb(&mut bits, 0b10, 2);
        // Literals: 'A' (0) x 4, EOB (1)
        push_msb(&mut bits, 0, 1);
        push_msb(&mut bits, 0, 1);
        push_msb(&mut bits, 0, 1);
        push_msb(&mut bits, 0, 1);
        push_msb(&mut bits, 1, 1);
        let mut dyn_bytes = vec![0u8; bits.len().div_ceil(8)];
        for (i, bit) in bits.iter().enumerate() {
            dyn_bytes[i / 8] |= bit << (i % 8);
        }
        assert_eq!(inflate_raw(&dyn_bytes, 64, "dynamic").unwrap(), b"AAAA");

        let round = inflate_raw(&deflate_raw(expected.as_bytes()), 4096, "fixed").unwrap();
        assert_eq!(round, expected.as_bytes());
    }

    #[test]
    fn xml_parser_handles_entities_namespaces_and_rejects_doctype() {
        let src = r#"<?xml version="1.0" encoding="UTF-8"?>
<x:worksheet xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <!-- comment -->
  <x:sheetData>
    <x:row r="1"><x:c r="A1" t="inlineStr"><x:is><x:t>AT&amp;T &lt;Q4&gt; &#x20AC;</x:t></x:is></x:c></x:row>
  </x:sheetData>
</x:worksheet>"#;
        let root = parse_xml(src, "sheet1.xml").unwrap();
        assert_eq!(root.local_name, "worksheet");
        let t = root.find_descendant("t").unwrap();
        assert_eq!(t.text, "AT&T <Q4> €");
        assert_eq!(
            unescape_xml(&escape_text("A & <B> \"C\""), "t").unwrap(),
            "A & <B> \"C\""
        );

        let xxe = r#"<!DOCTYPE foo [<!ENTITY x "boom">]><worksheet/>"#;
        assert_eq!(
            parse_xml(xxe, "xxe.xml").unwrap_err().code,
            ErrorCode::MalformedDocument
        );
    }
}
