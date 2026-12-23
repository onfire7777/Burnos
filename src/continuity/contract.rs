//! Shared Rust contract for BurnOS 2.0 durable agent job continuity.
//!
//! Defines stable job/attempt identity, versioned SHA-256-sealed checkpoint
//! envelopes, lifecycle state machine transitions, monotonic progress events,
//! unambiguous voice selection rules, orb continuity hints, and the
//! `ContinuityBackend` trait connecting the durable backend (`backend`) with
//! the assistant-facing voice/orb layer (`assistant`, `present`).

use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fmt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

/// Current on-disk checkpoint envelope schema version.
pub const CHECKPOINT_SCHEMA_VERSION: u32 = 1;
/// Hard upper bound on a single serialized checkpoint envelope (bytes).
pub const MAX_CHECKPOINT_BYTES: usize = 256 * 1024;
/// Maximum byte length of a user goal string.
pub const MAX_GOAL_BYTES: usize = 1024;
/// Maximum byte length of a step/result/failure summary string.
pub const MAX_SUMMARY_BYTES: usize = 1024;
/// Maximum number of planned steps in a single durable job.
pub const MAX_STEPS_PER_JOB: usize = 64;
/// Maximum number of evidence entries retained per completed step.
pub const MAX_EVIDENCE_PER_STEP: usize = 16;

/// Convenience result alias for continuity operations.
pub type ContractResult<T> = std::result::Result<T, ContinuityError>;

/// Stable, monotonically allocated, 1-based durable job identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct JobId(u64);

impl JobId {
    /// Construct a validated 1-based `JobId`. Zero is rejected.
    pub fn new(raw: u64) -> ContractResult<Self> {
        if raw == 0 {
            return Err(ContinuityError::InvalidJobId(raw));
        }
        Ok(Self(raw))
    }

    /// Return the underlying positive integer identifier.
    pub fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for JobId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Strictly monotonic, 1-based execution attempt number for a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AttemptId(u64);

impl AttemptId {
    /// Initial execution attempt when a job is first started.
    pub const INITIAL: Self = Self(1);

    /// Construct a validated 1-based `AttemptId`. Zero is rejected.
    pub fn new(raw: u64) -> ContractResult<Self> {
        if raw == 0 {
            return Err(ContinuityError::InvalidRequest(
                "Attempt IDs start at 1.".into(),
            ));
        }
        Ok(Self(raw))
    }

    /// Return the underlying positive attempt number.
    pub fn get(self) -> u64 {
        self.0
    }

    /// Increment the attempt counter without wrapping.
    pub fn next(self) -> ContractResult<Self> {
        self.0
            .checked_add(1)
            .map(Self)
            .ok_or_else(|| ContinuityError::InvalidRequest("Attempt counter exhausted.".into()))
    }
}

impl fmt::Display for AttemptId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Classification of a planned step's side-effect profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectKind {
    /// Pure local read or inspection with no persistent side effects.
    ReadOnly,
    /// Bounded mutation inside the bound workspace folder.
    WorkspaceMutation,
    /// External side effect outside local read-only inspection.
    ExternalSideEffect,
    /// Pure synthesis over prior step outputs.
    Synthesis,
}

impl EffectKind {
    /// True when executing this step can produce a persistent side effect that
    /// must be fenced by an `effect_key` against silent replay.
    pub fn has_side_effect(self) -> bool {
        matches!(self, Self::WorkspaceMutation | Self::ExternalSideEffect)
    }
}

/// Durable lifecycle state for a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Queued,
    Running,
    Interrupting,
    Interrupted,
    AwaitingApproval,
    Cancelled,
    Completed,
    Failed,
}

impl JobState {
    /// True when the job occupies an active slot (in-flight or awaiting review).
    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Queued | Self::Running | Self::Interrupting | Self::AwaitingApproval
        )
    }

    /// True when the job has reached a permanent terminal state.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Cancelled | Self::Completed | Self::Failed)
    }

    /// True when the job is paused at a resumable boundary.
    pub fn is_resumable(self) -> bool {
        matches!(self, Self::Interrupted)
    }

    /// True when cooperative interruption may be requested in this state.
    pub fn can_request_interrupt(self) -> bool {
        !self.is_terminal()
    }

    /// True when explicit terminal cancellation is permitted in this state.
    pub fn can_cancel(self) -> bool {
        !self.is_terminal()
    }

    /// Short human-readable label used in voice replies and `View::Facts` cards.
    pub fn label(self) -> &'static str {
        match self {
            Self::Queued => "Queued",
            Self::Running => "Running",
            Self::Interrupting => "Pausing",
            Self::Interrupted => "Paused",
            Self::AwaitingApproval => "Awaiting approval",
            Self::Cancelled => "Cancelled",
            Self::Completed => "Completed",
            Self::Failed => "Failed",
        }
    }
}

/// Why a job transitioned to `Interrupted` or `AwaitingApproval`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InterruptionReason {
    UserRequested,
    ProcessRestart,
    ApprovalBoundary,
    BudgetBoundary,
}

/// Whether a lifecycle control call applied a transition, armed a boundary, or was a no-op.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlDisposition {
    Applied,
    PendingBoundary,
    AlreadyInState,
}

