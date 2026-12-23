//! Explicit format capability, limitation, diagnostic, and package-limit types.
//!
//! Every format backend declares what operations it supports (`Supported`,
//! `Bounded`, `ReadOnly`, or `Unsupported`) and registers explicit `Limitation`
//! entries so unsupported features fail predictably and visibly rather than
//! silently corrupting files.

use crate::office::error::{OfficeError, OfficeResult};
use crate::office::model::Anchor;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{collections::BTreeMap, fmt, path::Path};

/// Supported office-document format families.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FormatKind {
    Markdown,
    Docx,
    Xlsx,
    Pptx,
    Pdf,
}

impl FormatKind {
    /// All five formats in canonical display order.
    pub const ALL: [Self; 5] = [
        Self::Markdown,
        Self::Docx,
        Self::Xlsx,
        Self::Pptx,
        Self::Pdf,
    ];

    /// Stable lowercase format identifier.
    pub const fn id(self) -> &'static str {
        match self {
            Self::Markdown => "markdown",
            Self::Docx => "docx",
            Self::Xlsx => "xlsx",
            Self::Pptx => "pptx",
            Self::Pdf => "pdf",
        }
    }

    /// Human-readable display label.
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Markdown => "Markdown",
            Self::Docx => "DOCX",
            Self::Xlsx => "XLSX",
            Self::Pptx => "PPTX",
            Self::Pdf => "PDF",
        }
    }

    /// Primary file extensions handled by this format (lowercase, without leading dot).
    pub const fn extensions(self) -> &'static [&'static str] {
        match self {
            Self::Markdown => &["md", "markdown"],
            Self::Docx => &["docx"],
            Self::Xlsx => &["xlsx"],
            Self::Pptx => &["pptx"],
            Self::Pdf => &["pdf"],
        }
    }

    /// Whether this format is a ZIP-packaged OOXML archive.
    pub const fn is_ooxml_zip(self) -> bool {
        matches!(self, Self::Docx | Self::Xlsx | Self::Pptx)
    }

    /// Map a file extension (with or without leading `.`) to a `FormatKind`.
    pub fn from_extension(ext: &str) -> Option<Self> {
        let normalized = ext.trim().trim_start_matches('.').to_ascii_lowercase();
        match normalized.as_str() {
            "md" | "markdown" => Some(Self::Markdown),
            "docx" => Some(Self::Docx),
            "xlsx" => Some(Self::Xlsx),
            "pptx" => Some(Self::Pptx),
            "pdf" => Some(Self::Pdf),
            _ => None,
        }
    }

    /// Detect format from a path's extension.
    pub fn from_path(path: &Path) -> Option<Self> {
        path.extension()
            .and_then(|s| s.to_str())
            .and_then(Self::from_extension)
    }
}

impl fmt::Display for FormatKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

/// Fine-grained capabilities a backend can declare.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityOp {
    ReadMetadata,
    ReadStructure,
    Search,
    ProposeEdit,
    ApplyEdit,
    RoundTripVerify,
    EditParagraph,
    InsertBlock,
    DeleteBlock,
    EditTableCell,
    EditSheetCell,
    EditSheetFormula,
    EditSlideText,
    EditSpeakerNotes,
    EditMetadata,
    AddPdfAnnotation,
    PreserveUntouchedParts,
}

impl CapabilityOp {
    /// Stable snake_case identifier.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReadMetadata => "read_metadata",
            Self::ReadStructure => "read_structure",
            Self::Search => "search",
            Self::ProposeEdit => "propose_edit",
            Self::ApplyEdit => "apply_edit",
            Self::RoundTripVerify => "round_trip_verify",
            Self::EditParagraph => "edit_paragraph",
            Self::InsertBlock => "insert_block",
            Self::DeleteBlock => "delete_block",
            Self::EditTableCell => "edit_table_cell",
            Self::EditSheetCell => "edit_sheet_cell",
            Self::EditSheetFormula => "edit_sheet_formula",
            Self::EditSlideText => "edit_slide_text",
            Self::EditSpeakerNotes => "edit_speaker_notes",
            Self::EditMetadata => "edit_metadata",
            Self::AddPdfAnnotation => "add_pdf_annotation",
            Self::PreserveUntouchedParts => "preserve_untouched_parts",
        }
    }
}

impl fmt::Display for CapabilityOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Level of support for a given operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SupportLevel {
    /// Supported across standard inputs within package resource bounds.
    Supported,
    /// Supported within explicit, documented format constraints.
    Bounded,
    /// Content can be inspected/searched, but mutation is intentionally refused.
    ReadOnly,
    /// Not supported by this backend.
    Unsupported,
}

