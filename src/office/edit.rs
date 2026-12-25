//! Reviewable edit proposals, pure-Rust unified diffs, atomic writes, and
//! round-trip verification types.
//!
//! Aligned with BurnOS's proposal-then-review invariant (`docs/v2/PLAN.md`) and
//! HermesOffice's byte-preserving round-trip model (`docs/v2/SOURCES.md`):
//! 1. A backend computes an [`EditProposal`] completely in memory with unified
//!    diffs, spoken summaries, OOXML part-change plans, and staged output bytes.
//! 2. The caller reviews the diff before anything touches disk.
//! 3. Applying validates `base_sha256` against the current file on disk,
//!    always verifies round-trip integrity BEFORE committing, writes
//!    atomically via temp-file + `sync_all` + rename, and verifies the written
//!    SHA-256 read-back.

use crate::hash_bytes;
use crate::office::capability::{CapabilityOp, Diagnostic, FormatKind};
use crate::office::error::{OfficeError, OfficeResult};
use crate::office::model::{Anchor, BlockKind, CellCoord, CellValue};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

/// Upper bound on DP matrix cells (`old_mid.len() * new_mid.len()`) for exact LCS
/// diffing before falling back to a single remove+add hunk.
const MAX_LCS_CELLS: usize = 250_000;

/// Relative insertion point for [`EditOperation::InsertBlock`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "where",
    content = "anchor",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum InsertPosition {
    Before(Anchor),
    After(Anchor),
    Start,
    End,
}

/// Typed, bounded edit operations shared across office formats.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum EditOperation {
    /// Replace text at an addressed anchor (paragraph, heading, table cell, slide shape, notes).
    ReplaceText {
        anchor: Anchor,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected: Option<String>,
        new_text: String,
    },
    /// Replace one exact unique substring inside an addressed anchor.
    ReplaceSubstring {
        anchor: Anchor,
        old_text: String,
        new_text: String,
    },
    /// Insert a new block into a flow document (Markdown or DOCX).
    InsertBlock {
        position: InsertPosition,
        kind: BlockKind,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        style: Option<String>,
    },
    /// Delete an addressed block from a flow document (Markdown or DOCX).
    DeleteBlock {
        anchor: Anchor,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected: Option<String>,
    },
    /// Update a worksheet cell value and/or stored formula (XLSX).
    SetCell {
        sheet: String,
        coord: CellCoord,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<CellValue>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        formula: Option<String>,
    },
    /// Update a bounded rectangular grid of cells starting at `start` (XLSX).
    SetCellRange {
        sheet: String,
        start: CellCoord,
        rows: Vec<Vec<CellValue>>,
    },
    /// Update speaker notes on a 0-based presentation slide (PPTX).
    SetSlideNotes { slide_index: usize, notes: String },
    /// Update a document metadata key (e.g., `title`, `author`, `subject`).
    SetMetadata { key: String, value: String },
    /// Append a bounded non-destructive text note/annotation on a 1-based PDF page.
    AddPageAnnotation {
        page_number: usize,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        author: Option<String>,
    },
}

impl EditOperation {
    /// Capability required to execute this edit operation.
    pub fn required_capability(&self) -> CapabilityOp {
        match self {
            Self::ReplaceText { anchor, .. } | Self::ReplaceSubstring { anchor, .. } => {
                match anchor {
                    Anchor::TableCell { .. } | Anchor::SlideTableCell { .. } => {
                        CapabilityOp::EditTableCell
                    }
                    Anchor::SheetCell { .. } | Anchor::SheetRange { .. } => {
                        CapabilityOp::EditSheetCell
                    }
                    Anchor::SlideShape { .. } | Anchor::Slide { .. } => CapabilityOp::EditSlideText,
                    Anchor::SlideNotes { .. } => CapabilityOp::EditSpeakerNotes,
                    Anchor::Metadata { .. } => CapabilityOp::EditMetadata,
                    _ => CapabilityOp::EditParagraph,
                }
            }
            Self::InsertBlock { .. } => CapabilityOp::InsertBlock,
            Self::DeleteBlock { .. } => CapabilityOp::DeleteBlock,
            Self::SetCell { formula, .. } => {
                if formula.is_some() {
                    CapabilityOp::EditSheetFormula
                } else {
                    CapabilityOp::EditSheetCell
                }
            }
            Self::SetCellRange { .. } => CapabilityOp::EditSheetCell,
            Self::SetSlideNotes { .. } => CapabilityOp::EditSpeakerNotes,
            Self::SetMetadata { .. } => CapabilityOp::EditMetadata,
            Self::AddPageAnnotation { .. } => CapabilityOp::AddPdfAnnotation,
        }
    }