/// Voice/UI job targeting selector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobSelector {
    Explicit(JobId),
    CurrentActive,
    LatestResumable,
    ByGoalQuery(String),
}

/// Typed description of a single planned step in a durable job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepSpec {
    pub step_id: String,
    pub label: String,
    pub effect_kind: EffectKind,
    pub effect_key: Option<String>,
    pub requires_approval: bool,
    pub payload: serde_json::Value,
}

/// Immutable receipt recorded after a step completes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletedStep {
    pub step_index: u32,
    pub step_id: String,
    pub label: String,
    pub effect_kind: EffectKind,
    pub effect_key: Option<String>,
    pub effect_committed: bool,
    pub output_summary: String,
    pub evidence: Vec<String>,
    pub completed_at_epoch_secs: u64,
}

/// Request to start a new durable job in a bound workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartJobRequest {
    pub goal: String,
    pub workspace_label: String,
    pub workspace_fingerprint: String,
    pub steps: Vec<StepSpec>,
}

impl StartJobRequest {
    /// Validate bounds, non-empty identifiers, unique step IDs, and side-effect keys.
    pub fn validate(&self) -> ContractResult<()> {
        let invalid = |msg: &str| ContinuityError::InvalidRequest(msg.into());
        if self.goal.trim().is_empty() || self.goal.len() > MAX_GOAL_BYTES {
            return Err(invalid("Provide a concise non-empty job goal."));
        }
        if self.workspace_label.trim().is_empty() || self.workspace_label.len() > 256 {
            return Err(invalid("Provide a valid workspace label."));
        }
        if self.workspace_fingerprint.trim().is_empty() || self.workspace_fingerprint.len() > 256 {
            return Err(invalid("Provide a valid workspace fingerprint."));
        }
        if self.steps.is_empty() || self.steps.len() > MAX_STEPS_PER_JOB {
            return Err(invalid("A job must include between 1 and 64 steps."));
        }
        let mut seen_ids = BTreeSet::new();
        for step in &self.steps {
            if step.step_id.trim().is_empty() || step.step_id.len() > 128 {
                return Err(invalid("Every step must have a concise non-empty step_id."));
            }
            if !seen_ids.insert(step.step_id.as_str()) {
                return Err(invalid("Step IDs within a job must be unique."));
            }
            if step.label.trim().is_empty() || step.label.len() > 256 {
                return Err(invalid("Every step must have a concise non-empty label."));
            }
            if step.effect_kind.has_side_effect() {
                match step.effect_key.as_deref() {
                    Some(k) if !k.trim().is_empty() && k.len() <= 256 => {}
                    _ => {
                        return Err(invalid(
                            "Side-effecting steps require a stable non-empty effect_key.",
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

/// Request to resume an interrupted or approval-gated job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumeJobRequest {
    pub current_workspace_fingerprint: String,
    pub approved_step_id: Option<String>,
    pub request_id: Option<String>,
}

impl ResumeJobRequest {
    /// Construct an ordinary resume request scoped to the active workspace fingerprint.
    pub fn for_workspace(workspace_fingerprint: impl Into<String>) -> Self {
        Self {
            current_workspace_fingerprint: workspace_fingerprint.into(),
            approved_step_id: None,
            request_id: None,
        }
    }

    /// Attach a single-use, desktop-reviewed step approval for the next pending step.
    pub fn with_approved_step(mut self, step_id: impl Into<String>) -> Self {
        self.approved_step_id = Some(step_id.into());
        self
    }

    /// Attach a process-local idempotency key for duplicate resume deduplication.
    pub fn with_request_id(mut self, request_id: impl Into<String>) -> Self {
        self.request_id = Some(request_id.into());
        self
    }
}

/// Filter criteria for `ContinuityBackend::list_jobs`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JobListFilter {
    pub only_active: bool,
    pub only_resumable: bool,
    pub workspace_fingerprint: Option<String>,
}

/// Lightweight projection of a job's current state for voice/UI presentation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobSummary {
    pub job_id: JobId,
    pub attempt: AttemptId,
    pub checkpoint_seq: u64,
    pub goal: String,
    pub workspace_label: String,
    pub workspace_fingerprint: String,
    pub state: JobState,
    pub completed_steps: u32,
    pub total_steps: u32,
    pub current_step_label: Option<String>,
    pub last_progress_message: String,
    pub interruption_reason: Option<InterruptionReason>,
    pub result_summary: Option<String>,
    pub failure_reason: Option<String>,
    pub resumable: bool,
    pub updated_at_epoch_secs: u64,
}

impl JobSummary {
    /// Integer progress percentage in `0..=100`.
    pub fn progress_percent(&self) -> u8 {
        if self.state == JobState::Completed {
            return 100;
        }
        if self.total_steps == 0 {
            return 0;
        }
        let done = self.completed_steps.min(self.total_steps) as u64;
        ((done * 100) / self.total_steps as u64) as u8
    }
}

/// Complete durable checkpoint state persisted per job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobCheckpoint {
    pub schema_version: u32,
    pub job_id: JobId,
    pub attempt: AttemptId,
    pub checkpoint_seq: u64,
    pub goal: String,
    pub workspace_label: String,
    pub workspace_fingerprint: String,
    pub state: JobState,
    pub steps: Vec<StepSpec>,
    pub next_step_index: u32,
    pub completed_steps: Vec<CompletedStep>,
    pub committed_effect_keys: Vec<String>,
    pub interruption_reason: Option<InterruptionReason>,
    pub last_progress_message: String,
    pub result_summary: Option<String>,
    pub failure_reason: Option<String>,
    pub created_at_epoch_secs: u64,
    pub updated_at_epoch_secs: u64,
}

impl JobCheckpoint {
    /// Construct the initial `Queued` checkpoint for a validated start request.
    pub fn initial(
        job_id: JobId,
        req: &StartJobRequest,
        now_epoch_secs: u64,
    ) -> ContractResult<Self> {
        req.validate()?;
        Ok(Self {
            schema_version: CHECKPOINT_SCHEMA_VERSION,
            job_id,
            attempt: AttemptId::INITIAL,
            checkpoint_seq: 1,
            goal: req.goal.clone(),
            workspace_label: req.workspace_label.clone(),
            workspace_fingerprint: req.workspace_fingerprint.clone(),
            state: JobState::Queued,
            steps: req.steps.clone(),
            next_step_index: 0,
            completed_steps: Vec::new(),
            committed_effect_keys: Vec::new(),
            interruption_reason: None,
            last_progress_message: "Queued.".into(),
            result_summary: None,
            failure_reason: None,
            created_at_epoch_secs: now_epoch_secs,
            updated_at_epoch_secs: now_epoch_secs,
        })
    }

    /// Validate schema version and structural checkpoint invariants.
    pub fn validate(&self) -> ContractResult<()> {
        if self.schema_version != CHECKPOINT_SCHEMA_VERSION {
            return Err(ContinuityError::CheckpointIncompatibleVersion {
                job_id: Some(self.job_id),
                found: self.schema_version,
                supported: CHECKPOINT_SCHEMA_VERSION,
            });
        }
        let corrupt = |detail: &str| ContinuityError::CheckpointCorrupt {
            job_id: Some(self.job_id),
            detail: detail.into(),
        };
        if self.job_id.get() == 0 || self.attempt.get() == 0 || self.checkpoint_seq == 0 {
            return Err(corrupt("Checkpoint identity or sequence is zero."));
        }
        if self.goal.trim().is_empty() || self.goal.len() > MAX_GOAL_BYTES {
            return Err(corrupt("Checkpoint goal is empty or exceeds size bounds."));
        }
        if self.workspace_label.trim().is_empty() || self.workspace_label.len() > 256 {
            return Err(corrupt("Checkpoint workspace label is invalid."));
        }
        if self.workspace_fingerprint.trim().is_empty() || self.workspace_fingerprint.len() > 256 {
            return Err(corrupt("Checkpoint workspace fingerprint is invalid."));
        }
        if self.steps.is_empty() || self.steps.len() > MAX_STEPS_PER_JOB {
            return Err(corrupt("Checkpoint step plan is empty or exceeds bounds."));
        }
        let mut step_ids = BTreeSet::new();
        for step in &self.steps {
            if step.step_id.trim().is_empty()
                || step.step_id.len() > 128
                || !step_ids.insert(step.step_id.as_str())
                || step.label.trim().is_empty()
                || step.label.len() > 256
            {
                return Err(corrupt("Checkpoint step specification is invalid."));
            }
            if step.effect_kind.has_side_effect()
                && !step
                    .effect_key
                    .as_deref()
                    .is_some_and(|k| !k.trim().is_empty() && k.len() <= 256)
            {
                return Err(corrupt("Side-effecting step is missing an effect_key."));
            }
        }
        if (self.next_step_index as usize) > self.steps.len() {
            return Err(corrupt("next_step_index exceeds step count."));
        }
        if self.completed_steps.len() > self.steps.len() {
            return Err(corrupt("completed_steps exceeds step count."));
        }
        if self.state == JobState::Completed && (self.next_step_index as usize) != self.steps.len()
        {
            return Err(corrupt("Completed checkpoint has remaining steps."));
        }
        let mut seen_indices = BTreeSet::new();
        for receipt in &self.completed_steps {
            if (receipt.step_index as usize) >= self.steps.len()
                || !seen_indices.insert(receipt.step_index)
            {
                return Err(corrupt("Duplicate or out-of-range completed step index."));
            }
            if receipt.evidence.len() > MAX_EVIDENCE_PER_STEP {
                return Err(corrupt("Completed step evidence exceeds bounds."));
            }
        }
        Ok(())
    }

    /// Return the next pending `(step_index, &StepSpec)` if any steps remain.
    pub fn next_pending_step(&self) -> Option<(u32, &StepSpec)> {
        self.steps
            .get(self.next_step_index as usize)
            .map(|spec| (self.next_step_index, spec))
    }

    /// True if a completion receipt exists for `step_index`.
    pub fn is_step_completed(&self, step_index: u32) -> bool {
        self.completed_steps
            .iter()
            .any(|s| s.step_index == step_index)
    }

    /// True if `effect_key` has been recorded in the durable replay fence.
    pub fn is_effect_committed(&self, effect_key: &str) -> bool {
        self.committed_effect_keys.iter().any(|k| k == effect_key)
    }

    /// Derive a lightweight `JobSummary` projection from this checkpoint.
    pub fn summary(&self) -> JobSummary {
        JobSummary {
            job_id: self.job_id,
            attempt: self.attempt,
            checkpoint_seq: self.checkpoint_seq,
            goal: self.goal.clone(),
            workspace_label: self.workspace_label.clone(),
            workspace_fingerprint: self.workspace_fingerprint.clone(),
            state: self.state,
            completed_steps: self.completed_steps.len() as u32,
            total_steps: self.steps.len() as u32,
            current_step_label: self.next_pending_step().map(|(_, s)| s.label.clone()),
            last_progress_message: self.last_progress_message.clone(),
            interruption_reason: self.interruption_reason,
            result_summary: self.result_summary.clone(),
            failure_reason: self.failure_reason.clone(),
            resumable: self.state.is_resumable(),
            updated_at_epoch_secs: self.updated_at_epoch_secs,
        }
    }
}

/// Versioned, SHA-256-sealed on-disk wrapper around a `JobCheckpoint`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointEnvelope {
    pub schema_version: u32,
    pub sha256: String,
    pub payload_json: String,
}

#[derive(Deserialize)]
struct EnvelopeHeader {
    schema_version: u32,
}

impl CheckpointEnvelope {
    /// Validate and seal a `JobCheckpoint` with a SHA-256 digest over its serialized JSON payload.
    pub fn seal(checkpoint: &JobCheckpoint) -> ContractResult<Self> {
        checkpoint.validate()?;
        let payload_json =
            serde_json::to_string(checkpoint).map_err(|e| ContinuityError::PersistenceFailure {
                detail: format!("Failed to serialize checkpoint payload: {e}"),
            })?;
        let sha256 = crate::hash_bytes(payload_json.as_bytes());
        Ok(Self {
            schema_version: checkpoint.schema_version,
            sha256,
            payload_json,
        })
    }

    /// Serialize the sealed envelope to bounded JSON bytes.
    pub fn to_json_bytes(&self) -> ContractResult<Vec<u8>> {
        let bytes = serde_json::to_vec(self).map_err(|e| ContinuityError::PersistenceFailure {
            detail: format!("Failed to serialize checkpoint envelope: {e}"),
        })?;
        if bytes.len() > MAX_CHECKPOINT_BYTES {
            return Err(ContinuityError::PersistenceFailure {
                detail: format!(
                    "Serialized checkpoint exceeds maximum allowed size ({MAX_CHECKPOINT_BYTES} bytes)."
                ),
            });
        }
        Ok(bytes)
    }

    /// Parse, version-check, integrity-verify, and validate a serialized checkpoint envelope.
    pub fn open_json_bytes(bytes: &[u8]) -> ContractResult<JobCheckpoint> {
        if bytes.len() > MAX_CHECKPOINT_BYTES {
            return Err(ContinuityError::CheckpointCorrupt {
                job_id: None,
                detail: format!(
                    "Checkpoint exceeds maximum allowed size ({MAX_CHECKPOINT_BYTES} bytes)."
                ),
            });
        }
        let header: EnvelopeHeader =
            serde_json::from_slice(bytes).map_err(|e| ContinuityError::CheckpointCorrupt {
                job_id: None,
                detail: format!("Malformed checkpoint envelope JSON: {e}"),
            })?;
        if header.schema_version != CHECKPOINT_SCHEMA_VERSION {
            return Err(ContinuityError::CheckpointIncompatibleVersion {
                job_id: None,
                found: header.schema_version,
                supported: CHECKPOINT_SCHEMA_VERSION,
            });
        }
        let envelope: Self =
            serde_json::from_slice(bytes).map_err(|e| ContinuityError::CheckpointCorrupt {
                job_id: None,
                detail: format!("Incomplete checkpoint envelope: {e}"),
            })?;
        let actual_sha = crate::hash_bytes(envelope.payload_json.as_bytes());
        if actual_sha != envelope.sha256 {
            return Err(ContinuityError::CheckpointCorrupt {
                job_id: None,
                detail: "Checkpoint SHA-256 digest mismatch (tampered or truncated).".into(),
            });
        }
        let checkpoint: JobCheckpoint =
            serde_json::from_str(&envelope.payload_json).map_err(|e| {
                ContinuityError::CheckpointCorrupt {
                    job_id: None,
                    detail: format!("Malformed checkpoint payload JSON: {e}"),
                }
            })?;
        if checkpoint.schema_version != envelope.schema_version {
            return Err(ContinuityError::CheckpointIncompatibleVersion {
                job_id: Some(checkpoint.job_id),
                found: checkpoint.schema_version,
                supported: CHECKPOINT_SCHEMA_VERSION,
            });
        }
        checkpoint.validate()?;
        Ok(checkpoint)
    }
}

/// Structured result of an interrupt, cancel, or resume control request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlOutcome {
    pub disposition: ControlDisposition,
    pub summary: JobSummary,
    pub skipped_completed_steps: u32,
    pub message: String,
}

/// Event kind emitted asynchronously by a `ContinuityBackend`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProgressEventKind {
    Started,
    StepStarted {
        step_index: u32,
        step_id: String,
    },
    StepCompleted {
        step_index: u32,
        step_id: String,
        effect_committed: bool,
    },
    CheckpointSaved {
        checkpoint_seq: u64,
    },
    InterruptRequested,
    Interrupted {
        reason: InterruptionReason,
    },
    ApprovalRequired {
        summary: String,
    },
    Resumed {
        from_step_index: u32,
        skipped_completed_steps: u32,
    },
    Recovered {
        prior_state: JobState,
    },
    Cancelled,
    Completed,
    Failed {
        reason: String,
    },
}

impl ProgressEventKind {
    /// True for milestone transitions that should be spoken when voice is idle.
    pub fn speak_by_default(&self) -> bool {
        matches!(
            self,
            Self::Interrupted { .. }
                | Self::ApprovalRequired { .. }
                | Self::Cancelled
                | Self::Completed
                | Self::Failed { .. }
        )
    }
}

/// Monotonically ordered progress update emitted by a `ContinuityBackend`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobProgressEvent {
    pub job_id: JobId,
    pub attempt: AttemptId,
    pub seq: u64,
    pub timestamp_epoch_secs: u64,
    pub state: JobState,
    pub kind: ProgressEventKind,
    pub completed_steps: u32,
    pub total_steps: u32,
    pub current_step_label: Option<String>,
    pub checkpoint_seq: u64,
    pub resumable: bool,
    pub message: String,
}