impl SupportLevel {
    /// Whether the operation may execute (`Supported` or `Bounded`).
    pub const fn is_available(self) -> bool {
        matches!(self, Self::Supported | Self::Bounded)
    }
}

/// Severity of a format limitation or runtime diagnostic.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LimitationSeverity {
    /// Informational behavior note (e.g., formulas stored without recalculation).
    Info,
    /// Operation succeeded with an explicit caveat.
    Warning,
    /// Operation cannot safely proceed and is refused.
    Blocking,
}

/// Structured declaration of an explicit format limitation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limitation {
    /// Stable snake_case identifier (e.g., `formula_recalculation_unsupported`).
    pub code: String,
    /// Human-readable feature area (e.g., `Formula recalculation`).
    pub feature: String,
    pub severity: LimitationSeverity,
    /// Concise, user- and agent-readable explanation.
    pub summary: String,
    /// Operations impacted by this limitation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub affected_ops: Vec<CapabilityOp>,
    /// Suggested next step or workaround.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<String>,
}

impl Limitation {
    pub fn new(
        code: impl Into<String>,
        feature: impl Into<String>,
        severity: LimitationSeverity,
        summary: impl Into<String>,
    ) -> Self {
        Self {
            code: code.into(),
            feature: feature.into(),
            severity,
            summary: summary.into(),
            affected_ops: Vec::new(),
            fallback: None,
        }
    }

    pub fn affecting(mut self, ops: impl IntoIterator<Item = CapabilityOp>) -> Self {
        self.affected_ops.extend(ops);
        self
    }

    pub fn with_fallback(mut self, fallback: impl Into<String>) -> Self {
        self.fallback = Some(fallback.into());
        self
    }
}

/// Advisory or caveat attached to a concrete read, search, edit, or verification result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub code: String,
    pub severity: LimitationSeverity,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<Anchor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggestion: Option<String>,
}

impl Diagnostic {
    pub fn info(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            severity: LimitationSeverity::Info,
            message: message.into(),
            anchor: None,
            suggestion: None,
        }
    }

    pub fn warning(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            severity: LimitationSeverity::Warning,
            message: message.into(),
            anchor: None,
            suggestion: None,
        }
    }

    pub fn blocking(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            severity: LimitationSeverity::Blocking,
            message: message.into(),
            anchor: None,
            suggestion: None,
        }
    }

    pub fn with_anchor(mut self, anchor: Anchor) -> Self {
        self.anchor = Some(anchor);
        self
    }

    pub fn with_suggestion(mut self, suggestion: impl Into<String>) -> Self {
        self.suggestion = Some(suggestion.into());
        self
    }

    /// Construct a diagnostic directly from a declared `Limitation`.
    pub fn from_limitation(limitation: &Limitation) -> Self {
        Self {
            code: limitation.code.clone(),
            severity: limitation.severity,
            message: limitation.summary.clone(),
            anchor: None,
            suggestion: limitation.fallback.clone(),
        }
    }
}

/// Resource ceilings enforced before inflating archives or reading large documents.
///
/// Modeled on HermesOffice's `packages/cli/src/limits.ts` package safety guards.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageLimits {
    /// Maximum raw on-disk file size accepted by the registry/backend.
    pub max_file_bytes: u64,
    /// Maximum number of entries in an OOXML ZIP archive.
    pub max_zip_entries: usize,
    /// Maximum uncompressed size of any single archive part.
    pub max_part_bytes: u64,
    /// Maximum combined uncompressed size across all archive parts.
    pub max_total_uncompressed_bytes: u64,
    /// Maximum allowed uncompressed/compressed ratio once above `ratio_floor_bytes`.
    pub max_compression_ratio: u32,
    /// Minimum uncompressed size before applying `max_compression_ratio`.
    pub ratio_floor_bytes: u64,
}

impl Default for PackageLimits {
    fn default() -> Self {
        Self {
            max_file_bytes: 64 * 1024 * 1024,
            max_zip_entries: 4_096,
            max_part_bytes: 32 * 1024 * 1024,
            max_total_uncompressed_bytes: 128 * 1024 * 1024,
            max_compression_ratio: 200,
            ratio_floor_bytes: 1024 * 1024,
        }
    }
}