    /// Primary anchor targeted by this operation.
    pub fn target_anchor(&self) -> Anchor {
        match self {
            Self::ReplaceText { anchor, .. }
            | Self::ReplaceSubstring { anchor, .. }
            | Self::DeleteBlock { anchor, .. } => anchor.clone(),
            Self::InsertBlock { position, .. } => match position {
                InsertPosition::Before(a) | InsertPosition::After(a) => a.clone(),
                InsertPosition::Start | InsertPosition::End => Anchor::Document,
            },
            Self::SetCell { sheet, coord, .. } => Anchor::SheetCell {
                sheet: sheet.clone(),
                coord: *coord,
            },
            Self::SetCellRange { sheet, start, rows } => {
                let row_span = rows.len().max(1) as u32 - 1;
                let col_span = rows.iter().map(Vec::len).max().unwrap_or(1).max(1) as u32 - 1;
                let end = CellCoord {
                    row: start.row.saturating_add(row_span),
                    col: start.col.saturating_add(col_span),
                };
                Anchor::SheetRange {
                    sheet: sheet.clone(),
                    start: *start,
                    end,
                }
            }
            Self::SetSlideNotes { slide_index, .. } => Anchor::SlideNotes {
                slide_index: *slide_index,
            },
            Self::SetMetadata { key, .. } => Anchor::Metadata { key: key.clone() },
            Self::AddPageAnnotation { page_number, .. } => Anchor::Page {
                page_number: *page_number,
            },
        }
    }
}

/// Ordered atomic batch of edit operations proposed together.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditBatch {
    pub operations: Vec<EditOperation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default)]
    pub dry_run: bool,
}

impl EditBatch {
    pub fn new(operations: Vec<EditOperation>) -> Self {
        Self {
            operations,
            reason: None,
            dry_run: false,
        }
    }

    pub fn single(op: EditOperation) -> Self {
        Self::new(vec![op])
    }

    pub fn with_reason(mut self, reason: impl Into<String>) -> Self {
        self.reason = Some(reason.into());
        self
    }

    pub fn dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }
}

/// Kind of line inside a unified diff hunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffLineKind {
    Context,
    Removed,
    Added,
}

/// One line inside a [`DiffHunk`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_line: Option<usize>,
    pub text: String,
    /// Preserve the EOF distinction even when the visible text is identical.
    pub no_newline: bool,
}

/// Standard unified diff hunk (`@@ -old_start,old_count +new_start,new_count @@`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffHunk {
    pub old_start: usize,
    pub old_count: usize,
    pub new_start: usize,
    pub new_count: usize,
    pub lines: Vec<DiffLine>,
}

/// Per-anchor human-reviewable before/after preview and unified diff.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangePreview {
    pub anchor: Anchor,
    pub location_label: String,
    pub summary: String,
    pub before: String,
    pub after: String,
    pub unified_diff: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hunks: Vec<DiffHunk>,
}

impl ChangePreview {
    /// Build a [`ChangePreview`] with standard 3-line unified diff hunks.
    pub fn from_text(
        anchor: Anchor,
        summary: impl Into<String>,
        before: impl Into<String>,
        after: impl Into<String>,
    ) -> Self {
        let location_label = anchor.canonical();
        let before = before.into();
        let after = after.into();
        let hunks = compute_diff_hunks(&before, &after, 3);
        let unified_diff = format_unified_diff_from_hunks(
            &format!("a/{location_label}"),
            &format!("b/{location_label}"),
            &hunks,
        );
        Self {
            anchor,
            location_label,
            summary: summary.into(),
            before,
            after,
            unified_diff,
            hunks,
        }
    }
}

