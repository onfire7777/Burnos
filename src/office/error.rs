//! Structured errors for local office-document tooling.
//!
//! Error codes and fields mirror BurnOS's explicit failure reporting and the
//! HermesOffice CLI error envelope (`code` / `message` / `suggestion` / `detail`)
//! so callers and voice/agent loops can branch deterministically without parsing prose.

use crate::office::capability::{CapabilityOp, FormatKind, Limitation};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, fmt, path::Path};

/// Stable machine-readable error classification.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    UnsupportedFormat,
    UnsupportedOperation,
    FormatLimitation,
    BackendNotRegistered,
    FileNotFound,
    OutsideWorkspace,
    ResourceLimit,
    MalformedDocument,
    TargetNotFound,
    OutOfRange,
    InvalidOperation,
    OutputExists,
    StaleDocument,
    VerificationFailed,
    ReviewRequired,
    IoError,
}

impl ErrorCode {
    /// Stable snake_case identifier for logs, JSON envelopes, and diagnostics.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UnsupportedFormat => "unsupported_format",
            Self::UnsupportedOperation => "unsupported_operation",
            Self::FormatLimitation => "format_limitation",
            Self::BackendNotRegistered => "backend_not_registered",
            Self::FileNotFound => "file_not_found",
            Self::OutsideWorkspace => "outside_workspace",
            Self::ResourceLimit => "resource_limit",
            Self::MalformedDocument => "malformed_document",
            Self::TargetNotFound => "target_not_found",
            Self::OutOfRange => "out_of_range",
            Self::InvalidOperation => "invalid_operation",
            Self::OutputExists => "output_exists",
            Self::StaleDocument => "stale_document",
            Self::VerificationFailed => "verification_failed",
            Self::ReviewRequired => "review_required",
            Self::IoError => "io_error",
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Structured error returned by all office-document traits and registry operations.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfficeError {
    pub code: ErrorCode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<FormatKind>,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggestion: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limitation: Option<Box<Limitation>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub detail: BTreeMap<String, Value>,
}

/// Convenience result alias for office-document operations.
pub type OfficeResult<T> = std::result::Result<T, OfficeError>;

impl OfficeError {
    /// Create a new structured error with the given code and message.
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            format: None,
            message: message.into(),
            suggestion: None,
            limitation: None,
            detail: BTreeMap::new(),
        }
    }

    /// Attach a format identifier to this error.
    pub fn with_format(mut self, format: FormatKind) -> Self {
        self.format = Some(format);
        self
    }

    /// Attach an actionable next-step suggestion.
    pub fn with_suggestion(mut self, suggestion: impl Into<String>) -> Self {
        self.suggestion = Some(suggestion.into());
        self
    }

    /// Attach an explicit structured limitation describing why an operation failed.
    pub fn with_limitation(mut self, limitation: Limitation) -> Self {
        if self.suggestion.is_none() {
            self.suggestion = limitation.fallback.clone();
        }
        self.limitation = Some(Box::new(limitation));
        self
    }

    /// Insert a structured detail field for programmatic recovery.
    pub fn with_detail(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.detail.insert(key.into(), value.into());
        self
    }

    /// Format cannot be identified or is not in the supported office set.
    pub fn unsupported_format(path: &Path) -> Self {
        Self::new(
            ErrorCode::UnsupportedFormat,
            format!(
                "Unsupported office document format for '{}'",
                path.display()
            ),
        )
        .with_detail("path", json!(path.display().to_string()))
        .with_suggestion("Use a .md, .markdown, .docx, .xlsx, .pptx, or .pdf document")
    }

    /// Requested operation is not supported by the target format backend.
    pub fn unsupported_operation(
        format: FormatKind,
        operation: CapabilityOp,
        limitation: Option<Limitation>,
    ) -> Self {
        let message = match &limitation {
            Some(lim) => format!(
                "{} does not support {}: {}",
                format.display_name(),
                operation.as_str(),
                lim.summary
            ),
            None => format!(
                "{} does not support {}",
                format.display_name(),
                operation.as_str()
            ),
        };
        let mut err = Self::new(ErrorCode::UnsupportedOperation, message)
            .with_format(format)
            .with_detail("operation", json!(operation.as_str()));
        if let Some(lim) = limitation {
            err = err.with_limitation(lim);
        }
        err
    }

    /// Operation encountered a documented format limitation (e.g. encrypted PDF, macros).
    pub fn format_limitation(format: FormatKind, limitation: Limitation) -> Self {
        let msg = format!("{}: {}", format.display_name(), limitation.summary);
        Self::new(ErrorCode::FormatLimitation, msg)
            .with_format(format)
            .with_detail("limitation_code", json!(limitation.code))
            .with_limitation(limitation)
    }

    /// No backend was registered in the registry for `format`.
    pub fn backend_not_registered(format: FormatKind) -> Self {
        Self::new(
            ErrorCode::BackendNotRegistered,
            format!("No backend registered for {}", format.display_name()),
        )
        .with_format(format)
        .with_suggestion("Register a DocumentBackend for this format in OfficeRegistry")
    }

    /// Target file does not exist.
    pub fn file_not_found(path: &Path) -> Self {
        Self::new(
            ErrorCode::FileNotFound,
            format!("Document not found: '{}'", path.display()),
        )
        .with_detail("path", json!(path.display().to_string()))
    }

    /// Path escapes the selected workspace, uses symlinks, or uses a hidden/disallowed name.
    pub fn outside_workspace(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::OutsideWorkspace, message)
            .with_suggestion("Use a regular file path inside the selected workspace")
    }

    /// Document or archive exceeds configured resource or compression-ratio limits.
    pub fn resource_limit(format: Option<FormatKind>, message: impl Into<String>) -> Self {
        let mut err = Self::new(ErrorCode::ResourceLimit, message);
        if let Some(fmt) = format {
            err = err.with_format(fmt);
        }
        err
    }

    /// Document bytes could not be parsed as valid content for `format`.
    pub fn malformed(format: FormatKind, message: impl Into<String>) -> Self {
        Self::new(ErrorCode::MalformedDocument, message).with_format(format)
    }

    /// Requested anchor, block, sheet, slide, shape, or cell was not found.
    pub fn target_not_found(format: FormatKind, message: impl Into<String>) -> Self {
        Self::new(ErrorCode::TargetNotFound, message)
            .with_format(format)
            .with_suggestion("Read the document first to inspect available anchors")
    }

    /// Numeric index is outside valid bounds `[min, max]`.
    pub fn out_of_range(
        format: FormatKind,
        message: impl Into<String>,
        min: usize,
        max: usize,
    ) -> Self {
        Self::new(ErrorCode::OutOfRange, message)
            .with_format(format)
            .with_detail("valid_range", json!([min, max]))
            .with_suggestion(format!("Use an index between {min} and {max}"))
    }

    /// Caller supplied an invalid edit batch, query, or argument.
    pub fn invalid_operation(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidOperation, message)
    }

    /// An output or snapshot would overwrite an existing file.
    pub fn output_exists(path: &Path) -> Self {
        Self::new(
            ErrorCode::OutputExists,
            format!("Output file already exists: '{}'", path.display()),
        )
        .with_detail("output_path", json!(path.display().to_string()))
        .with_suggestion(
            "Choose a new output path; existing snapshots and copies are never overwritten",
        )
    }

    /// File content changed on disk after the edit proposal was created.
    pub fn stale_document(path: &Path, expected_sha256: &str, actual_sha256: &str) -> Self {
        Self::new(
            ErrorCode::StaleDocument,
            format!(
                "Document '{}' changed on disk after the edit was proposed. The original was not replaced.",
                path.display()
            ),
        )
        .with_detail("path", json!(path.display().to_string()))
        .with_detail("expected_sha256", json!(expected_sha256))
        .with_detail("actual_sha256", json!(actual_sha256))
        .with_suggestion("Re-read the document and generate a fresh edit proposal")
    }

    /// Post-edit round-trip or read-back verification failed.
    pub fn verification_failed(format: FormatKind, message: impl Into<String>) -> Self {
        Self::new(ErrorCode::VerificationFailed, message)
            .with_format(format)
            .with_suggestion("Inspect verification checks before retrying the edit")
    }

    /// Write operation requires explicit user review before apply.
    pub fn review_required(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::ReviewRequired, message).with_suggestion(
            "Present the EditProposal diff to the user and apply only after confirmation",
        )
    }

    /// Filesystem I/O failure.
    pub fn io(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::IoError, message)
    }
}

impl fmt::Display for OfficeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.code, self.message)?;
        if let Some(suggestion) = &self.suggestion {
            write!(f, " (hint: {suggestion})")?;
        }
        Ok(())
    }
}

impl std::error::Error for OfficeError {}

impl From<std::io::Error> for OfficeError {
    fn from(err: std::io::Error) -> Self {
        if err.kind() == std::io::ErrorKind::NotFound {
            Self::new(ErrorCode::FileNotFound, err.to_string())
        } else {
            Self::new(ErrorCode::IoError, err.to_string())
        }
    }
}