impl PackageLimits {
    /// Validate that a ZIP entry name cannot escape the archive root or inject NULs.
    pub fn validate_archive_entry_name(name: &str) -> OfficeResult<()> {
        // ZIP members are not relationship URIs: a directory suffix is OK,
        // but absolute paths, aliases, streams and parent components are not.
        let trimmed = name.strip_suffix('/').unwrap_or(name);
        if name.contains(['\\', ':'])
            || name.chars().any(char::is_control)
            || trimmed
                .split('/')
                .any(|component| matches!(component, "" | "." | ".."))
        {
            return Err(
                OfficeError::resource_limit(None, "Unsafe archive entry name")
                    .with_detail("entry", json!(name))
                    .with_suggestion("Repair or re-save the package before retrying"),
            );
        }
        Ok(())
    }

    /// Bound ZIP directory entries before materializing parts.
    pub fn check_entry_count(&self, format: FormatKind, count: usize) -> OfficeResult<()> {
        if count > self.max_zip_entries {
            return Err(OfficeError::resource_limit(
                Some(format),
                format!(
                    "{} archive declares {count} entries, exceeding the {} entry limit",
                    format.display_name(),
                    self.max_zip_entries
                ),
            )
            .with_detail("entries", json!(count))
            .with_detail("limit", json!(self.max_zip_entries))
            .with_suggestion("Reduce embedded parts or split the document"));
        }
        Ok(())
    }

    /// Check a single archive part's name, uncompressed size, and compression ratio.
    pub fn check_part(
        &self,
        format: FormatKind,
        name: &str,
        compressed: u64,
        uncompressed: u64,
    ) -> OfficeResult<()> {
        Self::validate_archive_entry_name(name).map_err(|e| e.with_format(format))?;
        if uncompressed > self.max_part_bytes {
            return Err(OfficeError::resource_limit(
                Some(format),
                format!(
                    "Archive part '{name}' expands to {uncompressed} bytes, exceeding limit {}",
                    self.max_part_bytes
                ),
            )
            .with_detail("entry", json!(name))
            .with_detail("bytes", json!(uncompressed))
            .with_detail("limit", json!(self.max_part_bytes))
            .with_suggestion("Remove or shrink the oversized part"));
        }
        if uncompressed > self.ratio_floor_bytes {
            let denom = compressed.max(1);
            let ratio = uncompressed.div_ceil(denom);
            if ratio > u64::from(self.max_compression_ratio) {
                return Err(OfficeError::resource_limit(
                    Some(format),
                    format!(
                        "Archive part '{name}' inflates {compressed} -> {uncompressed} bytes ({ratio}:1), exceeding the {}:1 limit",
                        self.max_compression_ratio
                    ),
                )
                .with_detail("entry", json!(name))
                .with_detail("compressed", json!(compressed))
                .with_detail("bytes", json!(uncompressed))
                .with_detail("limit", json!(self.max_compression_ratio))
                .with_suggestion("Possible decompression bomb; verify the file before retrying"));
            }
        }
        Ok(())
    }

    /// Check cumulative uncompressed bytes and overall compression ratio across an archive.
    pub fn check_total(
        &self,
        format: FormatKind,
        total_compressed: u64,
        total_uncompressed: u64,
    ) -> OfficeResult<()> {
        if total_uncompressed > self.max_total_uncompressed_bytes {
            return Err(OfficeError::resource_limit(
                Some(format),
                format!(
                    "Archive uncompressed total {total_uncompressed} bytes exceeds limit {}",
                    self.max_total_uncompressed_bytes
                ),
            )
            .with_detail("bytes", json!(total_uncompressed))
            .with_detail("limit", json!(self.max_total_uncompressed_bytes))
            .with_suggestion("Split the document or remove large embedded media"));
        }
        if total_uncompressed > self.ratio_floor_bytes {
            let denom = total_compressed.max(1);
            let ratio = total_uncompressed.div_ceil(denom);
            if ratio > u64::from(self.max_compression_ratio) {
                return Err(OfficeError::resource_limit(
                    Some(format),
                    format!(
                        "Archive total inflates {total_compressed} -> {total_uncompressed} bytes ({ratio}:1), exceeding the {}:1 limit",
                        self.max_compression_ratio
                    ),
                )
                .with_detail("compressed", json!(total_compressed))
                .with_detail("bytes", json!(total_uncompressed))
                .with_detail("limit", json!(self.max_compression_ratio))
                .with_suggestion("Possible decompression bomb; verify the file before retrying"));
            }
        }
        Ok(())
    }
}

