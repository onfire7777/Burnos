//! Serializable tool request/response surface aligned with BurnOS `brain::Tool`
//! conventions and the local preview-first workflow from HermesOffice.
//!
//! Enforces the BurnOS security rule (`docs/v2/PLAN.md`): read-only inspection,
//! search, and edit *proposals* may execute directly, while committing an edit
//! to disk (`office_apply_edit`) is refused on the autonomous read-only path
//! until confirmed by the desktop owner.

use crate::office::capability::{Diagnostic, FormatKind};
use crate::office::edit::{ApplyOptions, EditBatch};
use crate::office::error::OfficeError;
use crate::office::model::ReadOptions;
use crate::office::registry::OfficeRegistry;
use crate::office::search::SearchQuery;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// Typed tool requests matching BurnOS's `#[serde(tag = "tool", deny_unknown_fields)]` style.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "tool", rename_all = "snake_case", deny_unknown_fields)]
pub enum OfficeToolRequest {
    OfficeCapabilities {
        #[serde(default)]
        format: Option<FormatKind>,
    },
    OfficeRead {
        path: String,
        #[serde(default)]
        options: ReadOptions,
    },
    OfficeSearch {
        path: String,
        query: SearchQuery,
    },
    OfficeProposeEdit {
        path: String,
        batch: EditBatch,
    },
    OfficeApplyEdit {
        proposal_id: String,
        #[serde(default)]
        options: ApplyOptions,
    },
}

impl OfficeToolRequest {
    /// Stable tool verb name.
    pub const fn command_name(&self) -> &'static str {
        match self {
            Self::OfficeCapabilities { .. } => "office_capabilities",
            Self::OfficeRead { .. } => "office_read",
            Self::OfficeSearch { .. } => "office_search",
            Self::OfficeProposeEdit { .. } => "office_propose_edit",
            Self::OfficeApplyEdit { .. } => "office_apply_edit",
        }
    }

    /// True if this request never mutates files on disk.
    pub const fn is_read_only(&self) -> bool {
        !matches!(self, Self::OfficeApplyEdit { .. })
    }
}

/// BurnOS JSON response envelope for office tool calls.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum OfficeToolResponse {
    Ok {
        command: String,
        summary: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_path: Option<PathBuf>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        diagnostics: Vec<Diagnostic>,
        detail: Value,
    },
    Error {
        command: String,
        error: OfficeError,
    },
}

/// Static tool descriptor for agent/voice help surfaces (`"What can I say?"`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfficeToolSpec {
    pub name: &'static str,
    pub read_only: bool,
    pub requires_review: bool,
    pub summary: &'static str,
}

/// Catalog of BurnOS office tools.
pub fn tool_catalog() -> Vec<OfficeToolSpec> {
    vec![
        OfficeToolSpec {
            name: "office_capabilities",
            read_only: true,
            requires_review: false,
            summary: "Inspect supported operations, resource limits, and explicit format limitations.",
        },
        OfficeToolSpec {
            name: "office_read",
            read_only: true,
            requires_review: false,
            summary: "Read metadata and structured blocks, sheets, slides, or pages from a local document.",
        },
        OfficeToolSpec {
            name: "office_search",
            read_only: true,
            requires_review: false,
            summary: "Run full-text or structured search with addressable anchors and excerpts.",
        },
        OfficeToolSpec {
            name: "office_propose_edit",
            read_only: true,
            requires_review: false,
            summary: "Generate a reviewable unified diff and staged edit proposal without writing to disk.",
        },
        OfficeToolSpec {
            name: "office_apply_edit",
            read_only: false,
            requires_review: true,
            summary: "Atomically apply a user-confirmed edit proposal with stale-file and round-trip checks.",
        },
    ]
}

/// Execute read-only office tool requests (`capabilities`, `read`, `search`, `propose_edit`).
///
/// Explicitly refuses `OfficeApplyEdit` with `ErrorCode::ReviewRequired` because
/// commits must go through the desktop owner's reviewed approval path (`OfficeRegistry::apply_edit`).
pub fn execute_read_only_tool(
    registry: &OfficeRegistry,
    workspace_root: &Path,
    request: &OfficeToolRequest,
) -> OfficeToolResponse {
    let command = request.command_name().to_owned();
    match request {
        OfficeToolRequest::OfficeCapabilities { format } => match format {
            Some(fmt) => match registry.capabilities(*fmt) {
                Ok(caps) => OfficeToolResponse::Ok {
                    command,
                    summary: format!(
                        "{}: implemented={}, read_only={}, {} documented limitation(s)",
                        caps.format.display_name(),
                        caps.implemented,
                        caps.read_only,
                        caps.limitations.len()
                    ),
                    output_path: None,
                    diagnostics: Vec::new(),
                    detail: json!(caps),
                },
                Err(error) => OfficeToolResponse::Error { command, error },
            },
            None => {
                let all = registry.all_capabilities();
                OfficeToolResponse::Ok {
                    command,
                    summary: format!("{} registered office format backend(s)", all.len()),
                    output_path: None,
                    diagnostics: Vec::new(),
                    detail: json!({ "formats": all }),
                }
            }
        },
        OfficeToolRequest::OfficeRead { path, options } => {
            match registry.read_file(workspace_root, Path::new(path), options) {
                Ok(doc) => {
                    let diagnostics = doc.diagnostics.clone();
                    let summary = format!(
                        "Read {} ({}, {} bytes)",
                        path,
                        doc.format.display_name(),
                        doc.metadata.file_size_bytes
                    );
                    OfficeToolResponse::Ok {
                        command,
                        summary,
                        output_path: None,
                        diagnostics,
                        detail: json!(doc),
                    }
                }
                Err(error) => OfficeToolResponse::Error { command, error },
            }
        }
        OfficeToolRequest::OfficeSearch { path, query } => {
            match registry.search_file(workspace_root, Path::new(path), query) {
                Ok(report) => {
                    let diagnostics = report.diagnostics.clone();
                    let summary = format!(
                        "{} match(es) for '{}' in {path}{}",
                        report.total_matches,
                        report.query,
                        if report.truncated { " (truncated)" } else { "" }
                    );
                    OfficeToolResponse::Ok {
                        command,
                        summary,
                        output_path: None,
                        diagnostics,
                        detail: json!(report),
                    }
                }
                Err(error) => OfficeToolResponse::Error { command, error },
            }
        }
        OfficeToolRequest::OfficeProposeEdit { path, batch } => {
            match registry.propose_edit(workspace_root, Path::new(path), batch) {
                Ok(proposal) => {
                    let diagnostics = proposal.diagnostics.clone();
                    let summary = proposal.spoken_summary.clone();
                    OfficeToolResponse::Ok {
                        command,
                        summary,
                        output_path: None,
                        diagnostics,
                        detail: json!(proposal),
                    }
                }
                Err(error) => OfficeToolResponse::Error { command, error },
            }
        }
        OfficeToolRequest::OfficeApplyEdit { proposal_id, .. } => OfficeToolResponse::Error {
            command,
            error: OfficeError::review_required(format!(
                "Proposal '{proposal_id}' cannot be committed on the read-only tool path; require explicit user approval and call OfficeRegistry::apply_edit."
            ))
            .with_detail("proposal_id", json!(proposal_id)),
        },
    }
}