impl JobProgressEvent {
    /// True when `(self.attempt, self.seq)` is strictly newer than `(last_attempt, last_seq)`.
    pub fn is_newer_than(&self, last_attempt: AttemptId, last_seq: u64) -> bool {
        (self.attempt, self.seq) > (last_attempt, last_seq)
    }
}

/// Metadata describing one unreadable or incompatible checkpoint moved to quarantine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuarantinedCheckpoint {
    pub original_filename: String,
    pub quarantine_filename: Option<String>,
    pub reason: String,
}

/// Startup recovery summary produced when a `ContinuityBackend` opens a profile.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryReport {
    pub recovered_interrupted: Vec<JobId>,
    pub loaded_intact: Vec<JobId>,
    pub quarantined: Vec<QuarantinedCheckpoint>,
}

/// Compact hint projected onto BurnOS's existing `orb::State`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OrbContinuityHint {
    pub active_jobs: usize,
    pub interrupted_jobs: usize,
    pub awaiting_approval: bool,
    pub progress_percent: Option<u8>,
    pub working_ring: bool,
    pub recent_failure: bool,
}

/// Typed error surface shared between continuity backend and assistant layers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContinuityError {
    InvalidJobId(u64),
    JobNotFound(JobId),
    AmbiguousSelection {
        matching_ids: Vec<JobId>,
    },
    InvalidTransition {
        job_id: JobId,
        from: JobState,
        to: JobState,
        action: &'static str,
    },
    NotResumable {
        job_id: JobId,
        state: JobState,
    },
    WorkspaceMismatch {
        job_id: JobId,
        expected: String,
        actual: String,
    },
    InvalidRequest(String),
    ConcurrentConflict {
        job_id: JobId,
        detail: String,
    },
    CheckpointCorrupt {
        job_id: Option<JobId>,
        detail: String,
    },
    CheckpointIncompatibleVersion {
        job_id: Option<JobId>,
        found: u32,
        supported: u32,
    },
    DuplicateEffectPrevented {
        job_id: JobId,
        effect_key: String,
    },
    ApprovalRequired {
        job_id: JobId,
        step_id: String,
        summary: String,
    },
    CapacityExceeded {
        max_active: usize,
    },
    PersistenceFailure {
        detail: String,
    },
    ExecutionFailure {
        detail: String,
    },
}