/// Action taken on an individual ZIP archive entry during an OOXML round trip.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PartAction {
    Modified,
    Added,
    Removed,
    Preserved,
}

/// Archive-part accountability record (DOCX/XLSX/PPTX round-trip fidelity).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartChange {
    pub part_path: String,
    pub action: PartAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_sha256: Option<String>,
}

/// Reviewable edit proposal staged in memory before anything is written to disk.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditProposal {
    /// Deterministic proposal fingerprint derived from path, base hash, and proposed hash.
    pub id: String,
    pub format: FormatKind,
    pub target_path: PathBuf,
    pub base_sha256: String,
    pub proposed_sha256: String,
    pub base_size_bytes: u64,
    pub proposed_size_bytes: u64,
    pub operations_applied: usize,
    pub changes: Vec<ChangePreview>,
    /// Combined unified diff across all changes for review surfaces.
    pub unified_diff: String,
    /// Concise spoken summary suitable for BurnOS's voice approval prompt.
    pub spoken_summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub part_changes: Vec<PartChange>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<Diagnostic>,
    /// Staged output bytes held in memory until `apply_edit` runs. Omitted from JSON logs.
    #[serde(skip)]
    proposed_bytes: Option<Vec<u8>>,
}

impl EditProposal {
    /// Construct a complete [`EditProposal`] from original bytes, proposed bytes,
    /// and structured change previews.
    pub fn build(
        format: FormatKind,
        target_path: PathBuf,
        original_bytes: &[u8],
        proposed_bytes: Vec<u8>,
        operations_applied: usize,
        changes: Vec<ChangePreview>,
        part_changes: Vec<PartChange>,
    ) -> Self {
        let base_sha256 = hash_bytes(original_bytes);
        let proposed_sha256 = hash_bytes(&proposed_bytes);
        let id_seed = format!(
            "{}:{}:{}:{}",
            format.id(),
            target_path.to_string_lossy(),
            base_sha256,
            proposed_sha256
        );
        let id = hash_bytes(id_seed.as_bytes())[..16].to_owned();

        let unified_diff = changes
            .iter()
            .filter(|c| !c.unified_diff.is_empty())
            .map(|c| c.unified_diff.as_str())
            .collect::<Vec<_>>()
            .join("\n");

        let preserved_parts = part_changes
            .iter()
            .filter(|p| p.action == PartAction::Preserved)
            .count();
        let modified_parts = part_changes
            .iter()
            .filter(|p| {
                matches!(
                    p.action,
                    PartAction::Modified | PartAction::Added | PartAction::Removed
                )
            })
            .count();

        let spoken_summary = build_spoken_summary(
            &target_path,
            &changes,
            modified_parts,
            preserved_parts,
            base_sha256 == proposed_sha256,
        );

        Self {
            id,
            format,
            target_path,
            base_sha256,
            proposed_sha256,
            base_size_bytes: original_bytes.len() as u64,
            proposed_size_bytes: proposed_bytes.len() as u64,
            operations_applied,
            changes,
            unified_diff,
            spoken_summary,
            part_changes,
            diagnostics: Vec::new(),
            proposed_bytes: Some(proposed_bytes),
        }
    }

    /// Access the staged output bytes ready for atomic commit.
    pub fn proposed_bytes(&self) -> OfficeResult<&[u8]> {
        self.proposed_bytes.as_deref().ok_or_else(|| {
            OfficeError::invalid_operation(
                "EditProposal does not contain staged bytes (deserialized proposals must be re-proposed before apply)",
            )
            .with_format(self.format)
            .with_suggestion("Re-run propose_edit on the target file to stage verified bytes")
        })
    }

    /// True if this proposal produces byte-identical output relative to the original file.
    pub fn is_no_op(&self) -> bool {
        self.base_sha256 == self.proposed_sha256
    }
}

