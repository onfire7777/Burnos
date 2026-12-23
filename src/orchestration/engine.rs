//! Bounded cross-step workflow orchestration engine with voice-directed flow
//! control, priority interruption handling, and deterministic recovery.
//!
//! Coordinates multi-step [`WorkflowPlan`] execution strictly behind the
//! object-safe orchestration ports ([`BrowserAdapter`], [`DesktopAppAdapter`],
//! [`Clock`], [`EventSource`]) and the verification subsystem without any live
//! desktop, browser, I/O, or platform runtime access.
//!
//! Core invariants enforced by [`WorkflowEngine`]:
//! - One immutable admitted [`WorkflowPlan`] and one shared [`Budget`] across
//!   all pauses, clarifications, retargets, and recoveries (never reset).
//! - [`Charge::FinishStep`] releases step-local deadlines before inter-step
//!   waiting while the run-wide `workflow_ms` and transition limits continue.
//! - Every observation and dispatch records a unique, strictly increasing
//!   [`OperationId`] under the active [`Scope`].
//! - Priority interruption handling (`Stop` > `Cancel` > others) at every safe
//!   point; `Stop` and `Cancel` preempt even if budget is exhausted.
//! - Mutating actions always require fresh, single-use owner approval via
//!   [`ReviewDecision`], revalidated immediately before dispatch. Receipts are
//!   never treated as proof, uncertain inputs are never retried, background
//!   delivery is never promoted to foreground, and clarification never grants
//!   consent.

use super::{
    Action, AdapterError, AppAction, AuditEvent, AuditKind, AuditSink, BoundViolation,
    BrowserAction, BrowserAdapter, Budget, Charge, Clock, Delivery, DesktopAppAdapter,
    DispatchReceipt, DispatchRequest, DispatchStatus, EventSource, Expectation, GuardReport,
    Interruption, InterruptionSignal, LoadState, MAX_STEPS, Mismatch, Observation,
    ObservationError, ObserveRequest, OperationId, PlanError, Precondition, REVIEW_MS,
    RecoveryPolicy, ReviewId, Scope, SlotId, Snapshot, SnapshotId, StepStatus, Surface,
    SurfacePort, Target, UtteranceId, VerificationHost, VerificationOutcome, VerificationReason,
    VerificationResult, Window, WorkflowPlan, WorkflowStep, capture_observation,
    check_cross_step_handoff, check_precondition, diff_snapshots, evaluate_post_action,
    revalidate_before_dispatch, verify_after_dispatch,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::num::NonZeroU16;

const DEFAULT_SIGNAL_DRAIN: u16 = 16;
const MAX_SIGNAL_DRAIN_CAP: u16 = 16;
const DEFAULT_PENDING_QUEUE: u16 = 8;
const MAX_PENDING_QUEUE_CAP: u16 = 16;

/// Borrowed runtime ports for multi-surface workflow execution.
///
/// Supports coordinated workflows spanning browser and desktop application
/// contexts behind the object-safe adapter traits.
pub struct EngineHost<'a> {
    pub browser: Option<&'a mut dyn BrowserAdapter>,
    pub desktop: Option<&'a mut dyn DesktopAppAdapter>,
    pub clock: &'a dyn Clock,
    pub events: Option<&'a mut dyn EventSource>,
}

/// Optional compensating action defined for a 1-based plan step.
///
/// Compensation is always proposed as a separate owner-reviewed checkpoint and
/// is never executed automatically or treated as implied consent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompensationSpec {
    pub for_step: NonZeroU16,
    pub action: Action,
    pub delivery: Delivery,
    pub require: Precondition,
    pub expect: Expectation,
}

impl CompensationSpec {
    fn as_workflow_step(self) -> WorkflowStep {
        WorkflowStep {
            action: self.action,
            delivery: self.delivery,
            require: self.require,
            expect: self.expect,
            recovery: RecoveryPolicy::Halt,
        }
    }
}

/// Optional static configuration supplied alongside an immutable [`WorkflowPlan`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EngineOptions {
    /// Optional compensating steps keyed by 1-based plan step index.
    pub compensations: Vec<CompensationSpec>,
    /// One-based steps observing an independently requested app launch
    /// (uses [`Window::Launch`] instead of [`Window::Input`]).
    pub launch_window_steps: BTreeSet<NonZeroU16>,
    /// Maximum ready signals drained per safe point (`1..=16`).
    pub max_signals_per_drain: u16,
    /// Maximum queued `Steer` or `Enqueue` utterances retained (`1..=16`).
    pub max_pending_queue: u16,
}

impl Default for EngineOptions {
    fn default() -> Self {
        Self {
            compensations: Vec::new(),
            launch_window_steps: BTreeSet::new(),
            max_signals_per_drain: DEFAULT_SIGNAL_DRAIN,
            max_pending_queue: DEFAULT_PENDING_QUEUE,
        }
    }
}

/// Active safe-point phase of [`WorkflowEngine`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Before step 1 or between settled steps (`step_deadline` is released).
    BetweenSteps,
    /// Step started; ready to capture pre-action state observation.
    PreObserve,
    /// Pre-action guards passed; waiting for fresh owner review/approval.
    AwaitingApproval,
    /// Owner approved; ready to freshly revalidate and dispatch the action.
    ReadyToDispatch,
    /// Action dispatched; verifying post-action convergence within [`Window`].
    AwaitingVerification,
    /// Paused at a clarification checkpoint due to ambiguity or drift.
    AwaitingClarification,
    /// Waiting for fresh owner approval of a separate recovery proposal.
    AwaitingRecoveryApproval,
    /// Recovery proposal approved or active; executing bounded recovery.
    MidRecovery,
    /// Paused by a matching-scope `Pause` signal; resumes on new-generation `Resume`.
    Paused,
    /// Interrupted by `BargeIn` or `Retarget`; awaiting host/user resolution.
    Interrupted,
    /// All steps in the admitted plan completed.
    Completed,
    /// Terminated cleanly by stop, cancel, failure, compensation, or bound exhaustion.
    Halted,
}

/// Per-step execution summary tracked without storing user text or raw values.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepRecord {
    pub step: NonZeroU16,
    pub target: Target,
    pub status: StepStatus,
    pub skipped: bool,
    pub last_snapshot: Option<SnapshotId>,
    pub dispatch_status: Option<DispatchStatus>,
    pub verification: Option<VerificationResult>,
    pub verification_reason: Option<VerificationReason>,
    pub recoveries_used: u16,
}

/// Owner review checkpoint emitted before any mutating step is dispatched.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalRequest {
    pub scope: Scope,
    pub step: NonZeroU16,
    pub operation: OperationId,
    pub target: Target,
    pub action: Action,
    pub delivery: Delivery,
    pub snapshot: SnapshotId,
    pub proposed_ms: u64,
    pub deadline_ms: u64,
}

/// Owner response to an [`ApprovalRequest`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ReviewDecision {
    Approved {
        scope: Scope,
        step: NonZeroU16,
        review: ReviewId,
        proposed_ms: u64,
        expected_snapshot: SnapshotId,
    },
    Denied {
        scope: Scope,
        step: NonZeroU16,
    },
}

/// Clarification checkpoint emitted when observation or verification is ambiguous
/// or drifted under [`RecoveryPolicy::Clarify`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClarificationRequest {
    pub scope: Scope,
    pub step: NonZeroU16,
    pub target: Target,
    pub post_dispatch: bool,
    pub snapshot: Option<SnapshotId>,
    pub result: VerificationResult,
    pub reason: Option<VerificationReason>,
}

/// User response to a [`ClarificationRequest`].
///
/// Clarification never grants consent for a mutating action.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ClarificationDecision {
    /// Re-observe fresh state (pre-action re-check or post-dispatch read-only reconciliation).
    Reobserve { scope: Scope, step: NonZeroU16 },
    /// Explicitly skip the ambiguous step and proceed to the next step.
    SkipStep { scope: Scope, step: NonZeroU16 },
    /// Halt the workflow cleanly.
    Abort { scope: Scope, step: NonZeroU16 },
}

/// Separate recovery action proposed to the owner for fresh approval.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum RecoveryProposal {
    /// Separate foreground refocus proposal (`FocusWindow` or `SelectTab`).
    Refocus {
        scope: Scope,
        step: NonZeroU16,
        target: Target,
        action: Action,
        for_reconciliation: bool,
        snapshot: Option<SnapshotId>,
        proposed_ms: u64,
        deadline_ms: u64,
    },
    /// Defined compensating/rollback step proposal for a failed or uncertain step.
    Compensate {
        scope: Scope,
        step: NonZeroU16,
        spec: CompensationSpec,
        snapshot: Option<SnapshotId>,
        proposed_ms: u64,
        deadline_ms: u64,
    },
}

impl RecoveryProposal {
    pub fn scope(&self) -> Scope {
        match *self {
            Self::Refocus { scope, .. } | Self::Compensate { scope, .. } => scope,
        }
    }

    pub fn step(&self) -> NonZeroU16 {
        match *self {
            Self::Refocus { step, .. } | Self::Compensate { step, .. } => step,
        }
    }

    pub fn snapshot(&self) -> Option<SnapshotId> {
        match *self {
            Self::Refocus { snapshot, .. } | Self::Compensate { snapshot, .. } => snapshot,
        }
    }

    pub fn proposed_ms(&self) -> u64 {
        match *self {
            Self::Refocus { proposed_ms, .. } | Self::Compensate { proposed_ms, .. } => proposed_ms,
        }
    }

    pub fn deadline_ms(&self) -> u64 {
        match *self {
            Self::Refocus { deadline_ms, .. } | Self::Compensate { deadline_ms, .. } => deadline_ms,
        }
    }
}

/// Context captured when `BargeIn` or `Retarget` interrupts the workflow.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InterruptContext {
    pub scope: Scope,
    pub signal: InterruptionSignal,
    pub interrupted_phase: Phase,
    pub active_step: Option<NonZeroU16>,
    pub in_flight_uncertain: bool,
    pub requested_target: Option<Target>,
}

/// Host/user resolution for an active [`Phase::Interrupted`] state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum InterruptionResolution {
    /// Continue the current immutable plan under the shared budget.
    ///
    /// If an action was already in-flight, performs read-only reconciliation
    /// rather than re-dispatching.
    ContinueCurrentPlan { scope: Scope },
    /// Advance to the next remaining step in the immutable plan matching `target`
    /// under the same shared budget.
    AdvanceToTargetStep { scope: Scope, target: Target },
    /// Abort the run cleanly.
    Abort { scope: Scope },
}

/// Terminal halt reason with actionable diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum HaltReason {
    Stopped(InterruptionSignal),
    Cancelled(InterruptionSignal),
    Interrupted(InterruptionSignal),
    GenerationOverflow,
    BudgetExhausted(BoundViolation),
    ApprovalDenied {
        step: NonZeroU16,
    },
    RecoveryDenied {
        step: NonZeroU16,
    },
    ClarificationAborted {
        step: NonZeroU16,
    },
    AdapterFault {
        step: NonZeroU16,
        fault: AdapterError,
    },
    PreconditionFailed {
        step: NonZeroU16,
        result: VerificationResult,
        reason: Option<VerificationReason>,
    },
    BackgroundPromotionForbidden {
        step: NonZeroU16,
    },
    DispatchRejected {
        step: NonZeroU16,
        fault: AdapterError,
    },
    VerificationFailed {
        step: NonZeroU16,
        result: VerificationResult,
        reason: Option<VerificationReason>,
    },
    RecoveryFailed {
        step: NonZeroU16,
        result: Option<VerificationResult>,
        reason: Option<VerificationReason>,
    },
    Compensated {
        step: NonZeroU16,
    },
    CompensationFailed {
        step: NonZeroU16,
        result: Option<VerificationResult>,
        reason: Option<VerificationReason>,
    },
}

/// Result of a single bounded tick or bounded run-until-wait call.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum TickOutcome {
    Progressed {
        scope: Scope,
        phase: Phase,
        step: Option<NonZeroU16>,
    },
    NeedsApproval(ApprovalRequest),
    NeedsClarification(ClarificationRequest),
    NeedsRecoveryApproval(RecoveryProposal),
    Paused {
        scope: Scope,
        step: Option<NonZeroU16>,
        in_flight_uncertain: bool,
    },
    Interrupted(InterruptContext),
    Completed {
        scope: Scope,
        steps_verified: u16,
        steps_skipped: u16,
    },
    Halted {
        scope: Scope,
        step: Option<NonZeroU16>,
        reason: HaltReason,
    },
}

/// Validation error when submitting an owner/user checkpoint decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum EngineInputError {
    WrongPhase {
        expected: Phase,
        actual: Phase,
    },
    WrongScope {
        expected: Scope,
        actual: Scope,
    },
    WrongStep {
        expected: NonZeroU16,
        actual: NonZeroU16,
    },
    SnapshotMismatch {
        expected: SnapshotId,
        actual: SnapshotId,
    },
    ReplayedReview(ReviewId),
    ReviewWindowExpired,
    RetargetNotInPlan(Target),
    BudgetExhausted(BoundViolation),
    Interrupted(InterruptionSignal),
}

/// Content-free diagnostic summary of engine state for reporting and UI status.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowStatusReport {
    pub scope: Scope,
    pub phase: Phase,
    pub usage: super::Usage,
    pub next_step_index: u16,
    pub total_steps: u16,
    pub active_step: Option<NonZeroU16>,
    pub pending_steers: u16,
    pub pending_enqueued: u16,
    pub halt_reason: Option<HaltReason>,
    pub steps: Vec<StepRecord>,
}

#[derive(Clone, Debug)]
struct PendingApprovalState {
    request: ApprovalRequest,
    approved_snapshot: Snapshot,
}

#[derive(Clone, Debug)]
struct ApprovedDispatchState {
    review: ReviewId,
    proposed_ms: u64,
    approved_snapshot: Snapshot,
}

#[derive(Clone, Debug)]
struct InFlightDispatchState {
    before: Observation,
    receipt: DispatchReceipt,
    window: Window,
}

#[derive(Clone, Debug)]
enum RecoveryState {
    PrepareRefocus {
        for_reconciliation: bool,
        in_flight: Option<InFlightDispatchState>,
    },
    PreActionRefocus {
        review: ReviewId,
        proposed_ms: u64,
        approved_snapshot: Option<Snapshot>,
        action: Action,
    },
    PostDispatchReobserve {
        before: Observation,
        receipt: DispatchReceipt,
    },
    PostDispatchRefocusAndReconcile {
        review: ReviewId,
        proposed_ms: u64,
        approved_snapshot: Option<Snapshot>,
        action: Action,
        before: Observation,
        receipt: DispatchReceipt,
    },
    PrepareCompensate {
        spec: CompensationSpec,
        orig_in_flight: Option<InFlightDispatchState>,
    },
    Compensate {
        spec: CompensationSpec,
        review: ReviewId,
        proposed_ms: u64,
        approved_snapshot: Snapshot,
        orig_in_flight: Option<InFlightDispatchState>,
    },
    PostCompensationReobserve {
        spec: CompensationSpec,
        before: Observation,
        receipt: DispatchReceipt,
    },
}

#[derive(Clone, Debug)]
struct PendingRecoveryState {
    proposal: RecoveryProposal,
    snapshot: Option<Snapshot>,
    in_flight: Option<InFlightDispatchState>,
}

#[derive(Clone, Debug)]
struct PendingClarificationState {
    request: ClarificationRequest,
    in_flight: Option<InFlightDispatchState>,
}

#[derive(Clone, Debug)]
enum ResumeTarget {
    BetweenSteps,
    PreObserve,
    PostDispatchReconcile(InFlightDispatchState),
    PrepareCompensate {
        spec: CompensationSpec,
        orig_in_flight: Option<InFlightDispatchState>,
    },
    PostCompensationReconcile {
        spec: CompensationSpec,
        before: Observation,
        receipt: DispatchReceipt,
    },
    AwaitingClarification(PendingClarificationState),
    AwaitingRecoveryApproval(PendingRecoveryState),
}

#[derive(Clone, Debug)]
struct PausedState {
    resume_target: ResumeTarget,
    in_flight_uncertain: bool,
}

#[derive(Clone, Debug)]
struct InterruptedState {
    context: InterruptContext,
    resume_target: ResumeTarget,
}

/// Bounded cross-step workflow state machine.
///
/// Owns an immutable admitted [`WorkflowPlan`] and a single non-deserializable
/// [`Budget`] shared across pauses, clarifications, retargets, and recovery.
#[derive(Debug)]
pub struct WorkflowEngine {
    plan: WorkflowPlan,
    options: EngineOptions,
    compensations: BTreeMap<NonZeroU16, CompensationSpec>,
    budget: Budget,
    scope: Scope,
    phase: Phase,
    next_step_index: usize,
    active_step: Option<NonZeroU16>,
    step_open: bool,
    step_records: Vec<StepRecord>,
    last_verified: Option<(usize, Observation)>,
    verified_slots: BTreeSet<SlotId>,
    consumed_reviews: BTreeSet<ReviewId>,
    pending_steers: VecDeque<UtteranceId>,
    pending_enqueued: VecDeque<UtteranceId>,
    pending_approval: Option<PendingApprovalState>,
    approved_dispatch: Option<ApprovedDispatchState>,
    in_flight: Option<InFlightDispatchState>,
    pending_clarification: Option<PendingClarificationState>,
    pending_recovery: Option<PendingRecoveryState>,
    mid_recovery: Option<RecoveryState>,
    paused: Option<PausedState>,
    interrupted: Option<InterruptedState>,
    halt_reason: Option<HaltReason>,
}

impl WorkflowEngine {
    /// Admit `plan` at `now_ms` with default [`EngineOptions`].
    pub fn start(plan: WorkflowPlan, now_ms: u64) -> Result<Self, PlanError> {
        Self::start_with_options(plan, EngineOptions::default(), now_ms)
    }

    /// Admit `plan` at `now_ms` with explicit [`EngineOptions`].
    pub fn start_with_options(
        plan: WorkflowPlan,
        options: EngineOptions,
        now_ms: u64,
    ) -> Result<Self, PlanError> {
        if !(1..=MAX_SIGNAL_DRAIN_CAP).contains(&options.max_signals_per_drain)
            || !(1..=MAX_PENDING_QUEUE_CAP).contains(&options.max_pending_queue)
            || options.compensations.len() > usize::from(MAX_STEPS)
        {
            return Err(PlanError::Bounds(BoundViolation::InvalidLimits));
        }

        let budget = plan.start(now_ms)?;
        let step_count = plan.steps.len() as u16;

        for &launch_step in &options.launch_window_steps {
            if launch_step.get() > step_count {
                return Err(PlanError::IncompatibleStep(launch_step.get()));
            }
        }

        let mut compensations = BTreeMap::new();
        for &spec in &options.compensations {
            if spec.for_step.get() > step_count {
                return Err(PlanError::IncompatibleStep(spec.for_step.get()));
            }
            if !compensation_compatible(spec) {
                return Err(PlanError::IncompatibleStep(spec.for_step.get()));
            }
            if compensations.insert(spec.for_step, spec).is_some() {
                return Err(PlanError::IncompatibleStep(spec.for_step.get()));
            }
        }

        let scope = plan.intent.scope;
        let step_records = (1u16..)
            .zip(&plan.steps)
            .map(|(idx, step)| StepRecord {
                step: NonZeroU16::new(idx).expect("1-based step index is non-zero"),
                target: step.action.target(),
                status: StepStatus::Proposed,
                skipped: false,
                last_snapshot: None,
                dispatch_status: None,
                verification: None,
                verification_reason: None,
                recoveries_used: 0,
            })
            .collect();

        Ok(Self {
            plan,
            options,
            compensations,
            budget,
            scope,
            phase: Phase::BetweenSteps,
            next_step_index: 0,
            active_step: None,
            step_open: false,
            step_records,
            last_verified: None,
            verified_slots: BTreeSet::new(),
            consumed_reviews: BTreeSet::new(),
            pending_steers: VecDeque::new(),
            pending_enqueued: VecDeque::new(),
            pending_approval: None,
            approved_dispatch: None,
            in_flight: None,
            pending_clarification: None,
            pending_recovery: None,
            mid_recovery: None,
            paused: None,
            interrupted: None,
            halt_reason: None,
        })
    }

    pub fn plan(&self) -> &WorkflowPlan {
        &self.plan
    }