impl fmt::Display for ContinuityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidJobId(id) => write!(f, "Invalid job ID {id}: job IDs start at 1."),
            Self::JobNotFound(id) => write!(f, "Job {id} not found."),
            Self::AmbiguousSelection { matching_ids } => {
                let ids: Vec<String> = matching_ids.iter().map(ToString::to_string).collect();
                write!(f, "Multiple jobs match: {}.", ids.join(", "))
            }
            Self::InvalidTransition {
                job_id,
                from,
                to,
                action,
            } => write!(
                f,
                "Cannot {action} job {job_id}: invalid transition from {} to {}.",
                from.label(),
                to.label()
            ),
            Self::NotResumable { job_id, state } => {
                write!(
                    f,
                    "Job {job_id} is {} and cannot be resumed.",
                    state.label().to_lowercase()
                )
            }
            Self::WorkspaceMismatch { job_id, .. } => {
                write!(f, "Job {job_id} belongs to a different workspace.")
            }
            Self::InvalidRequest(msg) => write!(f, "{msg}"),
            Self::ConcurrentConflict { job_id, detail } => {
                write!(f, "Concurrent conflict for job {job_id}: {detail}")
            }
            Self::CheckpointCorrupt { job_id, detail } => match job_id {
                Some(id) => write!(f, "Checkpoint for job {id} is corrupt: {detail}"),
                None => write!(f, "Checkpoint is corrupt: {detail}"),
            },
            Self::CheckpointIncompatibleVersion {
                job_id,
                found,
                supported,
            } => match job_id {
                Some(id) => write!(
                    f,
                    "Job {id} checkpoint schema v{found} is incompatible with supported v{supported}."
                ),
                None => write!(
                    f,
                    "Checkpoint schema v{found} is incompatible with supported v{supported}."
                ),
            },
            Self::DuplicateEffectPrevented { job_id, effect_key } => write!(
                f,
                "Blocked duplicate side effect '{effect_key}' for job {job_id}."
            ),
            Self::ApprovalRequired {
                job_id,
                step_id,
                summary,
            } => write!(
                f,
                "Job {job_id} step '{step_id}' requires approval: {summary}"
            ),
            Self::CapacityExceeded { max_active } => {
                write!(f, "Maximum active jobs ({max_active}) reached.")
            }
            Self::PersistenceFailure { detail } => {
                write!(f, "Checkpoint persistence failed: {detail}")
            }
            Self::ExecutionFailure { detail } => write!(f, "Job execution failed: {detail}"),
        }
    }
}

