//! Shared pure-Rust foundation for local office-document tooling.
//!
//! Provides:
//! - Common document representation (`model`): metadata, flow blocks/sections/tables,
//!   spreadsheet sheets/cells/formulas, presentation slides/shapes/notes, PDF pages,
//!   and stable addressable [`Anchor`]s.
//! - Uniform full-text and structured search (`search`) across all formats.
//! - Reviewable edit proposals (`edit`): pure-Rust unified diffs, spoken review
//!   summaries, OOXML part-change plans, optimistic-concurrency atomic apply,
//!   and pre-commit round-trip verification.
//! - Explicit capability and format-limitation reporting (`capability`, `error`) so
//!   unsupported operations fail predictably and visibly.
//! - Dynamic backend registration (`backend`, `registry`) plus clean per-format
//!   submodule boundaries (`markdown`, `docx`, `xlsx`, `pptx`, `pdf`) so parallel
//!   format workers never conflict on shared core files.
//! - Serializable BurnOS office tool schemas (`schema`).

#![forbid(unsafe_code)]

pub mod backend;
pub mod capability;
pub mod edit;
pub mod error;
pub mod model;
pub mod registry;
pub mod schema;
pub mod search;

// Pre-wired format backend boundaries (owned independently by downstream format tasks).
pub mod docx;
pub mod markdown;
pub mod pdf;
pub mod pptx;
pub mod xlsx;

pub use backend::{DocumentBackend, default_verify_round_trip, validate_batch_capabilities};
pub use capability::{
    CapabilityOp, Diagnostic, FormatCapabilities, FormatKind, Limitation, LimitationSeverity,
    PackageLimits, SupportLevel,
};
pub use edit::{
    ApplyOptions, ApplyReceipt, ChangePreview, DiffHunk, DiffLine, DiffLineKind, EditBatch,
    EditOperation, EditProposal, InsertPosition, PartAction, PartChange, RoundTripCheck,
    RoundTripReport, compute_diff_hunks, format_unified_diff,
};
pub use error::{ErrorCode, OfficeError, OfficeResult};
pub use model::{
    Anchor, Block, BlockKind, CellCoord, CellValue, Document, DocumentContent, DocumentMetadata,
    InlineRun, Page, ReadOptions, Section, Sheet, SheetCell, Slide, SlideShape, SlideShapeKind,
    Table, TableCell, TableRow, TextUnit, TextUnitKind, clip_preview,
};
pub use registry::{OfficeRegistry, PreparedEdit, WorkspaceSearchHit, WorkspaceSearchReport};
pub use schema::{
    OfficeToolRequest, OfficeToolResponse, OfficeToolSpec, execute_read_only_tool, tool_catalog,
};
pub use search::{
    MatchMode, SearchMatch, SearchQuery, SearchReport, SearchScope, extract_snippet,
    search_document,
};

#[cfg(test)]
mod tests;