fn build_spoken_summary(
    target_path: &Path,
    changes: &[ChangePreview],
    modified_parts: usize,
    preserved_parts: usize,
    no_op: bool,
) -> String {
    let name = target_path.display();
    if no_op && changes.is_empty() {
        return format!("No changes proposed for {name}.");
    }
    let change_word = if changes.len() == 1 {
        "change"
    } else {
        "changes"
    };
    let lead = match changes.first() {
        Some(first) if changes.len() == 1 => {
            format!("Edit {name}: 1 {change_word} ({}).", first.summary)
        }
        Some(first) => format!(
            "Edit {name}: {} {change_word}, starting with {}.",
            changes.len(),
            first.summary
        ),
        None => format!("Edit {name}: binary update staged."),
    };
    if preserved_parts > 0 || modified_parts > 0 {
        format!(
            "{lead} {modified_parts} archive part(s) updated, {preserved_parts} preserved byte-identical."
        )
    } else {
        lead
    }
}

/// Changed in-place edits always preserve a backup. A named output must be new.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplyOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_path: Option<PathBuf>,
}

/// One independently reported verification invariant.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoundTripCheck {
    pub name: String,
    pub passed: bool,
    pub detail: String,
}

impl RoundTripCheck {
    pub fn pass(name: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            passed: true,
            detail: detail.into(),
        }
    }

    pub fn fail(name: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            passed: false,
            detail: detail.into(),
        }
    }
}

/// Structured result of verifying round-trip integrity on proposed/written bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoundTripReport {
    pub passed: bool,
    pub format: FormatKind,
    pub before_sha256: String,
    pub after_sha256: String,
    pub untouched_parts_checked: usize,
    pub untouched_parts_preserved: usize,
    pub checks: Vec<RoundTripCheck>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<Diagnostic>,
}

/// Durable receipt returned after an [`EditProposal`] is atomically written and verified.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyReceipt {
    pub proposal_id: String,
    pub format: FormatKind,
    pub written_path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_path: Option<PathBuf>,
    pub before_sha256: String,
    pub after_sha256: String,
    pub bytes_written: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub round_trip: Option<RoundTripReport>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<Diagnostic>,
}

/// Compute unified diff hunks between `old` and `new` with `context_lines` surrounding lines.
pub fn compute_diff_hunks(old: &str, new: &str, context_lines: usize) -> Vec<DiffHunk> {
    if old == new {
        return Vec::new();
    }
    let old_lines: Vec<_> = old.split_inclusive('\n').collect();
    let new_lines: Vec<_> = new.split_inclusive('\n').collect();

    let ops = diff_line_ops(&old_lines, &new_lines);
    // Merge intersecting or adjacent context windows around changed lines.
    let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
    for (index, line) in ops.iter().enumerate() {
        if line.kind == DiffLineKind::Context {
            continue;
        }
        let start = index.saturating_sub(context_lines);
        let end = (index + 1).saturating_add(context_lines).min(ops.len());
        if let Some(last) = ranges.last_mut()
            && start <= last.end
        {
            last.end = end;
        } else {
            ranges.push(start..end);
        }
    }
    let mut hunks = Vec::new();
    for std::ops::Range { start, end } in ranges {
        let slice = ops[start..end].to_vec();
        let old_count = slice
            .iter()
            .filter(|l| matches!(l.kind, DiffLineKind::Context | DiffLineKind::Removed))
            .count();
        let new_count = slice
            .iter()
            .filter(|l| matches!(l.kind, DiffLineKind::Context | DiffLineKind::Added))
            .count();

        let old_start = slice
            .iter()
            .find_map(|l| l.old_line)
            .unwrap_or_else(|| preceding_old_line(&ops, start));
        let new_start = slice
            .iter()
            .find_map(|l| l.new_line)
            .unwrap_or_else(|| preceding_new_line(&ops, start));

        hunks.push(DiffHunk {
            old_start,
            old_count,
            new_start,
            new_count,
            lines: slice,
        });
    }

    hunks
}

/// Format a full unified diff (`--- old_label`, `+++ new_label`, `@@ ... @@`).
pub fn format_unified_diff(
    old_label: &str,
    new_label: &str,
    old: &str,
    new: &str,
    context_lines: usize,
) -> String {
    let hunks = compute_diff_hunks(old, new, context_lines);
    format_unified_diff_from_hunks(old_label, new_label, &hunks)
}

