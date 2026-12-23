//! Bounded OOXML Word document (`.docx`) backend using pure-Rust ZIP, DEFLATE, and XML.
//!
//! Preserves all untouched OOXML archive parts (styles, themes, settings, numbering,
//! headers/footers, media, relationships) byte-for-byte on round trip and surfaces
//! explicit structured limitations for tracked changes, macros/OLE, DrawingML, and encryption.

mod deflate;
mod document;
mod xml;
mod zip;

use self::document::{
    lim_content_controls, lim_drawingml_passthrough, lim_encrypted,
    lim_headers_footers_passthrough, lim_inline_structure, lim_macros_ole, lim_tracked_changes,
    propose_docx_edit, read_docx, verify_docx_round_trip,
};
use crate::office::backend::{
    DocumentBackend, default_verify_round_trip, validate_batch_capabilities,
};
use crate::office::capability::{CapabilityOp, FormatCapabilities, FormatKind, SupportLevel};
use crate::office::edit::{EditBatch, EditProposal, RoundTripReport};
use crate::office::error::OfficeResult;
use crate::office::model::{Document, ReadOptions};
use std::path::Path;

/// Local bounded OOXML Word document (`.docx`) backend.
#[derive(Clone, Copy, Debug, Default)]
pub struct DocxBackend;

/// Factory wired into [`crate::office::OfficeRegistry::with_builtins`].
pub fn backend() -> Box<dyn DocumentBackend> {
    Box::new(DocxBackend)
}

impl DocumentBackend for DocxBackend {
    fn format(&self) -> FormatKind {
        FormatKind::Docx
    }

    fn capabilities(&self) -> FormatCapabilities {
        FormatCapabilities::new(FormatKind::Docx, "burnos-office-docx", "0.2.0")
            .with_op(CapabilityOp::ReadMetadata, SupportLevel::Supported)
            .with_op(CapabilityOp::ReadStructure, SupportLevel::Bounded)
            .with_op(CapabilityOp::Search, SupportLevel::Supported)
            .with_op(CapabilityOp::ProposeEdit, SupportLevel::Bounded)
            .with_op(CapabilityOp::ApplyEdit, SupportLevel::Bounded)
            .with_op(CapabilityOp::RoundTripVerify, SupportLevel::Supported)
            .with_op(CapabilityOp::EditParagraph, SupportLevel::Bounded)
            .with_op(CapabilityOp::InsertBlock, SupportLevel::Bounded)
            .with_op(CapabilityOp::DeleteBlock, SupportLevel::Bounded)
            .with_op(CapabilityOp::EditTableCell, SupportLevel::Bounded)
            .with_op(CapabilityOp::EditMetadata, SupportLevel::Bounded)
            .with_op(
                CapabilityOp::PreserveUntouchedParts,
                SupportLevel::Supported,
            )
            .with_limitation(lim_tracked_changes())
            .with_limitation(lim_macros_ole())
            .with_limitation(lim_drawingml_passthrough())
            .with_limitation(lim_encrypted())
            .with_limitation(lim_headers_footers_passthrough())
            .with_limitation(lim_content_controls())
            .with_limitation(lim_inline_structure())
    }

    fn sniff(&self, bytes: &[u8]) -> bool {
        bytes.starts_with(b"PK\x03\x04") && contains_ascii(bytes, b"word/document.xml")
    }

    fn read_bytes(
        &self,
        bytes: &[u8],
        path: Option<&Path>,
        options: &ReadOptions,
    ) -> OfficeResult<Document> {
        let caps = self.capabilities();
        read_docx(bytes, path, options, caps)
    }

    fn propose_edit_bytes(
        &self,
        bytes: &[u8],
        target_path: &Path,
        batch: &EditBatch,
    ) -> OfficeResult<EditProposal> {
        let caps = self.capabilities();
        validate_batch_capabilities(&caps, batch)?;
        propose_docx_edit(bytes, target_path, batch, &caps.limits)
    }

    fn verify_round_trip(
        &self,
        original_bytes: &[u8],
        updated_bytes: &[u8],
        proposal: &EditProposal,
    ) -> OfficeResult<RoundTripReport> {
        let mut report = default_verify_round_trip(self, original_bytes, updated_bytes, proposal)?;
        let limits = self.capabilities().limits;
        verify_docx_round_trip(
            original_bytes,
            updated_bytes,
            proposal,
            &limits,
            &mut report,
        )?;
        Ok(report)
    }
}

fn contains_ascii(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}