impl std::error::Error for ContinuityError {}

/// Validate whether transitioning `job_id` from `from` to `to` under `action` is legal.
pub fn validate_transition(
    job_id: JobId,
    from: JobState,
    to: JobState,
    action: &'static str,
) -> ContractResult<()> {
    use JobState::*;
    let legal = matches!(
        (from, to),
        (
            Queued,
            Running | Interrupting | Interrupted | AwaitingApproval | Cancelled | Failed
        ) | (
            Running,
            Interrupting | Interrupted | AwaitingApproval | Cancelled | Completed | Failed
        ) | (Interrupting, Interrupted | Cancelled | Completed | Failed)
            | (
                Interrupted,
                Queued | Running | AwaitingApproval | Cancelled | Failed
            )
            | (
                AwaitingApproval,
                Queued | Running | Interrupting | Interrupted | Cancelled | Failed
            )
    );
    if legal {
        Ok(())
    } else {
        Err(ContinuityError::InvalidTransition {
            job_id,
            from,
            to,
            action,
        })
    }
}

/// Resolve a `JobSelector` unambiguously against workspace-scoped `jobs`.
pub fn select_job<'a>(
    jobs: &'a [JobSummary],
    selector: &JobSelector,
) -> ContractResult<&'a JobSummary> {
    match selector {
        JobSelector::Explicit(id) => jobs
            .iter()
            .find(|j| j.job_id == *id)
            .ok_or(ContinuityError::JobNotFound(*id)),
        JobSelector::CurrentActive => {
            let matches: Vec<&JobSummary> = jobs.iter().filter(|j| j.state.is_active()).collect();
            resolve_unique(matches, "No active job is running. Say show jobs.")
        }
        JobSelector::LatestResumable => {
            let matches: Vec<&JobSummary> = jobs
                .iter()
                .filter(|j| j.state.is_resumable() && j.resumable)
                .collect();
            resolve_unique(
                matches,
                "No paused job is waiting to resume. Say show jobs.",
            )
        }
        JobSelector::ByGoalQuery(query) => {
            let needle = query.trim().to_ascii_lowercase();
            if needle.is_empty() {
                return Err(ContinuityError::InvalidRequest(
                    "Say a job number or name, or say show jobs.".into(),
                ));
            }
            let matches: Vec<&JobSummary> = jobs
                .iter()
                .filter(|j| j.goal.to_ascii_lowercase().contains(&needle))
                .collect();
            resolve_unique(
                matches,
                &format!("No job matches '{}'. Say show jobs.", query.trim()),
            )
        }
    }
}

