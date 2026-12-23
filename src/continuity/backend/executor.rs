//! Typed, bounded workspace operations. Workers inspect or prepare a review;
//! only the owner returning that live review can apply the exact prepared edit.
use crate::{
    continuity::contract::{
        CompletedStep, EffectKind, JobCheckpoint, MAX_EVIDENCE_PER_STEP, MAX_SUMMARY_BYTES,
        StartJobRequest, StepSpec,
    },
    hash_bytes,
    platform::folders::OpenFolder,
    tools::{self, Edit, check_component, clip, resolve},
};
use serde::Deserialize;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

const MAX_EVIDENCE_ENTRY_BYTES: usize = 256;
const MAX_STEP_SUMMARY_BYTES: usize = 1024;
const MAX_COUNT_ENTRIES: usize = 1000;
const MAX_COUNT_DEPTH: usize = 10;

pub(super) struct StepExecutionOutput {
    pub summary: String,
    pub evidence: Vec<String>,
}

#[derive(Debug)]
pub(super) enum StepExecutionError {
    // Only valid BEFORE any effect was applied.
    Interrupted,
    Cancelled,
    Failed(String),
}

type Outcome = Result<StepExecutionOutput, StepExecutionError>;

pub(super) struct StepExecutionContext<'a> {
    #[cfg(test)]
    pub attempt: crate::continuity::AttemptId,
    pub goal: &'a str,
    pub step: &'a StepSpec,
    pub completed_steps: &'a [CompletedStep],
    pub workspace: &'a OpenFolder,
    pub cancel: &'a AtomicBool,
    pub interrupt: &'a AtomicBool,
}

impl<'a> StepExecutionContext<'a> {
    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }
    #[cfg(test)]
    pub fn should_stop(&self) -> bool {
        self.is_cancelled()
    }
    pub fn verify_workspace(&self) -> Result<&'a Path, StepExecutionError> {
        if self.is_cancelled() {
            return Err(StepExecutionError::Cancelled);
        }
        self.workspace
            .verify()
            .map_err(|_| StepExecutionError::Failed("Project folder changed.".into()))?;
        Ok(&self.workspace.folder.path)
    }
}