/// Render precomputed [`DiffHunk`]s into standard unified diff text.
pub fn format_unified_diff_from_hunks(
    old_label: &str,
    new_label: &str,
    hunks: &[DiffHunk],
) -> String {
    if hunks.is_empty() {
        return String::new();
    }
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(out, "--- {old_label}");
    let _ = writeln!(out, "+++ {new_label}");
    for hunk in hunks {
        let _ = writeln!(
            out,
            "@@ -{},{} +{},{} @@",
            hunk.old_start, hunk.old_count, hunk.new_start, hunk.new_count
        );
        for line in &hunk.lines {
            let prefix = match line.kind {
                DiffLineKind::Context => ' ',
                DiffLineKind::Removed => '-',
                DiffLineKind::Added => '+',
            };
            let _ = writeln!(out, "{prefix}{}", line.text);
            if line.no_newline {
                out.push_str("\\ No newline at end of file\n");
            }
        }
    }
    out
}

fn preceding_old_line(ops: &[DiffLine], idx: usize) -> usize {
    ops[..idx]
        .iter()
        .rev()
        .find_map(|l| l.old_line)
        .unwrap_or(0)
}

fn preceding_new_line(ops: &[DiffLine], idx: usize) -> usize {
    ops[..idx]
        .iter()
        .rev()
        .find_map(|l| l.new_line)
        .unwrap_or(0)
}