/// Complete capability and limitation profile advertised by a `DocumentBackend`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormatCapabilities {
    pub format: FormatKind,
    pub backend_name: String,
    pub backend_version: String,
    /// `false` for unimplemented skeleton stubs, `true` for active format backends.
    pub implemented: bool,
    /// `true` when the backend intentionally refuses all mutations.
    pub read_only: bool,
    pub operations: BTreeMap<CapabilityOp, SupportLevel>,
    pub limitations: Vec<Limitation>,
    pub limits: PackageLimits,
}

impl FormatCapabilities {
    /// Start building capabilities for `format`.
    pub fn new(
        format: FormatKind,
        backend_name: impl Into<String>,
        backend_version: impl Into<String>,
    ) -> Self {
        Self {
            format,
            backend_name: backend_name.into(),
            backend_version: backend_version.into(),
            implemented: true,
            read_only: false,
            operations: BTreeMap::new(),
            limitations: Vec::new(),
            limits: PackageLimits::default(),
        }
    }

    /// Build a stub capability descriptor for an unimplemented format placeholder.
    pub fn unimplemented_stub(
        format: FormatKind,
        backend_name: impl Into<String>,
        baseline_limitations: Vec<Limitation>,
    ) -> Self {
        let mut caps = Self::new(format, backend_name, "0.1.0-stub");
        caps.implemented = false;
        caps.read_only = true;
        for op in [
            CapabilityOp::ReadMetadata,
            CapabilityOp::ReadStructure,
            CapabilityOp::Search,
            CapabilityOp::ProposeEdit,
            CapabilityOp::ApplyEdit,
            CapabilityOp::RoundTripVerify,
        ] {
            caps.operations.insert(op, SupportLevel::Unsupported);
        }
        caps.limitations.push(
            Limitation::new(
                "backend_not_implemented",
                format!("{} backend", format.display_name()),
                LimitationSeverity::Blocking,
                format!(
                    "The {} backend module is scaffolded in core and awaits its format implementation.",
                    format.display_name()
                ),
            )
            .affecting([
                CapabilityOp::ReadMetadata,
                CapabilityOp::ReadStructure,
                CapabilityOp::Search,
                CapabilityOp::ProposeEdit,
                CapabilityOp::ApplyEdit,
                CapabilityOp::RoundTripVerify,
            ])
            .with_fallback("Register or implement the format backend in src/office/<format>.rs"),
        );
        caps.limitations.extend(baseline_limitations);
        caps
    }

    pub fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    pub fn with_op(mut self, op: CapabilityOp, level: SupportLevel) -> Self {
        self.operations.insert(op, level);
        self
    }

    pub fn with_limitation(mut self, limitation: Limitation) -> Self {
        self.limitations.push(limitation);
        self
    }

    pub fn with_limits(mut self, limits: PackageLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Look up the declared support level for `op` (defaults to `Unsupported`).
    pub fn support(&self, op: CapabilityOp) -> SupportLevel {
        if !self.implemented {
            return SupportLevel::Unsupported;
        }
        if self.read_only
            && !matches!(
                op,
                CapabilityOp::ReadMetadata
                    | CapabilityOp::ReadStructure
                    | CapabilityOp::Search
                    | CapabilityOp::RoundTripVerify
                    | CapabilityOp::PreserveUntouchedParts
            )
        {
            return SupportLevel::ReadOnly;
        }
        self.operations
            .get(&op)
            .copied()
            .unwrap_or(SupportLevel::Unsupported)
    }

    /// Returns `true` if `op` is `Supported` or `Bounded`.
    pub fn supports(&self, op: CapabilityOp) -> bool {
        self.support(op).is_available()
    }

    /// Find the first declared limitation matching `code`.
    pub fn limitation_by_code(&self, code: &str) -> Option<&Limitation> {
        self.limitations.iter().find(|l| l.code == code)
    }

    /// Return all limitations referencing `op`.
    pub fn limitations_for(&self, op: CapabilityOp) -> Vec<&Limitation> {
        self.limitations
            .iter()
            .filter(|l| l.affected_ops.contains(&op))
            .collect()
    }

    /// Enforce that `op` is supported; otherwise return a structured `OfficeError`
    /// carrying the most relevant declared `Limitation`.
    pub fn require(&self, op: CapabilityOp) -> OfficeResult<SupportLevel> {
        let level = self.support(op);
        if level.is_available() {
            return Ok(level);
        }
        let matching = self
            .limitations
            .iter()
            .find(|l| l.affected_ops.contains(&op) && l.severity == LimitationSeverity::Blocking)
            .or_else(|| {
                self.limitations
                    .iter()
                    .find(|l| l.affected_ops.contains(&op))
            })
            .cloned();
        Err(OfficeError::unsupported_operation(
            self.format,
            op,
            matching,
        ))
    }
}