pub(super) trait StepExecutor: Send + Sync {
    fn execute_step(&self, ctx: &StepExecutionContext<'_>) -> Outcome;
    fn review(&self, cp: &JobCheckpoint, folder: &OpenFolder) -> crate::Result<Option<Review>>;
}

pub(super) struct BurnosWorkspaceExecutor;

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum WorkspaceOp {
    List {
        #[serde(default)]
        path: String,
    },
    #[serde(alias = "analyze")]
    Count {
        #[serde(default)]
        path: String,
    },
    Read {
        path: String,
    },
    Search {
        #[serde(default)]
        path: String,
        #[serde(alias = "text", alias = "needle")]
        query: String,
    },
    #[serde(alias = "write")]
    WriteFile {
        path: String,
        #[serde(default)]
        content: Option<String>,
        #[serde(default)]
        from_prior_outputs: bool,
    },
    #[serde(alias = "patch")]
    PatchFile {
        path: String,
        old: String,
        new: String,
    },
    Mkdir {
        #[serde(alias = "name")]
        path: String,
    },
    #[serde(alias = "synthesize")]
    Summarize {
        #[serde(default)]
        heading: Option<String>,
    },
}

// Reuse the same whole-record scrubbing and spoken credential guard as
// BurnOS program proposals. Treat plain-text line breaks as whitespace.
pub(super) fn contains_sensitive_material(text: &str) -> bool {
    !tools::ordinary_terminal_text(&text.replace(['\r', '\n', '\t'], " "))
}

pub(super) fn safe_plan(goal: &str, label: &str, steps: &[StepSpec]) -> bool {
    !contains_sensitive_material(goal)
        && tools::ordinary_terminal_text(label)
        && steps.iter().all(|step| {
            tools::ordinary_terminal_text(&step.step_id)
                && tools::ordinary_terminal_text(&step.label)
                && step
                    .effect_key
                    .as_ref()
                    .is_none_or(|k| k.len() <= 256 && tools::ordinary_terminal_text(k))
                && step.payload.as_object().is_some_and(|fields| {
                    fields.iter().all(|(k, v)| {
                        // A closed, flat payload avoids persisting unknown fields such as approvals.
                        match k.as_str() {
                            "from_prior_outputs" => v.is_boolean(),
                            #[cfg(test)]
                            "append_file" => v.as_str().is_some_and(tools::ordinary_terminal_text),
                            "op" | "path" | "name" | "query" | "text" | "needle" | "heading"
                            | "goal" | "content" | "old" | "new" => {
                                v.as_str().is_some_and(|text| {
                                    text.len() <= tools::OUTPUT
                                        && !contains_sensitive_material(text)
                                })
                            }
                            _ => false,
                        }
                    })
                })
        })
}

// These values are never serialized or reconstructed from an approval ID.
pub(super) struct Review {
    pub preview: String,
    pub action: ReviewedAction,
}

pub(super) enum ReviewedAction {
    Edit(Edit),
    Folder {
        parent: OpenFolder,
        name: String,
        path: String,
    },
    Read,
}

impl ReviewedAction {
    pub fn apply(self, workspace: &OpenFolder) -> crate::Result<StepExecutionOutput> {
        workspace.verify()?;
        let root = &workspace.folder.path;
        let (summary, evidence) = match self {
            Self::Edit(edit) => {
                edit.apply(root)?; // checks reviewed before-image or create_new, then reads back
                (
                    format!("Saved {} ({} bytes)", edit.name, edit.after.len()),
                    format!(
                        "Workspace edit: {} (sha256:{})",
                        edit.name,
                        hash_bytes(edit.after.as_bytes())
                    ),
                )
            }
            Self::Folder { parent, name, path } => {
                parent.verify()?;
                fs::create_dir(parent.folder.path.join(&name))?;
                if !resolve(root, Path::new(&path))?.is_dir() {
                    return Err("Folder verification failed.".into());
                }
                (
                    format!("Created folder {path}"),
                    format!("Workspace mkdir: {path}"),
                )
            }
            Self::Read => return Err("Not a workspace change.".into()),
        };
        workspace.verify()?;
        Ok(StepExecutionOutput {
            summary,
            evidence: vec![evidence],
        })
    }
}

impl StepExecutor for BurnosWorkspaceExecutor {
    fn review(&self, cp: &JobCheckpoint, folder: &OpenFolder) -> crate::Result<Option<Review>> {
        let (_, step) = cp.next_pending_step().ok_or("Missing step")?;
        let op: WorkspaceOp = serde_json::from_value(step.payload.clone())?;
        folder.verify()?;
        let root = &folder.folder.path;
        let action = match op {
            WorkspaceOp::WriteFile {
                path,
                content,
                from_prior_outputs,
            } => {
                let body = match (content, from_prior_outputs) {
                    (Some(text), false) => text,
                    (prefix, true) => format!(
                        "{}{}",
                        prefix.map(|p| format!("{p}\n\n")).unwrap_or_default(),
                        render_prior_outputs(&cp.goal, &cp.completed_steps)
                    ),
                    _ => return Err("Specify the file contents.".into()),
                };
                ReviewedAction::Edit(Edit::write(root, path, body)?)
            }
            WorkspaceOp::PatchFile { path, old, new } => {
                ReviewedAction::Edit(Edit::patch(root, path, old, new)?)
            }
            WorkspaceOp::Mkdir { path } => {
                let relative = Path::new(&path);
                let name = relative.file_name().ok_or("Missing folder name.")?;
                check_component(name)?;
                let parent =
                    OpenFolder::open(&resolve(root, relative.parent().ok_or("Missing parent.")?)?)?;
                if parent.folder.path.join(name).try_exists()? {
                    return Err("Folder already exists.".into());
                }
                ReviewedAction::Folder {
                    parent,
                    name: name.to_str().ok_or("Invalid name.")?.to_owned(),
                    path,
                }
            }
            _ if step.effect_kind.has_side_effect() => return Err("Wrong operation type.".into()),
            _ if step.requires_approval => ReviewedAction::Read,
            _ => return Ok(None),
        };
        if !matches!(action, ReviewedAction::Read)
            && step.effect_kind != EffectKind::WorkspaceMutation
        {
            return Err("Operation requires a workspace mutation key.".into());
        }
        let description = match &action {
            ReviewedAction::Edit(edit) => {
                if contains_sensitive_material(&edit.after)
                    || edit
                        .before
                        .as_deref()
                        .is_some_and(contains_sensitive_material)
                {
                    return Err("Review withheld.".into());
                }
                edit.preview()
            }
            ReviewedAction::Folder { path, .. } => format!("Create folder {path}"),
            ReviewedAction::Read => format!("{}: {}", step.label, step.payload),
        };
        let preview = format!("{}: {description}", folder.folder.label());
        if preview.len() > MAX_SUMMARY_BYTES || contains_sensitive_material(&preview) {
            return Err("Review too large or sensitive.".into());
        }
        Ok(Some(Review { preview, action }))
    }