fn resolve_unique<'a>(
    matches: Vec<&'a JobSummary>,
    empty_msg: &str,
) -> ContractResult<&'a JobSummary> {
    match matches.as_slice() {
        [] => Err(ContinuityError::InvalidRequest(empty_msg.into())),
        [only] => Ok(*only),
        many => {
            let mut matching_ids: Vec<JobId> = many.iter().map(|j| j.job_id).collect();
            matching_ids.sort();
            Err(ContinuityError::AmbiguousSelection { matching_ids })
        }
    }
}

/// Derive a compact `OrbContinuityHint` from cached workspace-scoped `JobSummary` entries.
pub fn derive_orb_hint(jobs: &[JobSummary], focused: Option<JobId>) -> OrbContinuityHint {
    let active_jobs = jobs.iter().filter(|j| j.state.is_active()).count();
    let interrupted_jobs = jobs
        .iter()
        .filter(|j| j.state == JobState::Interrupted)
        .count();
    let awaiting_approval = jobs.iter().any(|j| j.state == JobState::AwaitingApproval);
    let working_ring = jobs.iter().any(|j| {
        matches!(
            j.state,
            JobState::Queued | JobState::Running | JobState::Interrupting
        )
    });
    let recent_failure = jobs.iter().any(|j| j.state == JobState::Failed);

    let focus = focused
        .and_then(|id| jobs.iter().find(|j| j.job_id == id))
        .filter(|j| j.state.is_active() || j.state == JobState::Interrupted)
        .or_else(|| {
            jobs.iter()
                .filter(|j| j.state.is_active())
                .max_by_key(|j| (j.updated_at_epoch_secs, j.job_id))
        })
        .or_else(|| focused.and_then(|id| jobs.iter().find(|j| j.job_id == id)));

    OrbContinuityHint {
        active_jobs,
        interrupted_jobs,
        awaiting_approval,
        progress_percent: focus.map(JobSummary::progress_percent),
        working_ring,
        recent_failure,
    }
}