    pub fn scope(&self) -> Scope {
        self.scope
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    pub fn budget(&self) -> &Budget {
        &self.budget
    }

    pub fn usage(&self) -> super::Usage {
        self.budget.usage()
    }

    pub fn active_step(&self) -> Option<NonZeroU16> {
        self.active_step
    }

    pub fn next_step_index(&self) -> usize {
        self.next_step_index
    }

    pub fn step_records(&self) -> &[StepRecord] {
        &self.step_records
    }

    pub fn pending_steers(&self) -> &VecDeque<UtteranceId> {
        &self.pending_steers
    }

    pub fn pending_enqueued(&self) -> &VecDeque<UtteranceId> {
        &self.pending_enqueued
    }

    pub fn take_steer(&mut self) -> Option<UtteranceId> {
        self.pending_steers.pop_front()
    }

    pub fn take_enqueued(&mut self) -> Option<UtteranceId> {
        self.pending_enqueued.pop_front()
    }

    pub fn halt_reason(&self) -> Option<HaltReason> {
        self.halt_reason
    }

    pub fn pending_approval(&self) -> Option<ApprovalRequest> {
        self.pending_approval.as_ref().map(|p| p.request)
    }

    pub fn pending_clarification(&self) -> Option<ClarificationRequest> {
        self.pending_clarification.as_ref().map(|p| p.request)
    }

    pub fn pending_recovery(&self) -> Option<RecoveryProposal> {
        self.pending_recovery.as_ref().map(|p| p.proposal)
    }

    pub fn interrupt_context(&self) -> Option<InterruptContext> {
        self.interrupted.as_ref().map(|i| i.context)
    }

    pub fn status_report(&self) -> WorkflowStatusReport {
        WorkflowStatusReport {
            scope: self.scope,
            phase: self.phase,
            usage: self.budget.usage(),
            next_step_index: self.next_step_index.min(usize::from(u16::MAX)) as u16,
            total_steps: self.plan.steps.len().min(usize::from(u16::MAX)) as u16,
            active_step: self.active_step,
            pending_steers: self.pending_steers.len().min(usize::from(u16::MAX)) as u16,
            pending_enqueued: self.pending_enqueued.len().min(usize::from(u16::MAX)) as u16,
            halt_reason: self.halt_reason,
            steps: self.step_records.clone(),
        }
    }

    /// Advance the state machine until it reaches a checkpoint waiting for
    /// external input or a terminal state (`Completed` / `Halted`).
    ///
    /// Bounded strictly by `max_transitions + 4` iterations so a misbehaving
    /// caller can never trigger an unbounded loop.
    pub fn run_until_wait(
        &mut self,
        host: &mut EngineHost<'_>,
        sink: &mut impl AuditSink,
    ) -> TickOutcome {
        let cap = usize::from(self.plan.bounds.max_transitions).saturating_add(4);
        for _ in 0..cap {
            let outcome = self.tick(host, sink);
            if !matches!(outcome, TickOutcome::Progressed { .. }) {
                return outcome;
            }
        }
        let now = host.clock.now_ms();
        self.halt(
            HaltReason::BudgetExhausted(BoundViolation::Transitions),
            now,
            sink,
        )
    }

    /// Execute one bounded safe-point transition of the workflow state machine.
    pub fn tick(&mut self, host: &mut EngineHost<'_>, sink: &mut impl AuditSink) -> TickOutcome {
        if let Some(terminal) = self.terminal_outcome() {
            return terminal;
        }

        let now = host.clock.now_ms();
        if let Some(outcome) = self.process_ready_signals(now, host, sink) {
            return outcome;
        }

        match self.phase {
            Phase::BetweenSteps => self.tick_between_steps(host, sink),
            Phase::PreObserve => self.tick_pre_observe(host, sink),
            Phase::AwaitingApproval => self.tick_awaiting_approval(host, sink),
            Phase::ReadyToDispatch => self.tick_ready_to_dispatch(host, sink),
            Phase::AwaitingVerification => self.tick_awaiting_verification(host, sink),
            Phase::AwaitingClarification => self.tick_awaiting_clarification(host, sink),
            Phase::AwaitingRecoveryApproval => self.tick_awaiting_recovery_approval(host, sink),
            Phase::MidRecovery => self.tick_mid_recovery(host, sink),
            Phase::Paused => self.tick_paused(host, sink),
            Phase::Interrupted => self.tick_interrupted(host, sink),
            Phase::Completed | Phase::Halted => self
                .terminal_outcome()
                .expect("terminal phase always has outcome"),
        }
    }

    /// Submit an owner review decision for the current [`ApprovalRequest`].
    pub fn submit_approval(
        &mut self,
        decision: ReviewDecision,
        host: &mut EngineHost<'_>,
        sink: &mut impl AuditSink,
    ) -> Result<TickOutcome, EngineInputError> {
        let now = host.clock.now_ms();
        if let Some(signal) = self.intercept_terminal_signal(now, host, sink) {
            return Err(EngineInputError::Interrupted(signal));
        }

        if self.phase != Phase::AwaitingApproval {
            return Err(EngineInputError::WrongPhase {
                expected: Phase::AwaitingApproval,
                actual: self.phase,
            });
        }
        let pending = self
            .pending_approval
            .as_ref()
            .expect("AwaitingApproval always has pending_approval")
            .clone();

        match decision {
            ReviewDecision::Denied { scope, step } => {
                if scope != self.scope {
                    return Err(EngineInputError::WrongScope {
                        expected: self.scope,
                        actual: scope,
                    });
                }
                if step != pending.request.step {
                    return Err(EngineInputError::WrongStep {
                        expected: pending.request.step,
                        actual: step,
                    });
                }
                self.pending_approval = None;
                self.mark_step_status(step, StepStatus::Failed, now, sink);
                Ok(self.halt(HaltReason::ApprovalDenied { step }, now, sink))
            }
            ReviewDecision::Approved {
                scope,
                step,
                review,
                proposed_ms,
                expected_snapshot,
            } => {
                if scope != self.scope {
                    return Err(EngineInputError::WrongScope {
                        expected: self.scope,
                        actual: scope,
                    });
                }
                if step != pending.request.step {
                    return Err(EngineInputError::WrongStep {
                        expected: pending.request.step,
                        actual: step,
                    });
                }
                if expected_snapshot != pending.request.snapshot {
                    return Err(EngineInputError::SnapshotMismatch {
                        expected: pending.request.snapshot,
                        actual: expected_snapshot,
                    });
                }
                if self.consumed_reviews.contains(&review) {
                    return Err(EngineInputError::ReplayedReview(review));
                }
                let deadline = self.check_deadline_or_halt(now, sink)?;
                let recorded_proposed_ms = pending.request.proposed_ms;
                if proposed_ms != recorded_proposed_ms
                    || !review_timing_valid(now, recorded_proposed_ms, deadline)
                    || !pending.approved_snapshot.fresh_at(now)
                {
                    return Err(EngineInputError::ReviewWindowExpired);
                }

                self.charge_or_halt(Charge::Transition, now, sink)?;
                self.consumed_reviews.insert(review);
                self.pending_approval = None;
                self.approved_dispatch = Some(ApprovedDispatchState {
                    review,
                    proposed_ms: recorded_proposed_ms,
                    approved_snapshot: pending.approved_snapshot,
                });
                self.phase = Phase::ReadyToDispatch;
                Ok(TickOutcome::Progressed {
                    scope: self.scope,
                    phase: self.phase,
                    step: self.active_step,
                })
            }
        }
    }

    /// Submit a user clarification decision for the current [`ClarificationRequest`].
    ///
    /// Clarification never grants consent for a mutating action.
    pub fn submit_clarification(
        &mut self,
        decision: ClarificationDecision,
        host: &mut EngineHost<'_>,
        sink: &mut impl AuditSink,
    ) -> Result<TickOutcome, EngineInputError> {
        let now = host.clock.now_ms();
        if let Some(signal) = self.intercept_terminal_signal(now, host, sink) {
            return Err(EngineInputError::Interrupted(signal));
        }

        if self.phase != Phase::AwaitingClarification {
            return Err(EngineInputError::WrongPhase {
                expected: Phase::AwaitingClarification,
                actual: self.phase,
            });
        }
        let pending = self
            .pending_clarification
            .as_ref()
            .expect("AwaitingClarification always has pending_clarification")
            .clone();

        let (scope, step) = match decision {
            ClarificationDecision::Reobserve { scope, step }
            | ClarificationDecision::SkipStep { scope, step }
            | ClarificationDecision::Abort { scope, step } => (scope, step),
        };
        if scope != self.scope {
            return Err(EngineInputError::WrongScope {
                expected: self.scope,
                actual: scope,
            });
        }
        if step != pending.request.step {
            return Err(EngineInputError::WrongStep {
                expected: pending.request.step,
                actual: step,
            });
        }

        self.pending_clarification = None;
        match decision {
            ClarificationDecision::Abort { .. } => {
                Ok(self.halt(HaltReason::ClarificationAborted { step }, now, sink))
            }
            ClarificationDecision::SkipStep { .. } => {
                if self.step_open {
                    self.charge_or_halt(Charge::FinishStep, now, sink)?;
                    self.step_open = false;
                } else {
                    self.charge_or_halt(Charge::Transition, now, sink)?;
                }
                if let Some(rec) = self.step_record_mut(step) {
                    rec.skipped = true;
                    if !pending.request.post_dispatch {
                        rec.status = StepStatus::Failed;
                    }
                }
                self.active_step = None;
                self.next_step_index = usize::from(step.get());
                if self.next_step_index >= self.plan.steps.len() {
                    self.phase = Phase::Completed;
                    Ok(self.completed_outcome())
                } else {
                    self.phase = Phase::BetweenSteps;
                    Ok(TickOutcome::Progressed {
                        scope: self.scope,
                        phase: self.phase,
                        step: None,
                    })
                }
            }
            ClarificationDecision::Reobserve { .. } => {
                self.charge_or_halt(Charge::Transition, now, sink)?;
                if pending.request.post_dispatch {
                    let Some(in_flight) = pending.in_flight else {
                        return Ok(self.halt(
                            HaltReason::RecoveryFailed {
                                step,
                                result: Some(pending.request.result),
                                reason: pending.request.reason,
                            },
                            now,
                            sink,
                        ));
                    };
                    self.mid_recovery = Some(RecoveryState::PostDispatchReobserve {
                        before: in_flight.before,
                        receipt: in_flight.receipt,
                    });
                    self.phase = Phase::MidRecovery;
                } else {
                    self.phase = Phase::PreObserve;
                }
                Ok(TickOutcome::Progressed {
                    scope: self.scope,
                    phase: self.phase,
                    step: self.active_step,
                })
            }
        }
    }

    /// Submit an owner review decision for a separate [`RecoveryProposal`].
    pub fn submit_recovery_approval(
        &mut self,
        decision: ReviewDecision,
        host: &mut EngineHost<'_>,
        sink: &mut impl AuditSink,
    ) -> Result<TickOutcome, EngineInputError> {
        let now = host.clock.now_ms();
        if let Some(signal) = self.intercept_terminal_signal(now, host, sink) {
            return Err(EngineInputError::Interrupted(signal));
        }

        if self.phase != Phase::AwaitingRecoveryApproval {
            return Err(EngineInputError::WrongPhase {
                expected: Phase::AwaitingRecoveryApproval,
                actual: self.phase,
            });
        }
        let pending = self
            .pending_recovery
            .as_ref()
            .expect("AwaitingRecoveryApproval always has pending_recovery")
            .clone();

        match decision {
            ReviewDecision::Denied { scope, step } => {
                if scope != self.scope {
                    return Err(EngineInputError::WrongScope {
                        expected: self.scope,
                        actual: scope,
                    });
                }
                if step != pending.proposal.step() {
                    return Err(EngineInputError::WrongStep {
                        expected: pending.proposal.step(),
                        actual: step,
                    });
                }
                self.pending_recovery = None;
                Ok(self.halt(HaltReason::RecoveryDenied { step }, now, sink))
            }
            ReviewDecision::Approved {
                scope,
                step,
                review,
                proposed_ms,
                expected_snapshot,
            } => {
                if scope != self.scope {
                    return Err(EngineInputError::WrongScope {
                        expected: self.scope,
                        actual: scope,
                    });
                }
                if step != pending.proposal.step() {
                    return Err(EngineInputError::WrongStep {
                        expected: pending.proposal.step(),
                        actual: step,
                    });
                }
                if let Some(expected_id) = pending.proposal.snapshot()
                    && expected_snapshot != expected_id
                {
                    return Err(EngineInputError::SnapshotMismatch {
                        expected: expected_id,
                        actual: expected_snapshot,
                    });
                }
                if self.consumed_reviews.contains(&review) {
                    return Err(EngineInputError::ReplayedReview(review));
                }
                let deadline = self.check_deadline_or_halt(now, sink)?;
                let recorded_proposed_ms = pending.proposal.proposed_ms();
                if proposed_ms != recorded_proposed_ms
                    || !review_timing_valid(now, recorded_proposed_ms, deadline)
                    || pending
                        .snapshot
                        .as_ref()
                        .is_some_and(|snap| !snap.fresh_at(now))
                {
                    return Err(EngineInputError::ReviewWindowExpired);
                }

                self.charge_or_halt(Charge::Transition, now, sink)?;
                self.consumed_reviews.insert(review);
                self.pending_recovery = None;

                let recovery_state = match pending.proposal {
                    RecoveryProposal::Refocus {
                        action,
                        for_reconciliation: false,
                        ..
                    } => RecoveryState::PreActionRefocus {
                        review,
                        proposed_ms: recorded_proposed_ms,
                        approved_snapshot: pending.snapshot,
                        action,
                    },
                    RecoveryProposal::Refocus {
                        action,
                        for_reconciliation: true,
                        ..
                    } => {
                        let Some(in_flight) = pending.in_flight else {
                            return Ok(self.halt(
                                HaltReason::RecoveryFailed {
                                    step,
                                    result: None,
                                    reason: None,
                                },
                                now,
                                sink,
                            ));
                        };
                        RecoveryState::PostDispatchRefocusAndReconcile {
                            review,
                            proposed_ms: recorded_proposed_ms,
                            approved_snapshot: pending.snapshot,
                            action,
                            before: in_flight.before,
                            receipt: in_flight.receipt,
                        }
                    }
                    RecoveryProposal::Compensate { spec, .. } => {
                        let Some(approved_snapshot) = pending
                            .snapshot
                            .filter(|s| s.surface.target() == spec.action.target())
                        else {
                            return Ok(self.halt(
                                HaltReason::CompensationFailed {
                                    step,
                                    result: Some(VerificationResult::Mismatch(
                                        Mismatch::StaleSnapshot,
                                    )),
                                    reason: Some(VerificationReason::TargetMismatch),
                                },
                                now,
                                sink,
                            ));
                        };
                        RecoveryState::Compensate {
                            spec,
                            review,
                            proposed_ms: recorded_proposed_ms,
                            approved_snapshot,
                            orig_in_flight: pending.in_flight,
                        }
                    }
                };

                self.mid_recovery = Some(recovery_state);
                self.phase = Phase::MidRecovery;
                Ok(TickOutcome::Progressed {
                    scope: self.scope,
                    phase: self.phase,
                    step: self.active_step,
                })
            }
        }
    }

    /// Resolve a `BargeIn` or `Retarget` interruption under the same admitted
    /// plan and shared [`Budget`].
    pub fn resolve_interruption(
        &mut self,
        resolution: InterruptionResolution,
        host: &mut EngineHost<'_>,
        sink: &mut impl AuditSink,
    ) -> Result<TickOutcome, EngineInputError> {
        let now = host.clock.now_ms();
        if let Some(signal) = self.intercept_terminal_signal(now, host, sink) {
            return Err(EngineInputError::Interrupted(signal));
        }

        if self.phase != Phase::Interrupted {
            return Err(EngineInputError::WrongPhase {
                expected: Phase::Interrupted,
                actual: self.phase,
            });
        }
        let state = self
            .interrupted
            .as_ref()
            .expect("Interrupted phase always has interrupted state")
            .clone();

        let scope = match resolution {
            InterruptionResolution::ContinueCurrentPlan { scope }
            | InterruptionResolution::AdvanceToTargetStep { scope, .. }
            | InterruptionResolution::Abort { scope } => scope,
        };
        if scope != self.scope {
            return Err(EngineInputError::WrongScope {
                expected: self.scope,
                actual: scope,
            });
        }

        match resolution {
            InterruptionResolution::Abort { .. } => {
                self.interrupted = None;
                Ok(self.halt(HaltReason::Interrupted(state.context.signal), now, sink))
            }
            InterruptionResolution::ContinueCurrentPlan { .. } => {
                self.charge_or_halt(Charge::Transition, now, sink)?;
                let deadline_ms = self.check_deadline_or_halt(now, sink)?;
                self.interrupted = None;
                self.restore_resume_target(state.resume_target, now, deadline_ms);
                Ok(TickOutcome::Progressed {
                    scope: self.scope,
                    phase: self.phase,
                    step: self.active_step,
                })
            }
            InterruptionResolution::AdvanceToTargetStep { target, .. } => {
                let search_start = if state.context.in_flight_uncertain {
                    self.active_step
                        .map(|s| usize::from(s.get()))
                        .unwrap_or(self.next_step_index)
                } else {
                    self.next_step_index
                };

                let Some(rel_idx) = self.plan.steps[search_start..]
                    .iter()
                    .position(|s| s.action.target() == target)
                else {
                    return Err(EngineInputError::RetargetNotInPlan(target));
                };
                let target_idx = search_start + rel_idx;

                if self.step_open {
                    self.charge_or_halt(Charge::FinishStep, now, sink)?;
                    self.step_open = false;
                } else {
                    self.charge_or_halt(Charge::Transition, now, sink)?;
                }

                for idx in self.next_step_index..target_idx {
                    if let Some(rec) = self.step_records.get_mut(idx) {
                        rec.skipped = true;
                    }
                }
                self.interrupted = None;
                self.active_step = None;
                self.next_step_index = target_idx;
                self.phase = Phase::BetweenSteps;
                Ok(TickOutcome::Progressed {
                    scope: self.scope,
                    phase: self.phase,
                    step: None,
                })
            }
        }
    }

    // --- Phase handlers ---

    fn tick_between_steps(
        &mut self,
        host: &mut EngineHost<'_>,
        sink: &mut impl AuditSink,
    ) -> TickOutcome {
        let now = host.clock.now_ms();
        if self.next_step_index >= self.plan.steps.len() {
            if let Err(v) = self.budget.deadline(now) {
                return self.halt_budget(v, now, sink);
            }
            self.phase = Phase::Completed;
            return self.completed_outcome();
        }

        if let Err(v) = self.budget.charge(Charge::StartStep, now) {
            return self.halt_budget(v, now, sink);
        }
        let step_num =
            NonZeroU16::new((self.next_step_index + 1) as u16).expect("step index non-zero");
        self.active_step = Some(step_num);
        self.step_open = true;
        self.phase = Phase::PreObserve;

        let op = self.current_operation(step_num);
        sink.record(AuditEvent {
            operation: op,
            at_ms: now,
            kind: AuditKind::Status(StepStatus::Proposed),
        });

        TickOutcome::Progressed {
            scope: self.scope,
            phase: self.phase,
            step: self.active_step,
        }
    }

    fn tick_pre_observe(
        &mut self,
        host: &mut EngineHost<'_>,
        sink: &mut impl AuditSink,
    ) -> TickOutcome {
        let step_num = self.active_step.expect("PreObserve always has active_step");
        let step_idx = usize::from(step_num.get() - 1);
        let step = self.plan.steps[step_idx];
        let target = step.action.target();

        let observe_recovery = if step.recovery == RecoveryPolicy::RetryRead {
            RecoveryPolicy::RetryRead
        } else {
            RecoveryPolicy::Halt
        };

        let capture_result =
            self.run_capture_observation(step_num, target, observe_recovery, host, sink);
        let now = host.clock.now_ms();

        match capture_result {
            Err(ObservationError::Interrupted(signal)) => self.apply_signal(signal, now, sink),
            Err(ObservationError::BoundExhausted(v)) => {
                self.mark_step_status(step_num, StepStatus::Failed, now, sink);
                self.halt(HaltReason::BudgetExhausted(v), now, sink)
            }
            Err(ObservationError::Adapter(fault)) => {
                self.handle_pre_action_adapter_fault(step_num, step, fault, now, sink)
            }
            Err(ObservationError::InvalidObservation {
                snapshot,
                result,
                reason,
            }) => {
                if let Some(rec) = self.step_record_mut(step_num) {
                    rec.last_snapshot = Some(snapshot);
                    rec.verification = Some(result);
                    rec.verification_reason = Some(reason);
                }
                self.handle_pre_action_guard_failure(
                    step_num,
                    step,
                    None,
                    Some(snapshot),
                    result,
                    Some(reason),
                    now,
                    sink,
                )
            }
            Ok(observation) => {
                if let Some(rec) = self.step_record_mut(step_num) {
                    rec.last_snapshot = Some(observation.snapshot.id);
                }

                let guard = self.evaluate_pre_action_guard(step_idx, &step, &observation, now);
                if guard.result != VerificationResult::Verified {
                    if let Some(rec) = self.step_record_mut(step_num) {
                        rec.verification = Some(guard.result);
                        rec.verification_reason = guard.reason;
                    }
                    return self.handle_pre_action_guard_failure(
                        step_num,
                        step,
                        Some(observation.snapshot),
                        Some(guard.snapshot),
                        guard.result,
                        guard.reason,
                        now,
                        sink,
                    );
                }

                // Read-only Action::Observe completes without owner consent or dispatch.
                if matches!(step.action, Action::Observe(_)) {
                    return self.complete_observe_step(
                        step_idx,
                        step_num,
                        step,
                        observation,
                        now,
                        sink,
                    );
                }

                // Mutating action: always checkpoint for fresh owner approval.
                if let Err(v) = self.budget.charge(Charge::Transition, now) {
                    self.mark_step_status(step_num, StepStatus::Failed, now, sink);
                    return self.halt_budget(v, now, sink);
                }
                let deadline_ms = match self.budget.deadline(now) {
                    Ok(d) => d,
                    Err(v) => {
                        self.mark_step_status(step_num, StepStatus::Failed, now, sink);
                        return self.halt_budget(v, now, sink);
                    }
                };
                let request = ApprovalRequest {
                    scope: self.scope,
                    step: step_num,
                    operation: self.current_operation(step_num),
                    target,
                    action: step.action,
                    delivery: step.delivery,
                    snapshot: observation.snapshot.id,
                    proposed_ms: now,
                    deadline_ms,
                };
                self.pending_approval = Some(PendingApprovalState {
                    request,
                    approved_snapshot: observation.snapshot,
                });
                self.phase = Phase::AwaitingApproval;
                TickOutcome::NeedsApproval(request)
            }
        }
    }

    fn tick_awaiting_approval(
        &mut self,
        host: &mut EngineHost<'_>,
        sink: &mut impl AuditSink,
    ) -> TickOutcome {
        let now = host.clock.now_ms();
        if let Err(v) = self.budget.deadline(now) {
            if let Some(step) = self.active_step {
                self.mark_step_status(step, StepStatus::Failed, now, sink);
            }
            return self.halt_budget(v, now, sink);
        }
        let pending = self
            .pending_approval
            .as_ref()
            .expect("AwaitingApproval always has pending_approval")
            .clone();
        let expired = if !pending.approved_snapshot.fresh_at(now) {
            Some(VerificationReason::ExpiredSnapshot)
        } else if !review_timing_valid(now, pending.request.proposed_ms, u64::MAX) {
            Some(VerificationReason::ReviewWindowExpired)
        } else {
            None
        };
        if expired.is_some() {
            let step_num = pending.request.step;
            let step = self.plan.steps[usize::from(step_num.get() - 1)];
            self.pending_approval = None;
            return self.handle_pre_action_guard_failure(
                step_num,
                step,
                Some(pending.approved_snapshot),
                Some(pending.request.snapshot),
                VerificationResult::Mismatch(Mismatch::StaleSnapshot),
                expired,
                now,
                sink,
            );
        }
        TickOutcome::NeedsApproval(pending.request)
    }

    fn tick_ready_to_dispatch(
        &mut self,
        host: &mut EngineHost<'_>,
        sink: &mut impl AuditSink,
    ) -> TickOutcome {
        let step_num = self
            .active_step
            .expect("ReadyToDispatch always has active_step");
        let step_idx = usize::from(step_num.get() - 1);
        let step = self.plan.steps[step_idx];
        let target = step.action.target();
        let approved = self
            .approved_dispatch
            .take()
            .expect("ReadyToDispatch always has approved_dispatch");

        let now = host.clock.now_ms();
        let deadline = match self.budget.deadline(now) {
            Ok(d) => d,
            Err(v) => {
                self.mark_step_status(step_num, StepStatus::Failed, now, sink);
                return self.halt_budget(v, now, sink);
            }
        };
        if !review_timing_valid(now, approved.proposed_ms, deadline) {
            return self.handle_pre_action_guard_failure(
                step_num,
                step,
                Some(approved.approved_snapshot),
                None,
                VerificationResult::Mismatch(Mismatch::StaleSnapshot),
                Some(VerificationReason::ReviewWindowExpired),
                now,
                sink,
            );
        }

        // Fresh observation immediately before dispatch to revalidate target,
        // focus, freshness, and complete control order/identity stability.
        let observe_recovery = if step.recovery == RecoveryPolicy::RetryRead {
            RecoveryPolicy::RetryRead
        } else {
            RecoveryPolicy::Halt
        };
        let fresh_obs =
            match self.run_capture_observation(step_num, target, observe_recovery, host, sink) {
                Ok(obs) => obs,
                Err(ObservationError::Interrupted(signal)) => {
                    let now_after = host.clock.now_ms();
                    return self.apply_signal(signal, now_after, sink);
                }
                Err(ObservationError::BoundExhausted(v)) => {
                    let now_after = host.clock.now_ms();
                    self.mark_step_status(step_num, StepStatus::Failed, now_after, sink);
                    return self.halt(HaltReason::BudgetExhausted(v), now_after, sink);
                }
                Err(ObservationError::Adapter(fault)) => {
                    let now_after = host.clock.now_ms();
                    return self
                        .handle_pre_action_adapter_fault(step_num, step, fault, now_after, sink);
                }
                Err(ObservationError::InvalidObservation {
                    snapshot,
                    result,
                    reason,
                }) => {
                    let now_after = host.clock.now_ms();
                    return self.handle_pre_action_guard_failure(
                        step_num,
                        step,
                        None,
                        Some(snapshot),
                        result,
                        Some(reason),
                        now_after,
                        sink,
                    );
                }
            };

        let now_reval = host.clock.now_ms();
        let deadline_reval = match self.budget.deadline(now_reval) {
            Ok(d) => d,
            Err(v) => {
                self.mark_step_status(step_num, StepStatus::Failed, now_reval, sink);
                return self.halt_budget(v, now_reval, sink);
            }
        };
        let review_valid = review_timing_valid(now_reval, approved.proposed_ms, deadline_reval);
        let reval = revalidate_before_dispatch(
            &step,
            self.scope,
            &approved.approved_snapshot,
            &fresh_obs,
            now_reval,
            review_valid,
        );
        if reval.result != VerificationResult::Verified {
            if let Some(rec) = self.step_record_mut(step_num) {
                rec.last_snapshot = Some(fresh_obs.snapshot.id);
                rec.verification = Some(reval.result);
                rec.verification_reason = reval.reason;
            }
            return self.handle_pre_action_guard_failure(
                step_num,
                step,
                Some(fresh_obs.snapshot),
                Some(reval.snapshot),
                reval.result,
                reval.reason,
                now_reval,
                sink,
            );
        }

        // Final interruption check right at the dispatch boundary.
        if let Some(outcome) = self.process_ready_signals(now_reval, host, sink) {
            return outcome;
        }

        // Reserve a unique OperationId before input.
        if let Err(v) = self.budget.charge(Charge::Transition, now_reval) {
            self.mark_step_status(step_num, StepStatus::Failed, now_reval, sink);
            return self.halt_budget(v, now_reval, sink);
        }
        let dispatch_deadline = match self.budget.deadline(now_reval) {
            Ok(d) => d,
            Err(v) => {
                self.mark_step_status(step_num, StepStatus::Failed, now_reval, sink);
                return self.halt_budget(v, now_reval, sink);
            }
        };
        let dispatch_op = self.current_operation(step_num);

        if let Some(rec) = self.step_record_mut(step_num) {
            rec.status = StepStatus::Running;
            rec.last_snapshot = Some(fresh_obs.snapshot.id);
        }
        sink.record(AuditEvent {
            operation: dispatch_op,
            at_ms: now_reval,
            kind: AuditKind::Status(StepStatus::Running),
        });

        let receipt = dispatch_action(
            host,
            dispatch_op,
            step.action,
            step.delivery,
            fresh_obs.snapshot.id,
            approved.review,
            approved.proposed_ms,
            dispatch_deadline,
        );
        let now_after = host.clock.now_ms();
        sink.record(AuditEvent {
            operation: dispatch_op,
            at_ms: now_after,
            kind: AuditKind::Dispatched(receipt.status),
        });
        if let Some(rec) = self.step_record_mut(step_num) {
            rec.dispatch_status = Some(receipt.status);
        }

        if let Err(v) = self.budget.deadline(now_after) {
            let status = if matches!(receipt.status, DispatchStatus::Rejected(_)) {
                StepStatus::Failed
            } else {
                StepStatus::OutcomeUnknown
            };
            self.mark_step_status(step_num, status, now_after, sink);
            return self.halt_budget(v, now_after, sink);
        }

        if receipt.operation != dispatch_op {
            let status = if matches!(receipt.status, DispatchStatus::Rejected(_)) {
                StepStatus::Failed
            } else {
                StepStatus::OutcomeUnknown
            };
            self.mark_step_status(step_num, status, now_after, sink);
            return self.halt(
                HaltReason::VerificationFailed {
                    step: step_num,
                    result: VerificationResult::Mismatch(Mismatch::WrongOperation),
                    reason: Some(VerificationReason::OutOfOrderOperation),
                },
                now_after,
                sink,
            );
        }

        let window = if self.options.launch_window_steps.contains(&step_num) {
            Window::Launch
        } else {
            Window::Input
        };
        self.in_flight = Some(InFlightDispatchState {
            before: fresh_obs,
            receipt,
            window,
        });
        self.phase = Phase::AwaitingVerification;

        TickOutcome::Progressed {
            scope: self.scope,
            phase: self.phase,
            step: self.active_step,
        }
    }

    fn tick_awaiting_verification(
        &mut self,
        host: &mut EngineHost<'_>,
        sink: &mut impl AuditSink,
    ) -> TickOutcome {
        let step_num = self
            .active_step
            .expect("AwaitingVerification always has active_step");
        let step_idx = usize::from(step_num.get() - 1);
        let step = self.plan.steps[step_idx];
        let in_flight = self
            .in_flight
            .take()
            .expect("AwaitingVerification always has in_flight");

        let (outcome, last_observed) =
            self.run_verify_after_dispatch(&step, &in_flight, host, sink);
        let now = host.clock.now_ms();

        if let Some(rec) = self.step_record_mut(step_num) {
            rec.status = outcome.step_status;
            rec.verification = Some(outcome.result);
            rec.verification_reason = outcome.reason;
            if let Some(after_id) = outcome.after {
                rec.last_snapshot = Some(after_id);
            }
        }

        if let Some(signal) = outcome.interrupted {
            // Re-store in_flight so Pause/BargeIn knows an action was dispatched.
            self.in_flight = Some(in_flight);
            return self.apply_signal(signal, now, sink);
        }

        if let Some(violation) = outcome.bound_violation {
            return self.halt(HaltReason::BudgetExhausted(violation), now, sink);
        }

        if outcome.result == VerificationResult::Verified {
            if let Some(obs) = last_observed
                && outcome.after == Some(obs.snapshot.id)
            {
                self.record_verified_slot(&step, &obs.snapshot);
                self.last_verified = Some((step_idx, obs));
            }
            return self.finish_verified_step(step_idx, step_num, now, sink);
        }

        // Clean rejection before input (no verification window opened).
        if let DispatchStatus::Rejected(fault) = in_flight.receipt.status {
            return self
                .handle_rejected_dispatch(step_num, step, fault, &in_flight, &outcome, now, sink);
        }

        // Post-dispatch non-verified outcome: NEVER auto-retry input.
        self.handle_post_dispatch_failure(
            step_num,
            step,
            in_flight,
            outcome,
            last_observed,
            now,
            host,
            sink,
        )
    }

    fn tick_awaiting_clarification(
        &mut self,
        host: &mut EngineHost<'_>,
        sink: &mut impl AuditSink,
    ) -> TickOutcome {
        let now = host.clock.now_ms();
        if let Err(v) = self.budget.deadline(now) {
            return self.halt_budget(v, now, sink);
        }
        let req = self
            .pending_clarification
            .as_ref()
            .expect("AwaitingClarification always has pending_clarification")
            .request;
        TickOutcome::NeedsClarification(req)
    }

    fn tick_awaiting_recovery_approval(
        &mut self,
        host: &mut EngineHost<'_>,
        sink: &mut impl AuditSink,
    ) -> TickOutcome {
        let now = host.clock.now_ms();
        let deadline_ms = match self.budget.deadline(now) {
            Ok(d) => d,
            Err(v) => return self.halt_budget(v, now, sink),
        };
        let pending = self
            .pending_recovery
            .as_ref()
            .expect("AwaitingRecoveryApproval always has pending_recovery")
            .clone();
        let proposal = pending.proposal;
        let snapshot_ok = match proposal {
            RecoveryProposal::Compensate { spec, .. } => pending
                .snapshot
                .as_ref()
                .is_some_and(|s| s.fresh_at(now) && s.surface.target() == spec.action.target()),
            RecoveryProposal::Refocus { .. } => {
                pending.snapshot.as_ref().is_none_or(|s| s.fresh_at(now))
            }
        };
        if review_timing_valid(now, proposal.proposed_ms(), u64::MAX) && snapshot_ok {
            return TickOutcome::NeedsRecoveryApproval(proposal);
        }

        // Nobody answered in time, or the bound snapshot expired.
        // Ask again with a new window (and a freshly observed target snapshot when
        // needed). The old review no longer matches and nothing has been sent.
        if let Err(v) = self.budget.charge(Charge::Transition, now) {
            return self.halt_budget(v, now, sink);
        }
        self.pending_recovery = None;
        if snapshot_ok {
            let mut refreshed = pending;
            refresh_proposal(&mut refreshed.proposal, self.scope, now, deadline_ms);
            let refreshed_proposal = refreshed.proposal;
            self.pending_recovery = Some(refreshed);
            self.phase = Phase::AwaitingRecoveryApproval;
            return TickOutcome::NeedsRecoveryApproval(refreshed_proposal);
        }
        match proposal {
            RecoveryProposal::Compensate { step, spec, .. } => {
                self.prepare_compensation_proposal(step, spec, pending.in_flight, host, sink)
            }
            RecoveryProposal::Refocus {
                step,
                for_reconciliation,
                ..
            } => self.prepare_refocus_proposal(
                step,
                for_reconciliation,
                pending.in_flight,
                host,
                sink,
            ),
        }
    }

    fn tick_mid_recovery(
        &mut self,
        host: &mut EngineHost<'_>,
        sink: &mut impl AuditSink,
    ) -> TickOutcome {
        let step_num = self
            .active_step
            .expect("MidRecovery always has active_step");
        let step_idx = usize::from(step_num.get() - 1);
        let step = self.plan.steps[step_idx];
        let recovery = self
            .mid_recovery
            .take()
            .expect("MidRecovery always has recovery state");

        match recovery {
            RecoveryState::PrepareRefocus {
                for_reconciliation,
                in_flight,
            } => self.prepare_refocus_proposal(step_num, for_reconciliation, in_flight, host, sink),
            RecoveryState::PreActionRefocus {
                review,
                proposed_ms,
                approved_snapshot,
                action,
            } => self.execute_refocus_recovery(
                step_idx,
                step_num,
                step,
                action,
                review,
                proposed_ms,
                approved_snapshot,
                None,
                host,
                sink,
            ),
            RecoveryState::PostDispatchReobserve { before, receipt } => self
                .execute_post_dispatch_reobserve(
                    step_idx, step_num, step, before, receipt, host, sink,
                ),
            RecoveryState::PostDispatchRefocusAndReconcile {
                review,
                proposed_ms,
                approved_snapshot,
                action,
                before,
                receipt,
            } => self.execute_refocus_recovery(
                step_idx,
                step_num,
                step,
                action,
                review,
                proposed_ms,
                approved_snapshot,
                Some((before, receipt)),
                host,
                sink,
            ),
            RecoveryState::PrepareCompensate {
                spec,
                orig_in_flight,
            } => self.prepare_compensation_proposal(step_num, spec, orig_in_flight, host, sink),
            RecoveryState::Compensate {
                spec,
                review,
                proposed_ms,
                approved_snapshot,
                orig_in_flight,
            } => self.execute_compensation_recovery(
                step_num,
                spec,
                review,
                proposed_ms,
                approved_snapshot,
                orig_in_flight,
                host,
                sink,
            ),
            RecoveryState::PostCompensationReobserve {
                spec,
                before,
                receipt,
            } => self
                .execute_post_compensation_reobserve(step_num, spec, before, receipt, host, sink),
        }
    }

    fn tick_paused(&mut self, host: &mut EngineHost<'_>, sink: &mut impl AuditSink) -> TickOutcome {
        let now = host.clock.now_ms();
        if let Err(v) = self.budget.deadline(now) {
            return self.halt_budget(v, now, sink);
        }
        let paused = self
            .paused
            .as_ref()
            .expect("Paused phase always has paused state");
        TickOutcome::Paused {
            scope: self.scope,
            step: self.active_step,
            in_flight_uncertain: paused.in_flight_uncertain,
        }
    }

    fn tick_interrupted(
        &mut self,
        host: &mut EngineHost<'_>,
        sink: &mut impl AuditSink,
    ) -> TickOutcome {
        let now = host.clock.now_ms();
        if let Err(v) = self.budget.deadline(now) {
            return self.halt_budget(v, now, sink);
        }
        let ctx = self
            .interrupted
            .as_ref()
            .expect("Interrupted phase always has interrupted state")
            .context;
        TickOutcome::Interrupted(ctx)
    }

    // --- Pre-action & observe helpers ---

    fn record_verified_slot(&mut self, step: &WorkflowStep, snapshot: &Snapshot) {
        let Some(slot) = snapshot.slot_ready else {
            return;
        };
        if step_produced_slot(step.action) == Some(slot)
            || step.expect == Expectation::SlotReady(slot)
        {
            self.verified_slots.insert(slot);
        }
    }

    fn evaluate_pre_action_guard(
        &self,
        step_idx: usize,
        step: &WorkflowStep,
        observation: &Observation,
        now_ms: u64,
    ) -> GuardReport {
        // A value this plan copies (or explicitly awaits via SlotReady) must be
        // verified first; values the plan never copies (e.g. dictated text) pass
        // through to owner approval at any step.
        if let Some(slot) = step_consumed_slot(step.action) {
            let plan_copies_slot = self.plan.steps.iter().any(|s| {
                step_produced_slot(s.action) == Some(slot)
                    || s.expect == Expectation::SlotReady(slot)
            });
            if plan_copies_slot && !self.verified_slots.contains(&slot) {
                return GuardReport {
                    snapshot: observation.snapshot.id,
                    checked_at_ms: now_ms,
                    result: VerificationResult::Mismatch(Mismatch::PredicateNotMet),
                    reason: Some(VerificationReason::SlotHandoffMissing(slot)),
                    diff_from_approved: None,
                };
            }
        }

        let Some((prev_idx, ref prev_verified)) = self.last_verified else {
            return check_precondition(step, self.scope, observation, now_ms);
        };
        let prev_step = &self.plan.steps[prev_idx];

        if prev_verified.operation.scope == self.scope {
            return check_cross_step_handoff(prev_step, prev_verified, step, observation, now_ms);
        }

        // Cross-generation handoff (after Pause/Resume or Retarget):
        // preserve owner/workflow continuity and monotonic step/sequence/time/revision
        // before running check_precondition.
        let snap_id = observation.snapshot.id;
        if prev_verified.operation.scope.owner != self.scope.owner
            || prev_verified.operation.scope.workflow != self.scope.workflow
            || observation.operation.scope != self.scope
        {
            return GuardReport {
                snapshot: snap_id,
                checked_at_ms: now_ms,
                result: VerificationResult::Mismatch(Mismatch::WrongOperation),
                reason: Some(VerificationReason::WrongScope),
                diff_from_approved: None,
            };
        }
        if step_idx <= prev_idx || observation.operation.step <= prev_verified.operation.step {
            return GuardReport {
                snapshot: snap_id,
                checked_at_ms: now_ms,
                result: VerificationResult::Mismatch(Mismatch::WrongOperation),
                reason: Some(VerificationReason::WrongStep),
                diff_from_approved: None,
            };
        }
        if observation.operation.sequence <= prev_verified.operation.sequence {
            return GuardReport {
                snapshot: snap_id,
                checked_at_ms: now_ms,
                result: VerificationResult::Mismatch(Mismatch::WrongOperation),
                reason: Some(VerificationReason::OutOfOrderOperation),
                diff_from_approved: None,
            };
        }
        if observation.snapshot.captured_ms < prev_verified.snapshot.captured_ms {
            return GuardReport {
                snapshot: snap_id,
                checked_at_ms: now_ms,
                result: VerificationResult::Mismatch(Mismatch::StaleSnapshot),
                reason: Some(VerificationReason::ClockSkewSnapshot),
                diff_from_approved: None,
            };
        }
        if prev_step.action.target() == step.action.target()
            && observation.snapshot.revision < prev_verified.snapshot.revision
        {
            return GuardReport {
                snapshot: snap_id,
                checked_at_ms: now_ms,
                result: VerificationResult::Mismatch(Mismatch::StaleSnapshot),
                reason: Some(VerificationReason::RevisionRegression),
                diff_from_approved: None,
            };
        }
        check_precondition(step, self.scope, observation, now_ms)
    }

    fn complete_observe_step(
        &mut self,
        step_idx: usize,
        step_num: NonZeroU16,
        step: WorkflowStep,
        observation: Observation,
        now: u64,
        sink: &mut impl AuditSink,
    ) -> TickOutcome {
        let prev_same_target = self
            .last_verified
            .as_ref()
            .filter(|(_, obs)| obs.snapshot.surface.target() == step.action.target())
            .map(|(_, obs)| &obs.snapshot);

        let (result, reason) =
            evaluate_observe_expectation(&step, prev_same_target, &observation.snapshot);
        if let Some(rec) = self.step_record_mut(step_num) {
            rec.verification = Some(result);
            rec.verification_reason = reason;
        }
        let op = observation.operation;
        if result == VerificationResult::Verified {
            sink.record(AuditEvent {
                operation: op,
                at_ms: now,
                kind: AuditKind::Status(StepStatus::Verified),
            });
            self.record_verified_slot(&step, &observation.snapshot);
            self.last_verified = Some((step_idx, observation));
            if let Some(rec) = self.step_record_mut(step_num) {
                rec.status = StepStatus::Verified;
            }
            return self.finish_verified_step(step_idx, step_num, now, sink);
        }

        self.handle_pre_action_guard_failure(
            step_num,
            step,
            Some(observation.snapshot.clone()),
            Some(observation.snapshot.id),
            result,
            reason,
            now,
            sink,
        )
    }

    fn finish_verified_step(
        &mut self,
        step_idx: usize,
        step_num: NonZeroU16,
        now: u64,
        sink: &mut impl AuditSink,
    ) -> TickOutcome {
        if let Some(rec) = self.step_record_mut(step_num) {
            rec.status = StepStatus::Verified;
        }
        if self.step_open {
            if let Err(v) = self.budget.charge(Charge::FinishStep, now) {
                return self.halt_budget(v, now, sink);
            }
            self.step_open = false;
        }
        self.active_step = None;
        self.next_step_index = step_idx + 1;
        if self.next_step_index >= self.plan.steps.len() {
            self.phase = Phase::Completed;
            self.completed_outcome()
        } else {
            self.phase = Phase::BetweenSteps;
            TickOutcome::Progressed {
                scope: self.scope,
                phase: self.phase,
                step: None,
            }
        }
    }

    // --- Recovery handlers ---

    fn handle_pre_action_adapter_fault(
        &mut self,
        step_num: NonZeroU16,
        step: WorkflowStep,
        fault: AdapterError,
        now: u64,
        sink: &mut impl AuditSink,
    ) -> TickOutcome {
        match fault {
            AdapterError::FocusChanged | AdapterError::ForegroundRequired
                if step.recovery == RecoveryPolicy::RequestRefocus =>
            {
                if step.delivery == Delivery::Background {
                    self.mark_step_status(step_num, StepStatus::Failed, now, sink);
                    return self.halt(
                        HaltReason::BackgroundPromotionForbidden { step: step_num },
                        now,
                        sink,
                    );
                }
                self.propose_refocus(step_num, step, false, None, None, now, sink)
            }
            AdapterError::Stale if step.recovery == RecoveryPolicy::Reobserve => {
                if let Err(v) = self.charge_recovery(step_num, RecoveryPolicy::Reobserve, now, sink)
                {
                    self.mark_step_status(step_num, StepStatus::Failed, now, sink);
                    return self.halt_budget(v, now, sink);
                }
                self.phase = Phase::PreObserve;
                TickOutcome::Progressed {
                    scope: self.scope,
                    phase: self.phase,
                    step: self.active_step,
                }
            }
            _ => {
                self.mark_step_status(step_num, StepStatus::Failed, now, sink);
                self.halt(
                    HaltReason::AdapterFault {
                        step: step_num,
                        fault,
                    },
                    now,
                    sink,
                )
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_pre_action_guard_failure(
        &mut self,
        step_num: NonZeroU16,
        step: WorkflowStep,
        snapshot: Option<Snapshot>,
        snapshot_id: Option<SnapshotId>,
        result: VerificationResult,
        reason: Option<VerificationReason>,
        now: u64,
        sink: &mut impl AuditSink,
    ) -> TickOutcome {
        match step.recovery {
            RecoveryPolicy::RequestRefocus
                if result == VerificationResult::Mismatch(Mismatch::ContextDrift)
                    && matches!(reason, Some(VerificationReason::NotForeground) | None) =>
            {
                if step.delivery == Delivery::Background {
                    self.mark_step_status(step_num, StepStatus::Failed, now, sink);
                    return self.halt(
                        HaltReason::BackgroundPromotionForbidden { step: step_num },
                        now,
                        sink,
                    );
                }
                self.propose_refocus(step_num, step, false, snapshot, None, now, sink)
            }
            RecoveryPolicy::Reobserve
                if matches!(
                    result,
                    VerificationResult::Mismatch(
                        Mismatch::StaleSnapshot
                            | Mismatch::UnavailableControl
                            | Mismatch::PredicateNotMet
                            | Mismatch::UnexpectedChange
                            | Mismatch::ContextDrift
                    ) | VerificationResult::Pending
                ) =>
            {
                if let Err(v) = self.charge_recovery(step_num, RecoveryPolicy::Reobserve, now, sink)
                {
                    self.mark_step_status(step_num, StepStatus::Failed, now, sink);
                    return self.halt_budget(v, now, sink);
                }
                self.phase = Phase::PreObserve;
                TickOutcome::Progressed {
                    scope: self.scope,
                    phase: self.phase,
                    step: self.active_step,
                }
            }
            RecoveryPolicy::Clarify
                if matches!(
                    result,
                    VerificationResult::Ambiguous
                        | VerificationResult::Mismatch(_)
                        | VerificationResult::Pending
                ) =>
            {
                if let Err(v) = self.charge_recovery(step_num, RecoveryPolicy::Clarify, now, sink) {
                    self.mark_step_status(step_num, StepStatus::Failed, now, sink);
                    return self.halt_budget(v, now, sink);
                }
                let request = ClarificationRequest {
                    scope: self.scope,
                    step: step_num,
                    target: step.action.target(),
                    post_dispatch: false,
                    snapshot: snapshot_id.or_else(|| snapshot.as_ref().map(|s| s.id)),
                    result,
                    reason,
                };
                self.pending_clarification = Some(PendingClarificationState {
                    request,
                    in_flight: None,
                });
                self.phase = Phase::AwaitingClarification;
                TickOutcome::NeedsClarification(request)
            }
            _ => {
                self.mark_step_status(step_num, StepStatus::Failed, now, sink);
                self.halt(
                    HaltReason::PreconditionFailed {
                        step: step_num,
                        result,
                        reason,
                    },
                    now,
                    sink,
                )
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_rejected_dispatch(
        &mut self,
        step_num: NonZeroU16,
        step: WorkflowStep,
        fault: AdapterError,
        in_flight: &InFlightDispatchState,
        outcome: &VerificationOutcome,
        now: u64,
        sink: &mut impl AuditSink,
    ) -> TickOutcome {
        match outcome.suggested_recovery {
            Some(RecoveryPolicy::RequestRefocus) => {
                if step.delivery == Delivery::Background {
                    return self.halt(
                        HaltReason::BackgroundPromotionForbidden { step: step_num },
                        now,
                        sink,
                    );
                }
                self.propose_refocus(
                    step_num,
                    step,
                    false,
                    Some(in_flight.before.snapshot.clone()),
                    None,
                    now,
                    sink,
                )
            }
            Some(RecoveryPolicy::Reobserve) => {
                if let Err(v) = self.charge_recovery(step_num, RecoveryPolicy::Reobserve, now, sink)
                {
                    return self.halt_budget(v, now, sink);
                }
                self.phase = Phase::PreObserve;
                TickOutcome::Progressed {
                    scope: self.scope,
                    phase: self.phase,
                    step: self.active_step,
                }
            }
            _ => self.halt(
                HaltReason::DispatchRejected {
                    step: step_num,
                    fault,
                },
                now,
                sink,
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_post_dispatch_failure(
        &mut self,
        step_num: NonZeroU16,
        step: WorkflowStep,
        in_flight: InFlightDispatchState,
        outcome: VerificationOutcome,
        last_observed: Option<Observation>,
        now: u64,
        host: &mut EngineHost<'_>,
        sink: &mut impl AuditSink,
    ) -> TickOutcome {
        let latest_snap = last_observed
            .map(|o| o.snapshot)
            .or_else(|| Some(in_flight.before.snapshot.clone()));

        match step.recovery {
            RecoveryPolicy::Reobserve
                if matches!(
                    outcome.result,
                    VerificationResult::OutcomeUnknown
                        | VerificationResult::Mismatch(
                            Mismatch::StaleSnapshot | Mismatch::ContextDrift
                        )
                ) =>
            {
                if let Err(v) = self.charge_recovery(step_num, RecoveryPolicy::Reobserve, now, sink)
                {
                    return self.halt_budget(v, now, sink);
                }
                self.mid_recovery = Some(RecoveryState::PostDispatchReobserve {
                    before: in_flight.before,
                    receipt: in_flight.receipt,
                });
                self.phase = Phase::MidRecovery;
                TickOutcome::Progressed {
                    scope: self.scope,
                    phase: self.phase,
                    step: self.active_step,
                }
            }
            RecoveryPolicy::Clarify => {
                if let Err(v) = self.charge_recovery(step_num, RecoveryPolicy::Clarify, now, sink) {
                    return self.halt_budget(v, now, sink);
                }
                // Release step-local verification window before waiting on human input.
                if self.step_open {
                    if let Err(v) = self.budget.charge(Charge::FinishStep, now) {
                        return self.halt_budget(v, now, sink);
                    }
                    self.step_open = false;
                }
                let request = ClarificationRequest {
                    scope: self.scope,
                    step: step_num,
                    target: step.action.target(),
                    post_dispatch: true,
                    snapshot: outcome.after.or(Some(in_flight.before.snapshot.id)),
                    result: outcome.result,
                    reason: outcome.reason,
                };
                self.pending_clarification = Some(PendingClarificationState {
                    request,
                    in_flight: Some(in_flight),
                });
                self.phase = Phase::AwaitingClarification;
                TickOutcome::NeedsClarification(request)
            }
            RecoveryPolicy::RequestRefocus
                if outcome.result == VerificationResult::Mismatch(Mismatch::ContextDrift) =>
            {
                if step.delivery == Delivery::Background {
                    return self.halt(
                        HaltReason::BackgroundPromotionForbidden { step: step_num },
                        now,
                        sink,
                    );
                }
                self.propose_refocus(
                    step_num,
                    step,
                    true,
                    latest_snap,
                    Some(in_flight),
                    now,
                    sink,
                )
            }
            RecoveryPolicy::RequestCompensation => {
                let Some(&spec) = self.compensations.get(&step_num) else {
                    return self.halt(
                        HaltReason::VerificationFailed {
                            step: step_num,
                            result: outcome.result,
                            reason: outcome.reason,
                        },
                        now,
                        sink,
                    );
                };
                if let Err(v) =
                    self.charge_recovery(step_num, RecoveryPolicy::RequestCompensation, now, sink)
                {
                    return self.halt_budget(v, now, sink);
                }
                // Close the failed step before awaiting owner approval for compensation.
                if self.step_open {
                    if let Err(v) = self.budget.charge(Charge::FinishStep, now) {
                        return self.halt_budget(v, now, sink);
                    }
                    self.step_open = false;
                }
                let comp_target = spec.action.target();
                if let Some(snap) =
                    latest_snap.filter(|s| s.surface.target() == comp_target && s.fresh_at(now))
                {
                    let deadline_ms = match self.budget.deadline(now) {
                        Ok(d) => d,
                        Err(v) => return self.halt_budget(v, now, sink),
                    };
                    let proposal = RecoveryProposal::Compensate {
                        scope: self.scope,
                        step: step_num,
                        spec,
                        snapshot: Some(snap.id),
                        proposed_ms: now,
                        deadline_ms,
                    };
                    self.pending_recovery = Some(PendingRecoveryState {
                        proposal,
                        snapshot: Some(snap),
                        in_flight: Some(in_flight),
                    });
                    self.phase = Phase::AwaitingRecoveryApproval;
                    TickOutcome::NeedsRecoveryApproval(proposal)
                } else {
                    self.prepare_compensation_proposal(step_num, spec, Some(in_flight), host, sink)
                }
            }
            _ => self.halt(
                HaltReason::VerificationFailed {
                    step: step_num,
                    result: outcome.result,
                    reason: outcome.reason,
                },
                now,
                sink,
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn propose_refocus(
        &mut self,
        step_num: NonZeroU16,
        step: WorkflowStep,
        for_reconciliation: bool,
        snapshot: Option<Snapshot>,
        in_flight: Option<InFlightDispatchState>,
        now: u64,
        sink: &mut impl AuditSink,
    ) -> TickOutcome {
        if let Err(v) = self.charge_recovery(step_num, RecoveryPolicy::RequestRefocus, now, sink) {
            if !for_reconciliation {
                self.mark_step_status(step_num, StepStatus::Failed, now, sink);
            }
            return self.halt_budget(v, now, sink);
        }
        if for_reconciliation && self.step_open {
            // Release 1.8s verification timer while awaiting owner refocus review;
            // the original action is never re-dispatched.
            if let Err(v) = self.budget.charge(Charge::FinishStep, now) {
                return self.halt_budget(v, now, sink);
            }
            self.step_open = false;
        }
        let deadline_ms = match self.budget.deadline(now) {
            Ok(d) => d,
            Err(v) => return self.halt_budget(v, now, sink),
        };
        let target = step.action.target();
        let refocus_action = match target {
            Target::Browser(ctx) => Action::Browser(ctx, BrowserAction::SelectTab),
            Target::App(ctx) => Action::App(ctx, AppAction::FocusWindow),
        };
        let proposal = RecoveryProposal::Refocus {
            scope: self.scope,
            step: step_num,
            target,
            action: refocus_action,
            for_reconciliation,
            snapshot: snapshot.as_ref().map(|s| s.id),
            proposed_ms: now,
            deadline_ms,
        };
        self.pending_recovery = Some(PendingRecoveryState {
            proposal,
            snapshot,
            in_flight,
        });
        self.phase = Phase::AwaitingRecoveryApproval;
        TickOutcome::NeedsRecoveryApproval(proposal)
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_refocus_recovery(
        &mut self,
        step_idx: usize,
        step_num: NonZeroU16,
        step: WorkflowStep,
        refocus_action: Action,
        review: ReviewId,
        proposed_ms: u64,
        approved_snapshot: Option<Snapshot>,
        reconcile: Option<(Observation, DispatchReceipt)>,
        host: &mut EngineHost<'_>,
        sink: &mut impl AuditSink,
    ) -> TickOutcome {
        let target = step.action.target();
        let now = host.clock.now_ms();

        // Capture fresh snapshot before refocus dispatch.
        let pre_refocus = match self.run_capture_observation(
            step_num,
            target,
            RecoveryPolicy::Halt,
            host,
            sink,
        ) {
            Ok(obs) => obs,
            Err(ObservationError::Interrupted(sig)) => {
                if let Some((before, receipt)) = reconcile {
                    self.in_flight = Some(InFlightDispatchState {
                        before,
                        receipt,
                        window: Window::Input,
                    });
                }
                let now_after = host.clock.now_ms();
                return self.apply_signal(sig, now_after, sink);
            }
            Err(ObservationError::BoundExhausted(v)) => {
                let now_after = host.clock.now_ms();
                return self.halt(HaltReason::BudgetExhausted(v), now_after, sink);
            }
            Err(ObservationError::Adapter(fault)) => {
                let now_after = host.clock.now_ms();
                return self.halt(
                    HaltReason::RecoveryFailed {
                        step: step_num,
                        result: None,
                        reason: Some(VerificationReason::DispatchRejected(fault)),
                    },
                    now_after,
                    sink,
                );
            }
            Err(ObservationError::InvalidObservation { result, reason, .. }) => {
                let now_after = host.clock.now_ms();
                return self.halt(
                    HaltReason::RecoveryFailed {
                        step: step_num,
                        result: Some(result),
                        reason: Some(reason),
                    },
                    now_after,
                    sink,
                );
            }
        };

        let now_dispatch = host.clock.now_ms();
        let deadline = match self.budget.deadline(now_dispatch) {
            Ok(d) => d,
            Err(v) => return self.halt_budget(v, now_dispatch, sink),
        };
        let refocus_step = WorkflowStep {
            action: refocus_action,
            delivery: Delivery::Background,
            require: Precondition::InScope,
            expect: Expectation::Foreground,
            recovery: RecoveryPolicy::Halt,
        };
        let review_valid = review_timing_valid(now_dispatch, proposed_ms, deadline);
        let guard = match approved_snapshot.as_ref() {
            Some(prev) => revalidate_before_dispatch(
                &refocus_step,
                self.scope,
                prev,
                &pre_refocus,
                now_dispatch,
                review_valid,
            ),
            None if !review_valid => GuardReport {
                snapshot: pre_refocus.snapshot.id,
                checked_at_ms: now_dispatch,
                result: VerificationResult::Mismatch(Mismatch::StaleSnapshot),
                reason: Some(VerificationReason::ReviewWindowExpired),
                diff_from_approved: None,
            },
            None => check_precondition(&refocus_step, self.scope, &pre_refocus, now_dispatch),
        };
        if guard.result != VerificationResult::Verified {
            return self.halt(
                HaltReason::RecoveryFailed {
                    step: step_num,
                    result: Some(guard.result),
                    reason: guard.reason,
                },
                now_dispatch,
                sink,
            );
        }

        let mut reconcile = reconcile;
        if let Some((before, receipt)) = reconcile.take() {
            self.in_flight = Some(InFlightDispatchState {
                before,
                receipt,
                window: Window::Input,
            });
        }
        if let Some(outcome) = self.process_ready_signals(now_dispatch, host, sink) {
            return outcome;
        }
        reconcile = self.in_flight.take().map(|f| (f.before, f.receipt));

        if let Err(v) = self.budget.charge(Charge::Transition, now_dispatch) {
            return self.halt_budget(v, now_dispatch, sink);
        }
        let dispatch_deadline = match self.budget.deadline(now_dispatch) {
            Ok(d) => d,
            Err(v) => return self.halt_budget(v, now_dispatch, sink),
        };
        let refocus_op = self.current_operation(step_num);
        let receipt = dispatch_action(
            host,
            refocus_op,
            refocus_action,
            Delivery::Foreground,
            pre_refocus.snapshot.id,
            review,
            proposed_ms,
            dispatch_deadline,
        );
        let now_after = host.clock.now_ms();
        sink.record(AuditEvent {
            operation: refocus_op,
            at_ms: now_after,
            kind: AuditKind::Dispatched(receipt.status),
        });

        if let Err(v) = self.budget.deadline(now_after) {
            return self.halt_budget(v, now_after, sink);
        }
        if receipt.operation != refocus_op || matches!(receipt.status, DispatchStatus::Rejected(_))
        {
            let reason = match receipt.status {
                DispatchStatus::Rejected(err) => Some(VerificationReason::DispatchRejected(err)),
                _ => Some(VerificationReason::OutOfOrderOperation),
            };
            return self.halt(
                HaltReason::RecoveryFailed {
                    step: step_num,
                    result: Some(VerificationResult::Mismatch(Mismatch::PredicateNotMet)),
                    reason,
                },
                now_after,
                sink,
            );
        }

        // Observe target after refocus to verify foreground restoration.
        let post_refocus = match self.run_capture_observation(
            step_num,
            target,
            RecoveryPolicy::Halt,
            host,
            sink,
        ) {
            Ok(obs) => obs,
            Err(ObservationError::Interrupted(sig)) => {
                if let Some((before, orig_receipt)) = reconcile {
                    self.in_flight = Some(InFlightDispatchState {
                        before,
                        receipt: orig_receipt,
                        window: Window::Input,
                    });
                }
                let now_err = host.clock.now_ms();
                return self.apply_signal(sig, now_err, sink);
            }
            Err(ObservationError::BoundExhausted(v)) => {
                let now_err = host.clock.now_ms();
                return self.halt(HaltReason::BudgetExhausted(v), now_err, sink);
            }
            Err(ObservationError::Adapter(fault)) => {
                let now_err = host.clock.now_ms();
                return self.halt(
                    HaltReason::RecoveryFailed {
                        step: step_num,
                        result: None,
                        reason: Some(VerificationReason::DispatchRejected(fault)),
                    },
                    now_err,
                    sink,
                );
            }
            Err(ObservationError::InvalidObservation { result, reason, .. }) => {
                let now_err = host.clock.now_ms();
                return self.halt(
                    HaltReason::RecoveryFailed {
                        step: step_num,
                        result: Some(result),
                        reason: Some(reason),
                    },
                    now_err,
                    sink,
                );
            }
        };

        let now_check = host.clock.now_ms();
        if post_refocus.snapshot.active != Some(target) {
            return self.halt(
                HaltReason::RecoveryFailed {
                    step: step_num,
                    result: Some(VerificationResult::Mismatch(Mismatch::ContextDrift)),
                    reason: Some(VerificationReason::NotForeground),
                },
                now_check,
                sink,
            );
        }

        if let Some((before, orig_receipt)) = reconcile {
            // Post-dispatch refocus: evaluate original step read-only without re-dispatching.
            let eval = evaluate_reconciled_post_action(
                &step,
                &orig_receipt,
                &before,
                &post_refocus,
                now_check,
            );
            sink.record(AuditEvent {
                operation: post_refocus.operation,
                at_ms: now_check,
                kind: AuditKind::Verification {
                    before: before.snapshot.id,
                    after: post_refocus.snapshot.id,
                    result: eval.result,
                },
            });
            if let Some(rec) = self.step_record_mut(step_num) {
                rec.last_snapshot = Some(post_refocus.snapshot.id);
                rec.verification = Some(eval.result);
                rec.verification_reason = eval.reason;
            }
            if eval.result == VerificationResult::Verified {
                sink.record(AuditEvent {
                    operation: post_refocus.operation,
                    at_ms: now_check,
                    kind: AuditKind::Status(StepStatus::Verified),
                });
                self.record_verified_slot(&step, &post_refocus.snapshot);
                self.last_verified = Some((step_idx, post_refocus));
                return self.finish_verified_step(step_idx, step_num, now_check, sink);
            }
            sink.record(AuditEvent {
                operation: post_refocus.operation,
                at_ms: now_check,
                kind: AuditKind::Status(StepStatus::OutcomeUnknown),
            });
            return self.halt(
                HaltReason::RecoveryFailed {
                    step: step_num,
                    result: Some(eval.result),
                    reason: eval.reason,
                },
                now_check,
                sink,
            );
        }

        // Pre-action refocus succeeded; return to PreObserve for fresh preconditions
        // and fresh owner approval on the actual step.
        let _ = now;
        self.phase = Phase::PreObserve;
        TickOutcome::Progressed {
            scope: self.scope,
            phase: self.phase,
            step: self.active_step,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_post_dispatch_reobserve(
        &mut self,
        step_idx: usize,
        step_num: NonZeroU16,
        step: WorkflowStep,
        before: Observation,
        receipt: DispatchReceipt,
        host: &mut EngineHost<'_>,
        sink: &mut impl AuditSink,
    ) -> TickOutcome {
        let target = step.action.target();
        let fresh = match self.run_capture_observation(
            step_num,
            target,
            RecoveryPolicy::Halt,
            host,
            sink,
        ) {
            Ok(obs) => obs,
            Err(ObservationError::Interrupted(sig)) => {
                self.in_flight = Some(InFlightDispatchState {
                    before,
                    receipt,
                    window: Window::Input,
                });
                let now_err = host.clock.now_ms();
                return self.apply_signal(sig, now_err, sink);
            }
            Err(ObservationError::BoundExhausted(v)) => {
                let now_err = host.clock.now_ms();
                return self.halt(HaltReason::BudgetExhausted(v), now_err, sink);
            }
            Err(ObservationError::Adapter(fault)) => {
                let now_err = host.clock.now_ms();
                return self.halt(
                    HaltReason::RecoveryFailed {
                        step: step_num,
                        result: Some(VerificationResult::OutcomeUnknown),
                        reason: Some(VerificationReason::DispatchUncertain(fault)),
                    },
                    now_err,
                    sink,
                );
            }
            Err(ObservationError::InvalidObservation { result, reason, .. }) => {
                let now_err = host.clock.now_ms();
                return self.halt(
                    HaltReason::RecoveryFailed {
                        step: step_num,
                        result: Some(result),
                        reason: Some(reason),
                    },
                    now_err,
                    sink,
                );
            }
        };

        let now = host.clock.now_ms();
        let eval = evaluate_reconciled_post_action(&step, &receipt, &before, &fresh, now);
        sink.record(AuditEvent {
            operation: fresh.operation,
            at_ms: now,
            kind: AuditKind::Verification {
                before: before.snapshot.id,
                after: fresh.snapshot.id,
                result: eval.result,
            },
        });
        if let Some(rec) = self.step_record_mut(step_num) {
            rec.last_snapshot = Some(fresh.snapshot.id);
            rec.verification = Some(eval.result);
            rec.verification_reason = eval.reason;
        }

        if eval.result == VerificationResult::Verified {
            sink.record(AuditEvent {
                operation: fresh.operation,
                at_ms: now,
                kind: AuditKind::Status(StepStatus::Verified),
            });
            self.record_verified_slot(&step, &fresh.snapshot);
            self.last_verified = Some((step_idx, fresh));
            return self.finish_verified_step(step_idx, step_num, now, sink);
        }

        sink.record(AuditEvent {
            operation: fresh.operation,
            at_ms: now,
            kind: AuditKind::Status(StepStatus::OutcomeUnknown),
        });
        self.halt(
            HaltReason::RecoveryFailed {
                step: step_num,
                result: Some(eval.result),
                reason: eval.reason,
            },
            now,
            sink,
        )
    }

    fn prepare_refocus_proposal(
        &mut self,
        step_num: NonZeroU16,
        for_reconciliation: bool,
        in_flight: Option<InFlightDispatchState>,
        host: &mut EngineHost<'_>,
        sink: &mut impl AuditSink,
    ) -> TickOutcome {
        let step_idx = usize::from(step_num.get() - 1);
        let step = self.plan.steps[step_idx];
        let target = step.action.target();
        let snapshot = match self.run_capture_observation(
            step_num,
            target,
            RecoveryPolicy::Halt,
            host,
            sink,
        ) {
            Ok(obs) => Some(obs.snapshot),
            Err(ObservationError::Adapter(
                AdapterError::FocusChanged | AdapterError::ForegroundRequired,
            )) => None,
            Err(ObservationError::Interrupted(sig)) => {
                self.mid_recovery = Some(RecoveryState::PrepareRefocus {
                    for_reconciliation,
                    in_flight,
                });
                let now_err = host.clock.now_ms();
                return self.apply_signal(sig, now_err, sink);
            }
            Err(ObservationError::BoundExhausted(v)) => {
                let now_err = host.clock.now_ms();
                return self.halt(HaltReason::BudgetExhausted(v), now_err, sink);
            }
            Err(ObservationError::Adapter(fault)) => {
                let now_err = host.clock.now_ms();
                return self.halt(
                    HaltReason::RecoveryFailed {
                        step: step_num,
                        result: None,
                        reason: Some(VerificationReason::DispatchRejected(fault)),
                    },
                    now_err,
                    sink,
                );
            }
            Err(ObservationError::InvalidObservation { result, reason, .. }) => {
                let now_err = host.clock.now_ms();
                return self.halt(
                    HaltReason::RecoveryFailed {
                        step: step_num,
                        result: Some(result),
                        reason: Some(reason),
                    },
                    now_err,
                    sink,
                );
            }
        };

        let now = host.clock.now_ms();
        let deadline_ms = match self.budget.deadline(now) {
            Ok(d) => d,
            Err(v) => return self.halt_budget(v, now, sink),
        };
        let refocus_action = match target {
            Target::Browser(ctx) => Action::Browser(ctx, BrowserAction::SelectTab),
            Target::App(ctx) => Action::App(ctx, AppAction::FocusWindow),
        };
        let proposal = RecoveryProposal::Refocus {
            scope: self.scope,
            step: step_num,
            target,
            action: refocus_action,
            for_reconciliation,
            snapshot: snapshot.as_ref().map(|s| s.id),
            proposed_ms: now,
            deadline_ms,
        };
        self.pending_recovery = Some(PendingRecoveryState {
            proposal,
            snapshot,
            in_flight,
        });
        self.phase = Phase::AwaitingRecoveryApproval;
        TickOutcome::NeedsRecoveryApproval(proposal)
    }

    fn prepare_compensation_proposal(
        &mut self,
        step_num: NonZeroU16,
        spec: CompensationSpec,
        orig_in_flight: Option<InFlightDispatchState>,
        host: &mut EngineHost<'_>,
        sink: &mut impl AuditSink,
    ) -> TickOutcome {
        let target = spec.action.target();
        let obs = match self.run_capture_observation(
            step_num,
            target,
            RecoveryPolicy::Halt,
            host,
            sink,
        ) {
            Ok(obs) => obs,
            Err(ObservationError::Interrupted(sig)) => {
                self.mid_recovery = Some(RecoveryState::PrepareCompensate {
                    spec,
                    orig_in_flight,
                });
                let now_err = host.clock.now_ms();
                return self.apply_signal(sig, now_err, sink);
            }
            Err(ObservationError::BoundExhausted(v)) => {
                let now_err = host.clock.now_ms();
                return self.halt(HaltReason::BudgetExhausted(v), now_err, sink);
            }
            Err(ObservationError::Adapter(fault)) => {
                let now_err = host.clock.now_ms();
                return self.halt(
                    HaltReason::CompensationFailed {
                        step: step_num,
                        result: None,
                        reason: Some(VerificationReason::DispatchRejected(fault)),
                    },
                    now_err,
                    sink,
                );
            }
            Err(ObservationError::InvalidObservation { result, reason, .. }) => {
                let now_err = host.clock.now_ms();
                return self.halt(
                    HaltReason::CompensationFailed {
                        step: step_num,
                        result: Some(result),
                        reason: Some(reason),
                    },
                    now_err,
                    sink,
                );
            }
        };

        let now = host.clock.now_ms();
        let deadline_ms = match self.budget.deadline(now) {
            Ok(d) => d,
            Err(v) => return self.halt_budget(v, now, sink),
        };
        let proposal = RecoveryProposal::Compensate {
            scope: self.scope,
            step: step_num,
            spec,
            snapshot: Some(obs.snapshot.id),
            proposed_ms: now,
            deadline_ms,
        };
        self.pending_recovery = Some(PendingRecoveryState {
            proposal,
            snapshot: Some(obs.snapshot),
            in_flight: orig_in_flight,
        });
        self.phase = Phase::AwaitingRecoveryApproval;
        TickOutcome::NeedsRecoveryApproval(proposal)
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_compensation_recovery(
        &mut self,
        step_num: NonZeroU16,
        spec: CompensationSpec,
        review: ReviewId,
        proposed_ms: u64,
        approved_snapshot: Snapshot,
        orig_in_flight: Option<InFlightDispatchState>,
        host: &mut EngineHost<'_>,
        sink: &mut impl AuditSink,
    ) -> TickOutcome {
        let comp_step = spec.as_workflow_step();
        let target = comp_step.action.target();

        let pre_comp = match self.run_capture_observation(
            step_num,
            target,
            RecoveryPolicy::Halt,
            host,
            sink,
        ) {
            Ok(obs) => obs,
            Err(ObservationError::Interrupted(sig)) => {
                self.mid_recovery = Some(RecoveryState::Compensate {
                    spec,
                    review,
                    proposed_ms,
                    approved_snapshot,
                    orig_in_flight,
                });
                let now_err = host.clock.now_ms();
                return self.apply_signal(sig, now_err, sink);
            }
            Err(ObservationError::BoundExhausted(v)) => {
                let now_err = host.clock.now_ms();
                return self.halt(HaltReason::BudgetExhausted(v), now_err, sink);
            }
            Err(ObservationError::Adapter(fault)) => {
                let now_err = host.clock.now_ms();
                return self.halt(
                    HaltReason::CompensationFailed {
                        step: step_num,
                        result: None,
                        reason: Some(VerificationReason::DispatchRejected(fault)),
                    },
                    now_err,
                    sink,
                );
            }
            Err(ObservationError::InvalidObservation { result, reason, .. }) => {
                let now_err = host.clock.now_ms();
                return self.halt(
                    HaltReason::CompensationFailed {
                        step: step_num,
                        result: Some(result),
                        reason: Some(reason),
                    },
                    now_err,
                    sink,
                );
            }
        };

        let now_reval = host.clock.now_ms();
        let deadline = match self.budget.deadline(now_reval) {
            Ok(d) => d,
            Err(v) => return self.halt_budget(v, now_reval, sink),
        };
        let review_valid = review_timing_valid(now_reval, proposed_ms, deadline);
        let guard = revalidate_before_dispatch(
            &comp_step,
            self.scope,
            &approved_snapshot,
            &pre_comp,
            now_reval,
            review_valid,
        );
        if guard.result != VerificationResult::Verified {
            let re_proposable =
                matches!(
                    guard.reason,
                    Some(
                        VerificationReason::StateChangedSinceApproval
                            | VerificationReason::ControlOrderChanged
                            | VerificationReason::ReviewWindowExpired
                            | VerificationReason::ExpiredSnapshot
                    )
                ) && check_precondition(&comp_step, self.scope, &pre_comp, now_reval).result
                    == VerificationResult::Verified;
            if re_proposable {
                if let Err(v) = self.budget.charge(Charge::Transition, now_reval) {
                    return self.halt_budget(v, now_reval, sink);
                }
                sink.record(AuditEvent {
                    operation: self.current_operation(step_num),
                    at_ms: now_reval,
                    kind: AuditKind::Recovery(RecoveryPolicy::RequestCompensation),
                });
                let deadline_ms = match self.budget.deadline(now_reval) {
                    Ok(d) => d,
                    Err(v) => return self.halt_budget(v, now_reval, sink),
                };
                let proposal = RecoveryProposal::Compensate {
                    scope: self.scope,
                    step: step_num,
                    spec,
                    snapshot: Some(pre_comp.snapshot.id),
                    proposed_ms: now_reval,
                    deadline_ms,
                };
                self.pending_recovery = Some(PendingRecoveryState {
                    proposal,
                    snapshot: Some(pre_comp.snapshot),
                    in_flight: orig_in_flight,
                });
                self.phase = Phase::AwaitingRecoveryApproval;
                return TickOutcome::NeedsRecoveryApproval(proposal);
            }
            return self.halt(
                HaltReason::CompensationFailed {
                    step: step_num,
                    result: Some(guard.result),
                    reason: guard.reason,
                },
                now_reval,
                sink,
            );
        }

        self.mid_recovery = Some(RecoveryState::Compensate {
            spec,
            review,
            proposed_ms,
            approved_snapshot,
            orig_in_flight,
        });
        if let Some(outcome) = self.process_ready_signals(now_reval, host, sink) {
            return outcome;
        }
        let Some(RecoveryState::Compensate {
            spec,
            review,
            proposed_ms,
            ..
        }) = self.mid_recovery.take()
        else {
            unreachable!("Compensate recovery state preserved when no signal triggered");
        };

        if let Err(v) = self.budget.charge(Charge::Transition, now_reval) {
            return self.halt_budget(v, now_reval, sink);
        }
        let dispatch_deadline = match self.budget.deadline(now_reval) {
            Ok(d) => d,
            Err(v) => return self.halt_budget(v, now_reval, sink),
        };
        let comp_op = self.current_operation(step_num);
        let receipt = dispatch_action(
            host,
            comp_op,
            comp_step.action,
            comp_step.delivery,
            pre_comp.snapshot.id,
            review,
            proposed_ms,
            dispatch_deadline,
        );
        let now_after = host.clock.now_ms();
        sink.record(AuditEvent {
            operation: comp_op,
            at_ms: now_after,
            kind: AuditKind::Dispatched(receipt.status),
        });

        if let Err(v) = self.budget.deadline(now_after) {
            return self.halt_budget(v, now_after, sink);
        }
        if receipt.operation != comp_op || matches!(receipt.status, DispatchStatus::Rejected(_)) {
            let reason = match receipt.status {
                DispatchStatus::Rejected(err) => Some(VerificationReason::DispatchRejected(err)),
                _ => Some(VerificationReason::OutOfOrderOperation),
            };
            return self.halt(
                HaltReason::CompensationFailed {
                    step: step_num,
                    result: Some(VerificationResult::Mismatch(Mismatch::PredicateNotMet)),
                    reason,
                },
                now_after,
                sink,
            );
        }

        // Bounded post-compensation verification reads (capped by max_polls and input_ms).
        let comp_verify_end = now_after.saturating_add(self.plan.bounds.input_ms);
        let mut last_result = VerificationResult::OutcomeUnknown;
        let mut last_reason = None;
        for _ in 0..self.plan.bounds.max_polls {
            let now_poll = host.clock.now_ms();
            if now_poll >= comp_verify_end {
                return self.halt(
                    HaltReason::CompensationFailed {
                        step: step_num,
                        result: Some(VerificationResult::OutcomeUnknown),
                        reason: last_reason,
                    },
                    now_poll,
                    sink,
                );
            }
            let obs = match self.run_capture_observation(
                step_num,
                target,
                RecoveryPolicy::Halt,
                host,
                sink,
            ) {
                Ok(obs) => obs,
                Err(ObservationError::Interrupted(sig)) => {
                    self.mid_recovery = Some(RecoveryState::PostCompensationReobserve {
                        spec,
                        before: pre_comp,
                        receipt,
                    });
                    let now_err = host.clock.now_ms();
                    return self.apply_signal(sig, now_err, sink);
                }
                Err(ObservationError::BoundExhausted(v)) => {
                    let now_err = host.clock.now_ms();
                    return self.halt(HaltReason::BudgetExhausted(v), now_err, sink);
                }
                Err(ObservationError::Adapter(AdapterError::Transient)) => continue,
                Err(ObservationError::Adapter(fault)) => {
                    let now_err = host.clock.now_ms();
                    return self.halt(
                        HaltReason::CompensationFailed {
                            step: step_num,
                            result: Some(VerificationResult::OutcomeUnknown),
                            reason: Some(VerificationReason::DispatchUncertain(fault)),
                        },
                        now_err,
                        sink,
                    );
                }
                Err(ObservationError::InvalidObservation { result, reason, .. }) => {
                    let now_err = host.clock.now_ms();
                    return self.halt(
                        HaltReason::CompensationFailed {
                            step: step_num,
                            result: Some(result),
                            reason: Some(reason),
                        },
                        now_err,
                        sink,
                    );
                }
            };

            let now_eval = host.clock.now_ms();
            if now_eval >= comp_verify_end {
                return self.halt(
                    HaltReason::CompensationFailed {
                        step: step_num,
                        result: Some(VerificationResult::OutcomeUnknown),
                        reason: last_reason,
                    },
                    now_eval,
                    sink,
                );
            }
            let eval = evaluate_post_action(
                &comp_step,
                &receipt,
                &pre_comp,
                &obs,
                Some(obs.operation),
                now_eval,
            );
            sink.record(AuditEvent {
                operation: obs.operation,
                at_ms: now_eval,
                kind: AuditKind::Verification {
                    before: pre_comp.snapshot.id,
                    after: obs.snapshot.id,
                    result: eval.result,
                },
            });
            match eval.result {
                VerificationResult::Verified => {
                    return self.halt(HaltReason::Compensated { step: step_num }, now_eval, sink);
                }
                VerificationResult::Pending => {
                    last_result = VerificationResult::Pending;
                    last_reason = eval.reason;
                }
                terminal => {
                    return self.halt(
                        HaltReason::CompensationFailed {
                            step: step_num,
                            result: Some(terminal),
                            reason: eval.reason,
                        },
                        now_eval,
                        sink,
                    );
                }
            }
        }

        let now_end = host.clock.now_ms();
        self.halt(
            HaltReason::CompensationFailed {
                step: step_num,
                result: Some(last_result),
                reason: last_reason,
            },
            now_end,
            sink,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_post_compensation_reobserve(
        &mut self,
        step_num: NonZeroU16,
        spec: CompensationSpec,
        before: Observation,
        receipt: DispatchReceipt,
        host: &mut EngineHost<'_>,
        sink: &mut impl AuditSink,
    ) -> TickOutcome {
        let comp_step = spec.as_workflow_step();
        let target = comp_step.action.target();
        let fresh = match self.run_capture_observation(
            step_num,
            target,
            RecoveryPolicy::Halt,
            host,
            sink,
        ) {
            Ok(obs) => obs,
            Err(ObservationError::Interrupted(sig)) => {
                self.mid_recovery = Some(RecoveryState::PostCompensationReobserve {
                    spec,
                    before,
                    receipt,
                });
                let now_err = host.clock.now_ms();
                return self.apply_signal(sig, now_err, sink);
            }
            Err(ObservationError::BoundExhausted(v)) => {
                let now_err = host.clock.now_ms();
                return self.halt(HaltReason::BudgetExhausted(v), now_err, sink);
            }
            Err(ObservationError::Adapter(fault)) => {
                let now_err = host.clock.now_ms();
                return self.halt(
                    HaltReason::CompensationFailed {
                        step: step_num,
                        result: Some(VerificationResult::OutcomeUnknown),
                        reason: Some(VerificationReason::DispatchUncertain(fault)),
                    },
                    now_err,
                    sink,
                );
            }
            Err(ObservationError::InvalidObservation { result, reason, .. }) => {
                let now_err = host.clock.now_ms();
                return self.halt(
                    HaltReason::CompensationFailed {
                        step: step_num,
                        result: Some(result),
                        reason: Some(reason),
                    },
                    now_err,
                    sink,
                );
            }
        };

        let now = host.clock.now_ms();
        let eval = evaluate_reconciled_post_action(&comp_step, &receipt, &before, &fresh, now);
        sink.record(AuditEvent {
            operation: fresh.operation,
            at_ms: now,
            kind: AuditKind::Verification {
                before: before.snapshot.id,
                after: fresh.snapshot.id,
                result: eval.result,
            },
        });

        if eval.result == VerificationResult::Verified {
            return self.halt(HaltReason::Compensated { step: step_num }, now, sink);
        }

        self.halt(
            HaltReason::CompensationFailed {
                step: step_num,
                result: Some(eval.result),
                reason: eval.reason,
            },
            now,
            sink,
        )
    }

    // --- Interruption handling ---

    fn process_ready_signals(
        &mut self,
        now: u64,
        host: &mut EngineHost<'_>,
        sink: &mut impl AuditSink,
    ) -> Option<TickOutcome> {
        let mut drained = self.drain_matching_signals(now, host);
        if drained.is_empty() {
            return None;
        }
        drained.sort_by_key(InterruptionSignal::priority_key);

        let mut resumed: Option<TickOutcome> = None;
        for signal in drained {
            if self.terminal_outcome().is_some() {
                break;
            }
            // Re-check scope because an earlier signal in the same batch may have
            // advanced generation (making remaining old-generation signals stale).
            if signal.scope != self.scope {
                continue;
            }
            match signal.kind {
                Interruption::Steer(utterance) => {
                    self.record_steer(utterance);
                }
                Interruption::Enqueue(utterance) => {
                    self.record_enqueued(utterance);
                }
                Interruption::Resume => {
                    if self.phase == Phase::Paused {
                        let outcome = self.apply_resume(now, sink);
                        if self.terminal_outcome().is_some() {
                            return Some(outcome);
                        }
                        resumed = Some(outcome);
                    }
                }
                Interruption::Stop
                | Interruption::Cancel
                | Interruption::Pause
                | Interruption::BargeIn(_)
                | Interruption::Retarget { .. } => {
                    return Some(self.apply_signal(signal, now, sink));
                }
            }
        }
        resumed
    }

    fn intercept_terminal_signal(
        &mut self,
        now: u64,
        host: &mut EngineHost<'_>,
        sink: &mut impl AuditSink,
    ) -> Option<InterruptionSignal> {
        let mut drained = self.drain_matching_signals(now, host);
        if drained.is_empty() {
            return None;
        }
        drained.sort_by_key(InterruptionSignal::priority_key);

        let mut interrupt: Option<InterruptionSignal> = None;
        let mut resumed: Option<InterruptionSignal> = None;
        for signal in drained {
            if self.terminal_outcome().is_some() {
                break;
            }
            if signal.scope != self.scope {
                continue;
            }
            match signal.kind {
                Interruption::Steer(u) if interrupt.is_none() => self.record_steer(u),
                Interruption::Enqueue(u) if interrupt.is_none() => self.record_enqueued(u),
                Interruption::Resume if interrupt.is_none() && self.phase == Phase::Paused => {
                    self.apply_resume(now, sink);
                    resumed = Some(signal);
                }
                Interruption::Stop
                | Interruption::Cancel
                | Interruption::Pause
                | Interruption::BargeIn(_)
                | Interruption::Retarget { .. } => {
                    self.apply_signal(signal, now, sink);
                    interrupt = Some(signal);
                    break;
                }
                _ => {}
            }
        }
        interrupt.or(resumed)
    }

    fn drain_matching_signals(
        &self,
        now: u64,
        host: &mut EngineHost<'_>,
    ) -> Vec<InterruptionSignal> {
        let Some(events) = host.events.as_deref_mut() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for _ in 0..self.options.max_signals_per_drain {
            let Some(signal) = events.poll_signal(now) else {
                break;
            };
            out.extend(signal.for_run(self.scope));
        }
        out
    }

    fn apply_signal(
        &mut self,
        signal: InterruptionSignal,
        now: u64,
        sink: &mut impl AuditSink,
    ) -> TickOutcome {
        let op = self.audit_operation();
        let Some(next_scope) = signal.next_scope(self.scope) else {
            // Stale scope or generation overflow: fail closed on overflow.
            if signal.scope == self.scope {
                self.invalidate_pending_checkpoints();
                sink.record(AuditEvent {
                    operation: op,
                    at_ms: now,
                    kind: AuditKind::Fault(AdapterError::Cancelled),
                });
                return self.halt(HaltReason::GenerationOverflow, now, sink);
            }
            return TickOutcome::Progressed {
                scope: self.scope,
                phase: self.phase,
                step: self.active_step,
            };
        };

        let in_flight_uncertain = self.has_uncertain_in_flight();
        let interrupted_phase = self.phase;

        // Always advance scope generation to invalidate outstanding callbacks.
        self.scope = next_scope;
        sink.record(AuditEvent {
            operation: op,
            at_ms: now,
            kind: AuditKind::Fault(AdapterError::Cancelled),
        });

        match signal.kind {
            Interruption::Stop | Interruption::Cancel => {
                self.invalidate_pending_checkpoints();
                self.pending_steers.clear();
                self.pending_enqueued.clear();
                if let Some(step) = self.active_step {
                    let status = if in_flight_uncertain {
                        StepStatus::OutcomeUnknown
                    } else {
                        StepStatus::Failed
                    };
                    self.mark_step_status(step, status, now, sink);
                }
                let reason = if signal.kind == Interruption::Stop {
                    HaltReason::Stopped(signal)
                } else {
                    HaltReason::Cancelled(signal)
                };
                self.halt(reason, now, sink)
            }
            Interruption::Pause => {
                let resume_target = self.capture_resume_target();
                if in_flight_uncertain {
                    if let Some(step) = self.active_step {
                        self.mark_step_status(step, StepStatus::OutcomeUnknown, now, sink);
                    }
                    if self.step_open {
                        if let Err(v) = self.budget.charge(Charge::FinishStep, now) {
                            return self.halt_budget(v, now, sink);
                        }
                        self.step_open = false;
                    } else if let Err(v) = self.budget.charge(Charge::Transition, now) {
                        return self.halt_budget(v, now, sink);
                    }
                } else if let Err(v) = self.budget.charge(Charge::Transition, now) {
                    return self.halt_budget(v, now, sink);
                }
                self.paused = Some(PausedState {
                    resume_target,
                    in_flight_uncertain,
                });
                self.phase = Phase::Paused;
                TickOutcome::Paused {
                    scope: self.scope,
                    step: self.active_step,
                    in_flight_uncertain,
                }
            }
            Interruption::BargeIn(_) | Interruption::Retarget { .. } => {
                let resume_target = self.capture_resume_target();
                if in_flight_uncertain {
                    if let Some(step) = self.active_step {
                        self.mark_step_status(step, StepStatus::OutcomeUnknown, now, sink);
                    }
                    if self.step_open {
                        if let Err(v) = self.budget.charge(Charge::FinishStep, now) {
                            return self.halt_budget(v, now, sink);
                        }
                        self.step_open = false;
                    } else if let Err(v) = self.budget.charge(Charge::Transition, now) {
                        return self.halt_budget(v, now, sink);
                    }
                } else if let Err(v) = self.budget.charge(Charge::Transition, now) {
                    return self.halt_budget(v, now, sink);
                }
                let requested_target = match signal.kind {
                    Interruption::Retarget { target, .. } => Some(target),
                    _ => None,
                };
                let context = InterruptContext {
                    scope: self.scope,
                    signal,
                    interrupted_phase,
                    active_step: self.active_step,
                    in_flight_uncertain,
                    requested_target,
                };
                self.interrupted = Some(InterruptedState {
                    context,
                    resume_target,
                });
                self.phase = Phase::Interrupted;
                TickOutcome::Interrupted(context)
            }
            Interruption::Resume | Interruption::Steer(_) | Interruption::Enqueue(_) => {
                TickOutcome::Progressed {
                    scope: self.scope,
                    phase: self.phase,
                    step: self.active_step,
                }
            }
        }
    }

    fn apply_resume(&mut self, now: u64, sink: &mut impl AuditSink) -> TickOutcome {
        if let Err(v) = self.budget.charge(Charge::Transition, now) {
            return self.halt_budget(v, now, sink);
        }
        let deadline_ms = match self.budget.deadline(now) {
            Ok(d) => d,
            Err(v) => return self.halt_budget(v, now, sink),
        };
        let paused = self
            .paused
            .take()
            .expect("Paused phase always has paused state");
        self.restore_resume_target(paused.resume_target, now, deadline_ms);
        TickOutcome::Progressed {
            scope: self.scope,
            phase: self.phase,
            step: self.active_step,
        }
    }

    fn has_uncertain_in_flight(&self) -> bool {
        if let Some(ref flight) = self.in_flight {
            return !matches!(flight.receipt.status, DispatchStatus::Rejected(_));
        }
        if let Some(ref rec) = self.mid_recovery {
            return matches!(
                rec,
                RecoveryState::PrepareRefocus {
                    for_reconciliation: true,
                    ..
                } | RecoveryState::PostDispatchReobserve { .. }
                    | RecoveryState::PostDispatchRefocusAndReconcile { .. }
                    | RecoveryState::PrepareCompensate { .. }
                    | RecoveryState::Compensate { .. }
                    | RecoveryState::PostCompensationReobserve { .. }
            );
        }
        if let Some(ref clar) = self.pending_clarification {
            return clar.request.post_dispatch
                || clar
                    .in_flight
                    .as_ref()
                    .is_some_and(|f| !matches!(f.receipt.status, DispatchStatus::Rejected(_)));
        }
        if let Some(ref rec) = self.pending_recovery {
            return matches!(
                rec.proposal,
                RecoveryProposal::Refocus {
                    for_reconciliation: true,
                    ..
                } | RecoveryProposal::Compensate { .. }
            ) || rec
                .in_flight
                .as_ref()
                .is_some_and(|f| !matches!(f.receipt.status, DispatchStatus::Rejected(_)));
        }
        if let Some(ref paused) = self.paused {
            return paused.in_flight_uncertain;
        }
        if let Some(ref interrupted) = self.interrupted {
            return interrupted.context.in_flight_uncertain;
        }
        false
    }

    fn capture_resume_target(&mut self) -> ResumeTarget {
        // Invalidate any approvals tied to the previous generation.
        self.pending_approval = None;
        self.approved_dispatch = None;

        if let Some(flight) = self.in_flight.take() {
            if !matches!(flight.receipt.status, DispatchStatus::Rejected(_)) {
                return ResumeTarget::PostDispatchReconcile(flight);
            }
            return ResumeTarget::PreObserve;
        }

        if let Some(recovery) = self.mid_recovery.take() {
            return match recovery {
                RecoveryState::PrepareRefocus {
                    for_reconciliation: false,
                    ..
                }
                | RecoveryState::PreActionRefocus { .. } => ResumeTarget::PreObserve,
                RecoveryState::PrepareRefocus {
                    for_reconciliation: true,
                    in_flight: Some(flight),
                } => ResumeTarget::PostDispatchReconcile(flight),
                RecoveryState::PrepareRefocus {
                    for_reconciliation: true,
                    in_flight: None,
                } => ResumeTarget::PreObserve,
                RecoveryState::PostDispatchReobserve { before, receipt }
                | RecoveryState::PostDispatchRefocusAndReconcile {
                    before, receipt, ..
                } => ResumeTarget::PostDispatchReconcile(InFlightDispatchState {
                    before,
                    receipt,
                    window: Window::Input,
                }),
                RecoveryState::PrepareCompensate {
                    spec,
                    orig_in_flight,
                }
                | RecoveryState::Compensate {
                    spec,
                    orig_in_flight,
                    ..
                } => {
                    // Re-observe compensation target and re-propose under the new generation
                    // so the old review is invalid and the new proposal stays bound to a fresh snapshot.
                    ResumeTarget::PrepareCompensate {
                        spec,
                        orig_in_flight,
                    }
                }
                RecoveryState::PostCompensationReobserve {
                    spec,
                    before,
                    receipt,
                } => ResumeTarget::PostCompensationReconcile {
                    spec,
                    before,
                    receipt,
                },
            };
        }

        if let Some(mut clar) = self.pending_clarification.take() {
            clar.request.scope = self.scope;
            return ResumeTarget::AwaitingClarification(clar);
        }

        if let Some(mut rec) = self.pending_recovery.take() {
            update_proposal_scope(&mut rec.proposal, self.scope);
            return ResumeTarget::AwaitingRecoveryApproval(rec);
        }

        if let Some(paused) = self.paused.take() {
            return paused.resume_target;
        }

        if let Some(interrupted) = self.interrupted.take() {
            return interrupted.resume_target;
        }

        match self.phase {
            Phase::BetweenSteps => ResumeTarget::BetweenSteps,
            _ => ResumeTarget::PreObserve,
        }
    }

    fn restore_resume_target(&mut self, target: ResumeTarget, now: u64, deadline_ms: u64) {
        match target {
            ResumeTarget::BetweenSteps => {
                self.phase = Phase::BetweenSteps;
            }
            ResumeTarget::PreObserve => {
                self.phase = Phase::PreObserve;
            }
            ResumeTarget::PostDispatchReconcile(flight) => {
                self.mid_recovery = Some(RecoveryState::PostDispatchReobserve {
                    before: flight.before,
                    receipt: flight.receipt,
                });
                self.phase = Phase::MidRecovery;
            }
            ResumeTarget::PrepareCompensate {
                spec,
                orig_in_flight,
            } => {
                self.mid_recovery = Some(RecoveryState::PrepareCompensate {
                    spec,
                    orig_in_flight,
                });
                self.phase = Phase::MidRecovery;
            }
            ResumeTarget::PostCompensationReconcile {
                spec,
                before,
                receipt,
            } => {
                self.mid_recovery = Some(RecoveryState::PostCompensationReobserve {
                    spec,
                    before,
                    receipt,
                });
                self.phase = Phase::MidRecovery;
            }
            ResumeTarget::AwaitingClarification(mut clar) => {
                clar.request.scope = self.scope;
                self.pending_clarification = Some(clar);
                self.phase = Phase::AwaitingClarification;
            }
            ResumeTarget::AwaitingRecoveryApproval(mut rec) => match rec.proposal {
                RecoveryProposal::Compensate { spec, .. } => {
                    let snapshot_ok = rec.snapshot.as_ref().is_some_and(|s| {
                        s.fresh_at(now) && s.surface.target() == spec.action.target()
                    });
                    if snapshot_ok {
                        refresh_proposal(&mut rec.proposal, self.scope, now, deadline_ms);
                        self.pending_recovery = Some(rec);
                        self.phase = Phase::AwaitingRecoveryApproval;
                    } else {
                        self.mid_recovery = Some(RecoveryState::PrepareCompensate {
                            spec,
                            orig_in_flight: rec.in_flight,
                        });
                        self.phase = Phase::MidRecovery;
                    }
                }
                RecoveryProposal::Refocus {
                    for_reconciliation, ..
                } => {
                    let stale_snapshot = rec.snapshot.as_ref().is_some_and(|s| !s.fresh_at(now));
                    if stale_snapshot {
                        self.mid_recovery = Some(RecoveryState::PrepareRefocus {
                            for_reconciliation,
                            in_flight: rec.in_flight,
                        });
                        self.phase = Phase::MidRecovery;
                    } else {
                        refresh_proposal(&mut rec.proposal, self.scope, now, deadline_ms);
                        self.pending_recovery = Some(rec);
                        self.phase = Phase::AwaitingRecoveryApproval;
                    }
                }
            },
        }
    }

    fn invalidate_pending_checkpoints(&mut self) {
        self.pending_approval = None;
        self.approved_dispatch = None;
        self.in_flight = None;
        self.pending_clarification = None;
        self.pending_recovery = None;
        self.mid_recovery = None;
        self.paused = None;
        self.interrupted = None;
    }

    fn record_steer(&mut self, utterance: UtteranceId) {
        if self.pending_steers.len() < usize::from(self.options.max_pending_queue) {
            self.pending_steers.push_back(utterance);
        }
    }

    fn record_enqueued(&mut self, utterance: UtteranceId) {
        if self.pending_enqueued.len() < usize::from(self.options.max_pending_queue) {
            self.pending_enqueued.push_back(utterance);
        }
    }

    // --- Port bridge helpers ---

    fn run_capture_observation(
        &mut self,
        step_num: NonZeroU16,
        target: Target,
        recovery: RecoveryPolicy,
        host: &mut EngineHost<'_>,
        sink: &mut impl AuditSink,
    ) -> Result<Observation, ObservationError> {
        let scope = self.scope;
        let max_drain = self.options.max_signals_per_drain;
        let mut tap = host
            .events
            .as_deref_mut()
            .map(|src| EventTap::new(src, scope, max_drain));

        let result = {
            let port = match target {
                Target::Browser(_) => match host.browser.as_deref_mut() {
                    Some(adapter) => SurfacePort::Browser(adapter),
                    None => return Err(ObservationError::Adapter(AdapterError::Unavailable)),
                },
                Target::App(_) => match host.desktop.as_deref_mut() {
                    Some(adapter) => SurfacePort::App(adapter),
                    None => return Err(ObservationError::Adapter(AdapterError::Unavailable)),
                },
            };
            let mut vhost = VerificationHost {
                port,
                clock: host.clock,
                events: tap.as_mut().map(|t| t as &mut dyn EventSource),
            };
            capture_observation(
                scope,
                step_num,
                target,
                recovery,
                &mut vhost,
                &mut self.budget,
                sink,
            )
        };

        if let Some(tap) = tap {
            for u in tap.steers {
                self.record_steer(u);
            }
            for u in tap.enqueued {
                self.record_enqueued(u);
            }
        }
        result
    }

    fn run_verify_after_dispatch(
        &mut self,
        step: &WorkflowStep,
        in_flight: &InFlightDispatchState,
        host: &mut EngineHost<'_>,
        sink: &mut impl AuditSink,
    ) -> (VerificationOutcome, Option<Observation>) {
        let scope = self.scope;
        let max_drain = self.options.max_signals_per_drain;
        let mut tap = host
            .events
            .as_deref_mut()
            .map(|src| EventTap::new(src, scope, max_drain));
        let mut recorded: Option<Observation> = None;

        let outcome = match step.action.target() {
            Target::Browser(_) => match host.browser.as_deref_mut() {
                Some(adapter) => {
                    let mut recorder = BrowserRecorder {
                        inner: adapter,
                        last: &mut recorded,
                    };
                    let mut vhost = VerificationHost {
                        port: SurfacePort::Browser(&mut recorder),
                        clock: host.clock,
                        events: tap.as_mut().map(|t| t as &mut dyn EventSource),
                    };
                    verify_after_dispatch(
                        step,
                        in_flight.window,
                        &in_flight.before,
                        &in_flight.receipt,
                        &mut vhost,
                        &mut self.budget,
                        sink,
                    )
                }
                None => unavailable_verification_outcome(&in_flight.before, &in_flight.receipt),
            },
            Target::App(_) => match host.desktop.as_deref_mut() {
                Some(adapter) => {
                    let mut recorder = DesktopRecorder {
                        inner: adapter,
                        last: &mut recorded,
                    };
                    let mut vhost = VerificationHost {
                        port: SurfacePort::App(&mut recorder),
                        clock: host.clock,
                        events: tap.as_mut().map(|t| t as &mut dyn EventSource),
                    };
                    verify_after_dispatch(
                        step,
                        in_flight.window,
                        &in_flight.before,
                        &in_flight.receipt,
                        &mut vhost,
                        &mut self.budget,
                        sink,
                    )
                }
                None => unavailable_verification_outcome(&in_flight.before, &in_flight.receipt),
            },
        };

        if let Some(tap) = tap {
            for u in tap.steers {
                self.record_steer(u);
            }
            for u in tap.enqueued {
                self.record_enqueued(u);
            }
        }
        (outcome, recorded)
    }

    // --- Budget, audit, and state helpers ---

    fn charge_recovery(
        &mut self,
        step_num: NonZeroU16,
        policy: RecoveryPolicy,
        now: u64,
        sink: &mut impl AuditSink,
    ) -> Result<(), BoundViolation> {
        self.budget.charge(Charge::Recovery, now)?;
        let op = self.current_operation(step_num);
        if let Some(rec) = self.step_record_mut(step_num) {
            rec.recoveries_used = rec.recoveries_used.saturating_add(1);
        }
        sink.record(AuditEvent {
            operation: op,
            at_ms: now,
            kind: AuditKind::Recovery(policy),
        });
        Ok(())
    }

    fn check_deadline_or_halt(
        &mut self,
        now: u64,
        sink: &mut impl AuditSink,
    ) -> Result<u64, EngineInputError> {
        match self.budget.deadline(now) {
            Ok(d) => Ok(d),
            Err(v) => {
                self.halt_budget(v, now, sink);
                Err(EngineInputError::BudgetExhausted(v))
            }
        }
    }

    fn charge_or_halt(
        &mut self,
        charge: Charge,
        now: u64,
        sink: &mut impl AuditSink,
    ) -> Result<(), EngineInputError> {
        match self.budget.charge(charge, now) {
            Ok(()) => Ok(()),
            Err(v) => {
                self.halt_budget(v, now, sink);
                Err(EngineInputError::BudgetExhausted(v))
            }
        }
    }

    fn halt_budget(
        &mut self,
        violation: BoundViolation,
        now: u64,
        sink: &mut impl AuditSink,
    ) -> TickOutcome {
        let op = self.audit_operation();
        sink.record(AuditEvent {
            operation: op,
            at_ms: now,
            kind: AuditKind::Exhausted(violation),
        });
        self.halt(HaltReason::BudgetExhausted(violation), now, sink)
    }

    fn halt(&mut self, reason: HaltReason, _now: u64, _sink: &mut impl AuditSink) -> TickOutcome {
        self.invalidate_pending_checkpoints();
        self.halt_reason = Some(reason);
        self.phase = Phase::Halted;
        TickOutcome::Halted {
            scope: self.scope,
            step: self.active_step,
            reason,
        }
    }

    fn mark_step_status(
        &mut self,
        step: NonZeroU16,
        status: StepStatus,
        now: u64,
        sink: &mut impl AuditSink,
    ) {
        if let Some(rec) = self.step_record_mut(step) {
            rec.status = status;
        }
        sink.record(AuditEvent {
            operation: self.audit_operation(),
            at_ms: now,
            kind: AuditKind::Status(status),
        });
    }

    fn step_record_mut(&mut self, step: NonZeroU16) -> Option<&mut StepRecord> {
        self.step_records.get_mut(usize::from(step.get() - 1))
    }

    fn current_operation(&self, step: NonZeroU16) -> OperationId {
        OperationId {
            scope: self.scope,
            step,
            sequence: NonZeroU16::new(self.budget.usage().transitions.max(1))
                .expect("non-zero transition sequence"),
        }
    }

    fn audit_operation(&self) -> OperationId {
        let step = self
            .active_step
            .or_else(|| {
                NonZeroU16::new((self.next_step_index + 1).min(self.plan.steps.len()) as u16)
            })
            .unwrap_or(NonZeroU16::MIN);
        self.current_operation(step)
    }

    fn completed_outcome(&self) -> TickOutcome {
        let steps_verified = self
            .step_records
            .iter()
            .filter(|r| r.status == StepStatus::Verified)
            .count() as u16;
        let steps_skipped = self.step_records.iter().filter(|r| r.skipped).count() as u16;
        TickOutcome::Completed {
            scope: self.scope,
            steps_verified,
            steps_skipped,
        }
    }

    fn terminal_outcome(&self) -> Option<TickOutcome> {
        match self.phase {
            Phase::Completed => Some(self.completed_outcome()),
            Phase::Halted => Some(TickOutcome::Halted {
                scope: self.scope,
                step: self.active_step,
                reason: self
                    .halt_reason
                    .expect("Halted phase always has halt_reason"),
            }),
            _ => None,
        }
    }
}

// --- Internal helpers & wrappers ---

struct EventTap<'a> {
    inner: &'a mut dyn EventSource,
    scope: Scope,
    max_drain: u16,
    steers: Vec<UtteranceId>,
    enqueued: Vec<UtteranceId>,
}

impl<'a> EventTap<'a> {
    fn new(inner: &'a mut dyn EventSource, scope: Scope, max_drain: u16) -> Self {
        Self {
            inner,
            scope,
            max_drain,
            steers: Vec::new(),
            enqueued: Vec::new(),
        }
    }
}

impl EventSource for EventTap<'_> {
    fn poll_signal(&mut self, now_ms: u64) -> Option<InterruptionSignal> {
        let mut matching = Vec::new();
        for _ in 0..self.max_drain {
            let Some(sig) = self.inner.poll_signal(now_ms) else {
                break;
            };
            matching.extend(sig.for_run(self.scope));
        }
        matching.sort_by_key(InterruptionSignal::priority_key);

        for sig in matching {
            match sig.kind {
                Interruption::Steer(u) => self.steers.push(u),
                Interruption::Enqueue(u) => self.enqueued.push(u),
                Interruption::Resume => {}
                Interruption::Stop
                | Interruption::Cancel
                | Interruption::Pause
                | Interruption::BargeIn(_)
                | Interruption::Retarget { .. } => return Some(sig),
            }
        }
        None
    }
}

struct BrowserRecorder<'a> {
    inner: &'a mut dyn BrowserAdapter,
    last: &'a mut Option<Observation>,
}

impl BrowserAdapter for BrowserRecorder<'_> {
    fn observe(
        &mut self,
        request: &ObserveRequest<super::BrowserContext>,
    ) -> Result<Observation, AdapterError> {
        let obs = self.inner.observe(request)?;
        *self.last = Some(obs.clone());
        Ok(obs)
    }

    fn dispatch(
        &mut self,
        request: &DispatchRequest<super::BrowserContext, BrowserAction>,
    ) -> DispatchReceipt {
        self.inner.dispatch(request)
    }
}

struct DesktopRecorder<'a> {
    inner: &'a mut dyn DesktopAppAdapter,
    last: &'a mut Option<Observation>,
}

impl DesktopAppAdapter for DesktopRecorder<'_> {
    fn observe(
        &mut self,
        request: &ObserveRequest<super::AppContext>,
    ) -> Result<Observation, AdapterError> {
        let obs = self.inner.observe(request)?;
        *self.last = Some(obs.clone());
        Ok(obs)
    }

    fn dispatch(
        &mut self,
        request: &DispatchRequest<super::AppContext, AppAction>,
    ) -> DispatchReceipt {
        self.inner.dispatch(request)
    }
}

#[allow(clippy::too_many_arguments)]
fn dispatch_action(
    host: &mut EngineHost<'_>,
    operation: OperationId,
    action: Action,
    delivery: Delivery,
    expected_snapshot: SnapshotId,
    review: ReviewId,
    proposed_ms: u64,
    deadline_ms: u64,
) -> DispatchReceipt {
    match action {
        Action::Browser(target, browser_action) => match host.browser.as_deref_mut() {
            Some(adapter) => adapter.dispatch(&DispatchRequest {
                operation,
                target,
                action: browser_action,
                delivery,
                expected_snapshot,
                review,
                proposed_ms,
                deadline_ms,
            }),
            None => DispatchReceipt {
                operation,
                status: DispatchStatus::Rejected(AdapterError::Unavailable),
            },
        },
        Action::App(target, app_action) => match host.desktop.as_deref_mut() {
            Some(adapter) => adapter.dispatch(&DispatchRequest {
                operation,
                target,
                action: app_action,
                delivery,
                expected_snapshot,
                review,
                proposed_ms,
                deadline_ms,
            }),
            None => DispatchReceipt {
                operation,
                status: DispatchStatus::Rejected(AdapterError::Unavailable),
            },
        },
        Action::Observe(_) => DispatchReceipt {
            operation,
            status: DispatchStatus::Rejected(AdapterError::Unsupported),
        },
    }
}

fn unavailable_verification_outcome(
    before: &Observation,
    receipt: &DispatchReceipt,
) -> VerificationOutcome {
    VerificationOutcome {
        result: VerificationResult::OutcomeUnknown,
        step_status: StepStatus::OutcomeUnknown,
        polls: 0,
        before: before.snapshot.id,
        after: None,
        reason: None,
        side_effects: Vec::new(),
        diff: None,
        dispatch_uncertain: matches!(receipt.status, DispatchStatus::OutcomeUnknown(_)),
        adapter_error: Some(AdapterError::Unavailable),
        bound_violation: None,
        interrupted: None,
        suggested_recovery: Some(RecoveryPolicy::Halt),
    }
}

fn evaluate_reconciled_post_action(
    step: &WorkflowStep,
    receipt: &DispatchReceipt,
    before: &Observation,
    after: &Observation,
    now_ms: u64,
) -> super::TransitionEvaluation {
    if after.operation.scope == before.operation.scope {
        return evaluate_post_action(step, receipt, before, after, Some(after.operation), now_ms);
    }
    // Cross-generation read-only reconciliation after Pause/Resume or BargeIn/Continue
    // on the same (owner, workflow) with strictly newer generation and sequence.
    if after.operation.scope.owner == before.operation.scope.owner
        && after.operation.scope.workflow == before.operation.scope.workflow
        && after.operation.scope.generation > before.operation.scope.generation
    {
        let mut aligned_before = before.clone();
        aligned_before.operation.scope = after.operation.scope;
        let mut aligned_receipt = *receipt;
        aligned_receipt.operation.scope = after.operation.scope;
        return evaluate_post_action(
            step,
            &aligned_receipt,
            &aligned_before,
            after,
            Some(after.operation),
            now_ms,
        );
    }
    evaluate_post_action(step, receipt, before, after, Some(after.operation), now_ms)
}

fn evaluate_observe_expectation(
    step: &WorkflowStep,
    prev_same_target: Option<&Snapshot>,
    snap: &Snapshot,
) -> (VerificationResult, Option<VerificationReason>) {
    let target = step.action.target();
    match step.expect {
        Expectation::Foreground => {
            if snap.active == Some(target) {
                (VerificationResult::Verified, None)
            } else {
                (
                    VerificationResult::Mismatch(Mismatch::ContextDrift),
                    Some(VerificationReason::NotForeground),
                )
            }
        }
        Expectation::PageReady(expected_page) => match snap.surface {
            Surface::Browser { page, load, .. } => {
                if page != expected_page {
                    (
                        VerificationResult::Mismatch(Mismatch::ContextDrift),
                        Some(VerificationReason::WrongPage {
                            expected: expected_page,
                            actual: page,
                        }),
                    )
                } else if load == LoadState::Ready {
                    (VerificationResult::Verified, None)
                } else if load == LoadState::Failed {
                    (
                        VerificationResult::Mismatch(Mismatch::PredicateNotMet),
                        Some(VerificationReason::PageLoadFailed),
                    )
                } else {
                    (
                        VerificationResult::Pending,
                        Some(VerificationReason::PageNotReady(load)),
                    )
                }
            }
            Surface::App(_) => (
                VerificationResult::Mismatch(Mismatch::ContextDrift),
                Some(VerificationReason::TargetMismatch),
            ),
        },
        Expectation::Changed => match prev_same_target {
            Some(prev) if !diff_snapshots(prev, snap).has_observable_change() => (
                VerificationResult::Pending,
                Some(VerificationReason::ExpectationUnmet),
            ),
            _ => (VerificationResult::Verified, None),
        },
        Expectation::Available(control_id) => {
            if snap
                .controls
                .iter()
                .any(|c| c.control == control_id && c.enabled)
            {
                (VerificationResult::Verified, None)
            } else {
                (
                    VerificationResult::Mismatch(Mismatch::UnavailableControl),
                    Some(VerificationReason::ControlUnavailable(control_id)),
                )
            }
        }
        Expectation::Focused(control_id) => {
            if snap
                .controls
                .iter()
                .any(|c| c.control == control_id && c.enabled && c.focused)
            {
                (VerificationResult::Verified, None)
            } else {
                (
                    VerificationResult::Mismatch(Mismatch::PredicateNotMet),
                    Some(VerificationReason::ControlNotFocused(control_id)),
                )
            }
        }
        Expectation::Checked { control, checked } => {
            if snap
                .controls
                .iter()
                .any(|c| c.control == control && c.enabled && c.checked == Some(checked))
            {
                (VerificationResult::Verified, None)
            } else {
                (
                    VerificationResult::Mismatch(Mismatch::PredicateNotMet),
                    Some(VerificationReason::ExpectationUnmet),
                )
            }
        }
        Expectation::ValueMatches { field, value } => {
            if snap
                .controls
                .iter()
                .any(|c| c.control == field && c.enabled && c.value_matches == Some(value))
            {
                (VerificationResult::Verified, None)
            } else {
                (
                    VerificationResult::Mismatch(Mismatch::PredicateNotMet),
                    Some(VerificationReason::ExpectationUnmet),
                )
            }
        }
        Expectation::SlotReady(slot) => {
            if snap.slot_ready == Some(slot) {
                (VerificationResult::Verified, None)
            } else {
                (
                    VerificationResult::Mismatch(Mismatch::PredicateNotMet),
                    Some(VerificationReason::SlotHandoffMissing(slot)),
                )
            }
        }
    }
}

fn compensation_compatible(spec: CompensationSpec) -> bool {
    if matches!(spec.action, Action::Observe(_)) {
        return false;
    }
    if matches!(spec.action.target(), Target::App(_))
        && (matches!(spec.require, Precondition::AtPage(_))
            || matches!(spec.expect, Expectation::PageReady(_)))
    {
        return false;
    }
    if spec.delivery == Delivery::Background
        && (matches!(
            spec.action,
            Action::App(_, AppAction::FocusWindow | AppAction::FocusField(_))
                | Action::Browser(_, BrowserAction::SelectTab)
        ) || matches!(spec.expect, Expectation::Foreground))
    {
        return false;
    }
    match spec.action {
        Action::App(_, AppAction::Copy { into, .. })
        | Action::Browser(_, BrowserAction::Copy { into, .. }) => {
            spec.expect == Expectation::SlotReady(into)
        }
        Action::App(_, AppAction::Insert { field, value }) => {
            spec.require == Precondition::Focused(field)
                && spec.expect == Expectation::ValueMatches { field, value }
        }
        Action::Browser(_, BrowserAction::Fill { field, value }) => {
            matches!(spec.require, Precondition::Available(id) | Precondition::Focused(id) if id == field)
                && spec.expect == Expectation::ValueMatches { field, value }
        }
        Action::Browser(_, BrowserAction::Navigate(page)) => {
            spec.expect == Expectation::PageReady(page)
        }
        Action::App(_, AppAction::FocusWindow) | Action::Browser(_, BrowserAction::SelectTab) => {
            spec.expect == Expectation::Foreground
        }
        Action::App(_, AppAction::FocusField(control)) => {
            spec.expect == Expectation::Focused(control)
        }
        _ => true,
    }
}

fn step_consumed_slot(action: Action) -> Option<SlotId> {
    match action {
        Action::Browser(_, BrowserAction::Fill { value, .. })
        | Action::App(_, AppAction::Insert { value, .. }) => Some(value),
        _ => None,
    }
}

fn step_produced_slot(action: Action) -> Option<SlotId> {
    match action {
        Action::Browser(_, BrowserAction::Copy { into, .. })
        | Action::App(_, AppAction::Copy { into, .. }) => Some(into),
        _ => None,
    }
}

fn review_timing_valid(now_ms: u64, proposed_ms: u64, deadline_ms: u64) -> bool {
    now_ms < deadline_ms
        && now_ms
            .checked_sub(proposed_ms)
            .is_some_and(|age| age < REVIEW_MS)
}

fn update_proposal_scope(proposal: &mut RecoveryProposal, scope: Scope) {
    match proposal {
        RecoveryProposal::Refocus { scope: s, .. }
        | RecoveryProposal::Compensate { scope: s, .. } => {
            *s = scope;
        }
    }
}

fn refresh_proposal(
    proposal: &mut RecoveryProposal,
    scope: Scope,
    proposed_ms: u64,
    deadline_ms: u64,
) {
    match proposal {
        RecoveryProposal::Refocus {
            scope: s,
            proposed_ms: p,
            deadline_ms: d,
            ..
        }
        | RecoveryProposal::Compensate {
            scope: s,
            proposed_ms: p,
            deadline_ms: d,
            ..
        } => {
            *s = scope;
            *p = proposed_ms;
            *d = deadline_ms;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::orchestration::{
        AppContext, AppId, BrowserContext, ControlId, ControlState, ExecutionBounds, LabelId,
        OriginId, OwnerId, PageId, ProcessId, Role, SessionId, TabId, WindowId, WorkflowId,
        WorkflowIntent,
    };
    use std::cell::Cell;

    fn nz64(n: u64) -> std::num::NonZeroU64 {
        std::num::NonZeroU64::new(n).unwrap()
    }

    fn nz16(n: u16) -> NonZeroU16 {
        NonZeroU16::new(n).unwrap()
    }

    fn scope(generation: u64) -> Scope {
        Scope {
            owner: OwnerId(nz64(1)),
            workflow: WorkflowId(nz64(2)),
            generation,
        }
    }

    fn intent() -> WorkflowIntent {
        WorkflowIntent {
            scope: scope(1),
            utterance: UtteranceId(nz64(10)),
        }
    }

    fn browser_ctx() -> BrowserContext {
        BrowserContext {
            session: SessionId(nz64(100)),
            tab: TabId(nz64(101)),
            origin: OriginId(nz64(102)),
        }
    }

    fn app_a() -> AppContext {
        AppContext {
            app: AppId(nz64(200)),
            process: ProcessId(nz64(201)),
            window: WindowId(nz64(202)),
        }
    }

    fn app_b() -> AppContext {
        AppContext {
            app: AppId(nz64(300)),
            process: ProcessId(nz64(301)),
            window: WindowId(nz64(302)),
        }
    }

    fn button(id: u64, label: u64) -> ControlState {
        ControlState {
            control: ControlId(nz64(id)),
            label: LabelId(nz64(label)),
            role: Role::Button,
            enabled: true,
            focused: false,
            checked: None,
            value_matches: None,
        }
    }

    fn field(id: u64, label: u64, focused: bool, value_matches: Option<SlotId>) -> ControlState {
        ControlState {
            control: ControlId(nz64(id)),
            label: LabelId(nz64(label)),
            role: Role::Field,
            enabled: true,
            focused,
            checked: None,
            value_matches,
        }
    }

    struct ManualClock {
        now: Cell<u64>,
    }

    impl ManualClock {
        fn new(start: u64) -> Self {
            Self {
                now: Cell::new(start),
            }
        }

        fn advance(&self, delta: u64) {
            self.now.set(self.now.get().saturating_add(delta));
        }

        fn set(&self, ts: u64) {
            self.now.set(ts);
        }
    }

    impl Clock for ManualClock {
        fn now_ms(&self) -> u64 {
            self.now.get()
        }
    }

    struct ScriptedEvents {
        queue: VecDeque<InterruptionSignal>,
    }

    impl ScriptedEvents {
        fn new(signals: impl IntoIterator<Item = InterruptionSignal>) -> Self {
            Self {
                queue: signals.into_iter().collect(),
            }
        }

        fn push(&mut self, sig: InterruptionSignal) {
            self.queue.push_back(sig);
        }
    }

    impl EventSource for ScriptedEvents {
        fn poll_signal(&mut self, now_ms: u64) -> Option<InterruptionSignal> {
            let pos = self.queue.iter().position(|s| s.at_ms <= now_ms)?;
            self.queue.remove(pos)
        }
    }

    struct ScriptedBrowser<'a> {
        clock: &'a ManualClock,
        observes: VecDeque<(u64, Result<Snapshot, AdapterError>)>,
        dispatches: VecDeque<(u64, DispatchStatus)>,
        dispatch_log: Vec<(OperationId, BrowserAction, Delivery, ReviewId)>,
        observe_ops: Vec<OperationId>,
    }

    impl<'a> ScriptedBrowser<'a> {
        fn new(clock: &'a ManualClock) -> Self {
            Self {
                clock,
                observes: VecDeque::new(),
                dispatches: VecDeque::new(),
                dispatch_log: Vec::new(),
                observe_ops: Vec::new(),
            }
        }

        fn push_observe(&mut self, advance_ms: u64, res: Result<Snapshot, AdapterError>) {
            self.observes.push_back((advance_ms, res));
        }

        fn push_dispatch(&mut self, advance_ms: u64, status: DispatchStatus) {
            self.dispatches.push_back((advance_ms, status));
        }
    }

    impl BrowserAdapter for ScriptedBrowser<'_> {
        fn observe(
            &mut self,
            request: &ObserveRequest<BrowserContext>,
        ) -> Result<Observation, AdapterError> {
            self.observe_ops.push(request.operation);
            let (advance, res) = self
                .observes
                .pop_front()
                .expect("scripted browser observe available");
            self.clock.advance(advance);
            res.map(|snapshot| Observation {
                operation: request.operation,
                snapshot,
            })
        }

        fn dispatch(
            &mut self,
            request: &DispatchRequest<BrowserContext, BrowserAction>,
        ) -> DispatchReceipt {
            self.dispatch_log.push((
                request.operation,
                request.action,
                request.delivery,
                request.review,
            ));
            let (advance, status) = self
                .dispatches
                .pop_front()
                .unwrap_or((0, DispatchStatus::Accepted));
            self.clock.advance(advance);
            DispatchReceipt {
                operation: request.operation,
                status,
            }
        }
    }

    struct ScriptedDesktop<'a> {
        clock: &'a ManualClock,
        observes: VecDeque<(u64, Result<Snapshot, AdapterError>)>,
        dispatches: VecDeque<(u64, DispatchStatus)>,
        dispatch_log: Vec<(OperationId, AppContext, AppAction, Delivery, ReviewId)>,
        observe_ops: Vec<OperationId>,
    }

    impl<'a> ScriptedDesktop<'a> {
        fn new(clock: &'a ManualClock) -> Self {
            Self {
                clock,
                observes: VecDeque::new(),
                dispatches: VecDeque::new(),
                dispatch_log: Vec::new(),
                observe_ops: Vec::new(),
            }
        }

        fn push_observe(&mut self, advance_ms: u64, res: Result<Snapshot, AdapterError>) {
            self.observes.push_back((advance_ms, res));
        }

        fn push_dispatch(&mut self, advance_ms: u64, status: DispatchStatus) {
            self.dispatches.push_back((advance_ms, status));
        }
    }

    impl DesktopAppAdapter for ScriptedDesktop<'_> {
        fn observe(
            &mut self,
            request: &ObserveRequest<AppContext>,
        ) -> Result<Observation, AdapterError> {
            self.observe_ops.push(request.operation);
            let (advance, res) = self
                .observes
                .pop_front()
                .expect("scripted desktop observe available");
            self.clock.advance(advance);
            res.map(|snapshot| Observation {
                operation: request.operation,
                snapshot,
            })
        }

        fn dispatch(
            &mut self,
            request: &DispatchRequest<AppContext, AppAction>,
        ) -> DispatchReceipt {
            self.dispatch_log.push((
                request.operation,
                request.target,
                request.action,
                request.delivery,
                request.review,
            ));
            let (advance, status) = self
                .dispatches
                .pop_front()
                .unwrap_or((0, DispatchStatus::Accepted));
            self.clock.advance(advance);
            DispatchReceipt {
                operation: request.operation,
                status,
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn browser_snap(
        id: u64,
        captured_ms: u64,
        revision: u64,
        active: Option<Target>,
        page: u64,
        load: LoadState,
        slot_ready: Option<SlotId>,
        controls: Vec<ControlState>,
    ) -> Snapshot {
        Snapshot {
            id: SnapshotId(nz64(id)),
            captured_ms,
            surface: Surface::Browser {
                context: browser_ctx(),
                page: PageId(nz64(page)),
                load,
            },
            active,
            revision,
            slot_ready,
            controls,
        }
    }

    fn app_snap(
        ctx: AppContext,
        id: u64,
        captured_ms: u64,
        revision: u64,
        active: Option<Target>,
        slot_ready: Option<SlotId>,
        controls: Vec<ControlState>,
    ) -> Snapshot {
        Snapshot {
            id: SnapshotId(nz64(id)),
            captured_ms,
            surface: Surface::App(ctx),
            active,
            revision,
            slot_ready,
            controls,
        }
    }

    fn approve_request(req: ApprovalRequest, review_id: u64) -> ReviewDecision {
        ReviewDecision::Approved {
            scope: req.scope,
            step: req.step,
            review: ReviewId(nz64(review_id)),
            proposed_ms: req.proposed_ms,
            expected_snapshot: req.snapshot,
        }
    }

    #[test]
    fn multi_step_browser_and_multi_app_progression_with_slot_handoff_and_finish_step() {
        let clock = ManualClock::new(1_000);
        let slot = SlotId(nz64(50));
        let src = ControlId(nz64(60));
        let field_a = ControlId(nz64(61));
        let btn_b = ControlId(nz64(62));

        let plan = WorkflowPlan {
            intent: intent(),
            bounds: ExecutionBounds {
                step_ms: 5_000,
                workflow_ms: 60_000,
                ..Default::default()
            },
            steps: vec![
                // 1. Read-only browser observation (no approval required)
                WorkflowStep {
                    action: Action::Observe(Target::Browser(browser_ctx())),
                    delivery: Delivery::Background,
                    require: Precondition::AtPage(PageId(nz64(1))),
                    expect: Expectation::PageReady(PageId(nz64(1))),
                    recovery: RecoveryPolicy::Halt,
                },
                // 2. Background browser copy into slot
                WorkflowStep {
                    action: Action::Browser(
                        browser_ctx(),
                        BrowserAction::Copy {
                            source: src,
                            into: slot,
                        },
                    ),
                    delivery: Delivery::Background,
                    require: Precondition::Available(src),
                    expect: Expectation::SlotReady(slot),
                    recovery: RecoveryPolicy::Halt,
                },
                // 3. Cross-app switch: focus app_a
                WorkflowStep {
                    action: Action::App(app_a(), AppAction::FocusWindow),
                    delivery: Delivery::Foreground,
                    require: Precondition::InScope,
                    expect: Expectation::Foreground,
                    recovery: RecoveryPolicy::Halt,
                },
                // 4. Insert slot value into focused field in app_a
                WorkflowStep {
                    action: Action::App(
                        app_a(),
                        AppAction::Insert {
                            field: field_a,
                            value: slot,
                        },
                    ),
                    delivery: Delivery::Foreground,
                    require: Precondition::Focused(field_a),
                    expect: Expectation::ValueMatches {
                        field: field_a,
                        value: slot,
                    },
                    recovery: RecoveryPolicy::Halt,
                },
                // 5. Switch to second desktop app (app_b) and click button
                WorkflowStep {
                    action: Action::App(app_b(), AppAction::Click(btn_b)),
                    delivery: Delivery::Foreground,
                    require: Precondition::Available(btn_b),
                    expect: Expectation::Changed,
                    recovery: RecoveryPolicy::Halt,
                },
            ],
        };

        let mut browser = ScriptedBrowser::new(&clock);
        let mut desktop = ScriptedDesktop::new(&clock);
        let mut events = ScriptedEvents::new([]);
        let mut sink = Vec::new();

        // Step 1: Observe browser
        browser.push_observe(
            10,
            Ok(browser_snap(
                1,
                1_005,
                1,
                Some(Target::App(app_b())),
                1,
                LoadState::Ready,
                None,
                vec![button(60, 1)],
            )),
        );
        // Step 2: PreObserve, PreDispatch reval, PostDispatch poll
        browser.push_observe(
            10,
            Ok(browser_snap(
                2,
                1_015,
                1,
                Some(Target::App(app_b())),
                1,
                LoadState::Ready,
                None,
                vec![button(60, 1)],
            )),
        );
        browser.push_observe(
            10,
            Ok(browser_snap(
                3,
                1_025,
                1,
                Some(Target::App(app_b())),
                1,
                LoadState::Ready,
                None,
                vec![button(60, 1)],
            )),
        );
        browser.push_dispatch(10, DispatchStatus::Accepted);
        browser.push_observe(
            20,
            Ok(browser_snap(
                4,
                1_055,
                2,
                Some(Target::App(app_b())),
                1,
                LoadState::Ready,
                Some(slot),
                vec![button(60, 1)],
            )),
        );

        // Step 3: Focus app_a (we advance clock > step_ms between steps to prove FinishStep)
        desktop.push_observe(
            10,
            Ok(app_snap(
                app_a(),
                10,
                10_060,
                1,
                Some(Target::App(app_a())),
                None,
                vec![field(61, 2, true, None)],
            )),
        );
        desktop.push_observe(
            10,
            Ok(app_snap(
                app_a(),
                11,
                10_070,
                1,
                Some(Target::App(app_a())),
                None,
                vec![field(61, 2, true, None)],
            )),
        );
        desktop.push_dispatch(10, DispatchStatus::Accepted);
        desktop.push_observe(
            20,
            Ok(app_snap(
                app_a(),
                12,
                10_100,
                2,
                Some(Target::App(app_a())),
                None,
                vec![field(61, 2, true, None)],
            )),
        );

        // Step 4: Insert slot into app_a (slot carried across intermediate FocusWindow!)
        desktop.push_observe(
            10,
            Ok(app_snap(
                app_a(),
                13,
                10_115,
                2,
                Some(Target::App(app_a())),
                None,
                vec![field(61, 2, true, None)],
            )),
        );
        desktop.push_observe(
            10,
            Ok(app_snap(
                app_a(),
                14,
                10_125,
                2,
                Some(Target::App(app_a())),
                None,
                vec![field(61, 2, true, None)],
            )),
        );
        desktop.push_dispatch(10, DispatchStatus::Accepted);
        desktop.push_observe(
            20,
            Ok(app_snap(
                app_a(),
                15,
                10_155,
                3,
                Some(Target::App(app_a())),
                None,
                vec![field(61, 2, true, Some(slot))],
            )),
        );

        // Step 5: Click button in app_b
        desktop.push_observe(
            10,
            Ok(app_snap(
                app_b(),
                20,
                10_170,
                1,
                Some(Target::App(app_b())),
                None,
                vec![button(62, 3)],
            )),
        );
        desktop.push_observe(
            10,
            Ok(app_snap(
                app_b(),
                21,
                10_180,
                1,
                Some(Target::App(app_b())),
                None,
                vec![button(62, 3)],
            )),
        );
        desktop.push_dispatch(10, DispatchStatus::Accepted);
        desktop.push_observe(
            20,
            Ok(app_snap(
                app_b(),
                22,
                10_210,
                2,
                Some(Target::App(app_b())),
                None,
                vec![button(62, 3)],
            )),
        );

        let mut engine = WorkflowEngine::start(plan, clock.now_ms()).unwrap();
        let mut host = EngineHost {
            browser: Some(&mut browser),
            desktop: Some(&mut desktop),
            clock: &clock,
            events: Some(&mut events),
        };

        // Step 1 completes without approval; engine stops at Step 2 approval.
        let out = engine.run_until_wait(&mut host, &mut sink);
        let TickOutcome::NeedsApproval(req2) = out else {
            panic!("expected NeedsApproval for step 2, got {out:?}");
        };
        assert_eq!(req2.step, nz16(2));
        assert_eq!(engine.step_records()[0].status, StepStatus::Verified);

        engine
            .submit_approval(approve_request(req2, 501), &mut host, &mut sink)
            .unwrap();
        // Tick through ReadyToDispatch -> AwaitingVerification -> BetweenSteps
        assert_eq!(engine.phase(), Phase::ReadyToDispatch);
        engine.tick(&mut host, &mut sink);
        assert_eq!(engine.phase(), Phase::AwaitingVerification);
        engine.tick(&mut host, &mut sink);
        assert_eq!(engine.phase(), Phase::BetweenSteps);

        // Wait 9,000 ms (> step_ms of 5,000 ms!) between steps to verify FinishStep released step_deadline.
        clock.advance(9_000);

        // Step 3 approval -> complete
        let TickOutcome::NeedsApproval(req3) = engine.run_until_wait(&mut host, &mut sink) else {
            panic!("expected NeedsApproval for step 3");
        };
        assert_eq!(req3.step, nz16(3));
        engine
            .submit_approval(approve_request(req3, 502), &mut host, &mut sink)
            .unwrap();

        // Step 4 approval -> complete
        let TickOutcome::NeedsApproval(req4) = engine.run_until_wait(&mut host, &mut sink) else {
            panic!("expected NeedsApproval for step 4");
        };
        assert_eq!(req4.step, nz16(4));
        engine
            .submit_approval(approve_request(req4, 503), &mut host, &mut sink)
            .unwrap();

        // Step 5 approval -> Completed
        let TickOutcome::NeedsApproval(req5) = engine.run_until_wait(&mut host, &mut sink) else {
            panic!("expected NeedsApproval for step 5");
        };
        assert_eq!(req5.step, nz16(5));
        engine
            .submit_approval(approve_request(req5, 504), &mut host, &mut sink)
            .unwrap();

        let done = engine.run_until_wait(&mut host, &mut sink);
        assert_eq!(
            done,
            TickOutcome::Completed {
                scope: scope(1),
                steps_verified: 5,
                steps_skipped: 0,
            }
        );
        assert_eq!(engine.usage().steps, 5);
        assert!(
            engine
                .step_records()
                .iter()
                .all(|r| r.status == StepStatus::Verified)
        );

        // Verify strictly unique, monotonic operation sequences across adapters.
        let mut all_ops: Vec<u16> = browser
            .observe_ops
            .iter()
            .chain(desktop.observe_ops.iter())
            .map(|o| o.sequence.get())
            .collect();
        let before_dedup = all_ops.len();
        all_ops.sort_unstable();
        all_ops.dedup();
        assert_eq!(all_ops.len(), before_dedup);

        // Status report round-trips cleanly via serde_json without content.
        let report = engine.status_report();
        let json = serde_json::to_vec(&report).unwrap();
        let decoded: WorkflowStatusReport = serde_json::from_slice(&json).unwrap();
        assert_eq!(report, decoded);
    }

    #[test]
    fn approval_guards_reject_replayed_reviews_wrong_scope_denial_and_pre_dispatch_drift() {
        let clock = ManualClock::new(100);
        let btn1 = ControlId(nz64(1));
        let btn2 = ControlId(nz64(2));
        let plan = WorkflowPlan {
            intent: intent(),
            bounds: ExecutionBounds::default(),
            steps: vec![
                WorkflowStep {
                    action: Action::App(app_a(), AppAction::Click(btn1)),
                    delivery: Delivery::Foreground,
                    require: Precondition::Available(btn1),
                    expect: Expectation::Changed,
                    recovery: RecoveryPolicy::Halt,
                },
                WorkflowStep {
                    action: Action::App(app_a(), AppAction::Click(btn2)),
                    delivery: Delivery::Foreground,
                    require: Precondition::Available(btn2),
                    expect: Expectation::Changed,
                    recovery: RecoveryPolicy::Halt,
                },
            ],
        };

        let mut desktop = ScriptedDesktop::new(&clock);
        let mut events = ScriptedEvents::new([]);
        let mut sink = Vec::new();
        // Step 1 pre-observe, pre-dispatch reval, post-dispatch verify
        desktop.push_observe(
            5,
            Ok(app_snap(
                app_a(),
                1,
                105,
                1,
                Some(Target::App(app_a())),
                None,
                vec![button(1, 10), button(2, 11)],
            )),
        );
        desktop.push_observe(
            5,
            Ok(app_snap(
                app_a(),
                2,
                110,
                1,
                Some(Target::App(app_a())),
                None,
                vec![button(1, 10), button(2, 11)],
            )),
        );
        desktop.push_dispatch(5, DispatchStatus::Accepted);
        desktop.push_observe(
            5,
            Ok(app_snap(
                app_a(),
                3,
                120,
                2,
                Some(Target::App(app_a())),
                None,
                vec![button(1, 10), button(2, 11)],
            )),
        );
        // Step 2 pre-observe, then pre-dispatch reval with swapped control order!
        desktop.push_observe(
            5,
            Ok(app_snap(
                app_a(),
                4,
                125,
                2,
                Some(Target::App(app_a())),
                None,
                vec![button(1, 10), button(2, 11)],
            )),
        );
        desktop.push_observe(
            5,
            Ok(app_snap(
                app_a(),
                5,
                130,
                3,
                Some(Target::App(app_a())),
                None,
                vec![button(2, 11), button(1, 10)],
            )),
        );

        let mut engine = WorkflowEngine::start(plan.clone(), clock.now_ms()).unwrap();
        let mut host = EngineHost {
            browser: None,
            desktop: Some(&mut desktop),
            clock: &clock,
            events: Some(&mut events),
        };

        let TickOutcome::NeedsApproval(req1) = engine.run_until_wait(&mut host, &mut sink) else {
            panic!("expected step 1 approval");
        };

        // Wrong scope rejected
        assert_eq!(
            engine.submit_approval(
                ReviewDecision::Approved {
                    scope: scope(99),
                    step: req1.step,
                    review: ReviewId(nz64(700)),
                    proposed_ms: req1.proposed_ms,
                    expected_snapshot: req1.snapshot,
                },
                &mut host,
                &mut sink,
            ),
            Err(EngineInputError::WrongScope {
                expected: scope(1),
                actual: scope(99),
            })
        );
        // Wrong snapshot rejected
        assert_eq!(
            engine.submit_approval(
                ReviewDecision::Approved {
                    scope: req1.scope,
                    step: req1.step,
                    review: ReviewId(nz64(700)),
                    proposed_ms: req1.proposed_ms,
                    expected_snapshot: SnapshotId(nz64(999)),
                },
                &mut host,
                &mut sink,
            ),
            Err(EngineInputError::SnapshotMismatch {
                expected: req1.snapshot,
                actual: SnapshotId(nz64(999)),
            })
        );

        // Valid approval with ReviewId 700 completes step 1
        engine
            .submit_approval(approve_request(req1, 700), &mut host, &mut sink)
            .unwrap();
        let TickOutcome::NeedsApproval(req2) = engine.run_until_wait(&mut host, &mut sink) else {
            panic!("expected step 2 approval");
        };

        // Replaying ReviewId 700 on step 2 is rejected!
        assert_eq!(
            engine.submit_approval(approve_request(req2, 700), &mut host, &mut sink),
            Err(EngineInputError::ReplayedReview(ReviewId(nz64(700))))
        );

        // Fresh ReviewId 701 accepted, but pre-dispatch revalidation catches swapped control order!
        engine
            .submit_approval(approve_request(req2, 701), &mut host, &mut sink)
            .unwrap();
        let halted = engine.run_until_wait(&mut host, &mut sink);
        assert!(matches!(
            halted,
            TickOutcome::Halted {
                reason: HaltReason::PreconditionFailed {
                    step,
                    result: VerificationResult::Mismatch(Mismatch::UnexpectedChange),
                    reason: Some(VerificationReason::ControlOrderChanged),
                },
                ..
            } if step == nz16(2)
        ));
        // Only step 1 was ever dispatched!
        assert_eq!(desktop.dispatch_log.len(), 1);

        // Separate run: explicit owner denial halts cleanly with zero dispatches.
        let clock2 = ManualClock::new(100);
        let mut desktop2 = ScriptedDesktop::new(&clock2);
        desktop2.push_observe(
            5,
            Ok(app_snap(
                app_a(),
                1,
                105,
                1,
                Some(Target::App(app_a())),
                None,
                vec![button(1, 10)],
            )),
        );
        let mut engine2 = WorkflowEngine::start(plan, clock2.now_ms()).unwrap();
        let mut host2 = EngineHost {
            browser: None,
            desktop: Some(&mut desktop2),
            clock: &clock2,
            events: None,
        };
        let TickOutcome::NeedsApproval(req) = engine2.run_until_wait(&mut host2, &mut sink) else {
            panic!("expected approval");
        };
        let out = engine2
            .submit_approval(
                ReviewDecision::Denied {
                    scope: req.scope,
                    step: req.step,
                },
                &mut host2,
                &mut sink,
            )
            .unwrap();
        assert_eq!(
            out,
            TickOutcome::Halted {
                scope: scope(1),
                step: Some(nz16(1)),
                reason: HaltReason::ApprovalDenied { step: nz16(1) },
            }
        );
        assert!(desktop2.dispatch_log.is_empty());
    }

    #[test]
    fn interruption_at_every_phase_settles_cleanly_without_corrupt_state() {
        let btn = ControlId(nz64(1));
        let single_step_plan = WorkflowPlan {
            intent: intent(),
            bounds: ExecutionBounds::default(),
            steps: vec![WorkflowStep {
                action: Action::App(app_a(), AppAction::Click(btn)),
                delivery: Delivery::Foreground,
                require: Precondition::Available(btn),
                expect: Expectation::Changed,
                recovery: RecoveryPolicy::RequestRefocus,
            }],
        };

        // 1. Pre-action (PreObserve): Stop preempts observation cleanly.
        {
            let clock = ManualClock::new(100);
            let mut desktop = ScriptedDesktop::new(&clock);
            let mut events = ScriptedEvents::new([InterruptionSignal {
                scope: scope(1),
                at_ms: 100,
                sequence: 1,
                kind: Interruption::Stop,
            }]);
            let mut sink = Vec::new();
            let mut engine = WorkflowEngine::start(single_step_plan.clone(), 100).unwrap();
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: Some(&mut events),
            };
            let out = engine.run_until_wait(&mut host, &mut sink);
            assert!(matches!(
                out,
                TickOutcome::Halted {
                    scope: s,
                    reason: HaltReason::Stopped(_),
                    ..
                } if s == scope(2)
            ));
            assert!(desktop.observe_ops.is_empty());
            assert!(desktop.dispatch_log.is_empty());
        }

        // 2. AwaitingApproval: Pause invalidates pending approval; stale Resume ignored;
        //    new-generation Resume re-observes & requires fresh approval.
        {
            let clock = ManualClock::new(100);
            let mut desktop = ScriptedDesktop::new(&clock);
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    1,
                    105,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            // After resume: fresh pre-observe, pre-dispatch reval, post-dispatch verify
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    2,
                    125,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    3,
                    130,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            desktop.push_dispatch(5, DispatchStatus::Accepted);
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    4,
                    140,
                    2,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );

            let mut events = ScriptedEvents::new([]);
            let mut sink = Vec::new();
            let mut engine = WorkflowEngine::start(single_step_plan.clone(), 100).unwrap();
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: Some(&mut events),
            };
            let TickOutcome::NeedsApproval(req_gen1) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected NeedsApproval");
            };
            assert_eq!(req_gen1.scope, scope(1));

            // Inject Pause while AwaitingApproval
            events.push(InterruptionSignal {
                scope: scope(1),
                at_ms: 110,
                sequence: 1,
                kind: Interruption::Pause,
            });
            // Also inject stale generation-1 Resume (must be ignored!)
            events.push(InterruptionSignal {
                scope: scope(1),
                at_ms: 115,
                sequence: 2,
                kind: Interruption::Resume,
            });
            clock.set(115);

            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: Some(&mut events),
            };
            let paused = engine.tick(&mut host, &mut sink);
            assert_eq!(
                paused,
                TickOutcome::Paused {
                    scope: scope(2),
                    step: Some(nz16(1)),
                    in_flight_uncertain: false,
                }
            );
            // Old approval cannot be submitted while paused or after generation bump
            assert!(
                engine
                    .submit_approval(approve_request(req_gen1, 801), &mut host, &mut sink)
                    .is_err()
            );
            // Stale gen-1 Resume did NOT resume
            assert_eq!(engine.phase(), Phase::Paused);

            // Inject matching gen-2 Resume
            events.push(InterruptionSignal {
                scope: scope(2),
                at_ms: 120,
                sequence: 3,
                kind: Interruption::Resume,
            });
            clock.set(120);
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: Some(&mut events),
            };
            let TickOutcome::NeedsApproval(req_gen2) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected fresh NeedsApproval after resume");
            };
            assert_eq!(req_gen2.scope, scope(2));
            assert_eq!(req_gen2.snapshot, SnapshotId(nz64(2)));
            engine
                .submit_approval(approve_request(req_gen2, 802), &mut host, &mut sink)
                .unwrap();
            let done = engine.run_until_wait(&mut host, &mut sink);
            assert_eq!(
                done,
                TickOutcome::Completed {
                    scope: scope(2),
                    steps_verified: 1,
                    steps_skipped: 0,
                }
            );
        }

        // 3. ReadyToDispatch: Cancel right before dispatch prevents input completely.
        {
            let clock = ManualClock::new(100);
            let mut desktop = ScriptedDesktop::new(&clock);
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    1,
                    105,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            let mut events = ScriptedEvents::new([]);
            let mut sink = Vec::new();
            let mut engine = WorkflowEngine::start(single_step_plan.clone(), 100).unwrap();
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: Some(&mut events),
            };
            let TickOutcome::NeedsApproval(req) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected approval");
            };
            engine
                .submit_approval(approve_request(req, 803), &mut host, &mut sink)
                .unwrap();
            assert_eq!(engine.phase(), Phase::ReadyToDispatch);
            events.push(InterruptionSignal {
                scope: scope(1),
                at_ms: 105,
                sequence: 1,
                kind: Interruption::Cancel,
            });
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: Some(&mut events),
            };
            let out = engine.tick(&mut host, &mut sink);
            assert!(matches!(
                out,
                TickOutcome::Halted {
                    reason: HaltReason::Cancelled(_),
                    ..
                }
            ));
            assert!(desktop.dispatch_log.is_empty());
            assert_eq!(engine.step_records()[0].status, StepStatus::Failed);
        }

        // 4. AwaitingVerification (mid-poll): Pause settles step as OutcomeUnknown;
        //    Resume performs read-only reconciliation (NEVER re-dispatches!).
        {
            let clock = ManualClock::new(100);
            let mut desktop = ScriptedDesktop::new(&clock);
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    1,
                    105,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    2,
                    110,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            desktop.push_dispatch(5, DispatchStatus::Accepted);
            // Poll 1: still unchanged (Pending), advances clock to 130 where Pause triggers!
            desktop.push_observe(
                15,
                Ok(app_snap(
                    app_a(),
                    3,
                    130,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            // Reconciliation read after Resume at t=3_000 (past 1.8s input_ms, proves FinishStep released poll timer!)
            desktop.push_observe(
                10,
                Ok(app_snap(
                    app_a(),
                    4,
                    3_010,
                    2,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );

            let mut events = ScriptedEvents::new([InterruptionSignal {
                scope: scope(1),
                at_ms: 130,
                sequence: 1,
                kind: Interruption::Pause,
            }]);
            let mut sink = Vec::new();
            let mut engine = WorkflowEngine::start(single_step_plan.clone(), 100).unwrap();
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: Some(&mut events),
            };
            let TickOutcome::NeedsApproval(req) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected approval");
            };
            engine
                .submit_approval(approve_request(req, 804), &mut host, &mut sink)
                .unwrap();
            let paused = engine.run_until_wait(&mut host, &mut sink);
            assert_eq!(
                paused,
                TickOutcome::Paused {
                    scope: scope(2),
                    step: Some(nz16(1)),
                    in_flight_uncertain: true,
                }
            );
            assert_eq!(engine.step_records()[0].status, StepStatus::OutcomeUnknown);

            // Resume at t=3_000 on gen 2 -> read-only reconciliation verifies without re-dispatching!
            assert_eq!(desktop.dispatch_log.len(), 1);
            clock.set(3_000);
            events.push(InterruptionSignal {
                scope: scope(2),
                at_ms: 3_000,
                sequence: 2,
                kind: Interruption::Resume,
            });
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: Some(&mut events),
            };
            let done = engine.run_until_wait(&mut host, &mut sink);
            assert_eq!(
                done,
                TickOutcome::Completed {
                    scope: scope(2),
                    steps_verified: 1,
                    steps_skipped: 0,
                }
            );
            // Crucially: still ONLY 1 dispatch! Never retried uncertain input!
            assert_eq!(desktop.dispatch_log.len(), 1);
        }

        // 5. MidRecovery: Stop arrives after refocus approval while in Phase::MidRecovery.
        {
            let clock = ManualClock::new(100);
            let mut desktop = ScriptedDesktop::new(&clock);
            // Pre-observe sees wrong foreground app -> proposes Refocus
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    1,
                    105,
                    1,
                    Some(Target::App(app_b())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            let mut events = ScriptedEvents::new([]);
            let mut sink = Vec::new();
            let mut engine = WorkflowEngine::start(single_step_plan, 100).unwrap();
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: Some(&mut events),
            };
            let TickOutcome::NeedsRecoveryApproval(RecoveryProposal::Refocus {
                scope: rec_scope,
                step,
                snapshot,
                proposed_ms,
                ..
            }) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected refocus proposal");
            };
            engine
                .submit_recovery_approval(
                    ReviewDecision::Approved {
                        scope: rec_scope,
                        step,
                        review: ReviewId(nz64(805)),
                        proposed_ms,
                        expected_snapshot: snapshot.unwrap(),
                    },
                    &mut host,
                    &mut sink,
                )
                .unwrap();
            assert_eq!(engine.phase(), Phase::MidRecovery);

            // Inject Stop mid-recovery before refocus dispatch
            events.push(InterruptionSignal {
                scope: scope(1),
                at_ms: 105,
                sequence: 1,
                kind: Interruption::Stop,
            });
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: Some(&mut events),
            };
            let halted = engine.tick(&mut host, &mut sink);
            assert!(matches!(
                halted,
                TickOutcome::Halted {
                    scope: s,
                    reason: HaltReason::Stopped(_),
                    ..
                } if s == scope(2)
            ));
            assert!(desktop.dispatch_log.is_empty());
        }
    }

    #[test]
    fn voice_barge_in_retarget_steer_enqueue_and_stop_priority_over_exhausted_budget() {
        let clock = ManualClock::new(100);
        let btn_a = ControlId(nz64(1));
        let btn_b = ControlId(nz64(2));
        let plan = WorkflowPlan {
            intent: intent(),
            bounds: ExecutionBounds::default(),
            steps: vec![
                WorkflowStep {
                    action: Action::App(app_a(), AppAction::Click(btn_a)),
                    delivery: Delivery::Foreground,
                    require: Precondition::Available(btn_a),
                    expect: Expectation::Changed,
                    recovery: RecoveryPolicy::Halt,
                },
                WorkflowStep {
                    action: Action::App(app_b(), AppAction::Click(btn_b)),
                    delivery: Delivery::Foreground,
                    require: Precondition::Available(btn_b),
                    expect: Expectation::Changed,
                    recovery: RecoveryPolicy::Halt,
                },
            ],
        };

        let mut desktop = ScriptedDesktop::new(&clock);
        desktop.push_observe(
            5,
            Ok(app_snap(
                app_a(),
                1,
                105,
                1,
                Some(Target::App(app_a())),
                None,
                vec![button(1, 10)],
            )),
        );
        // After retargeting to app_b: pre-observe, pre-dispatch reval, post-dispatch verify
        desktop.push_observe(
            5,
            Ok(app_snap(
                app_b(),
                2,
                115,
                1,
                Some(Target::App(app_b())),
                None,
                vec![button(2, 11)],
            )),
        );
        desktop.push_observe(
            5,
            Ok(app_snap(
                app_b(),
                3,
                120,
                1,
                Some(Target::App(app_b())),
                None,
                vec![button(2, 11)],
            )),
        );
        desktop.push_dispatch(5, DispatchStatus::Accepted);
        desktop.push_observe(
            5,
            Ok(app_snap(
                app_b(),
                4,
                130,
                2,
                Some(Target::App(app_b())),
                None,
                vec![button(2, 11)],
            )),
        );

        let mut events = ScriptedEvents::new([
            // Steer and Enqueue arrive during pre-observe on step 1 without invalidating scope!
            InterruptionSignal {
                scope: scope(1),
                at_ms: 100,
                sequence: 1,
                kind: Interruption::Steer(UtteranceId(nz64(901))),
            },
            InterruptionSignal {
                scope: scope(1),
                at_ms: 100,
                sequence: 2,
                kind: Interruption::Enqueue(UtteranceId(nz64(902))),
            },
        ]);
        let mut sink = Vec::new();
        let mut engine = WorkflowEngine::start(plan.clone(), 100).unwrap();
        let mut host = EngineHost {
            browser: None,
            desktop: Some(&mut desktop),
            clock: &clock,
            events: Some(&mut events),
        };

        let TickOutcome::NeedsApproval(req1) = engine.run_until_wait(&mut host, &mut sink) else {
            panic!("expected step 1 approval");
        };
        assert_eq!(req1.scope, scope(1));
        assert_eq!(engine.take_steer(), Some(UtteranceId(nz64(901))));
        assert_eq!(engine.take_enqueued(), Some(UtteranceId(nz64(902))));

        // Voice Retarget to app_b while awaiting approval on step 1
        events.push(InterruptionSignal {
            scope: scope(1),
            at_ms: 110,
            sequence: 3,
            kind: Interruption::Retarget {
                utterance: UtteranceId(nz64(903)),
                target: Target::App(app_b()),
            },
        });
        clock.set(110);
        let mut host = EngineHost {
            browser: None,
            desktop: Some(&mut desktop),
            clock: &clock,
            events: Some(&mut events),
        };
        let TickOutcome::Interrupted(ctx) = engine.tick(&mut host, &mut sink) else {
            panic!("expected Interrupted");
        };
        assert_eq!(ctx.scope, scope(2));
        assert_eq!(ctx.requested_target, Some(Target::App(app_b())));

        // Unknown target in AdvanceToTargetStep fails closed
        assert_eq!(
            engine.resolve_interruption(
                InterruptionResolution::AdvanceToTargetStep {
                    scope: scope(2),
                    target: Target::Browser(browser_ctx()),
                },
                &mut host,
                &mut sink,
            ),
            Err(EngineInputError::RetargetNotInPlan(Target::Browser(
                browser_ctx()
            )))
        );

        let transitions_before_retarget = engine.usage().transitions;
        engine
            .resolve_interruption(
                InterruptionResolution::AdvanceToTargetStep {
                    scope: scope(2),
                    target: Target::App(app_b()),
                },
                &mut host,
                &mut sink,
            )
            .unwrap();
        // Same shared budget continued (never reset!), step 1 marked skipped.
        assert!(engine.usage().transitions > transitions_before_retarget);
        assert!(engine.step_records()[0].skipped);
        assert_eq!(engine.plan().steps.len(), 2);

        let TickOutcome::NeedsApproval(req2) = engine.run_until_wait(&mut host, &mut sink) else {
            panic!("expected approval for retargeted step 2");
        };
        assert_eq!(req2.step, nz16(2));
        assert_eq!(req2.scope, scope(2));
        engine
            .submit_approval(approve_request(req2, 904), &mut host, &mut sink)
            .unwrap();
        let done = engine.run_until_wait(&mut host, &mut sink);
        assert_eq!(
            done,
            TickOutcome::Completed {
                scope: scope(2),
                steps_verified: 1,
                steps_skipped: 1,
            }
        );

        // Stop preempts Pause/Cancel/Steer AND succeeds even when workflow_ms has expired!
        let clock_stop = ManualClock::new(0);
        let mut desktop_stop = ScriptedDesktop::new(&clock_stop);
        let mut tight_plan = plan;
        tight_plan.bounds.workflow_ms = 50;
        let mut engine_stop = WorkflowEngine::start(tight_plan, 0).unwrap();
        clock_stop.set(100); // Past workflow_ms = 50!
        let mut events_stop = ScriptedEvents::new([
            InterruptionSignal {
                scope: scope(1),
                at_ms: 100,
                sequence: 1,
                kind: Interruption::Pause,
            },
            InterruptionSignal {
                scope: scope(1),
                at_ms: 100,
                sequence: 2,
                kind: Interruption::Cancel,
            },
            InterruptionSignal {
                scope: scope(1),
                at_ms: 100,
                sequence: 3,
                kind: Interruption::Stop,
            },
        ]);
        let mut host_stop = EngineHost {
            browser: None,
            desktop: Some(&mut desktop_stop),
            clock: &clock_stop,
            events: Some(&mut events_stop),
        };
        let halted = engine_stop.tick(&mut host_stop, &mut sink);
        assert!(matches!(
            halted,
            TickOutcome::Halted {
                reason: HaltReason::Stopped(_),
                ..
            }
        ));

        // Generation overflow fails closed.
        let mut max_gen_plan = engine_stop.plan().clone();
        max_gen_plan.intent.scope.generation = u64::MAX;
        let mut engine_ovf = WorkflowEngine::start(max_gen_plan, 0).unwrap();
        let mut events_ovf = ScriptedEvents::new([InterruptionSignal {
            scope: scope(u64::MAX),
            at_ms: 1,
            sequence: 1,
            kind: Interruption::Stop,
        }]);
        clock_stop.set(1);
        let mut host_ovf = EngineHost {
            browser: None,
            desktop: Some(&mut desktop_stop),
            clock: &clock_stop,
            events: Some(&mut events_ovf),
        };
        assert!(matches!(
            engine_ovf.tick(&mut host_ovf, &mut sink),
            TickOutcome::Halted {
                reason: HaltReason::GenerationOverflow,
                ..
            }
        ));
    }

    #[test]
    fn recovery_from_transient_observe_focus_drift_and_post_dispatch_reobserve() {
        let btn = ControlId(nz64(1));

        // 1. Transient Observe failure with RetryRead + Pre-action focus drift with RequestRefocus
        {
            let clock = ManualClock::new(1_000);
            let plan = WorkflowPlan {
                intent: intent(),
                bounds: ExecutionBounds::default(),
                steps: vec![
                    WorkflowStep {
                        action: Action::Observe(Target::App(app_a())),
                        delivery: Delivery::Background,
                        require: Precondition::Available(btn),
                        expect: Expectation::Available(btn),
                        recovery: RecoveryPolicy::RetryRead,
                    },
                    WorkflowStep {
                        action: Action::App(app_a(), AppAction::Click(btn)),
                        delivery: Delivery::Foreground,
                        require: Precondition::Available(btn),
                        expect: Expectation::Changed,
                        recovery: RecoveryPolicy::RequestRefocus,
                    },
                ],
            };

            let mut desktop = ScriptedDesktop::new(&clock);
            // Step 1: 1 transient fault then success
            desktop.push_observe(5, Err(AdapterError::Transient));
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    1,
                    1_010,
                    1,
                    Some(Target::App(app_b())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            // Step 2: Pre-observe sees app_b in foreground (focus drift!)
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    2,
                    1_015,
                    1,
                    Some(Target::App(app_b())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            // Refocus execution: pre-refocus observe, FocusWindow dispatch, post-refocus observe
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    3,
                    1_020,
                    1,
                    Some(Target::App(app_b())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            desktop.push_dispatch(5, DispatchStatus::Accepted);
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    4,
                    1_030,
                    2,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            // Step 2 retry PreObserve (now foreground!), PreDispatch reval, Click dispatch, Verify
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    5,
                    1_035,
                    2,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    6,
                    1_040,
                    2,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            desktop.push_dispatch(5, DispatchStatus::Accepted);
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    7,
                    1_050,
                    3,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );

            let mut sink = Vec::new();
            let mut engine = WorkflowEngine::start(plan, 1_000).unwrap();
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: None,
            };

            let TickOutcome::NeedsRecoveryApproval(RecoveryProposal::Refocus {
                scope: rec_scope,
                step,
                action,
                for_reconciliation,
                snapshot,
                proposed_ms,
                ..
            }) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected Refocus proposal");
            };
            assert_eq!(step, nz16(2));
            assert!(!for_reconciliation);
            assert_eq!(action, Action::App(app_a(), AppAction::FocusWindow));
            assert_eq!(engine.usage().total_retries, 1);
            assert_eq!(engine.usage().recoveries, 1);

            engine
                .submit_recovery_approval(
                    ReviewDecision::Approved {
                        scope: rec_scope,
                        step,
                        review: ReviewId(nz64(950)),
                        proposed_ms,
                        expected_snapshot: snapshot.unwrap(),
                    },
                    &mut host,
                    &mut sink,
                )
                .unwrap();

            // After refocus succeeds, engine asks for fresh approval on Step 2 Click
            let TickOutcome::NeedsApproval(req2) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected fresh approval after refocus");
            };
            assert_eq!(req2.step, nz16(2));
            engine
                .submit_approval(approve_request(req2, 951), &mut host, &mut sink)
                .unwrap();

            let done = engine.run_until_wait(&mut host, &mut sink);
            assert_eq!(
                done,
                TickOutcome::Completed {
                    scope: scope(1),
                    steps_verified: 2,
                    steps_skipped: 0,
                }
            );
            assert_eq!(desktop.dispatch_log.len(), 2);
            assert_eq!(desktop.dispatch_log[0].2, AppAction::FocusWindow);
            assert_eq!(desktop.dispatch_log[1].2, AppAction::Click(btn));
        }

        // 2. Post-dispatch ContextDrift with RequestRefocus -> refocus + read-only reconciliation
        //    (original Click is NEVER re-dispatched!).
        {
            let clock = ManualClock::new(1_000);
            let plan = WorkflowPlan {
                intent: intent(),
                bounds: ExecutionBounds::default(),
                steps: vec![WorkflowStep {
                    action: Action::App(app_a(), AppAction::Click(btn)),
                    delivery: Delivery::Foreground,
                    require: Precondition::Available(btn),
                    expect: Expectation::Changed,
                    recovery: RecoveryPolicy::RequestRefocus,
                }],
            };
            let mut desktop = ScriptedDesktop::new(&clock);
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    1,
                    1_005,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    2,
                    1_010,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            desktop.push_dispatch(5, DispatchStatus::Accepted);
            // Verification poll sees focus stolen by app_b -> ContextDrift
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    3,
                    1_020,
                    2,
                    Some(Target::App(app_b())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            // Refocus pre-observe, FocusWindow dispatch, post-refocus observe showing change landed!
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    4,
                    1_025,
                    2,
                    Some(Target::App(app_b())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            desktop.push_dispatch(5, DispatchStatus::Accepted);
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    5,
                    1_035,
                    3,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );

            let mut sink = Vec::new();
            let mut engine = WorkflowEngine::start(plan, 1_000).unwrap();
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: None,
            };

            let TickOutcome::NeedsApproval(req) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected approval");
            };
            engine
                .submit_approval(approve_request(req, 960), &mut host, &mut sink)
                .unwrap();
            let TickOutcome::NeedsRecoveryApproval(RecoveryProposal::Refocus {
                scope: rec_scope,
                step,
                for_reconciliation,
                snapshot,
                proposed_ms,
                ..
            }) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected post-dispatch refocus proposal");
            };
            assert!(for_reconciliation);

            engine
                .submit_recovery_approval(
                    ReviewDecision::Approved {
                        scope: rec_scope,
                        step,
                        review: ReviewId(nz64(961)),
                        proposed_ms,
                        expected_snapshot: snapshot.unwrap(),
                    },
                    &mut host,
                    &mut sink,
                )
                .unwrap();

            let done = engine.run_until_wait(&mut host, &mut sink);
            assert_eq!(
                done,
                TickOutcome::Completed {
                    scope: scope(1),
                    steps_verified: 1,
                    steps_skipped: 0,
                }
            );
            // Click dispatched once, then FocusWindow once; Click was NEVER retried!
            assert_eq!(desktop.dispatch_log.len(), 2);
            assert_eq!(desktop.dispatch_log[0].2, AppAction::Click(btn));
            assert_eq!(desktop.dispatch_log[1].2, AppAction::FocusWindow);
        }

        // 3. Background delivery NEVER promotes to foreground refocus!
        {
            let clock = ManualClock::new(1_000);
            let plan = WorkflowPlan {
                intent: intent(),
                bounds: ExecutionBounds::default(),
                steps: vec![WorkflowStep {
                    action: Action::App(app_a(), AppAction::Click(btn)),
                    delivery: Delivery::Background,
                    require: Precondition::Available(btn),
                    expect: Expectation::Changed,
                    recovery: RecoveryPolicy::RequestRefocus,
                }],
            };
            let mut desktop = ScriptedDesktop::new(&clock);
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    1,
                    1_005,
                    1,
                    Some(Target::App(app_b())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    2,
                    1_010,
                    1,
                    Some(Target::App(app_b())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            desktop.push_dispatch(
                5,
                DispatchStatus::Rejected(AdapterError::ForegroundRequired),
            );
            let mut sink = Vec::new();
            let mut engine = WorkflowEngine::start(plan, 1_000).unwrap();
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: None,
            };
            let TickOutcome::NeedsApproval(req) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected approval");
            };
            engine
                .submit_approval(approve_request(req, 962), &mut host, &mut sink)
                .unwrap();
            let halted = engine.run_until_wait(&mut host, &mut sink);
            assert_eq!(
                halted,
                TickOutcome::Halted {
                    scope: scope(1),
                    step: Some(nz16(1)),
                    reason: HaltReason::BackgroundPromotionForbidden { step: nz16(1) },
                }
            );
        }
    }

    #[test]
    fn clarification_checkpoint_and_defined_compensation_rollback() {
        let btn = ControlId(nz64(1));
        let undo_btn = ControlId(nz64(99));

        // 1. Ambiguous verification triggers ClarificationRequest; clarification never grants consent.
        {
            let clock = ManualClock::new(100);
            let plan = WorkflowPlan {
                intent: intent(),
                bounds: ExecutionBounds::default(),
                steps: vec![
                    WorkflowStep {
                        action: Action::App(app_a(), AppAction::Click(btn)),
                        delivery: Delivery::Foreground,
                        require: Precondition::Available(btn),
                        expect: Expectation::Available(btn),
                        recovery: RecoveryPolicy::Clarify,
                    },
                    WorkflowStep {
                        action: Action::Observe(Target::App(app_a())),
                        delivery: Delivery::Foreground,
                        require: Precondition::InScope,
                        expect: Expectation::Foreground,
                        recovery: RecoveryPolicy::Halt,
                    },
                ],
            };
            let mut desktop = ScriptedDesktop::new(&clock);
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    1,
                    105,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    2,
                    110,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            desktop.push_dispatch(5, DispatchStatus::Accepted);
            // Control 1 replaced by Control 2 with same label 10 -> Ambiguous!
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    3,
                    120,
                    2,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(2, 10)],
                )),
            );
            // Step 2 observe after SkipStep
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    4,
                    125,
                    2,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(2, 10)],
                )),
            );

            let mut sink = Vec::new();
            let mut engine = WorkflowEngine::start(plan, 100).unwrap();
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: None,
            };
            let TickOutcome::NeedsApproval(req) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected approval");
            };
            engine
                .submit_approval(approve_request(req, 970), &mut host, &mut sink)
                .unwrap();

            let TickOutcome::NeedsClarification(clar) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected NeedsClarification");
            };
            assert!(clar.post_dispatch);
            assert_eq!(clar.result, VerificationResult::Ambiguous);
            assert_eq!(
                clar.reason,
                Some(VerificationReason::ControlIdentityAmbiguous(btn))
            );

            engine
                .submit_clarification(
                    ClarificationDecision::SkipStep {
                        scope: clar.scope,
                        step: clar.step,
                    },
                    &mut host,
                    &mut sink,
                )
                .unwrap();
            let done = engine.run_until_wait(&mut host, &mut sink);
            assert_eq!(
                done,
                TickOutcome::Completed {
                    scope: scope(1),
                    steps_verified: 1,
                    steps_skipped: 1,
                }
            );
            // Step 1 stays OutcomeUnknown (never fabricated as Verified!)
            assert_eq!(engine.step_records()[0].status, StepStatus::OutcomeUnknown);
            assert!(engine.step_records()[0].skipped);
        }

        // 2. Post-dispatch UnexpectedChange with RequestCompensation executes owner-approved rollback.
        {
            let clock = ManualClock::new(100);
            let slot_a = SlotId(nz64(10));
            let slot_b = SlotId(nz64(11));
            let field_1 = ControlId(nz64(1));
            let plan = WorkflowPlan {
                intent: intent(),
                bounds: ExecutionBounds::default(),
                steps: vec![WorkflowStep {
                    action: Action::App(
                        app_a(),
                        AppAction::Insert {
                            field: field_1,
                            value: slot_a,
                        },
                    ),
                    delivery: Delivery::Foreground,
                    require: Precondition::Focused(field_1),
                    expect: Expectation::ValueMatches {
                        field: field_1,
                        value: slot_a,
                    },
                    recovery: RecoveryPolicy::RequestCompensation,
                }],
            };
            let comp = CompensationSpec {
                for_step: nz16(1),
                action: Action::App(app_a(), AppAction::Click(undo_btn)),
                delivery: Delivery::Foreground,
                require: Precondition::Available(undo_btn),
                expect: Expectation::Changed,
            };
            let options = EngineOptions {
                compensations: vec![comp],
                ..Default::default()
            };

            let mut desktop = ScriptedDesktop::new(&clock);
            // Pre-observe & pre-dispatch reval
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    1,
                    105,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![
                        field(1, 10, true, None),
                        field(2, 11, false, None),
                        button(99, 12),
                    ],
                )),
            );
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    2,
                    110,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![
                        field(1, 10, true, None),
                        field(2, 11, false, None),
                        button(99, 12),
                    ],
                )),
            );
            desktop.push_dispatch(5, DispatchStatus::Accepted);
            // Post-action poll: unrelated field_2 mutated -> UnexpectedControlMutation!
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    3,
                    120,
                    2,
                    Some(Target::App(app_a())),
                    None,
                    vec![
                        field(1, 10, true, Some(slot_a)),
                        field(2, 11, false, Some(slot_b)),
                        button(99, 12),
                    ],
                )),
            );
            // Compensation pre-observe, Undo dispatch, compensation verification poll
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    4,
                    125,
                    2,
                    Some(Target::App(app_a())),
                    None,
                    vec![
                        field(1, 10, true, Some(slot_a)),
                        field(2, 11, false, Some(slot_b)),
                        button(99, 12),
                    ],
                )),
            );
            desktop.push_dispatch(5, DispatchStatus::Accepted);
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    5,
                    135,
                    3,
                    Some(Target::App(app_a())),
                    None,
                    vec![
                        field(1, 10, true, None),
                        field(2, 11, false, None),
                        button(99, 12),
                    ],
                )),
            );

            let mut sink = Vec::new();
            let mut engine =
                WorkflowEngine::start_with_options(plan.clone(), options, 100).unwrap();
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: None,
            };

            let TickOutcome::NeedsApproval(req) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected approval");
            };
            engine
                .submit_approval(approve_request(req, 980), &mut host, &mut sink)
                .unwrap();

            let TickOutcome::NeedsRecoveryApproval(RecoveryProposal::Compensate {
                scope: rec_scope,
                step,
                spec,
                snapshot,
                proposed_ms,
                ..
            }) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected Compensate proposal");
            };
            assert_eq!(spec, comp);

            engine
                .submit_recovery_approval(
                    ReviewDecision::Approved {
                        scope: rec_scope,
                        step,
                        review: ReviewId(nz64(981)),
                        proposed_ms,
                        expected_snapshot: snapshot.unwrap(),
                    },
                    &mut host,
                    &mut sink,
                )
                .unwrap();

            let halted = engine.run_until_wait(&mut host, &mut sink);
            assert_eq!(
                halted,
                TickOutcome::Halted {
                    scope: scope(1),
                    step: Some(nz16(1)),
                    reason: HaltReason::Compensated { step: nz16(1) },
                }
            );
            assert_eq!(desktop.dispatch_log.len(), 2);
            assert_eq!(desktop.dispatch_log[1].2, AppAction::Click(undo_btn));

            // Invalid CompensationSpec (background FocusWindow) is rejected at admission.
            let bad_options = EngineOptions {
                compensations: vec![CompensationSpec {
                    for_step: nz16(1),
                    action: Action::App(app_a(), AppAction::FocusWindow),
                    delivery: Delivery::Background,
                    require: Precondition::InScope,
                    expect: Expectation::Foreground,
                }],
                ..Default::default()
            };
            assert_eq!(
                WorkflowEngine::start_with_options(plan, bad_options, 100).unwrap_err(),
                PlanError::IncompatibleStep(1)
            );
        }
    }

    #[test]
    fn hard_enforcement_of_all_execution_bounds() {
        let btn = ControlId(nz64(1));

        // 1. max_retries_per_step exhausted on Observe transient failures
        {
            let clock = ManualClock::new(100);
            let plan = WorkflowPlan {
                intent: intent(),
                bounds: ExecutionBounds {
                    max_retries_per_step: 1,
                    max_total_retries: 3,
                    ..Default::default()
                },
                steps: vec![WorkflowStep {
                    action: Action::Observe(Target::App(app_a())),
                    delivery: Delivery::Background,
                    require: Precondition::InScope,
                    expect: Expectation::Available(btn),
                    recovery: RecoveryPolicy::RetryRead,
                }],
            };
            let mut desktop = ScriptedDesktop::new(&clock);
            desktop.push_observe(1, Err(AdapterError::Transient));
            desktop.push_observe(1, Err(AdapterError::Transient));
            let mut sink = Vec::new();
            let mut engine = WorkflowEngine::start(plan, 100).unwrap();
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: None,
            };
            let halted = engine.run_until_wait(&mut host, &mut sink);
            assert_eq!(
                halted,
                TickOutcome::Halted {
                    scope: scope(1),
                    step: Some(nz16(1)),
                    reason: HaltReason::BudgetExhausted(BoundViolation::StepRetries),
                }
            );
            assert_eq!(engine.usage().step_retries, 1);
            // Terminal Halted state makes zero further adapter calls
            assert_eq!(engine.tick(&mut host, &mut sink), halted);
        }

        // 2. max_recoveries exhausted on repeated Reobserve
        {
            let clock = ManualClock::new(100);
            let plan = WorkflowPlan {
                intent: intent(),
                bounds: ExecutionBounds {
                    max_recoveries: 2,
                    ..Default::default()
                },
                steps: vec![WorkflowStep {
                    action: Action::Observe(Target::App(app_a())),
                    delivery: Delivery::Background,
                    require: Precondition::Available(btn),
                    expect: Expectation::Available(btn),
                    recovery: RecoveryPolicy::Reobserve,
                }],
            };
            let mut desktop = ScriptedDesktop::new(&clock);
            for i in 1..=4 {
                desktop.push_observe(
                    1,
                    Ok(app_snap(
                        app_a(),
                        i,
                        100 + i,
                        i,
                        Some(Target::App(app_a())),
                        None,
                        vec![],
                    )),
                );
            }
            let mut sink = Vec::new();
            let mut engine = WorkflowEngine::start(plan, 100).unwrap();
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: None,
            };
            let halted = engine.run_until_wait(&mut host, &mut sink);
            assert_eq!(
                halted,
                TickOutcome::Halted {
                    scope: scope(1),
                    step: Some(nz16(1)),
                    reason: HaltReason::BudgetExhausted(BoundViolation::Recoveries),
                }
            );
            assert_eq!(engine.usage().recoveries, 2);
        }

        // 3. max_polls exhausted during post-action verification
        {
            let clock = ManualClock::new(100);
            let plan = WorkflowPlan {
                intent: intent(),
                bounds: ExecutionBounds {
                    max_polls: 2,
                    ..Default::default()
                },
                steps: vec![WorkflowStep {
                    action: Action::App(app_a(), AppAction::Click(btn)),
                    delivery: Delivery::Foreground,
                    require: Precondition::Available(btn),
                    expect: Expectation::Changed,
                    recovery: RecoveryPolicy::Halt,
                }],
            };
            let mut desktop = ScriptedDesktop::new(&clock);
            for i in 1..=2 {
                desktop.push_observe(
                    5,
                    Ok(app_snap(
                        app_a(),
                        i,
                        100 + i * 5,
                        1,
                        Some(Target::App(app_a())),
                        None,
                        vec![button(1, 10)],
                    )),
                );
            }
            desktop.push_dispatch(5, DispatchStatus::Accepted);
            // 2 polls with no change -> 3rd poll hits BoundViolation::Polls
            for i in 3..=4 {
                desktop.push_observe(
                    5,
                    Ok(app_snap(
                        app_a(),
                        i,
                        100 + i * 5,
                        1,
                        Some(Target::App(app_a())),
                        None,
                        vec![button(1, 10)],
                    )),
                );
            }
            let mut sink = Vec::new();
            let mut engine = WorkflowEngine::start(plan, 100).unwrap();
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: None,
            };
            let TickOutcome::NeedsApproval(req) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected approval");
            };
            engine
                .submit_approval(approve_request(req, 990), &mut host, &mut sink)
                .unwrap();
            let halted = engine.run_until_wait(&mut host, &mut sink);
            assert_eq!(
                halted,
                TickOutcome::Halted {
                    scope: scope(1),
                    step: Some(nz16(1)),
                    reason: HaltReason::BudgetExhausted(BoundViolation::Polls),
                }
            );
            assert_eq!(engine.usage().polls, 2);
            assert_eq!(engine.step_records()[0].status, StepStatus::OutcomeUnknown);
        }

        // 4. Launch window (4,500 ms) vs Input window (1,800 ms) and WorkflowTimeout during pause
        {
            let clock = ManualClock::new(1_000);
            let plan = WorkflowPlan {
                intent: intent(),
                bounds: ExecutionBounds {
                    workflow_ms: 10_000,
                    step_ms: 6_000,
                    input_ms: 1_800,
                    launch_ms: 4_500,
                    ..Default::default()
                },
                steps: vec![WorkflowStep {
                    action: Action::App(app_a(), AppAction::FocusWindow),
                    delivery: Delivery::Foreground,
                    require: Precondition::InScope,
                    expect: Expectation::Foreground,
                    recovery: RecoveryPolicy::Halt,
                }],
            };
            let mut options = EngineOptions::default();
            options.launch_window_steps.insert(nz16(1));

            let mut desktop = ScriptedDesktop::new(&clock);
            desktop.push_observe(
                10,
                Ok(app_snap(
                    app_a(),
                    1,
                    1_010,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![],
                )),
            );
            desktop.push_observe(
                10,
                Ok(app_snap(
                    app_a(),
                    2,
                    1_020,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![],
                )),
            );
            desktop.push_dispatch(10, DispatchStatus::Accepted);
            // Poll 1 after 2,500 ms (> input_ms 1,800 ms, < launch_ms 4,500 ms!) succeeds!
            desktop.push_observe(
                2_500,
                Ok(app_snap(
                    app_a(),
                    3,
                    3_530,
                    2,
                    Some(Target::App(app_a())),
                    None,
                    vec![],
                )),
            );

            let mut sink = Vec::new();
            let mut engine =
                WorkflowEngine::start_with_options(plan.clone(), options, 1_000).unwrap();
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: None,
            };
            let TickOutcome::NeedsApproval(req) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected approval");
            };
            engine
                .submit_approval(approve_request(req, 991), &mut host, &mut sink)
                .unwrap();
            assert_eq!(
                engine.run_until_wait(&mut host, &mut sink),
                TickOutcome::Completed {
                    scope: scope(1),
                    steps_verified: 1,
                    steps_skipped: 0,
                }
            );

            // WorkflowTimeout enforced while paused & ClockRegression halts permanently
            let clock2 = ManualClock::new(1_000);
            let mut events2 = ScriptedEvents::new([InterruptionSignal {
                scope: scope(1),
                at_ms: 1_000,
                sequence: 1,
                kind: Interruption::Pause,
            }]);
            let mut engine2 = WorkflowEngine::start(plan.clone(), 1_000).unwrap();
            let mut host2 = EngineHost {
                browser: None,
                desktop: None,
                clock: &clock2,
                events: Some(&mut events2),
            };
            assert!(matches!(
                engine2.tick(&mut host2, &mut sink),
                TickOutcome::Paused { .. }
            ));
            clock2.set(11_000); // Exactly workflow_deadline = 1_000 + 10_000
            assert_eq!(
                engine2.tick(&mut host2, &mut sink),
                TickOutcome::Halted {
                    scope: scope(2),
                    step: None,
                    reason: HaltReason::BudgetExhausted(BoundViolation::WorkflowTimeout),
                }
            );

            // ClockRegression check
            let clock3 = ManualClock::new(1_000);
            let mut engine3 = WorkflowEngine::start(plan, 1_000).unwrap();
            clock3.set(999);
            let mut host3 = EngineHost {
                browser: None,
                desktop: None,
                clock: &clock3,
                events: None,
            };
            assert_eq!(
                engine3.tick(&mut host3, &mut sink),
                TickOutcome::Halted {
                    scope: scope(1),
                    step: None,
                    reason: HaltReason::BudgetExhausted(BoundViolation::ClockRegression),
                }
            );
        }

        // 5. max_transitions enforced cleanly
        {
            let clock = ManualClock::new(100);
            let plan = WorkflowPlan {
                intent: intent(),
                bounds: ExecutionBounds {
                    max_transitions: 2,
                    ..Default::default()
                },
                steps: vec![WorkflowStep {
                    action: Action::App(app_a(), AppAction::Click(btn)),
                    delivery: Delivery::Foreground,
                    require: Precondition::Available(btn),
                    expect: Expectation::Changed,
                    recovery: RecoveryPolicy::Halt,
                }],
            };
            let mut desktop = ScriptedDesktop::new(&clock);
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    1,
                    105,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            let mut sink = Vec::new();
            let mut engine = WorkflowEngine::start(plan, 100).unwrap();
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: None,
            };
            // Transition 1: StartStep, Transition 2: PreObserve, Transition 3 (NeedsApproval): exhausted!
            let halted = engine.run_until_wait(&mut host, &mut sink);
            assert_eq!(
                halted,
                TickOutcome::Halted {
                    scope: scope(1),
                    step: Some(nz16(1)),
                    reason: HaltReason::BudgetExhausted(BoundViolation::Transitions),
                }
            );
            assert_eq!(engine.usage().transitions, 2);
        }

        // 6. StepTimeout and VerificationTimeout (input_ms) and TotalRetries across steps
        {
            // StepTimeout while waiting for approval
            let clock = ManualClock::new(100);
            let plan = WorkflowPlan {
                intent: intent(),
                bounds: ExecutionBounds {
                    step_ms: 500,
                    workflow_ms: 10_000,
                    ..Default::default()
                },
                steps: vec![WorkflowStep {
                    action: Action::App(app_a(), AppAction::Click(btn)),
                    delivery: Delivery::Foreground,
                    require: Precondition::Available(btn),
                    expect: Expectation::Changed,
                    recovery: RecoveryPolicy::Halt,
                }],
            };
            let mut desktop = ScriptedDesktop::new(&clock);
            desktop.push_observe(
                10,
                Ok(app_snap(
                    app_a(),
                    1,
                    110,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            let mut sink = Vec::new();
            let mut engine = WorkflowEngine::start(plan.clone(), 100).unwrap();
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: None,
            };
            assert!(matches!(
                engine.run_until_wait(&mut host, &mut sink),
                TickOutcome::NeedsApproval(_)
            ));
            clock.set(600); // step_deadline = 100 + 500
            assert_eq!(
                engine.tick(&mut host, &mut sink),
                TickOutcome::Halted {
                    scope: scope(1),
                    step: Some(nz16(1)),
                    reason: HaltReason::BudgetExhausted(BoundViolation::StepTimeout),
                }
            );

            // VerificationTimeout (input_ms = 1_800)
            let clock_v = ManualClock::new(1_000);
            let mut plan_v = plan;
            plan_v.bounds.step_ms = 10_000;
            plan_v.bounds.input_ms = 1_800;
            let mut desktop_v = ScriptedDesktop::new(&clock_v);
            desktop_v.push_observe(
                10,
                Ok(app_snap(
                    app_a(),
                    1,
                    1_010,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            desktop_v.push_observe(
                10,
                Ok(app_snap(
                    app_a(),
                    2,
                    1_020,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            desktop_v.push_dispatch(10, DispatchStatus::Accepted);
            // Poll takes 1_800 ms -> hits VerificationTimeout!
            desktop_v.push_observe(
                1_800,
                Ok(app_snap(
                    app_a(),
                    3,
                    2_830,
                    2,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            let mut engine_v = WorkflowEngine::start(plan_v, 1_000).unwrap();
            let mut host_v = EngineHost {
                browser: None,
                desktop: Some(&mut desktop_v),
                clock: &clock_v,
                events: None,
            };
            let TickOutcome::NeedsApproval(req) = engine_v.run_until_wait(&mut host_v, &mut sink)
            else {
                panic!("expected approval");
            };
            engine_v
                .submit_approval(approve_request(req, 992), &mut host_v, &mut sink)
                .unwrap();
            assert_eq!(
                engine_v.run_until_wait(&mut host_v, &mut sink),
                TickOutcome::Halted {
                    scope: scope(1),
                    step: Some(nz16(1)),
                    reason: HaltReason::BudgetExhausted(BoundViolation::VerificationTimeout),
                }
            );
            assert_eq!(
                engine_v.step_records()[0].status,
                StepStatus::OutcomeUnknown
            );

            // TotalRetries across two Observe steps
            let clock_r = ManualClock::new(100);
            let plan_r = WorkflowPlan {
                intent: intent(),
                bounds: ExecutionBounds {
                    max_retries_per_step: 2,
                    max_total_retries: 2,
                    ..Default::default()
                },
                steps: vec![
                    WorkflowStep {
                        action: Action::Observe(Target::App(app_a())),
                        delivery: Delivery::Background,
                        require: Precondition::Available(btn),
                        expect: Expectation::Available(btn),
                        recovery: RecoveryPolicy::RetryRead,
                    },
                    WorkflowStep {
                        action: Action::Observe(Target::App(app_a())),
                        delivery: Delivery::Background,
                        require: Precondition::Available(btn),
                        expect: Expectation::Available(btn),
                        recovery: RecoveryPolicy::RetryRead,
                    },
                ],
            };
            let mut desktop_r = ScriptedDesktop::new(&clock_r);
            // Step 1 uses 1 retry and succeeds
            desktop_r.push_observe(1, Err(AdapterError::Transient));
            desktop_r.push_observe(
                1,
                Ok(app_snap(
                    app_a(),
                    1,
                    102,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            // Step 2 tries 2 retries -> 2nd retry hits TotalRetries (limit 2)!
            desktop_r.push_observe(1, Err(AdapterError::Transient));
            desktop_r.push_observe(1, Err(AdapterError::Transient));
            desktop_r.push_observe(1, Err(AdapterError::Transient));
            let mut engine_r = WorkflowEngine::start(plan_r, 100).unwrap();
            let mut host_r = EngineHost {
                browser: None,
                desktop: Some(&mut desktop_r),
                clock: &clock_r,
                events: None,
            };
            assert_eq!(
                engine_r.run_until_wait(&mut host_r, &mut sink),
                TickOutcome::Halted {
                    scope: scope(1),
                    step: Some(nz16(2)),
                    reason: HaltReason::BudgetExhausted(BoundViolation::TotalRetries),
                }
            );
            assert_eq!(engine_r.usage().total_retries, 2);
        }
    }

    #[test]
    fn uncertain_dispatch_never_retries_and_barge_in_reconciles_read_only() {
        let btn = ControlId(nz64(1));

        // 1. OutcomeUnknown(Transient) on generic Changed + Reobserve -> single read-only re-observe,
        //    never re-dispatches, fails closed because generic Changed cannot disambiguate uncertainty!
        {
            let clock = ManualClock::new(100);
            let plan = WorkflowPlan {
                intent: intent(),
                bounds: ExecutionBounds::default(),
                steps: vec![WorkflowStep {
                    action: Action::App(app_a(), AppAction::Click(btn)),
                    delivery: Delivery::Foreground,
                    require: Precondition::Available(btn),
                    expect: Expectation::Changed,
                    recovery: RecoveryPolicy::Reobserve,
                }],
            };
            let mut desktop = ScriptedDesktop::new(&clock);
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    1,
                    105,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    2,
                    110,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            desktop.push_dispatch(5, DispatchStatus::OutcomeUnknown(AdapterError::Transient));
            // Poll 1 sees generic revision bump -> OutcomeUnknown (cannot disambiguate)
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    3,
                    120,
                    2,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            // Post-dispatch Reobserve read also sees generic revision bump -> still OutcomeUnknown -> fail closed!
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    4,
                    125,
                    3,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            let mut sink = Vec::new();
            let mut engine = WorkflowEngine::start(plan, 100).unwrap();
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: None,
            };
            let TickOutcome::NeedsApproval(req) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected approval");
            };
            engine
                .submit_approval(approve_request(req, 995), &mut host, &mut sink)
                .unwrap();
            let halted = engine.run_until_wait(&mut host, &mut sink);
            assert_eq!(
                halted,
                TickOutcome::Halted {
                    scope: scope(1),
                    step: Some(nz16(1)),
                    reason: HaltReason::RecoveryFailed {
                        step: nz16(1),
                        result: Some(VerificationResult::OutcomeUnknown),
                        reason: Some(VerificationReason::DispatchUncertain(
                            AdapterError::Transient
                        )),
                    },
                }
            );
            // Exactly 1 dispatch, zero retries!
            assert_eq!(desktop.dispatch_log.len(), 1);
            assert_eq!(engine.usage().total_retries, 0);
            assert_eq!(engine.usage().recoveries, 1);
        }

        // 2. BargeIn while AwaitingVerification -> ContinueCurrentPlan performs read-only reconciliation.
        {
            let clock = ManualClock::new(100);
            let plan = WorkflowPlan {
                intent: intent(),
                bounds: ExecutionBounds::default(),
                steps: vec![WorkflowStep {
                    action: Action::App(app_a(), AppAction::Click(btn)),
                    delivery: Delivery::Foreground,
                    require: Precondition::Available(btn),
                    expect: Expectation::Changed,
                    recovery: RecoveryPolicy::Halt,
                }],
            };
            let mut desktop = ScriptedDesktop::new(&clock);
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    1,
                    105,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    2,
                    110,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            desktop.push_dispatch(5, DispatchStatus::Accepted);
            // After BargeIn -> ContinueCurrentPlan: read-only reconciliation confirms change!
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    3,
                    120,
                    2,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            let mut events = ScriptedEvents::new([]);
            let mut sink = Vec::new();
            let mut engine = WorkflowEngine::start(plan, 100).unwrap();
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: Some(&mut events),
            };
            let TickOutcome::NeedsApproval(req) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected approval");
            };
            engine
                .submit_approval(approve_request(req, 996), &mut host, &mut sink)
                .unwrap();
            // Dispatch -> AwaitingVerification
            engine.tick(&mut host, &mut sink);
            assert_eq!(engine.phase(), Phase::AwaitingVerification);

            // BargeIn right at AwaitingVerification boundary
            events.push(InterruptionSignal {
                scope: scope(1),
                at_ms: 115,
                sequence: 1,
                kind: Interruption::BargeIn(UtteranceId(nz64(777))),
            });
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: Some(&mut events),
            };
            let TickOutcome::Interrupted(ctx) = engine.tick(&mut host, &mut sink) else {
                panic!("expected Interrupted");
            };
            assert_eq!(ctx.interrupted_phase, Phase::AwaitingVerification);
            assert!(ctx.in_flight_uncertain);
            assert_eq!(ctx.scope, scope(2));

            engine
                .resolve_interruption(
                    InterruptionResolution::ContinueCurrentPlan { scope: scope(2) },
                    &mut host,
                    &mut sink,
                )
                .unwrap();
            assert_eq!(engine.phase(), Phase::MidRecovery);
            let done = engine.run_until_wait(&mut host, &mut sink);
            assert_eq!(
                done,
                TickOutcome::Completed {
                    scope: scope(2),
                    steps_verified: 1,
                    steps_skipped: 0,
                }
            );
            // Still only 1 dispatch!
            assert_eq!(desktop.dispatch_log.len(), 1);
        }

        // 3. Missing adapter fails closed cleanly with AdapterError::Unavailable.
        {
            let clock = ManualClock::new(100);
            let plan = WorkflowPlan {
                intent: intent(),
                bounds: ExecutionBounds::default(),
                steps: vec![WorkflowStep {
                    action: Action::Observe(Target::Browser(browser_ctx())),
                    delivery: Delivery::Background,
                    require: Precondition::InScope,
                    expect: Expectation::PageReady(PageId(nz64(1))),
                    recovery: RecoveryPolicy::Halt,
                }],
            };
            let mut sink = Vec::new();
            let mut engine = WorkflowEngine::start(plan, 100).unwrap();
            let mut host = EngineHost {
                browser: None,
                desktop: None,
                clock: &clock,
                events: None,
            };
            assert_eq!(
                engine.run_until_wait(&mut host, &mut sink),
                TickOutcome::Halted {
                    scope: scope(1),
                    step: Some(nz16(1)),
                    reason: HaltReason::AdapterFault {
                        step: nz16(1),
                        fault: AdapterError::Unavailable,
                    },
                }
            );
        }
    }

    #[test]
    fn post_dispatch_refocus_interrupted_before_dispatch_preserves_in_flight() {
        let btn = ControlId(nz64(1));

        // 1. Pause right before refocus dispatch preserves in-flight state and
        //    reconciles read-only on Resume without re-dispatching the original step.
        {
            let clock = ManualClock::new(100);
            let plan = WorkflowPlan {
                intent: intent(),
                bounds: ExecutionBounds::default(),
                steps: vec![WorkflowStep {
                    action: Action::App(app_a(), AppAction::Click(btn)),
                    delivery: Delivery::Foreground,
                    require: Precondition::Available(btn),
                    expect: Expectation::Changed,
                    recovery: RecoveryPolicy::RequestRefocus,
                }],
            };
            let mut desktop = ScriptedDesktop::new(&clock);
            // Pre-observe (t: 100 -> 105)
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    1,
                    105,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            // Pre-dispatch revalidation observe (t: 105 -> 110)
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    2,
                    110,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            // Original step dispatch (t: 110 -> 115)
            desktop.push_dispatch(5, DispatchStatus::Accepted);
            // Post-dispatch verification poll sees ContextDrift (t: 115 -> 120)
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    3,
                    120,
                    1,
                    Some(Target::App(app_b())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            // Inside execute_refocus_recovery: pre_refocus observe (t: 120 -> 130)
            desktop.push_observe(
                10,
                Ok(app_snap(
                    app_a(),
                    4,
                    130,
                    1,
                    Some(Target::App(app_b())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            // After Pause -> Resume: read-only reconciliation confirms step succeeded (t: 130 -> 140)
            desktop.push_observe(
                10,
                Ok(app_snap(
                    app_a(),
                    5,
                    140,
                    2,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );

            // Pause fires at t = 130: AFTER pre_refocus observe completes, right at
            // execute_refocus_recovery's pre-dispatch process_ready_signals safe point!
            let mut events = ScriptedEvents::new([InterruptionSignal {
                scope: scope(1),
                at_ms: 130,
                sequence: 1,
                kind: Interruption::Pause,
            }]);
            let mut sink = Vec::new();
            let mut engine = WorkflowEngine::start(plan, 100).unwrap();
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: Some(&mut events),
            };

            let TickOutcome::NeedsApproval(req) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected initial approval");
            };
            engine
                .submit_approval(approve_request(req, 1001), &mut host, &mut sink)
                .unwrap();

            let TickOutcome::NeedsRecoveryApproval(RecoveryProposal::Refocus {
                scope: rec_scope,
                step,
                for_reconciliation,
                snapshot,
                proposed_ms,
                ..
            }) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected post-dispatch refocus proposal");
            };
            assert!(for_reconciliation);

            engine
                .submit_recovery_approval(
                    ReviewDecision::Approved {
                        scope: rec_scope,
                        step,
                        review: ReviewId(nz64(1002)),
                        proposed_ms,
                        expected_snapshot: snapshot.unwrap(),
                    },
                    &mut host,
                    &mut sink,
                )
                .unwrap();
            assert_eq!(engine.phase(), Phase::MidRecovery);

            // Tick MidRecovery: pre_refocus runs (clock -> 130), then Pause fires before refocus dispatch!
            let paused = engine.tick(&mut host, &mut sink);
            assert_eq!(
                paused,
                TickOutcome::Paused {
                    scope: scope(2),
                    step: Some(nz16(1)),
                    in_flight_uncertain: true,
                }
            );
            assert_eq!(engine.step_records()[0].status, StepStatus::OutcomeUnknown);
            assert_eq!(desktop.dispatch_log.len(), 1);

            // Resume under scope(2): must run read-only reconciliation, NEVER re-dispatching step 1!
            events.push(InterruptionSignal {
                scope: scope(2),
                at_ms: 130,
                sequence: 2,
                kind: Interruption::Resume,
            });
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: Some(&mut events),
            };
            let resumed = engine.tick(&mut host, &mut sink);
            assert_eq!(
                resumed,
                TickOutcome::Progressed {
                    scope: scope(2),
                    phase: Phase::MidRecovery,
                    step: Some(nz16(1)),
                }
            );
            let done = engine.run_until_wait(&mut host, &mut sink);
            assert_eq!(
                done,
                TickOutcome::Completed {
                    scope: scope(2),
                    steps_verified: 1,
                    steps_skipped: 0,
                }
            );
            assert_eq!(desktop.dispatch_log.len(), 1);
        }

        // 2. Stop right before post-dispatch refocus dispatch marks step OutcomeUnknown (not Failed).
        {
            let clock = ManualClock::new(100);
            let plan = WorkflowPlan {
                intent: intent(),
                bounds: ExecutionBounds::default(),
                steps: vec![WorkflowStep {
                    action: Action::App(app_a(), AppAction::Click(btn)),
                    delivery: Delivery::Foreground,
                    require: Precondition::Available(btn),
                    expect: Expectation::Changed,
                    recovery: RecoveryPolicy::RequestRefocus,
                }],
            };
            let mut desktop = ScriptedDesktop::new(&clock);
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    1,
                    105,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    2,
                    110,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            desktop.push_dispatch(5, DispatchStatus::Accepted);
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    3,
                    120,
                    1,
                    Some(Target::App(app_b())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            desktop.push_observe(
                10,
                Ok(app_snap(
                    app_a(),
                    4,
                    130,
                    1,
                    Some(Target::App(app_b())),
                    None,
                    vec![button(1, 10)],
                )),
            );

            let mut events = ScriptedEvents::new([InterruptionSignal {
                scope: scope(1),
                at_ms: 130,
                sequence: 1,
                kind: Interruption::Stop,
            }]);
            let mut sink = Vec::new();
            let mut engine = WorkflowEngine::start(plan, 100).unwrap();
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: Some(&mut events),
            };
            let TickOutcome::NeedsApproval(req) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected approval");
            };
            engine
                .submit_approval(approve_request(req, 1003), &mut host, &mut sink)
                .unwrap();
            let TickOutcome::NeedsRecoveryApproval(RecoveryProposal::Refocus {
                scope: rec_scope,
                step,
                snapshot,
                proposed_ms,
                ..
            }) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected refocus proposal");
            };
            engine
                .submit_recovery_approval(
                    ReviewDecision::Approved {
                        scope: rec_scope,
                        step,
                        review: ReviewId(nz64(1004)),
                        proposed_ms,
                        expected_snapshot: snapshot.unwrap(),
                    },
                    &mut host,
                    &mut sink,
                )
                .unwrap();

            let halted = engine.tick(&mut host, &mut sink);
            assert!(matches!(
                halted,
                TickOutcome::Halted {
                    scope: s,
                    step: Some(st),
                    reason: HaltReason::Stopped(_),
                } if s == scope(2) && st == nz16(1)
            ));
            assert_eq!(engine.step_records()[0].status, StepStatus::OutcomeUnknown);
            assert_eq!(desktop.dispatch_log.len(), 1);
        }
    }

    #[test]
    fn mid_compensation_interruptions_preserve_state_and_refresh_proposal_windows() {
        let f1 = ControlId(nz64(1));
        let undo_btn = ControlId(nz64(99));
        let slot = SlotId(nz64(11));

        let make_plan_and_opts = || {
            let plan = WorkflowPlan {
                intent: intent(),
                bounds: ExecutionBounds::default(),
                steps: vec![WorkflowStep {
                    action: Action::App(
                        app_a(),
                        AppAction::Insert {
                            field: f1,
                            value: slot,
                        },
                    ),
                    delivery: Delivery::Foreground,
                    require: Precondition::Focused(f1),
                    expect: Expectation::ValueMatches {
                        field: f1,
                        value: slot,
                    },
                    recovery: RecoveryPolicy::RequestCompensation,
                }],
            };
            let comp = CompensationSpec {
                for_step: nz16(1),
                action: Action::App(app_a(), AppAction::Click(undo_btn)),
                delivery: Delivery::Foreground,
                require: Precondition::Available(undo_btn),
                expect: Expectation::Changed,
            };
            let options = EngineOptions {
                compensations: vec![comp],
                ..Default::default()
            };
            (plan, options, comp)
        };

        let push_failed_step_script = |desktop: &mut ScriptedDesktop<'_>| {
            // Pre-observe (100 -> 105)
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    1,
                    105,
                    1,
                    Some(Target::App(app_a())),
                    Some(slot),
                    vec![
                        field(1, 10, true, None),
                        field(2, 11, false, None),
                        button(99, 12),
                    ],
                )),
            );
            // Revalidate (105 -> 110)
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    2,
                    110,
                    1,
                    Some(Target::App(app_a())),
                    Some(slot),
                    vec![
                        field(1, 10, true, None),
                        field(2, 11, false, None),
                        button(99, 12),
                    ],
                )),
            );
            // Dispatch Insert (110 -> 115)
            desktop.push_dispatch(5, DispatchStatus::Accepted);
            // Post-dispatch verification sees UnexpectedChange on unrelated field f2 (115 -> 120)
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    3,
                    120,
                    2,
                    Some(Target::App(app_a())),
                    Some(slot),
                    vec![
                        field(1, 10, true, None),
                        field(2, 11, false, Some(slot)),
                        button(99, 12),
                    ],
                )),
            );
        };

        // 1. Pause in Phase::MidRecovery BEFORE tick_mid_recovery runs, advance past REVIEW_MS
        //    (to 35_000 ms), then Resume -> re-proposed Compensate has refreshed non-zero
        //    proposed_ms/deadline_ms and succeeds without re-running step 1.
        {
            let clock = ManualClock::new(100);
            let (plan, options, comp) = make_plan_and_opts();
            let mut desktop = ScriptedDesktop::new(&clock);
            push_failed_step_script(&mut desktop);
            // After Resume at t = 35_000:
            // prepare_compensation_proposal observe (35_000 -> 35_000, snap 4),
            // then after fresh approval: pre_comp observe (35_000 -> 35_005, snap 5),
            // Undo dispatch (35_005 -> 35_010), verify (35_010 -> 35_015, snap 6).
            desktop.push_observe(
                0,
                Ok(app_snap(
                    app_a(),
                    4,
                    35_000,
                    2,
                    Some(Target::App(app_a())),
                    None,
                    vec![
                        field(1, 10, true, None),
                        field(2, 11, false, Some(slot)),
                        button(99, 12),
                    ],
                )),
            );
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    5,
                    35_005,
                    2,
                    Some(Target::App(app_a())),
                    None,
                    vec![
                        field(1, 10, true, None),
                        field(2, 11, false, Some(slot)),
                        button(99, 12),
                    ],
                )),
            );
            desktop.push_dispatch(5, DispatchStatus::Accepted);
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    6,
                    35_015,
                    3,
                    Some(Target::App(app_a())),
                    None,
                    vec![
                        field(1, 10, true, None),
                        field(2, 11, false, None),
                        button(99, 12),
                    ],
                )),
            );

            let mut events = ScriptedEvents::new([]);
            let mut sink = Vec::new();
            let mut engine = WorkflowEngine::start_with_options(plan, options, 100).unwrap();
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: Some(&mut events),
            };

            let TickOutcome::NeedsApproval(req) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected approval");
            };
            engine
                .submit_approval(approve_request(req, 1101), &mut host, &mut sink)
                .unwrap();
            let TickOutcome::NeedsRecoveryApproval(RecoveryProposal::Compensate {
                scope: rec_scope,
                step,
                snapshot,
                proposed_ms,
                ..
            }) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected compensation proposal");
            };
            engine
                .submit_recovery_approval(
                    ReviewDecision::Approved {
                        scope: rec_scope,
                        step,
                        review: ReviewId(nz64(1102)),
                        proposed_ms,
                        expected_snapshot: snapshot.unwrap(),
                    },
                    &mut host,
                    &mut sink,
                )
                .unwrap();
            assert_eq!(engine.phase(), Phase::MidRecovery);

            // Pause before tick_mid_recovery runs
            events.push(InterruptionSignal {
                scope: scope(1),
                at_ms: 120,
                sequence: 1,
                kind: Interruption::Pause,
            });
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: Some(&mut events),
            };
            let paused = engine.tick(&mut host, &mut sink);
            assert_eq!(
                paused,
                TickOutcome::Paused {
                    scope: scope(2),
                    step: Some(nz16(1)),
                    in_flight_uncertain: true,
                }
            );

            // Advance past REVIEW_MS (30_000 ms) and Resume under scope(2)
            clock.set(35_000);
            events.push(InterruptionSignal {
                scope: scope(2),
                at_ms: 35_000,
                sequence: 2,
                kind: Interruption::Resume,
            });
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: Some(&mut events),
            };
            let resumed = engine.run_until_wait(&mut host, &mut sink);
            let TickOutcome::NeedsRecoveryApproval(RecoveryProposal::Compensate {
                scope: new_scope,
                step: new_step,
                spec: new_spec,
                snapshot: new_snapshot,
                proposed_ms: new_proposed_ms,
                deadline_ms: new_deadline_ms,
                ..
            }) = resumed
            else {
                panic!("expected re-proposed Compensate, got {resumed:?}");
            };
            assert_eq!(new_scope, scope(2));
            assert_eq!(new_step, nz16(1));
            assert_eq!(new_spec, comp);
            assert_eq!(new_snapshot, Some(SnapshotId(nz64(4))));
            assert_eq!(new_proposed_ms, 35_000);
            assert!(new_deadline_ms > 35_000);

            // Approve refreshed proposal bound to fresh snapshot and complete compensation cleanly
            engine
                .submit_recovery_approval(
                    ReviewDecision::Approved {
                        scope: new_scope,
                        step: new_step,
                        review: ReviewId(nz64(1103)),
                        proposed_ms: new_proposed_ms,
                        expected_snapshot: new_snapshot.unwrap(),
                    },
                    &mut host,
                    &mut sink,
                )
                .unwrap();
            let halted = engine.run_until_wait(&mut host, &mut sink);
            assert_eq!(
                halted,
                TickOutcome::Halted {
                    scope: scope(2),
                    step: Some(nz16(1)),
                    reason: HaltReason::Compensated { step: nz16(1) },
                }
            );
            assert_eq!(desktop.dispatch_log.len(), 2);
            assert_eq!(desktop.dispatch_log[1].2, AppAction::Click(undo_btn));
        }

        // 2. Interrupt during pre-compensation observation in execute_compensation_recovery
        //    preserves compensation state and never falls back to PreObserve on step 1.
        {
            let clock = ManualClock::new(100);
            let (plan, options, _) = make_plan_and_opts();
            let mut desktop = ScriptedDesktop::new(&clock);
            push_failed_step_script(&mut desktop);
            // pre_comp observe fails with Transient first (120 -> 125) OR wait:
            // signal at at_ms=120 is polled BEFORE pre_comp observe runs in capture_observation!
            // Actually at_ms=120 would be consumed in tick() before tick_mid_recovery unless
            // we trigger after tick_mid_recovery starts, OR let's push pre_comp observe that
            // advances clock to 125 and put signal at 125 for the pre-dispatch drain test (case 3),
            // and for pre_comp observe interruption we use a transient-read? Wait: capture_observation
            // polls EventTap on entry when RecoveryPolicy::Halt; if we use a custom EventSource
            // that yields after 1 poll (skipping tick()'s initial poll), we hit capture_observation's
            // Interrupted directly!
            struct DelayedSignalEvents {
                skip_polls: usize,
                signal: Option<InterruptionSignal>,
            }
            impl EventSource for DelayedSignalEvents {
                fn poll_signal(&mut self, _now_ms: u64) -> Option<InterruptionSignal> {
                    if self.skip_polls > 0 {
                        self.skip_polls -= 1;
                        return None;
                    }
                    self.signal.take()
                }
            }

            let mut sink = Vec::new();
            let mut engine = WorkflowEngine::start_with_options(plan, options, 100).unwrap();
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: None,
            };
            let TickOutcome::NeedsApproval(req) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected approval");
            };
            engine
                .submit_approval(approve_request(req, 1104), &mut host, &mut sink)
                .unwrap();
            let TickOutcome::NeedsRecoveryApproval(RecoveryProposal::Compensate {
                scope: rec_scope,
                step,
                snapshot,
                proposed_ms,
                ..
            }) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected compensation proposal");
            };
            engine
                .submit_recovery_approval(
                    ReviewDecision::Approved {
                        scope: rec_scope,
                        step,
                        review: ReviewId(nz64(1105)),
                        proposed_ms,
                        expected_snapshot: snapshot.unwrap(),
                    },
                    &mut host,
                    &mut sink,
                )
                .unwrap();

            // Skip tick()'s own poll_signal (1 poll), then fire Pause inside capture_observation!
            let mut delayed = DelayedSignalEvents {
                skip_polls: 1,
                signal: Some(InterruptionSignal {
                    scope: scope(1),
                    at_ms: 120,
                    sequence: 1,
                    kind: Interruption::Pause,
                }),
            };
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: Some(&mut delayed),
            };
            let paused = engine.tick(&mut host, &mut sink);
            assert_eq!(
                paused,
                TickOutcome::Paused {
                    scope: scope(2),
                    step: Some(nz16(1)),
                    in_flight_uncertain: true,
                }
            );
            assert_eq!(desktop.dispatch_log.len(), 1);

            // Resume -> observes fresh snapshot and re-proposes Compensate (NOT PreObserve on step 1!)
            desktop.push_observe(
                0,
                Ok(app_snap(
                    app_a(),
                    4,
                    125,
                    2,
                    Some(Target::App(app_a())),
                    None,
                    vec![
                        field(1, 10, true, None),
                        field(2, 11, false, Some(slot)),
                        button(99, 12),
                    ],
                )),
            );
            let mut resume_events = ScriptedEvents::new([InterruptionSignal {
                scope: scope(2),
                at_ms: 125,
                sequence: 2,
                kind: Interruption::Resume,
            }]);
            clock.set(125);
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: Some(&mut resume_events),
            };
            let next = engine.run_until_wait(&mut host, &mut sink);
            assert!(matches!(
                next,
                TickOutcome::NeedsRecoveryApproval(RecoveryProposal::Compensate {
                    scope: s,
                    snapshot: Some(snap_id),
                    proposed_ms: 125,
                    deadline_ms,
                    ..
                }) if s == scope(2) && snap_id == SnapshotId(nz64(4)) && deadline_ms > 125
            ));
            assert_eq!(desktop.dispatch_log.len(), 1);
        }

        // 3. Interrupt at pre-dispatch signal drain inside execute_compensation_recovery
        //    (after pre_comp observe succeeds, right before compensation dispatch).
        {
            let clock = ManualClock::new(100);
            let (plan, options, _) = make_plan_and_opts();
            let mut desktop = ScriptedDesktop::new(&clock);
            push_failed_step_script(&mut desktop);
            // pre_comp observe advances clock 120 -> 130
            desktop.push_observe(
                10,
                Ok(app_snap(
                    app_a(),
                    4,
                    130,
                    2,
                    Some(Target::App(app_a())),
                    Some(slot),
                    vec![
                        field(1, 10, true, None),
                        field(2, 11, false, Some(slot)),
                        button(99, 12),
                    ],
                )),
            );
            // After BargeIn -> ContinueCurrentPlan: prepare observe (snap 5 at 130),
            // then after fresh approval: pre_comp (snap 6 at 135), Undo, verify (snap 7 at 145)
            desktop.push_observe(
                0,
                Ok(app_snap(
                    app_a(),
                    5,
                    130,
                    2,
                    Some(Target::App(app_a())),
                    None,
                    vec![
                        field(1, 10, true, None),
                        field(2, 11, false, Some(slot)),
                        button(99, 12),
                    ],
                )),
            );
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    6,
                    135,
                    2,
                    Some(Target::App(app_a())),
                    None,
                    vec![
                        field(1, 10, true, None),
                        field(2, 11, false, Some(slot)),
                        button(99, 12),
                    ],
                )),
            );
            desktop.push_dispatch(5, DispatchStatus::Accepted);
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    7,
                    145,
                    3,
                    Some(Target::App(app_a())),
                    None,
                    vec![
                        field(1, 10, true, None),
                        field(2, 11, false, None),
                        button(99, 12),
                    ],
                )),
            );

            // BargeIn fires at t = 130 (right after pre_comp observe, at process_ready_signals!)
            let mut events = ScriptedEvents::new([InterruptionSignal {
                scope: scope(1),
                at_ms: 130,
                sequence: 1,
                kind: Interruption::BargeIn(UtteranceId(nz64(888))),
            }]);
            let mut sink = Vec::new();
            let mut engine = WorkflowEngine::start_with_options(plan, options, 100).unwrap();
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: Some(&mut events),
            };
            let TickOutcome::NeedsApproval(req) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected approval");
            };
            engine
                .submit_approval(approve_request(req, 1106), &mut host, &mut sink)
                .unwrap();
            let TickOutcome::NeedsRecoveryApproval(RecoveryProposal::Compensate {
                scope: rec_scope,
                step,
                snapshot,
                proposed_ms,
                ..
            }) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected compensation proposal");
            };
            engine
                .submit_recovery_approval(
                    ReviewDecision::Approved {
                        scope: rec_scope,
                        step,
                        review: ReviewId(nz64(1107)),
                        proposed_ms,
                        expected_snapshot: snapshot.unwrap(),
                    },
                    &mut host,
                    &mut sink,
                )
                .unwrap();

            let TickOutcome::Interrupted(ctx) = engine.tick(&mut host, &mut sink) else {
                panic!("expected Interrupted at pre-dispatch compensation drain");
            };
            assert!(ctx.in_flight_uncertain);
            assert_eq!(ctx.scope, scope(2));
            assert_eq!(desktop.dispatch_log.len(), 1);

            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: Some(&mut events),
            };
            engine
                .resolve_interruption(
                    InterruptionResolution::ContinueCurrentPlan { scope: scope(2) },
                    &mut host,
                    &mut sink,
                )
                .unwrap();
            let TickOutcome::NeedsRecoveryApproval(RecoveryProposal::Compensate {
                scope: new_scope,
                step: new_step,
                snapshot: new_snapshot,
                proposed_ms: new_proposed_ms,
                deadline_ms: new_deadline_ms,
                ..
            }) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected refreshed Compensate proposal");
            };
            assert_eq!(new_scope, scope(2));
            assert_eq!(new_snapshot, Some(SnapshotId(nz64(5))));
            assert_eq!(new_proposed_ms, 130);
            assert!(new_deadline_ms > 130);

            engine
                .submit_recovery_approval(
                    ReviewDecision::Approved {
                        scope: new_scope,
                        step: new_step,
                        review: ReviewId(nz64(1108)),
                        proposed_ms: new_proposed_ms,
                        expected_snapshot: new_snapshot.unwrap(),
                    },
                    &mut host,
                    &mut sink,
                )
                .unwrap();
            let halted = engine.run_until_wait(&mut host, &mut sink);
            assert_eq!(
                halted,
                TickOutcome::Halted {
                    scope: scope(2),
                    step: Some(nz16(1)),
                    reason: HaltReason::Compensated { step: nz16(1) },
                }
            );
            assert_eq!(desktop.dispatch_log.len(), 2);
            assert_eq!(desktop.dispatch_log[1].2, AppAction::Click(undo_btn));
        }

        // 4. Interrupt during post-compensation verification polling AFTER compensation was
        //    already dispatched -> Resume performs read-only reconciliation and NEVER
        //    re-dispatches either the original step or the compensation action!
        {
            let clock = ManualClock::new(100);
            let (plan, options, _) = make_plan_and_opts();
            let mut desktop = ScriptedDesktop::new(&clock);
            push_failed_step_script(&mut desktop);
            // pre_comp observe (120 -> 125)
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    4,
                    125,
                    2,
                    Some(Target::App(app_a())),
                    Some(slot),
                    vec![
                        field(1, 10, true, None),
                        field(2, 11, false, Some(slot)),
                        button(99, 12),
                    ],
                )),
            );
            // Compensation Undo dispatch (125 -> 140)
            desktop.push_dispatch(15, DispatchStatus::Accepted);
            // After Pause -> Resume: single read-only post-compensation reconciliation observe (140 -> 150)
            desktop.push_observe(
                10,
                Ok(app_snap(
                    app_a(),
                    5,
                    150,
                    3,
                    Some(Target::App(app_a())),
                    None,
                    vec![
                        field(1, 10, true, None),
                        field(2, 11, false, None),
                        button(99, 12),
                    ],
                )),
            );

            // Pause fires at t = 140: right AFTER Undo dispatch completes, during the first
            // post-compensation verification poll!
            let mut events = ScriptedEvents::new([InterruptionSignal {
                scope: scope(1),
                at_ms: 140,
                sequence: 1,
                kind: Interruption::Pause,
            }]);
            let mut sink = Vec::new();
            let mut engine = WorkflowEngine::start_with_options(plan, options, 100).unwrap();
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: Some(&mut events),
            };
            let TickOutcome::NeedsApproval(req) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected approval");
            };
            engine
                .submit_approval(approve_request(req, 1109), &mut host, &mut sink)
                .unwrap();
            let TickOutcome::NeedsRecoveryApproval(RecoveryProposal::Compensate {
                scope: rec_scope,
                step,
                snapshot,
                proposed_ms,
                ..
            }) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected compensation proposal");
            };
            engine
                .submit_recovery_approval(
                    ReviewDecision::Approved {
                        scope: rec_scope,
                        step,
                        review: ReviewId(nz64(1110)),
                        proposed_ms,
                        expected_snapshot: snapshot.unwrap(),
                    },
                    &mut host,
                    &mut sink,
                )
                .unwrap();

            let paused = engine.tick(&mut host, &mut sink);
            assert_eq!(
                paused,
                TickOutcome::Paused {
                    scope: scope(2),
                    step: Some(nz16(1)),
                    in_flight_uncertain: true,
                }
            );
            // Both original step and Undo were dispatched once; no extra dispatch happened.
            assert_eq!(desktop.dispatch_log.len(), 2);

            // Resume -> read-only post-compensation reconciliation verifies Undo -> Compensated!
            events.push(InterruptionSignal {
                scope: scope(2),
                at_ms: 140,
                sequence: 2,
                kind: Interruption::Resume,
            });
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: Some(&mut events),
            };
            let done = engine.run_until_wait(&mut host, &mut sink);
            assert_eq!(
                done,
                TickOutcome::Halted {
                    scope: scope(2),
                    step: Some(nz16(1)),
                    reason: HaltReason::Compensated { step: nz16(1) },
                }
            );
            // Crucially: still ONLY 2 dispatches (step 1 once + Undo once)!
            assert_eq!(desktop.dispatch_log.len(), 2);
        }
    }

    #[test]
    fn post_dispatch_clarification_and_recovery_checkpoints_preserve_uncertain_in_flight() {
        let btn = ControlId(nz64(1));
        let f1 = ControlId(nz64(1));
        let undo_btn = ControlId(nz64(99));
        let slot = SlotId(nz64(11));

        // 1. Post-dispatch AwaitingClarification: Stop marks OutcomeUnknown, and Retarget +
        //    AdvanceToTargetStep cannot re-select already-dispatched step 1.
        for use_stop in [true, false] {
            let clock = ManualClock::new(100);
            let plan = WorkflowPlan {
                intent: intent(),
                bounds: ExecutionBounds::default(),
                steps: vec![WorkflowStep {
                    action: Action::App(app_a(), AppAction::Click(btn)),
                    delivery: Delivery::Foreground,
                    require: Precondition::Available(btn),
                    expect: Expectation::Changed,
                    recovery: RecoveryPolicy::Clarify,
                }],
            };
            let mut desktop = ScriptedDesktop::new(&clock);
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    1,
                    105,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    2,
                    110,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            desktop.push_dispatch(5, DispatchStatus::OutcomeUnknown(AdapterError::Transient));
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    3,
                    120,
                    2,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );

            let mut events = ScriptedEvents::new([]);
            let mut sink = Vec::new();
            let mut engine = WorkflowEngine::start(plan, 100).unwrap();
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: Some(&mut events),
            };
            let TickOutcome::NeedsApproval(req) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected approval");
            };
            engine
                .submit_approval(approve_request(req, 1201), &mut host, &mut sink)
                .unwrap();
            let TickOutcome::NeedsClarification(clar) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected post-dispatch clarification");
            };
            assert!(clar.post_dispatch);
            assert_eq!(engine.phase(), Phase::AwaitingClarification);

            if use_stop {
                events.push(InterruptionSignal {
                    scope: scope(1),
                    at_ms: 120,
                    sequence: 1,
                    kind: Interruption::Stop,
                });
                let mut host = EngineHost {
                    browser: None,
                    desktop: Some(&mut desktop),
                    clock: &clock,
                    events: Some(&mut events),
                };
                let halted = engine.tick(&mut host, &mut sink);
                assert!(matches!(
                    halted,
                    TickOutcome::Halted {
                        reason: HaltReason::Stopped(_),
                        ..
                    }
                ));
                assert_eq!(engine.step_records()[0].status, StepStatus::OutcomeUnknown);
            } else {
                events.push(InterruptionSignal {
                    scope: scope(1),
                    at_ms: 120,
                    sequence: 1,
                    kind: Interruption::Retarget {
                        utterance: UtteranceId(nz64(900)),
                        target: Target::App(app_a()),
                    },
                });
                let mut host = EngineHost {
                    browser: None,
                    desktop: Some(&mut desktop),
                    clock: &clock,
                    events: Some(&mut events),
                };
                let TickOutcome::Interrupted(ctx) = engine.tick(&mut host, &mut sink) else {
                    panic!("expected Interrupted");
                };
                assert!(ctx.in_flight_uncertain);
                assert_eq!(
                    engine.resolve_interruption(
                        InterruptionResolution::AdvanceToTargetStep {
                            scope: scope(2),
                            target: Target::App(app_a()),
                        },
                        &mut host,
                        &mut sink,
                    ),
                    Err(EngineInputError::RetargetNotInPlan(Target::App(app_a())))
                );
                assert_eq!(desktop.dispatch_log.len(), 1);
            }
        }

        // 2. Post-dispatch AwaitingRecoveryApproval (Refocus for_reconciliation: true):
        //    Stop marks OutcomeUnknown; Retarget + AdvanceToTargetStep cannot re-run step 1.
        for use_stop in [true, false] {
            let clock = ManualClock::new(100);
            let plan = WorkflowPlan {
                intent: intent(),
                bounds: ExecutionBounds::default(),
                steps: vec![WorkflowStep {
                    action: Action::App(app_a(), AppAction::Click(btn)),
                    delivery: Delivery::Foreground,
                    require: Precondition::Available(btn),
                    expect: Expectation::Changed,
                    recovery: RecoveryPolicy::RequestRefocus,
                }],
            };
            let mut desktop = ScriptedDesktop::new(&clock);
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    1,
                    105,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    2,
                    110,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            desktop.push_dispatch(5, DispatchStatus::Accepted);
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    3,
                    120,
                    1,
                    Some(Target::App(app_b())),
                    None,
                    vec![button(1, 10)],
                )),
            );

            let mut events = ScriptedEvents::new([]);
            let mut sink = Vec::new();
            let mut engine = WorkflowEngine::start(plan, 100).unwrap();
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: Some(&mut events),
            };
            let TickOutcome::NeedsApproval(req) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected approval");
            };
            engine
                .submit_approval(approve_request(req, 1202), &mut host, &mut sink)
                .unwrap();
            assert!(matches!(
                engine.run_until_wait(&mut host, &mut sink),
                TickOutcome::NeedsRecoveryApproval(RecoveryProposal::Refocus {
                    for_reconciliation: true,
                    ..
                })
            ));

            if use_stop {
                events.push(InterruptionSignal {
                    scope: scope(1),
                    at_ms: 120,
                    sequence: 1,
                    kind: Interruption::Stop,
                });
                let mut host = EngineHost {
                    browser: None,
                    desktop: Some(&mut desktop),
                    clock: &clock,
                    events: Some(&mut events),
                };
                let halted = engine.tick(&mut host, &mut sink);
                assert!(matches!(
                    halted,
                    TickOutcome::Halted {
                        reason: HaltReason::Stopped(_),
                        ..
                    }
                ));
                assert_eq!(engine.step_records()[0].status, StepStatus::OutcomeUnknown);
            } else {
                events.push(InterruptionSignal {
                    scope: scope(1),
                    at_ms: 120,
                    sequence: 1,
                    kind: Interruption::Retarget {
                        utterance: UtteranceId(nz64(901)),
                        target: Target::App(app_a()),
                    },
                });
                let mut host = EngineHost {
                    browser: None,
                    desktop: Some(&mut desktop),
                    clock: &clock,
                    events: Some(&mut events),
                };
                let TickOutcome::Interrupted(ctx) = engine.tick(&mut host, &mut sink) else {
                    panic!("expected Interrupted");
                };
                assert!(ctx.in_flight_uncertain);
                assert_eq!(
                    engine.resolve_interruption(
                        InterruptionResolution::AdvanceToTargetStep {
                            scope: scope(2),
                            target: Target::App(app_a()),
                        },
                        &mut host,
                        &mut sink,
                    ),
                    Err(EngineInputError::RetargetNotInPlan(Target::App(app_a())))
                );
            }
        }

        // 3. AwaitingRecoveryApproval (Compensate): Stop marks OutcomeUnknown;
        //    Retarget + AdvanceToTargetStep cannot re-select already-dispatched step 1.
        for use_stop in [true, false] {
            let clock = ManualClock::new(100);
            let plan = WorkflowPlan {
                intent: intent(),
                bounds: ExecutionBounds::default(),
                steps: vec![WorkflowStep {
                    action: Action::App(
                        app_a(),
                        AppAction::Insert {
                            field: f1,
                            value: slot,
                        },
                    ),
                    delivery: Delivery::Foreground,
                    require: Precondition::Focused(f1),
                    expect: Expectation::ValueMatches {
                        field: f1,
                        value: slot,
                    },
                    recovery: RecoveryPolicy::RequestCompensation,
                }],
            };
            let options = EngineOptions {
                compensations: vec![CompensationSpec {
                    for_step: nz16(1),
                    action: Action::App(app_a(), AppAction::Click(undo_btn)),
                    delivery: Delivery::Foreground,
                    require: Precondition::Available(undo_btn),
                    expect: Expectation::Changed,
                }],
                ..Default::default()
            };
            let mut desktop = ScriptedDesktop::new(&clock);
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    1,
                    105,
                    1,
                    Some(Target::App(app_a())),
                    Some(slot),
                    vec![
                        field(1, 10, true, None),
                        field(2, 11, false, None),
                        button(99, 12),
                    ],
                )),
            );
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    2,
                    110,
                    1,
                    Some(Target::App(app_a())),
                    Some(slot),
                    vec![
                        field(1, 10, true, None),
                        field(2, 11, false, None),
                        button(99, 12),
                    ],
                )),
            );
            desktop.push_dispatch(5, DispatchStatus::Accepted);
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    3,
                    120,
                    2,
                    Some(Target::App(app_a())),
                    Some(slot),
                    vec![
                        field(1, 10, true, None),
                        field(2, 11, false, Some(slot)),
                        button(99, 12),
                    ],
                )),
            );

            let mut events = ScriptedEvents::new([]);
            let mut sink = Vec::new();
            let mut engine = WorkflowEngine::start_with_options(plan, options, 100).unwrap();
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: Some(&mut events),
            };
            let TickOutcome::NeedsApproval(req) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected approval");
            };
            engine
                .submit_approval(approve_request(req, 1203), &mut host, &mut sink)
                .unwrap();
            assert!(matches!(
                engine.run_until_wait(&mut host, &mut sink),
                TickOutcome::NeedsRecoveryApproval(RecoveryProposal::Compensate { .. })
            ));

            if use_stop {
                events.push(InterruptionSignal {
                    scope: scope(1),
                    at_ms: 120,
                    sequence: 1,
                    kind: Interruption::Stop,
                });
                let mut host = EngineHost {
                    browser: None,
                    desktop: Some(&mut desktop),
                    clock: &clock,
                    events: Some(&mut events),
                };
                let halted = engine.tick(&mut host, &mut sink);
                assert!(matches!(
                    halted,
                    TickOutcome::Halted {
                        reason: HaltReason::Stopped(_),
                        ..
                    }
                ));
                assert_eq!(engine.step_records()[0].status, StepStatus::OutcomeUnknown);
            } else {
                events.push(InterruptionSignal {
                    scope: scope(1),
                    at_ms: 120,
                    sequence: 1,
                    kind: Interruption::Retarget {
                        utterance: UtteranceId(nz64(902)),
                        target: Target::App(app_a()),
                    },
                });
                let mut host = EngineHost {
                    browser: None,
                    desktop: Some(&mut desktop),
                    clock: &clock,
                    events: Some(&mut events),
                };
                let TickOutcome::Interrupted(ctx) = engine.tick(&mut host, &mut sink) else {
                    panic!("expected Interrupted");
                };
                assert!(ctx.in_flight_uncertain);
                assert_eq!(
                    engine.resolve_interruption(
                        InterruptionResolution::AdvanceToTargetStep {
                            scope: scope(2),
                            target: Target::App(app_a()),
                        },
                        &mut host,
                        &mut sink,
                    ),
                    Err(EngineInputError::RetargetNotInPlan(Target::App(app_a())))
                );
            }
        }
    }

    #[test]
    fn review_window_expiry_rejects_spoofed_proposed_ms_and_stale_recovery_snapshot() {
        let btn = ControlId(nz64(1));

        // 1. submit_approval rejects caller-supplied proposed_ms = now trying to bypass REVIEW_MS.
        {
            let clock = ManualClock::new(100);
            let plan = WorkflowPlan {
                intent: intent(),
                bounds: ExecutionBounds::default(),
                steps: vec![WorkflowStep {
                    action: Action::App(app_a(), AppAction::Click(btn)),
                    delivery: Delivery::Foreground,
                    require: Precondition::Available(btn),
                    expect: Expectation::Changed,
                    recovery: RecoveryPolicy::Halt,
                }],
            };
            let mut desktop = ScriptedDesktop::new(&clock);
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    1,
                    105,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            let mut sink = Vec::new();
            let mut engine = WorkflowEngine::start(plan, 100).unwrap();
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: None,
            };
            let TickOutcome::NeedsApproval(req) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected approval");
            };
            assert_eq!(req.proposed_ms, 105);

            // Advance past REVIEW_MS (30_000 ms) while still within SNAPSHOT_MS (45_000 ms)
            // and step_ms (45_000 ms), then attempt to spoof proposed_ms = now!
            clock.set(105 + REVIEW_MS);
            assert_eq!(
                engine.submit_approval(
                    ReviewDecision::Approved {
                        scope: req.scope,
                        step: req.step,
                        review: ReviewId(nz64(1301)),
                        proposed_ms: clock.now_ms(),
                        expected_snapshot: req.snapshot,
                    },
                    &mut host,
                    &mut sink,
                ),
                Err(EngineInputError::ReviewWindowExpired)
            );
            assert_eq!(engine.phase(), Phase::AwaitingApproval);
        }

        // 2. submit_recovery_approval rejects caller-supplied proposed_ms = now trying to bypass REVIEW_MS.
        {
            let clock = ManualClock::new(100);
            let plan = WorkflowPlan {
                intent: intent(),
                bounds: ExecutionBounds::default(),
                steps: vec![WorkflowStep {
                    action: Action::App(app_a(), AppAction::Click(btn)),
                    delivery: Delivery::Foreground,
                    require: Precondition::Available(btn),
                    expect: Expectation::Changed,
                    recovery: RecoveryPolicy::RequestRefocus,
                }],
            };
            let mut desktop = ScriptedDesktop::new(&clock);
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    1,
                    105,
                    1,
                    Some(Target::App(app_b())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            let mut sink = Vec::new();
            let mut engine = WorkflowEngine::start(plan, 100).unwrap();
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: None,
            };
            let TickOutcome::NeedsRecoveryApproval(proposal) =
                engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected refocus proposal");
            };
            assert_eq!(proposal.proposed_ms(), 105);

            clock.set(105 + REVIEW_MS);
            assert_eq!(
                engine.submit_recovery_approval(
                    ReviewDecision::Approved {
                        scope: proposal.scope(),
                        step: proposal.step(),
                        review: ReviewId(nz64(1302)),
                        proposed_ms: clock.now_ms(),
                        expected_snapshot: proposal.snapshot().unwrap(),
                    },
                    &mut host,
                    &mut sink,
                ),
                Err(EngineInputError::ReviewWindowExpired)
            );
            assert_eq!(engine.phase(), Phase::AwaitingRecoveryApproval);
        }

        // 3. submit_recovery_approval rejects expired snapshot even when REVIEW_MS has not elapsed.
        {
            let clock = ManualClock::new(25_000);
            let bounds = ExecutionBounds {
                step_ms: 60_000,
                ..Default::default()
            };
            let plan = WorkflowPlan {
                intent: intent(),
                bounds,
                steps: vec![WorkflowStep {
                    action: Action::App(app_a(), AppAction::Click(btn)),
                    delivery: Delivery::Foreground,
                    require: Precondition::Available(btn),
                    expect: Expectation::Changed,
                    recovery: RecoveryPolicy::RequestRefocus,
                }],
            };
            let mut desktop = ScriptedDesktop::new(&clock);
            // Snapshot captured at t = 1_000 (fresh at t = 25_000 since age 24_000 < 45_000,
            // but expires at t = 46_000!).
            desktop.push_observe(
                0,
                Ok(app_snap(
                    app_a(),
                    1,
                    1_000,
                    1,
                    Some(Target::App(app_b())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            let mut sink = Vec::new();
            let mut engine = WorkflowEngine::start(plan, 25_000).unwrap();
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: None,
            };
            let TickOutcome::NeedsRecoveryApproval(proposal) =
                engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected refocus proposal");
            };
            assert_eq!(proposal.proposed_ms(), 25_000);

            // At t = 47_000: review age is 22_000 < REVIEW_MS (30_000),
            // but snapshot age is 46_000 >= SNAPSHOT_MS (45_000) -> must reject!
            clock.set(47_000);
            assert_eq!(
                engine.submit_recovery_approval(
                    ReviewDecision::Approved {
                        scope: proposal.scope(),
                        step: proposal.step(),
                        review: ReviewId(nz64(1303)),
                        proposed_ms: proposal.proposed_ms(),
                        expected_snapshot: proposal.snapshot().unwrap(),
                    },
                    &mut host,
                    &mut sink,
                ),
                Err(EngineInputError::ReviewWindowExpired)
            );
            assert_eq!(engine.phase(), Phase::AwaitingRecoveryApproval);
        }
    }

    #[test]
    fn verified_slots_require_establishing_step_and_resume_survives_stale_decision() {
        let btn = ControlId(nz64(1));
        let field_id = ControlId(nz64(2));
        let slot = SlotId(nz64(702));

        // 1. Unrelated Observe returning slot_ready does NOT verify a skipped copy slot.
        {
            let clock = ManualClock::new(100);
            let plan = WorkflowPlan {
                intent: intent(),
                bounds: ExecutionBounds::default(),
                steps: vec![
                    WorkflowStep {
                        action: Action::App(
                            app_a(),
                            AppAction::Copy {
                                source: field_id,
                                into: slot,
                            },
                        ),
                        delivery: Delivery::Background,
                        require: Precondition::Available(field_id),
                        expect: Expectation::SlotReady(slot),
                        recovery: RecoveryPolicy::Clarify,
                    },
                    WorkflowStep {
                        action: Action::Observe(Target::App(app_a())),
                        delivery: Delivery::Background,
                        require: Precondition::InScope,
                        expect: Expectation::Available(field_id),
                        recovery: RecoveryPolicy::Halt,
                    },
                    WorkflowStep {
                        action: Action::App(
                            app_a(),
                            AppAction::Insert {
                                field: field_id,
                                value: slot,
                            },
                        ),
                        delivery: Delivery::Foreground,
                        require: Precondition::Focused(field_id),
                        expect: Expectation::ValueMatches {
                            field: field_id,
                            value: slot,
                        },
                        recovery: RecoveryPolicy::Halt,
                    },
                ],
            };
            let mut desktop = ScriptedDesktop::new(&clock);
            // Step 1 pre-observe & revalidate
            desktop.push_observe(
                0,
                Ok(app_snap(
                    app_a(),
                    1,
                    100,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![field(2, 20, true, None)],
                )),
            );
            desktop.push_observe(
                0,
                Ok(app_snap(
                    app_a(),
                    2,
                    100,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![field(2, 20, true, None)],
                )),
            );
            desktop.push_dispatch(5, DispatchStatus::Accepted);
            // Post-copy verify read fails -> OutcomeUnknown -> Clarify
            desktop.push_observe(5, Err(AdapterError::Unavailable));
            // Step 2 unrelated Observe sees slot_ready = Some(slot)
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    3,
                    115,
                    2,
                    Some(Target::App(app_a())),
                    Some(slot),
                    vec![field(2, 20, true, None)],
                )),
            );
            // Step 3 pre-observe
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    4,
                    120,
                    2,
                    Some(Target::App(app_a())),
                    Some(slot),
                    vec![field(2, 20, true, None)],
                )),
            );

            let mut sink = Vec::new();
            let mut engine = WorkflowEngine::start(plan, 100).unwrap();
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: None,
            };
            let TickOutcome::NeedsApproval(req) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected copy approval");
            };
            engine
                .submit_approval(approve_request(req, 1401), &mut host, &mut sink)
                .unwrap();
            let TickOutcome::NeedsClarification(clar) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected clarification");
            };
            engine
                .submit_clarification(
                    ClarificationDecision::SkipStep {
                        scope: clar.scope,
                        step: clar.step,
                    },
                    &mut host,
                    &mut sink,
                )
                .unwrap();
            let halted = engine.run_until_wait(&mut host, &mut sink);
            assert!(
                matches!(
                    halted,
                    TickOutcome::Halted {
                        reason: HaltReason::PreconditionFailed {
                            reason: Some(VerificationReason::SlotHandoffMissing(missing)),
                            ..
                        },
                        ..
                    } if missing == slot
                ),
                "expected SlotHandoffMissing after unrelated observe, got {halted:?}"
            );
            assert_eq!(desktop.dispatch_log.len(), 1);
        }

        // 2. Stale submit_approval arriving alongside Resume while Paused never swallows Resume.
        {
            let clock = ManualClock::new(100);
            let plan = WorkflowPlan {
                intent: intent(),
                bounds: ExecutionBounds::default(),
                steps: vec![WorkflowStep {
                    action: Action::App(app_a(), AppAction::Click(btn)),
                    delivery: Delivery::Foreground,
                    require: Precondition::Available(btn),
                    expect: Expectation::Changed,
                    recovery: RecoveryPolicy::Halt,
                }],
            };
            let mut desktop = ScriptedDesktop::new(&clock);
            desktop.push_observe(
                0,
                Ok(app_snap(
                    app_a(),
                    1,
                    100,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            desktop.push_observe(
                0,
                Ok(app_snap(
                    app_a(),
                    2,
                    110,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );

            let mut events = ScriptedEvents::new([InterruptionSignal {
                scope: scope(1),
                at_ms: 105,
                sequence: 1,
                kind: Interruption::Pause,
            }]);
            let mut sink = Vec::new();
            let mut engine = WorkflowEngine::start(plan, 100).unwrap();
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: Some(&mut events),
            };
            let TickOutcome::NeedsApproval(req) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected initial approval");
            };
            clock.set(105);
            assert!(matches!(
                engine.run_until_wait(&mut host, &mut sink),
                TickOutcome::Paused { .. }
            ));

            // Queue Resume on scope(2) and deliver the stale gen-1 approval simultaneously.
            clock.set(110);
            events.push(InterruptionSignal {
                scope: scope(2),
                at_ms: 110,
                sequence: 2,
                kind: Interruption::Resume,
            });
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: Some(&mut events),
            };
            let err = engine
                .submit_approval(approve_request(req, 1402), &mut host, &mut sink)
                .unwrap_err();
            assert!(
                matches!(err, EngineInputError::Interrupted(sig) if sig.kind == Interruption::Resume)
            );
            assert_eq!(engine.phase(), Phase::PreObserve);

            let next = engine.run_until_wait(&mut host, &mut sink);
            assert!(
                matches!(next, TickOutcome::NeedsApproval(new_req) if new_req.scope == scope(2)),
                "expected fresh approval after resume, got {next:?}"
            );
            assert!(desktop.dispatch_log.is_empty());
        }
    }

    #[test]
    fn same_tick_signals_after_resume_and_recovery_revalidation_fail_closed() {
        let btn = ControlId(nz64(1));

        // 1. Same-tick [Resume, Pause], [Resume, BargeIn], [Resume, Steer], [Resume, Enqueue]
        //    are all preserved in process_ready_signals.
        for kind in [
            Interruption::Pause,
            Interruption::BargeIn(UtteranceId(nz64(701))),
            Interruption::Steer(UtteranceId(nz64(702))),
            Interruption::Enqueue(UtteranceId(nz64(703))),
        ] {
            let clock = ManualClock::new(100);
            let plan = WorkflowPlan {
                intent: intent(),
                bounds: ExecutionBounds::default(),
                steps: vec![WorkflowStep {
                    action: Action::App(app_a(), AppAction::Click(btn)),
                    delivery: Delivery::Foreground,
                    require: Precondition::Available(btn),
                    expect: Expectation::Changed,
                    recovery: RecoveryPolicy::Halt,
                }],
            };
            let mut desktop = ScriptedDesktop::new(&clock);
            desktop.push_observe(
                0,
                Ok(app_snap(
                    app_a(),
                    1,
                    100,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            desktop.push_observe(
                0,
                Ok(app_snap(
                    app_a(),
                    2,
                    110,
                    1,
                    Some(Target::App(app_a())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            let mut events = ScriptedEvents::new([InterruptionSignal {
                scope: scope(1),
                at_ms: 105,
                sequence: 1,
                kind: Interruption::Pause,
            }]);
            let mut sink = Vec::new();
            let mut engine = WorkflowEngine::start(plan, 100).unwrap();
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: Some(&mut events),
            };
            assert!(matches!(
                engine.run_until_wait(&mut host, &mut sink),
                TickOutcome::NeedsApproval(_)
            ));
            clock.set(105);
            assert!(matches!(
                engine.run_until_wait(&mut host, &mut sink),
                TickOutcome::Paused { .. }
            ));

            clock.set(110);
            events.push(InterruptionSignal {
                scope: scope(2),
                at_ms: 110,
                sequence: 2,
                kind: Interruption::Resume,
            });
            events.push(InterruptionSignal {
                scope: scope(2),
                at_ms: 110,
                sequence: 3,
                kind,
            });
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: Some(&mut events),
            };
            let out = engine.run_until_wait(&mut host, &mut sink);
            match kind {
                Interruption::Pause => {
                    assert_eq!(
                        out,
                        TickOutcome::Paused {
                            scope: scope(3),
                            step: Some(nz16(1)),
                            in_flight_uncertain: false,
                        }
                    );
                }
                Interruption::BargeIn(u) => {
                    assert!(matches!(
                        out,
                        TickOutcome::Interrupted(ctx)
                            if ctx.scope == scope(3) && ctx.signal.kind == Interruption::BargeIn(u)
                    ));
                }
                Interruption::Steer(u) => {
                    assert!(matches!(out, TickOutcome::NeedsApproval(_)));
                    assert_eq!(engine.take_steer(), Some(u));
                }
                Interruption::Enqueue(u) => {
                    assert!(matches!(out, TickOutcome::NeedsApproval(_)));
                    assert_eq!(engine.take_enqueued(), Some(u));
                }
                _ => unreachable!(),
            }
            assert!(desktop.dispatch_log.is_empty());
        }

        // 2. Refocus approval is invalidated if target revision increases before dispatch.
        {
            let clock = ManualClock::new(100);
            let plan = WorkflowPlan {
                intent: intent(),
                bounds: ExecutionBounds::default(),
                steps: vec![WorkflowStep {
                    action: Action::App(app_a(), AppAction::Click(btn)),
                    delivery: Delivery::Foreground,
                    require: Precondition::Available(btn),
                    expect: Expectation::Changed,
                    recovery: RecoveryPolicy::RequestRefocus,
                }],
            };
            let mut desktop = ScriptedDesktop::new(&clock);
            desktop.push_observe(
                0,
                Ok(app_snap(
                    app_a(),
                    1,
                    100,
                    1,
                    Some(Target::App(app_b())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            // Pre-refocus observe sees bumped revision 2 after approval.
            desktop.push_observe(
                5,
                Ok(app_snap(
                    app_a(),
                    2,
                    105,
                    2,
                    Some(Target::App(app_b())),
                    None,
                    vec![button(1, 10)],
                )),
            );
            let mut sink = Vec::new();
            let mut engine = WorkflowEngine::start(plan, 100).unwrap();
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: None,
            };
            let TickOutcome::NeedsRecoveryApproval(proposal) =
                engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected refocus proposal");
            };
            engine
                .submit_recovery_approval(
                    ReviewDecision::Approved {
                        scope: proposal.scope(),
                        step: proposal.step(),
                        review: ReviewId(nz64(1501)),
                        proposed_ms: proposal.proposed_ms(),
                        expected_snapshot: proposal.snapshot().unwrap(),
                    },
                    &mut host,
                    &mut sink,
                )
                .unwrap();
            let halted = engine.run_until_wait(&mut host, &mut sink);
            assert_eq!(
                halted,
                TickOutcome::Halted {
                    scope: scope(1),
                    step: Some(nz16(1)),
                    reason: HaltReason::RecoveryFailed {
                        step: nz16(1),
                        result: Some(VerificationResult::Mismatch(Mismatch::UnexpectedChange)),
                        reason: Some(VerificationReason::StateChangedSinceApproval),
                    },
                }
            );
            assert!(desktop.dispatch_log.is_empty());
        }

        // 3. Replayed SnapshotId before dispatch halts without sending input.
        {
            let clock = ManualClock::new(100);
            let plan = WorkflowPlan {
                intent: intent(),
                bounds: ExecutionBounds::default(),
                steps: vec![WorkflowStep {
                    action: Action::App(app_a(), AppAction::Click(btn)),
                    delivery: Delivery::Foreground,
                    require: Precondition::Available(btn),
                    expect: Expectation::Changed,
                    recovery: RecoveryPolicy::Halt,
                }],
            };
            let mut desktop = ScriptedDesktop::new(&clock);
            let snap = app_snap(
                app_a(),
                1,
                100,
                1,
                Some(Target::App(app_a())),
                None,
                vec![button(1, 10)],
            );
            desktop.push_observe(0, Ok(snap.clone()));
            desktop.push_observe(5, Ok(snap));
            let mut sink = Vec::new();
            let mut engine = WorkflowEngine::start(plan, 100).unwrap();
            let mut host = EngineHost {
                browser: None,
                desktop: Some(&mut desktop),
                clock: &clock,
                events: None,
            };
            let TickOutcome::NeedsApproval(req) = engine.run_until_wait(&mut host, &mut sink)
            else {
                panic!("expected approval");
            };
            engine
                .submit_approval(approve_request(req, 1502), &mut host, &mut sink)
                .unwrap();
            let halted = engine.run_until_wait(&mut host, &mut sink);
            assert_eq!(
                halted,
                TickOutcome::Halted {
                    scope: scope(1),
                    step: Some(nz16(1)),
                    reason: HaltReason::PreconditionFailed {
                        step: nz16(1),
                        result: VerificationResult::Mismatch(Mismatch::StaleSnapshot),
                        reason: Some(VerificationReason::ReplayedSnapshot),
                    },
                }
            );
            assert!(desktop.dispatch_log.is_empty());
        }
    }
}