    fn execute_step(&self, ctx: &StepExecutionContext<'_>) -> Outcome {
        let op: WorkspaceOp = serde_json::from_value(ctx.step.payload.clone())
            .map_err(|_| StepExecutionError::Failed("Unsupported workspace operation.".into()))?;
        match op {
            WorkspaceOp::List { path } => {
                ensure_effect_kind(ctx.step, &[EffectKind::ReadOnly])?;
                let root = ctx.verify_workspace()?;
                let rel = Path::new(&path);
                let listing = tools::list(root, rel)
                    .map_err(|e| StepExecutionError::Failed(e.to_string()))?;
                ctx.verify_workspace()?;
                if contains_sensitive_material(&listing) {
                    return Err(StepExecutionError::Failed(
                        "Workspace listing matched a credential pattern and was withheld.".into(),
                    ));
                }
                let scope = if path.trim().is_empty() {
                    ".".to_owned()
                } else {
                    path
                };
                Ok(StepExecutionOutput {
                    summary: clip(&listing, MAX_STEP_SUMMARY_BYTES),
                    evidence: bounded_evidence(vec![format!("Workspace list: {scope}")]),
                })
            }
            WorkspaceOp::Count { path } => {
                ensure_effect_kind(ctx.step, &[EffectKind::ReadOnly])?;
                let root = ctx.verify_workspace()?;
                let (files, dirs, truncated) =
                    count_workspace_entries(root, Path::new(&path), ctx)?;
                ctx.verify_workspace()?;
                let note = if truncated { " (truncated)" } else { "" };
                let scope = if path.trim().is_empty() {
                    ".".to_owned()
                } else {
                    path
                };
                Ok(StepExecutionOutput {
                    summary: format!("{files} file(s), {dirs} folder(s) in {scope}{note}"),
                    evidence: bounded_evidence(vec![format!(
                        "Workspace count ({scope}): files={files}, dirs={dirs}"
                    )]),
                })
            }
            WorkspaceOp::Read { path } => {
                ensure_effect_kind(ctx.step, &[EffectKind::ReadOnly])?;
                let root = ctx.verify_workspace()?;
                let text = tools::read(root, Path::new(&path))
                    .map_err(|e| StepExecutionError::Failed(e.to_string()))?;
                ctx.verify_workspace()?;
                if contains_sensitive_material(&text) {
                    return Err(StepExecutionError::Failed(
                        "That file may contain credentials; content was withheld from checkpoints."
                            .into(),
                    ));
                }
                let digest = hash_bytes(text.as_bytes());
                let short_digest = &digest[..12];
                let lines = text.lines().count();
                Ok(StepExecutionOutput {
                    summary: format!(
                        "Read {path}: {lines} line(s) in bounded text, sha256:{short_digest}"
                    ),
                    evidence: bounded_evidence(vec![format!(
                        "Workspace read: {path} ({lines} lines, sha256:{short_digest})"
                    )]),
                })
            }
            WorkspaceOp::Search { path, query } => {
                ensure_effect_kind(ctx.step, &[EffectKind::ReadOnly])?;
                let root = ctx.verify_workspace()?;
                let result = tools::search(root, Path::new(&path), &query, ctx.cancel);
                if ctx.is_cancelled() {
                    return Err(StepExecutionError::Cancelled);
                }
                let text = result.map_err(|e| StepExecutionError::Failed(e.to_string()))?;
                ctx.verify_workspace()?;
                if contains_sensitive_material(&text) {
                    return Err(StepExecutionError::Failed(
                        "Search matches contained credential patterns and were withheld.".into(),
                    ));
                }
                let match_lines = if text == "No matches in readable text." {
                    0
                } else {
                    text.lines().count()
                };
                Ok(StepExecutionOutput {
                    summary: format!(
                        "Search: {match_lines} result line(s){}",
                        if text.contains("Search truncated.") {
                            " (truncated)"
                        } else {
                            ""
                        }
                    ),
                    evidence: bounded_evidence(vec![format!(
                        "Workspace search '{query}': {match_lines} line(s)"
                    )]),
                })
            }
            WorkspaceOp::WriteFile { .. }
            | WorkspaceOp::PatchFile { .. }
            | WorkspaceOp::Mkdir { .. } => Err(StepExecutionError::Failed(
                "Only the owner may apply a reviewed change.".into(),
            )),
            WorkspaceOp::Summarize { heading } => {
                ensure_effect_kind(ctx.step, &[EffectKind::Synthesis, EffectKind::ReadOnly])?;
                let prefix = heading
                    .as_deref()
                    .filter(|h| !h.trim().is_empty())
                    .unwrap_or("Summary");
                let summary = synthesize_completed_steps(prefix, ctx.goal, ctx.completed_steps);
                Ok(StepExecutionOutput {
                    summary: clip(&summary, MAX_STEP_SUMMARY_BYTES),
                    evidence: bounded_evidence(vec![format!(
                        "Synthesized {} prior step(s)",
                        ctx.completed_steps.len()
                    )]),
                })
            }
        }
    }
}

fn ensure_effect_kind(
    step: &StepSpec,
    allowed: &[EffectKind],
) -> std::result::Result<(), StepExecutionError> {
    if allowed.contains(&step.effect_kind) {
        Ok(())
    } else {
        Err(StepExecutionError::Failed(format!(
            "Step '{}' effect_kind {:?} is not permitted for its operation.",
            step.step_id, step.effect_kind
        )))
    }
}

fn count_workspace_entries(
    root: &Path,
    dir: &Path,
    ctx: &StepExecutionContext<'_>,
) -> std::result::Result<(usize, usize, bool), StepExecutionError> {
    let mut stack: Vec<PathBuf> = vec![dir.to_path_buf()];
    let mut files = 0usize;
    let mut dirs = 0usize;
    let mut seen = 0usize;
    while let Some(rel) = stack.pop() {
        if ctx.is_cancelled() {
            return Err(StepExecutionError::Cancelled);
        }
        let resolved =
            resolve(root, &rel).map_err(|e| StepExecutionError::Failed(e.to_string()))?;
        let entries = fs::read_dir(&resolved)
            .map_err(|e| StepExecutionError::Failed(format!("Failed to read folder: {e}")))?;
        for entry in entries {
            if ctx.is_cancelled() {
                return Err(StepExecutionError::Cancelled);
            }
            if ctx.interrupt.load(Ordering::Acquire) {
                return Err(StepExecutionError::Interrupted);
            }
            seen += 1;
            if seen > MAX_COUNT_ENTRIES {
                return Ok((files, dirs, true));
            }
            let entry =
                entry.map_err(|e| StepExecutionError::Failed(format!("Read error: {e}")))?;
            let name = entry.file_name();
            let ft = entry
                .file_type()
                .map_err(|e| StepExecutionError::Failed(format!("Metadata error: {e}")))?;
            if check_component(&name).is_err()
                || ft.is_symlink()
                || name == "target"
                || name == "node_modules"
            {
                continue;
            }
            let next_rel = rel.join(name);
            if ft.is_dir() {
                dirs += 1;
                if next_rel.components().count() <= MAX_COUNT_DEPTH {
                    stack.push(next_rel);
                }
            } else if ft.is_file() {
                files += 1;
            }
        }
    }
    Ok((files, dirs, false))
}

fn render_prior_outputs(goal: &str, completed: &[CompletedStep]) -> String {
    let mut out = format!("# {}\n", clip(goal.trim(), 160));
    if completed.is_empty() {
        out.push_str("\nNo prior step outputs.\n");
        return out;
    }
    for step in completed {
        out.push_str(&format!(
            "\n## {}. {}\n{}\n",
            step.step_index + 1,
            step.label,
            clip(&step.output_summary, 400)
        ));
    }
    clip(&out, tools::OUTPUT.min(4096))
}

fn synthesize_completed_steps(prefix: &str, goal: &str, completed: &[CompletedStep]) -> String {
    if completed.is_empty() {
        return clip(
            &format!("{prefix} for '{goal}': no prior steps recorded."),
            MAX_SUMMARY_BYTES,
        );
    }
    let parts: Vec<String> = completed
        .iter()
        .map(|s| format!("{}: {}", s.label, clip(&s.output_summary, 200)))
        .collect();
    clip(
        &format!(
            "{prefix} ({} steps): {}",
            completed.len(),
            parts.join(" | ")
        ),
        MAX_SUMMARY_BYTES,
    )
}

pub(crate) fn bounded_evidence(items: Vec<String>) -> Vec<String> {
    items
        .into_iter()
        .take(MAX_EVIDENCE_PER_STEP)
        .map(|s| clip(&s, MAX_EVIDENCE_ENTRY_BYTES))
        .collect()
}

/// Build a real bounded multi-step workspace inspection plan ready for `ContinuityBackend::start_job`.
///
/// Steps are strictly bounded and scoped to the bound workspace directory:
/// 1. List top-level workspace entries (`ReadOnly`)
/// 2. Count visible files and folders (`ReadOnly`)
/// 3. Optional text search (`ReadOnly`)
/// 4. Optional workspace summary note write (`WorkspaceMutation` with stable `effect_key`)
/// 5. Synthesize final concise summary (`Synthesis`)
pub fn workspace_audit_plan(
    goal: impl Into<String>,
    workspace_label: impl Into<String>,
    workspace_fingerprint: impl Into<String>,
    search_query: Option<&str>,
    output_note: Option<(&str, bool)>,
) -> StartJobRequest {
    let mut steps = vec![
        StepSpec {
            step_id: "list-workspace".into(),
            label: "List workspace files".into(),
            effect_kind: EffectKind::ReadOnly,
            effect_key: None,
            requires_approval: false,
            payload: serde_json::json!({"op": "list", "path": ""}),
        },
        StepSpec {
            step_id: "count-workspace".into(),
            label: "Count workspace files".into(),
            effect_kind: EffectKind::ReadOnly,
            effect_key: None,
            requires_approval: false,
            payload: serde_json::json!({"op": "count", "path": ""}),
        },
    ];

    if let Some(query) = search_query.filter(|q| !q.trim().is_empty()) {
        steps.push(StepSpec {
            step_id: "search-workspace".into(),
            label: format!("Search workspace for '{}'", clip(query.trim(), 48)),
            effect_kind: EffectKind::ReadOnly,
            effect_key: None,
            requires_approval: false,
            payload: serde_json::json!({"op": "search", "path": "", "query": query}),
        });
    }

    if let Some((note_path, _)) = output_note {
        steps.push(StepSpec {
            step_id: "write-report".into(),
            label: format!("Write {}", clip(note_path, 64)),
            effect_kind: EffectKind::WorkspaceMutation,
            effect_key: Some(format!("write:{note_path}:v1")),
            requires_approval: true,
            payload: serde_json::json!({
                "op": "write_file",
                "path": note_path,
                "from_prior_outputs": true
            }),
        });
    }

    steps.push(StepSpec {
        step_id: "synthesize-summary".into(),
        label: "Synthesize job summary".into(),
        effect_kind: EffectKind::Synthesis,
        effect_key: None,
        requires_approval: false,
        payload: serde_json::json!({"op": "summarize", "heading": "Workspace Audit"}),
    });

    StartJobRequest {
        goal: goal.into(),
        workspace_label: workspace_label.into(),
        workspace_fingerprint: workspace_fingerprint.into(),
        steps,
    }
}