/// Directory storing active and completed sealed job checkpoints under a BurnOS profile.
pub fn checkpoints_dir(profile_dir: &Path) -> PathBuf {
    profile_dir.join("continuity").join("checkpoints")
}

/// Directory storing quarantined corrupt or incompatible checkpoint files.
pub fn quarantine_dir(profile_dir: &Path) -> PathBuf {
    profile_dir.join("continuity").join("quarantine")
}

/// Canonical filename for a job's sealed checkpoint (`job-00000000000000000001.json`).
pub fn checkpoint_file_path(profile_dir: &Path, job_id: JobId) -> PathBuf {
    checkpoints_dir(profile_dir).join(format!("job-{:020}.json", job_id.get()))
}

/// Collision-free temporary `.partial` path in the same parent directory as `target`.
pub fn temp_checkpoint_path(target: &Path) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let name = target
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("checkpoint.json");
    target.with_file_name(format!("{name}.{}.{seq}.partial", std::process::id()))
}

/// Target path inside `quarantine_dir` for a corrupt/incompatible checkpoint file.
pub fn quarantine_file_path(profile_dir: &Path, original_name: &str, stamp: u64) -> PathBuf {
    let safe_name: String = original_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = safe_name.trim_matches('.');
    let leaf = if trimmed.is_empty() {
        "corrupt"
    } else {
        trimmed
    };
    quarantine_dir(profile_dir).join(format!("{stamp}-{leaf}.quarantine"))
}

/// Normalize a path string across macOS and Windows (`\\?\`, `\` vs `/`, trailing slashes,
/// Windows drive-letter casing) and hash to a 64-character lowercase hex SHA-256 fingerprint.
pub fn normalize_workspace_fingerprint_str(raw: &str) -> String {
    let mut s = raw.trim().replace('\\', "/");
    if let Some(rest) = s.strip_prefix("//?/UNC/") {
        s = format!("//{rest}");
    } else if let Some(rest) = s.strip_prefix("//?/") {
        s = rest.to_owned();
    }
    let unc = s.starts_with("//");
    let mut collapsed = String::with_capacity(s.len());
    let mut prev_slash = false;
    for (idx, ch) in s.chars().enumerate() {
        if ch == '/' {
            if !prev_slash || (unc && idx == 1) {
                collapsed.push('/');
            }
            prev_slash = true;
        } else {
            collapsed.push(ch);
            prev_slash = false;
        }
    }
    let is_windows_drive = collapsed.len() >= 2
        && collapsed.as_bytes()[0].is_ascii_alphabetic()
        && collapsed.as_bytes()[1] == b':';
    let min_len = if is_windows_drive {
        3
    } else if unc {
        2
    } else {
        1
    };
    while collapsed.len() > min_len && collapsed.ends_with('/') {
        collapsed.pop();
    }
    if is_windows_drive {
        collapsed = collapsed.to_ascii_lowercase();
    }
    crate::hash_bytes(collapsed.as_bytes())
}

/// Normalize a filesystem `Path` into a 64-character hex workspace fingerprint.
pub fn normalize_workspace_fingerprint(path: &Path) -> String {
    normalize_workspace_fingerprint_str(&path.to_string_lossy())
}

/// Shared trait implemented by durable and synthetic test continuity backends.
pub trait ContinuityBackend: Send + Sync {
    fn start_job(&self, req: StartJobRequest) -> ContractResult<JobSummary>;
    fn job_status(&self, job_id: JobId) -> ContractResult<JobSummary>;
    fn load_checkpoint(&self, job_id: JobId) -> ContractResult<JobCheckpoint>;
    fn list_jobs(&self, filter: JobListFilter) -> ContractResult<Vec<JobSummary>>;
    fn interrupt_job(&self, job_id: JobId) -> ContractResult<ControlOutcome>;
    fn cancel_job(&self, job_id: JobId) -> ContractResult<ControlOutcome>;
    fn resume_job(&self, job_id: JobId, req: ResumeJobRequest) -> ContractResult<ControlOutcome>;
    fn poll_events(&self) -> Vec<JobProgressEvent>;
    fn recovery_report(&self) -> RecoveryReport;
}

impl<B: ContinuityBackend + ?Sized> ContinuityBackend for Arc<B> {
    fn start_job(&self, req: StartJobRequest) -> ContractResult<JobSummary> {
        (**self).start_job(req)
    }

    fn job_status(&self, job_id: JobId) -> ContractResult<JobSummary> {
        (**self).job_status(job_id)
    }

    fn load_checkpoint(&self, job_id: JobId) -> ContractResult<JobCheckpoint> {
        (**self).load_checkpoint(job_id)
    }

    fn list_jobs(&self, filter: JobListFilter) -> ContractResult<Vec<JobSummary>> {
        (**self).list_jobs(filter)
    }

    fn interrupt_job(&self, job_id: JobId) -> ContractResult<ControlOutcome> {
        (**self).interrupt_job(job_id)
    }

    fn cancel_job(&self, job_id: JobId) -> ContractResult<ControlOutcome> {
        (**self).cancel_job(job_id)
    }

    fn resume_job(&self, job_id: JobId, req: ResumeJobRequest) -> ContractResult<ControlOutcome> {
        (**self).resume_job(job_id, req)
    }

    fn poll_events(&self) -> Vec<JobProgressEvent> {
        (**self).poll_events()
    }