fn diff_line_ops(old: &[&str], new: &[&str]) -> Vec<DiffLine> {
    let mut prefix = 0usize;
    while prefix < old.len() && prefix < new.len() && old[prefix] == new[prefix] {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix < (old.len() - prefix)
        && suffix < (new.len() - prefix)
        && old[old.len() - 1 - suffix] == new[new.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let (m, n) = (old.len() - prefix - suffix, new.len() - prefix - suffix);
    // For large changes use one contiguous replacement between the common
    // prefix and suffix. Never allocate an unbounded quadratic matrix.
    let cols = n + 1;
    let mut dp = Vec::new();
    if (m + 1).saturating_mul(cols) <= MAX_LCS_CELLS {
        dp.resize((m + 1) * cols, 0u32);
        for i in (0..m).rev() {
            for j in (0..n).rev() {
                dp[i * cols + j] = if old[prefix + i] == new[prefix + j] {
                    dp[(i + 1) * cols + j + 1] + 1
                } else {
                    dp[(i + 1) * cols + j].max(dp[i * cols + j + 1])
                };
            }
        }
    }
    let mut ops = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < old.len() || j < new.len() {
        let (kind, raw) = if i < prefix
            || (i >= prefix + m && j >= prefix + n)
            || (!dp.is_empty() && i < prefix + m && j < prefix + n && old[i] == new[j])
        {
            (DiffLineKind::Context, old[i])
        } else if i < prefix + m
            && (j >= prefix + n
                || dp.is_empty()
                || dp[(i - prefix + 1) * cols + j - prefix]
                    >= dp[(i - prefix) * cols + j - prefix + 1])
        {
            (DiffLineKind::Removed, old[i])
        } else {
            (DiffLineKind::Added, new[j])
        };
        let has_old = kind != DiffLineKind::Added;
        let has_new = kind != DiffLineKind::Removed;
        i += usize::from(has_old);
        j += usize::from(has_new);
        ops.push(DiffLine {
            kind,
            old_line: has_old.then_some(i),
            new_line: has_new.then_some(j),
            text: raw.strip_suffix('\n').unwrap_or(raw).to_owned(),
            no_newline: !raw.ends_with('\n'),
        });
    }
    ops
}

static ATOMIC_SEQ: AtomicU64 = AtomicU64::new(1);

/// Publish only fully written bytes. New destinations and snapshots use a
/// no-clobber hard link, never a racy existence check followed by rename.
pub(super) fn atomic_write_file(
    path: &Path,
    content: &[u8],
    replace: bool,
    revalidate: impl FnOnce() -> OfficeResult<()>,
) -> OfficeResult<()> {
    let parent = path
        .parent()
        .ok_or_else(|| OfficeError::io("Target path has no parent directory"))?;
    let leaf = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| OfficeError::io("Target path has no Unicode file name"))?;

    let seq = ATOMIC_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{leaf}.{}.{seq}.partial", std::process::id()));

    let mut open = OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.mode(0o600);
    }

    let mut file = open.open(&tmp)?;
    let write_res = (|| -> OfficeResult<()> {
        file.write_all(content)?;
        file.sync_all()?;
        drop(file);
        revalidate()?;
        if replace {
            fs::rename(&tmp, path)?;
        } else {
            publish_no_clobber(&tmp, path, leaf, content, |src, dst| {
                fs::hard_link(src, dst)
            })?;
        }
        #[cfg(unix)]
        if let Ok(dir) = fs::File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_res
}

fn publish_no_clobber(
    tmp: &Path,
    path: &Path,
    leaf: &str,
    content: &[u8],
    link_fn: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> OfficeResult<()> {
    match link_fn(tmp, path) {
        Ok(()) => {
            fs::remove_file(tmp)?;
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            Err(OfficeError::output_exists(Path::new(leaf)))
        }
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) =>
        {
            // Fallback for filesystems without hard-link support (e.g. FAT32/exFAT/SMB).
            let mut dest_open = OpenOptions::new();
            dest_open.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                dest_open.mode(0o600);
            }
            let mut dest = match dest_open.open(path) {
                Ok(f) => f,
                Err(open_err) if open_err.kind() == std::io::ErrorKind::AlreadyExists => {
                    return Err(OfficeError::output_exists(Path::new(leaf)));
                }
                Err(open_err) => return Err(open_err.into()),
            };
            if let Err(io_err) = dest.write_all(content).and_then(|()| dest.sync_all()) {
                drop(dest);
                let _ = fs::remove_file(path);
                return Err(io_err.into());
            }
            drop(dest);
            fs::remove_file(tmp)?;
            Ok(())
        }
        Err(err) => Err(err.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::office::error::ErrorCode;

    fn temp_dir(tag: &str) -> PathBuf {
        let seq = ATOMIC_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "burnos-office-edit-{tag}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn publish_no_clobber_falls_back_on_unsupported_and_permission_denied() {
        let dir = temp_dir("fallback");
        for (name, kind) in [
            ("unsupported.txt", std::io::ErrorKind::Unsupported),
            ("denied.txt", std::io::ErrorKind::PermissionDenied),
        ] {
            let tmp = dir.join(format!(".{name}.partial"));
            let dest = dir.join(name);
            fs::write(&tmp, b"payload").unwrap();

            publish_no_clobber(&tmp, &dest, name, b"payload", |_, _| {
                Err(std::io::Error::new(kind, "hard_link unsupported"))
            })
            .unwrap();
            assert_eq!(fs::read(&dest).unwrap(), b"payload");
            assert!(!tmp.exists(), "temp file must be removed after fallback");

            // Existing destination must never be clobbered by fallback.
            fs::write(&tmp, b"overwrite").unwrap();
            let err = publish_no_clobber(&tmp, &dest, name, b"overwrite", |_, _| {
                Err(std::io::Error::new(kind, "hard_link unsupported"))
            })
            .unwrap_err();
            assert_eq!(err.code, ErrorCode::OutputExists);
            assert_eq!(fs::read(&dest).unwrap(), b"payload");
            let _ = fs::remove_file(&tmp);
        }

        // Direct AlreadyExists from hard_link maps to OutputExists.
        let tmp = dir.join(".exists.partial");
        let dest = dir.join("exists.txt");
        fs::write(&tmp, b"new").unwrap();
        fs::write(&dest, b"orig").unwrap();
        let err = publish_no_clobber(&tmp, &dest, "exists.txt", b"new", |_, _| {
            Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "already exists",
            ))
        })
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::OutputExists);
        assert_eq!(fs::read(&dest).unwrap(), b"orig");

        fs::remove_dir_all(&dir).unwrap();
    }
}