    fn recovery_report(&self) -> RecoveryReport {
        (**self).recovery_report()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_req() -> StartJobRequest {
        StartJobRequest {
            goal: "Inspect fictional project".into(),
            workspace_label: "Synthetic".into(),
            workspace_fingerprint: normalize_workspace_fingerprint_str("/tmp/synthetic"),
            steps: vec![
                StepSpec {
                    step_id: "step-1".into(),
                    label: "List files".into(),
                    effect_kind: EffectKind::ReadOnly,
                    effect_key: None,
                    requires_approval: false,
                    payload: serde_json::json!({"op": "list"}),
                },
                StepSpec {
                    step_id: "step-2".into(),
                    label: "Write summary".into(),
                    effect_kind: EffectKind::WorkspaceMutation,
                    effect_key: Some("write:summary.md:v1".into()),
                    requires_approval: true,
                    payload: serde_json::json!({"op": "write_file", "path": "summary.md"}),
                },
            ],
        }
    }

    #[test]
    fn ids_reject_zero_and_increment_monotonically() {
        assert_eq!(JobId::new(0), Err(ContinuityError::InvalidJobId(0)));
        assert_eq!(JobId::new(7).unwrap().get(), 7);
        assert!(AttemptId::new(0).is_err());
        assert_eq!(AttemptId::INITIAL.next().unwrap().get(), 2);
    }

    #[test]
    fn checkpoint_envelope_seals_verifies_and_detects_tamper_and_version_mismatch() {
        let cp =
            JobCheckpoint::initial(JobId::new(1).unwrap(), &sample_req(), 1_700_000_000).unwrap();
        let env = CheckpointEnvelope::seal(&cp).unwrap();
        let bytes = env.to_json_bytes().unwrap();
        assert_eq!(CheckpointEnvelope::open_json_bytes(&bytes).unwrap(), cp);

        let tampered = String::from_utf8(bytes.clone())
            .unwrap()
            .replace("Inspect fictional project", "Tampered fictional project");
        assert!(matches!(
            CheckpointEnvelope::open_json_bytes(tampered.as_bytes()),
            Err(ContinuityError::CheckpointCorrupt { .. })
        ));

        let mut future = env;
        future.schema_version = CHECKPOINT_SCHEMA_VERSION + 5;
        let future_bytes = serde_json::to_vec(&future).unwrap();
        assert!(matches!(
            CheckpointEnvelope::open_json_bytes(&future_bytes),
            Err(ContinuityError::CheckpointIncompatibleVersion {
                found,
                supported: CHECKPOINT_SCHEMA_VERSION,
                ..
            }) if found == CHECKPOINT_SCHEMA_VERSION + 5
        ));
    }

    #[test]
    fn state_transitions_enforce_terminal_immutability() {
        let id = JobId::new(1).unwrap();
        assert!(validate_transition(id, JobState::Queued, JobState::Running, "run").is_ok());
        assert!(
            validate_transition(id, JobState::Running, JobState::Interrupting, "interrupt").is_ok()
        );
        assert!(
            validate_transition(id, JobState::Interrupting, JobState::Interrupted, "pause").is_ok()
        );
        assert!(validate_transition(id, JobState::Interrupted, JobState::Queued, "resume").is_ok());
        assert!(
            validate_transition(
                id,
                JobState::AwaitingApproval,
                JobState::Cancelled,
                "cancel"
            )
            .is_ok()
        );
        for terminal in [JobState::Cancelled, JobState::Completed, JobState::Failed] {
            for target in [
                JobState::Queued,
                JobState::Running,
                JobState::Interrupted,
                JobState::Cancelled,
            ] {
                assert!(validate_transition(id, terminal, target, "transition").is_err());
            }
        }
    }

    #[test]
    fn workspace_fingerprint_normalizes_mac_and_windows_paths() {
        assert_eq!(
            normalize_workspace_fingerprint_str(r"\\?\C:\Users\Demo\Alpha\"),
            normalize_workspace_fingerprint_str("c:/users/demo/alpha")
        );
        assert_eq!(
            normalize_workspace_fingerprint_str("/tmp//demo///"),
            normalize_workspace_fingerprint_str("/tmp/demo")
        );
        assert_ne!(
            normalize_workspace_fingerprint_str("/tmp/demo-a"),
            normalize_workspace_fingerprint_str("/tmp/demo-b")
        );
    }

    #[test]
    fn select_job_enforces_unambiguous_resolution() {
        let mut s1 = JobCheckpoint::initial(JobId::new(1).unwrap(), &sample_req(), 10)
            .unwrap()
            .summary();
        s1.state = JobState::Running;
        let mut s2 = JobCheckpoint::initial(JobId::new(2).unwrap(), &sample_req(), 20)
            .unwrap()
            .summary();
        s2.state = JobState::Running;
        assert!(matches!(
            select_job(&[s1.clone(), s2.clone()], &JobSelector::CurrentActive),
            Err(ContinuityError::AmbiguousSelection { matching_ids })
                if matching_ids == vec![JobId::new(1).unwrap(), JobId::new(2).unwrap()]
        ));
        assert_eq!(
            select_job(&[s1.clone(), s2], &JobSelector::Explicit(s1.job_id))
                .unwrap()
                .job_id,
            s1.job_id
        );
    }
}
