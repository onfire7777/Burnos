//! Deterministic state observation, snapshot diffing, pre-action guard checks,
//! and bounded post-action verification over the core orchestration contracts.
//!
//! All checks operate strictly on content-free orchestration records and the
//! object-safe adapter traits ([`BrowserAdapter`], [`DesktopAppAdapter`],
//! [`Clock`], [`EventSource`]). No platform APIs, live windows, or user text
//! enter this module.
//!
//! Verification charges [`Charge::Verify`] once per step and [`Charge::Poll`]
//! before each post-action read, checking [`Budget::deadline`] before dispatch
//! and on return. A [`DispatchReceipt`] alone never establishes success, and
//! any failure after an accepted or uncertain dispatch terminates as
//! [`StepStatus::OutcomeUnknown`] without automatic retries.

use super::{
    Action, AdapterError, AppAction, AuditEvent, AuditKind, BoundViolation, BrowserAction,
    BrowserAdapter, Budget, Charge, Clock, ControlId, ControlState, Delivery, DesktopAppAdapter,
    DispatchReceipt, DispatchStatus, EventSource, Expectation, InterruptionSignal, LabelId,
    LoadState, MAX_CONTROLS, Mismatch, Observation, ObserveRequest, OperationId, PageId,
    Precondition, RecoveryPolicy, Role, Scope, SlotId, Snapshot, SnapshotId, StepStatus, Surface,
    Target, VerificationResult, Window, WorkflowStep,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU16;

const MAX_SIGNAL_DRAIN: u16 = 16;

/// Object-safe surface adapter handle paired with a single target domain.
pub enum SurfacePort<'a> {
    Browser(&'a mut dyn BrowserAdapter),
    App(&'a mut dyn DesktopAppAdapter),
}

/// Borrowed runtime ports for bounded observation and verification loops.
pub struct VerificationHost<'a> {
    pub port: SurfacePort<'a>,
    pub clock: &'a dyn Clock,
    pub events: Option<&'a mut dyn EventSource>,
}

impl SurfacePort<'_> {
    /// Execute a single bounded observation against `target`.
    ///
    /// Returns [`AdapterError::OutOfScope`] if the port kind does not match
    /// `target`.
    pub fn observe_target(
        &mut self,
        operation: OperationId,
        target: Target,
        deadline_ms: u64,
    ) -> Result<Observation, AdapterError> {
        match (self, target) {
            (Self::Browser(adapter), Target::Browser(context)) => {
                adapter.observe(&ObserveRequest {
                    operation,
                    target: context,
                    deadline_ms,
                })
            }
            (Self::App(adapter), Target::App(context)) => adapter.observe(&ObserveRequest {
                operation,
                target: context,
                deadline_ms,
            }),
            _ => Err(AdapterError::OutOfScope),
        }
    }
}

/// Sink for structured content-free verification trace events.
pub trait AuditSink {
    fn record(&mut self, event: AuditEvent);
}

impl AuditSink for Vec<AuditEvent> {
    fn record(&mut self, event: AuditEvent) {
        self.push(event);
    }
}

/// Attribute-level delta for a control present in both snapshots.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlDelta {
    pub control: ControlId,
    pub before_index: u16,
    pub after_index: u16,
    pub label_changed: bool,
    pub role_changed: bool,
    pub enabled_changed: bool,
    pub focused_changed: bool,
    pub checked_changed: bool,
    pub value_matches_changed: bool,
}

impl ControlDelta {
    pub fn order_changed(&self) -> bool {
        self.before_index != self.after_index
    }

    pub fn state_changed(&self) -> bool {
        self.label_changed
            || self.role_changed
            || self.enabled_changed
            || self.focused_changed
            || self.checked_changed
            || self.value_matches_changed
    }
}

/// Deterministic, content-free comparison between two [`Snapshot`]s.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotDiff {
    pub before: SnapshotId,
    pub after: SnapshotId,
    pub elapsed_ms: Option<u64>,
    pub surface_changed: bool,
    pub target_changed: bool,
    pub page_changed: Option<(PageId, PageId)>,
    pub load_changed: Option<(LoadState, LoadState)>,
    pub active_changed: Option<(Option<Target>, Option<Target>)>,
    pub revision_changed: Option<(u64, u64)>,
    pub slot_ready_changed: Option<(Option<SlotId>, Option<SlotId>)>,
    pub added_controls: Vec<ControlId>,
    pub removed_controls: Vec<ControlId>,
    pub changed_controls: Vec<ControlDelta>,
    pub order_changed: bool,
}

impl SnapshotDiff {
    /// Returns `true` if any observable surface, focus, revision, slot, or
    /// control property changed between `before` and `after`.
    pub fn has_observable_change(&self) -> bool {
        self.surface_changed
            || self.active_changed.is_some()
            || self.revision_changed.is_some()
            || self.slot_ready_changed.is_some()
            || !self.added_controls.is_empty()
            || !self.removed_controls.is_empty()
            || !self.changed_controls.is_empty()
            || self.order_changed
    }

    /// Returns `true` if controls were added, removed, reordered, or changed
    /// label/role identity.
    pub fn control_structure_changed(&self) -> bool {
        !self.added_controls.is_empty()
            || !self.removed_controls.is_empty()
            || self.order_changed
            || self
                .changed_controls
                .iter()
                .any(|delta| delta.label_changed || delta.role_changed)
    }
}

/// Compute a deterministic diff between `before` and `after`.
pub fn diff_snapshots(before: &Snapshot, after: &Snapshot) -> SnapshotDiff {
    let elapsed_ms = after.captured_ms.checked_sub(before.captured_ms);
    let surface_changed = before.surface != after.surface;
    let target_changed = before.surface.target() != after.surface.target();
    let (page_changed, load_changed) = match (before.surface, after.surface) {
        (
            Surface::Browser {
                page: before_page,
                load: before_load,
                ..
            },
            Surface::Browser {
                page: after_page,
                load: after_load,
                ..
            },
        ) => (
            (before_page != after_page).then_some((before_page, after_page)),
            (before_load != after_load).then_some((before_load, after_load)),
        ),
        _ => (None, None),
    };
    let active_changed = (before.active != after.active).then_some((before.active, after.active));
    let revision_changed =
        (before.revision != after.revision).then_some((before.revision, after.revision));
    let slot_ready_changed =
        (before.slot_ready != after.slot_ready).then_some((before.slot_ready, after.slot_ready));

    let mut before_by_id: BTreeMap<ControlId, (u16, ControlState)> = BTreeMap::new();
    for (index, control) in before.controls.iter().enumerate() {
        before_by_id
            .entry(control.control)
            .or_insert((index.min(usize::from(u16::MAX)) as u16, *control));
    }

    let mut after_ids = BTreeSet::new();
    let mut added_controls = Vec::new();
    let mut changed_controls = Vec::new();
    let mut surviving_after = Vec::new();

    for (index, after_control) in after.controls.iter().enumerate() {
        if !after_ids.insert(after_control.control) {
            continue;
        }
        if let Some(&(before_index, before_control)) = before_by_id.get(&after_control.control) {
            surviving_after.push(after_control.control);
            let delta = ControlDelta {
                control: after_control.control,
                before_index,
                after_index: index.min(usize::from(u16::MAX)) as u16,
                label_changed: before_control.label != after_control.label,
                role_changed: before_control.role != after_control.role,
                enabled_changed: before_control.enabled != after_control.enabled,
                focused_changed: before_control.focused != after_control.focused,
                checked_changed: before_control.checked != after_control.checked,
                value_matches_changed: before_control.value_matches != after_control.value_matches,
            };
            if delta.state_changed() {
                changed_controls.push(delta);
            }
        } else {
            added_controls.push(after_control.control);
        }
    }

    let mut seen_before = BTreeSet::new();
    let mut removed_controls = Vec::new();
    let mut surviving_before = Vec::new();
    for control in &before.controls {
        if !seen_before.insert(control.control) {
            continue;
        }
        if after_ids.contains(&control.control) {
            surviving_before.push(control.control);
        } else {
            removed_controls.push(control.control);
        }
    }

    let order_changed = surviving_before != surviving_after;

    SnapshotDiff {
        before: before.id,
        after: after.id,
        elapsed_ms,
        surface_changed,
        target_changed,
        page_changed,
        load_changed,
        active_changed,
        revision_changed,
        slot_ready_changed,
        added_controls,
        removed_controls,
        changed_controls,
        order_changed,
    }
}

/// Unintended observable side effects detected during post-action verification.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum SideEffect {
    UnexpectedForegroundTakeover,
    UnexpectedNavigation {
        expected: Option<PageId>,
        actual: PageId,
    },
    UnexpectedSlotChange {
        expected: Option<SlotId>,
        actual: Option<SlotId>,
    },
    UnexpectedControlMutation(ControlId),
    ControlIdentityChanged(ControlId),
}

/// Structured classification explaining a guard or verification decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum VerificationReason {
    WrongScope,
    WrongStep,
    OutOfOrderOperation,
    ExpiredSnapshot,
    ClockSkewSnapshot,
    ReplayedSnapshot,
    RevisionRegression,
    TooManyControls,
    DuplicateControlId(ControlId),
    MultipleFocusedControls,
    ControlIdentityAmbiguous(ControlId),
    TargetMismatch,
    NotForeground,
    WrongPage { expected: PageId, actual: PageId },
    PageLoadFailed,
    PageNotReady(LoadState),
    ControlUnavailable(ControlId),
    ControlRoleMismatch { control: ControlId, role: Role },
    ControlNotFocused(ControlId),
    ControlOrderChanged,
    StateChangedSinceApproval,
    ToggleAlreadyInTargetState(ControlId),
    ReviewWindowExpired,
    DispatchRejected(AdapterError),
    DispatchUncertain(AdapterError),
    SideEffect(SideEffect),
    ExpectationUnmet,
    SlotHandoffMissing(SlotId),
}

/// Result of a pre-action guard or cross-step handoff check.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuardReport {
    pub snapshot: SnapshotId,
    pub checked_at_ms: u64,
    pub result: VerificationResult,
    pub reason: Option<VerificationReason>,
    pub diff_from_approved: Option<SnapshotDiff>,
}

/// Result of evaluating a single post-action observation against `before`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransitionEvaluation {
    pub before: SnapshotId,
    pub after: SnapshotId,
    pub result: VerificationResult,
    pub reason: Option<VerificationReason>,
    pub side_effects: Vec<SideEffect>,
    pub dispatch_uncertain: bool,
    pub diff: SnapshotDiff,
}

/// Failure from bounded state observation capture.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ObservationError {
    Adapter(AdapterError),
    BoundExhausted(BoundViolation),
    Interrupted(InterruptionSignal),
    InvalidObservation {
        snapshot: SnapshotId,
        result: VerificationResult,
        reason: VerificationReason,
    },
}

/// Final structured report for a bounded post-action verification loop.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerificationOutcome {
    pub result: VerificationResult,
    pub step_status: StepStatus,
    pub polls: u16,
    pub before: SnapshotId,
    pub after: Option<SnapshotId>,
    pub reason: Option<VerificationReason>,
    pub side_effects: Vec<SideEffect>,
    pub diff: Option<SnapshotDiff>,
    pub dispatch_uncertain: bool,
    pub adapter_error: Option<AdapterError>,
    pub bound_violation: Option<BoundViolation>,
    pub interrupted: Option<InterruptionSignal>,
    pub suggested_recovery: Option<RecoveryPolicy>,
}

/// Resolve a label to a unique enabled control in `snapshot`.
///
/// Fails closed on duplicate control IDs, repeated labels, or missing/disabled
/// controls.
pub fn resolve_unique_label(
    snapshot: &Snapshot,
    label: LabelId,
) -> Result<ControlState, VerificationResult> {
    if snapshot.controls.len() > MAX_CONTROLS {
        return Err(VerificationResult::Mismatch(Mismatch::UnexpectedChange));
    }
    if find_duplicate_control_id(&snapshot.controls).is_some() {
        return Err(VerificationResult::Ambiguous);
    }
    let mut matched: Option<ControlState> = None;
    for &control in &snapshot.controls {
        if control.label == label {
            if matched.is_some() {
                return Err(VerificationResult::Ambiguous);
            }
            matched = Some(control);
        }
    }
    match matched {
        Some(control) if control.enabled => Ok(control),
        _ => Err(VerificationResult::Mismatch(Mismatch::UnavailableControl)),
    }
}

/// Check pre-action guards for `step` against `observation` at `now_ms`.
pub fn check_precondition(
    step: &WorkflowStep,
    expected_scope: Scope,
    observation: &Observation,
    now_ms: u64,
) -> GuardReport {
    check_precondition_inner(step, expected_scope, None, observation, now_ms, true)
}

/// Revalidate a freshly captured pre-dispatch observation against the
/// previously approved snapshot and review timing window.
///
/// Enforces focus, target identity, freshness, review expiry, and complete
/// control order/identity stability before input is dispatched.
pub fn revalidate_before_dispatch(
    step: &WorkflowStep,
    expected_scope: Scope,
    approved: &Snapshot,
    current: &Observation,
    now_ms: u64,
    review_window_valid: bool,
) -> GuardReport {
    check_precondition_inner(
        step,
        expected_scope,
        Some(approved),
        current,
        now_ms,
        review_window_valid,
    )
}

/// Verify cross-step continuity from a verified `prev_step` observation to a
/// fresh `next_step` pre-action observation.
///
/// Checks matching scope, strictly advancing step and operation sequence,
/// monotonic timestamps, same-target revision non-regression, required
/// [`SlotId`] handoff availability, and `next_step`'s own pre-action guards.
pub fn check_cross_step_handoff(
    prev_step: &WorkflowStep,
    prev_verified: &Observation,
    next_step: &WorkflowStep,
    next_pre: &Observation,
    now_ms: u64,
) -> GuardReport {
    let snap_id = next_pre.snapshot.id;
    if next_pre.operation.scope != prev_verified.operation.scope {
        return guard_fail(
            snap_id,
            now_ms,
            VerificationResult::Mismatch(Mismatch::WrongOperation),
            VerificationReason::WrongScope,
            None,
        );
    }
    if next_pre.operation.step <= prev_verified.operation.step {
        return guard_fail(
            snap_id,
            now_ms,
            VerificationResult::Mismatch(Mismatch::WrongOperation),
            VerificationReason::WrongStep,
            None,
        );
    }
    if next_pre.operation.sequence <= prev_verified.operation.sequence {
        return guard_fail(
            snap_id,
            now_ms,
            VerificationResult::Mismatch(Mismatch::WrongOperation),
            VerificationReason::OutOfOrderOperation,
            None,
        );
    }
    if next_pre.snapshot.captured_ms < prev_verified.snapshot.captured_ms {
        return guard_fail(
            snap_id,
            now_ms,
            VerificationResult::Mismatch(Mismatch::StaleSnapshot),
            VerificationReason::ClockSkewSnapshot,
            None,
        );
    }
    if prev_step.action.target() == next_step.action.target()
        && next_pre.snapshot.revision < prev_verified.snapshot.revision
    {
        return guard_fail(
            snap_id,
            now_ms,
            VerificationResult::Mismatch(Mismatch::StaleSnapshot),
            VerificationReason::RevisionRegression,
            None,
        );
    }
    if let Some(required_slot) = consumed_slot(next_step.action)
        && (produced_slot(prev_step.action) == Some(required_slot)
            || prev_step.expect == Expectation::SlotReady(required_slot))
        && prev_verified.snapshot.slot_ready != Some(required_slot)
    {
        return guard_fail(
            snap_id,
            now_ms,
            VerificationResult::Mismatch(Mismatch::PredicateNotMet),
            VerificationReason::SlotHandoffMissing(required_slot),
            None,
        );
    }
    check_precondition(next_step, prev_verified.operation.scope, next_pre, now_ms)
}

/// Evaluate a single post-action observation `after` against `before` and
/// `receipt` at `now_ms`.
pub fn evaluate_post_action(
    step: &WorkflowStep,
    receipt: &DispatchReceipt,
    before: &Observation,
    after: &Observation,
    expected_after_operation: Option<OperationId>,
    now_ms: u64,
) -> TransitionEvaluation {
    let diff = diff_snapshots(&before.snapshot, &after.snapshot);
    let dispatch_uncertain = matches!(receipt.status, DispatchStatus::OutcomeUnknown(_));

    if let Some((result, reason)) = validate_post_action_envelope(
        step,
        receipt,
        before,
        after,
        expected_after_operation,
        now_ms,
    ) {
        return TransitionEvaluation {
            before: before.snapshot.id,
            after: after.snapshot.id,
            result,
            reason: Some(reason),
            side_effects: Vec::new(),
            dispatch_uncertain,
            diff,
        };
    }

    if let DispatchStatus::Rejected(err) = receipt.status {
        return TransitionEvaluation {
            before: before.snapshot.id,
            after: after.snapshot.id,
            result: VerificationResult::Mismatch(Mismatch::PredicateNotMet),
            reason: Some(VerificationReason::DispatchRejected(err)),
            side_effects: Vec::new(),
            dispatch_uncertain: false,
            diff,
        };
    }

    let side_effects = detect_side_effects(step, &before.snapshot, &after.snapshot, &diff);
    if let Some(&first) = side_effects.first() {
        return TransitionEvaluation {
            before: before.snapshot.id,
            after: after.snapshot.id,
            result: VerificationResult::Mismatch(Mismatch::UnexpectedChange),
            reason: Some(VerificationReason::SideEffect(first)),
            side_effects,
            dispatch_uncertain,
            diff,
        };
    }

    let (result, reason) =
        evaluate_expectation(step, receipt, &before.snapshot, &after.snapshot, &diff);

    TransitionEvaluation {
        before: before.snapshot.id,
        after: after.snapshot.id,
        result,
        reason,
        side_effects,
        dispatch_uncertain,
        diff,
    }
}

/// Capture a fresh, validated [`Observation`] for `target` within `budget`.
///
/// Charges [`Charge::Transition`] for the initial read and [`Charge::Retry`]
/// only when [`RecoveryPolicy::allows_retry`] permits retrying a transient
/// observation failure. Every attempt uses a fresh [`OperationId`] and checks
/// [`Budget::deadline`] before and after the adapter call.
pub fn capture_observation(
    scope: Scope,
    step: NonZeroU16,
    target: Target,
    recovery: RecoveryPolicy,
    host: &mut VerificationHost<'_>,
    budget: &mut Budget,
    sink: &mut impl AuditSink,
) -> Result<Observation, ObservationError> {
    let mut next_charge = Charge::Transition;
    let mut last_operation = OperationId {
        scope,
        step,
        sequence: NonZeroU16::new(budget.usage().transitions.max(1)).expect("non-zero sequence"),
    };

    loop {
        let now = host.clock.now_ms();
        if let Some(signal) = poll_invalidating_signal(scope, now, &mut host.events) {
            sink.record(AuditEvent {
                operation: last_operation,
                at_ms: now,
                kind: AuditKind::Fault(AdapterError::Cancelled),
            });
            return Err(ObservationError::Interrupted(signal));
        }

        if let Err(violation) = budget.charge(next_charge, now) {
            sink.record(AuditEvent {
                operation: last_operation,
                at_ms: now,
                kind: AuditKind::Exhausted(violation),
            });
            return Err(ObservationError::BoundExhausted(violation));
        }

        let operation = OperationId {
            scope,
            step,
            sequence: NonZeroU16::new(budget.usage().transitions)
                .expect("charged transition is non-zero"),
        };
        last_operation = operation;

        let deadline_ms = match budget.deadline(now) {
            Ok(deadline) => deadline,
            Err(violation) => {
                sink.record(AuditEvent {
                    operation,
                    at_ms: now,
                    kind: AuditKind::Exhausted(violation),
                });
                return Err(ObservationError::BoundExhausted(violation));
            }
        };

        let read = host.port.observe_target(operation, target, deadline_ms);
        let now_after = host.clock.now_ms();

        if let Err(violation) = budget.deadline(now_after) {
            sink.record(AuditEvent {
                operation,
                at_ms: now_after,
                kind: AuditKind::Exhausted(violation),
            });
            return Err(ObservationError::BoundExhausted(violation));
        }

        if let Some(signal) = poll_invalidating_signal(scope, now_after, &mut host.events) {
            sink.record(AuditEvent {
                operation,
                at_ms: now_after,
                kind: AuditKind::Fault(AdapterError::Cancelled),
            });
            return Err(ObservationError::Interrupted(signal));
        }

        match read {
            Ok(observation) => {
                if let Some((result, reason)) =
                    validate_captured_observation(operation, target, &observation, now_after)
                {
                    sink.record(AuditEvent {
                        operation,
                        at_ms: now_after,
                        kind: AuditKind::Observed(observation.snapshot.id),
                    });
                    return Err(ObservationError::InvalidObservation {
                        snapshot: observation.snapshot.id,
                        result,
                        reason,
                    });
                }
                sink.record(AuditEvent {
                    operation,
                    at_ms: now_after,
                    kind: AuditKind::Observed(observation.snapshot.id),
                });
                return Ok(observation);
            }
            Err(fault) => {
                sink.record(AuditEvent {
                    operation,
                    at_ms: now_after,
                    kind: AuditKind::Fault(fault),
                });
                if recovery.allows_retry(Action::Observe(target), fault) {
                    sink.record(AuditEvent {
                        operation,
                        at_ms: now_after,
                        kind: AuditKind::Recovery(recovery),
                    });
                    next_charge = Charge::Retry;
                    continue;
                }
                return Err(ObservationError::Adapter(fault));
            }
        }
    }
}

/// Run a bounded post-action verification loop for `step` after `receipt`.
///
/// Charges [`Charge::Verify`] once for `window` and [`Charge::Poll`] before
/// each read, stopping immediately on verified convergence, terminal mismatch,
/// ambiguity, interruption, adapter failure, or bound exhaustion.
pub fn verify_after_dispatch(
    step: &WorkflowStep,
    window: Window,
    before: &Observation,
    receipt: &DispatchReceipt,
    host: &mut VerificationHost<'_>,
    budget: &mut Budget,
    sink: &mut impl AuditSink,
) -> VerificationOutcome {
    let scope = before.operation.scope;
    let step_num = before.operation.step;
    let target = step.action.target();
    let dispatch_uncertain = matches!(receipt.status, DispatchStatus::OutcomeUnknown(_));

    let now_start = host.clock.now_ms();
    if let Some(reason) = validate_receipt_envelope(before, receipt) {
        sink.record(AuditEvent {
            operation: receipt.operation,
            at_ms: now_start,
            kind: AuditKind::Status(StepStatus::Failed),
        });
        return VerificationOutcome {
            result: VerificationResult::Mismatch(Mismatch::WrongOperation),
            step_status: StepStatus::Failed,
            polls: 0,
            before: before.snapshot.id,
            after: None,
            reason: Some(reason),
            side_effects: Vec::new(),
            diff: None,
            dispatch_uncertain,
            adapter_error: None,
            bound_violation: None,
            interrupted: None,
            suggested_recovery: Some(RecoveryPolicy::Halt),
        };
    }

    if let DispatchStatus::Rejected(fault) = receipt.status {
        sink.record(AuditEvent {
            operation: receipt.operation,
            at_ms: now_start,
            kind: AuditKind::Fault(fault),
        });
        sink.record(AuditEvent {
            operation: receipt.operation,
            at_ms: now_start,
            kind: AuditKind::Status(StepStatus::Failed),
        });
        return VerificationOutcome {
            result: VerificationResult::Mismatch(Mismatch::PredicateNotMet),
            step_status: StepStatus::Failed,
            polls: 0,
            before: before.snapshot.id,
            after: None,
            reason: Some(VerificationReason::DispatchRejected(fault)),
            side_effects: Vec::new(),
            diff: None,
            dispatch_uncertain: false,
            adapter_error: Some(fault),
            bound_violation: None,
            interrupted: None,
            suggested_recovery: suggest_recovery_for_rejected(step, fault),
        };
    }

    if let Some(signal) = poll_invalidating_signal(scope, now_start, &mut host.events) {
        sink.record(AuditEvent {
            operation: receipt.operation,
            at_ms: now_start,
            kind: AuditKind::Fault(AdapterError::Cancelled),
        });
        sink.record(AuditEvent {
            operation: receipt.operation,
            at_ms: now_start,
            kind: AuditKind::Status(StepStatus::OutcomeUnknown),
        });
        return VerificationOutcome {
            result: VerificationResult::OutcomeUnknown,
            step_status: StepStatus::OutcomeUnknown,
            polls: 0,
            before: before.snapshot.id,
            after: None,
            reason: None,
            side_effects: Vec::new(),
            diff: None,
            dispatch_uncertain,
            adapter_error: Some(AdapterError::Cancelled),
            bound_violation: None,
            interrupted: Some(signal),
            suggested_recovery: Some(RecoveryPolicy::Halt),
        };
    }

    if let Err(violation) = budget.charge(Charge::Verify(window), now_start) {
        sink.record(AuditEvent {
            operation: receipt.operation,
            at_ms: now_start,
            kind: AuditKind::Exhausted(violation),
        });
        sink.record(AuditEvent {
            operation: receipt.operation,
            at_ms: now_start,
            kind: AuditKind::Status(StepStatus::OutcomeUnknown),
        });
        return VerificationOutcome {
            result: VerificationResult::OutcomeUnknown,
            step_status: StepStatus::OutcomeUnknown,
            polls: 0,
            before: before.snapshot.id,
            after: None,
            reason: None,
            side_effects: Vec::new(),
            diff: None,
            dispatch_uncertain,
            adapter_error: None,
            bound_violation: Some(violation),
            interrupted: None,
            suggested_recovery: Some(RecoveryPolicy::Halt),
        };
    }

    let mut polls: u16 = 0;
    let mut last_poll_snapshot: Option<Snapshot> = None;
    let mut last_eval: Option<TransitionEvaluation> = None;
    let mut last_op = receipt.operation;

    loop {
        let now = host.clock.now_ms();
        if let Some(signal) = poll_invalidating_signal(scope, now, &mut host.events) {
            sink.record(AuditEvent {
                operation: last_op,
                at_ms: now,
                kind: AuditKind::Fault(AdapterError::Cancelled),
            });
            sink.record(AuditEvent {
                operation: last_op,
                at_ms: now,
                kind: AuditKind::Status(StepStatus::OutcomeUnknown),
            });
            return VerificationOutcome {
                result: VerificationResult::OutcomeUnknown,
                step_status: StepStatus::OutcomeUnknown,
                polls,
                before: before.snapshot.id,
                after: last_poll_snapshot.as_ref().map(|s| s.id),
                reason: last_eval.as_ref().and_then(|e| e.reason),
                side_effects: last_eval
                    .as_ref()
                    .map(|e| e.side_effects.clone())
                    .unwrap_or_default(),
                diff: last_eval.map(|e| e.diff),
                dispatch_uncertain,
                adapter_error: Some(AdapterError::Cancelled),
                bound_violation: None,
                interrupted: Some(signal),
                suggested_recovery: Some(RecoveryPolicy::Halt),
            };
        }

        if let Err(violation) = budget.charge(Charge::Poll, now) {
            sink.record(AuditEvent {
                operation: last_op,
                at_ms: now,
                kind: AuditKind::Exhausted(violation),
            });
            sink.record(AuditEvent {
                operation: last_op,
                at_ms: now,
                kind: AuditKind::Status(StepStatus::OutcomeUnknown),
            });
            return VerificationOutcome {
                result: VerificationResult::OutcomeUnknown,
                step_status: StepStatus::OutcomeUnknown,
                polls,
                before: before.snapshot.id,
                after: last_poll_snapshot.as_ref().map(|s| s.id),
                reason: last_eval.as_ref().and_then(|e| e.reason),
                side_effects: last_eval
                    .as_ref()
                    .map(|e| e.side_effects.clone())
                    .unwrap_or_default(),
                diff: last_eval.map(|e| e.diff),
                dispatch_uncertain,
                adapter_error: None,
                bound_violation: Some(violation),
                interrupted: None,
                suggested_recovery: Some(RecoveryPolicy::Halt),
            };
        }

        polls = polls.saturating_add(1);
        let poll_op = OperationId {
            scope,
            step: step_num,
            sequence: NonZeroU16::new(budget.usage().transitions)
                .expect("charged poll transition is non-zero"),
        };
        last_op = poll_op;

        let deadline_ms = match budget.deadline(now) {
            Ok(deadline) => deadline,
            Err(violation) => {
                sink.record(AuditEvent {
                    operation: poll_op,
                    at_ms: now,
                    kind: AuditKind::Exhausted(violation),
                });
                sink.record(AuditEvent {
                    operation: poll_op,
                    at_ms: now,
                    kind: AuditKind::Status(StepStatus::OutcomeUnknown),
                });
                return VerificationOutcome {
                    result: VerificationResult::OutcomeUnknown,
                    step_status: StepStatus::OutcomeUnknown,
                    polls,
                    before: before.snapshot.id,
                    after: last_poll_snapshot.as_ref().map(|s| s.id),
                    reason: last_eval.as_ref().and_then(|e| e.reason),
                    side_effects: last_eval
                        .as_ref()
                        .map(|e| e.side_effects.clone())
                        .unwrap_or_default(),
                    diff: last_eval.map(|e| e.diff),
                    dispatch_uncertain,
                    adapter_error: None,
                    bound_violation: Some(violation),
                    interrupted: None,
                    suggested_recovery: Some(RecoveryPolicy::Halt),
                };
            }
        };

        let read = host.port.observe_target(poll_op, target, deadline_ms);
        let now_after = host.clock.now_ms();

        if let Err(violation) = budget.deadline(now_after) {
            sink.record(AuditEvent {
                operation: poll_op,
                at_ms: now_after,
                kind: AuditKind::Exhausted(violation),
            });
            sink.record(AuditEvent {
                operation: poll_op,
                at_ms: now_after,
                kind: AuditKind::Status(StepStatus::OutcomeUnknown),
            });
            return VerificationOutcome {
                result: VerificationResult::OutcomeUnknown,
                step_status: StepStatus::OutcomeUnknown,
                polls,
                before: before.snapshot.id,
                after: last_poll_snapshot.as_ref().map(|s| s.id),
                reason: last_eval.as_ref().and_then(|e| e.reason),
                side_effects: last_eval
                    .as_ref()
                    .map(|e| e.side_effects.clone())
                    .unwrap_or_default(),
                diff: last_eval.map(|e| e.diff),
                dispatch_uncertain,
                adapter_error: None,
                bound_violation: Some(violation),
                interrupted: None,
                suggested_recovery: Some(RecoveryPolicy::Halt),
            };
        }

        if let Some(signal) = poll_invalidating_signal(scope, now_after, &mut host.events) {
            sink.record(AuditEvent {
                operation: poll_op,
                at_ms: now_after,
                kind: AuditKind::Fault(AdapterError::Cancelled),
            });
            sink.record(AuditEvent {
                operation: poll_op,
                at_ms: now_after,
                kind: AuditKind::Status(StepStatus::OutcomeUnknown),
            });
            return VerificationOutcome {
                result: VerificationResult::OutcomeUnknown,
                step_status: StepStatus::OutcomeUnknown,
                polls,
                before: before.snapshot.id,
                after: last_poll_snapshot.as_ref().map(|s| s.id),
                reason: last_eval.as_ref().and_then(|e| e.reason),
                side_effects: last_eval
                    .as_ref()
                    .map(|e| e.side_effects.clone())
                    .unwrap_or_default(),
                diff: last_eval.map(|e| e.diff),
                dispatch_uncertain,
                adapter_error: Some(AdapterError::Cancelled),
                bound_violation: None,
                interrupted: Some(signal),
                suggested_recovery: Some(RecoveryPolicy::Halt),
            };
        }

        match read {
            Err(AdapterError::Transient) => {
                sink.record(AuditEvent {
                    operation: poll_op,
                    at_ms: now_after,
                    kind: AuditKind::Fault(AdapterError::Transient),
                });
                continue;
            }
            Err(fault) => {
                sink.record(AuditEvent {
                    operation: poll_op,
                    at_ms: now_after,
                    kind: AuditKind::Fault(fault),
                });
                sink.record(AuditEvent {
                    operation: poll_op,
                    at_ms: now_after,
                    kind: AuditKind::Status(StepStatus::OutcomeUnknown),
                });
                let result = if fault == AdapterError::FocusChanged {
                    VerificationResult::Mismatch(Mismatch::ContextDrift)
                } else {
                    VerificationResult::OutcomeUnknown
                };
                return VerificationOutcome {
                    result,
                    step_status: StepStatus::OutcomeUnknown,
                    polls,
                    before: before.snapshot.id,
                    after: last_poll_snapshot.as_ref().map(|s| s.id),
                    reason: None,
                    side_effects: Vec::new(),
                    diff: last_eval.map(|e| e.diff),
                    dispatch_uncertain,
                    adapter_error: Some(fault),
                    bound_violation: None,
                    interrupted: None,
                    suggested_recovery: suggest_recovery_post_dispatch(step, result),
                };
            }
            Ok(after) => {
                sink.record(AuditEvent {
                    operation: poll_op,
                    at_ms: now_after,
                    kind: AuditKind::Observed(after.snapshot.id),
                });

                // Ensure consecutive polls are strictly non-replayed and monotonic.
                if let Some(prev) = last_poll_snapshot.as_ref()
                    && let Some(reason) = validate_consecutive_poll(prev, &after.snapshot)
                {
                    let result = VerificationResult::Mismatch(Mismatch::StaleSnapshot);
                    let diff = diff_snapshots(&before.snapshot, &after.snapshot);
                    sink.record(AuditEvent {
                        operation: poll_op,
                        at_ms: now_after,
                        kind: AuditKind::Verification {
                            before: before.snapshot.id,
                            after: after.snapshot.id,
                            result,
                        },
                    });
                    sink.record(AuditEvent {
                        operation: poll_op,
                        at_ms: now_after,
                        kind: AuditKind::Status(StepStatus::OutcomeUnknown),
                    });
                    return VerificationOutcome {
                        result,
                        step_status: StepStatus::OutcomeUnknown,
                        polls,
                        before: before.snapshot.id,
                        after: Some(after.snapshot.id),
                        reason: Some(reason),
                        side_effects: Vec::new(),
                        diff: Some(diff),
                        dispatch_uncertain,
                        adapter_error: None,
                        bound_violation: None,
                        interrupted: None,
                        suggested_recovery: suggest_recovery_post_dispatch(step, result),
                    };
                }

                let eval =
                    evaluate_post_action(step, receipt, before, &after, Some(poll_op), now_after);
                sink.record(AuditEvent {
                    operation: poll_op,
                    at_ms: now_after,
                    kind: AuditKind::Verification {
                        before: before.snapshot.id,
                        after: after.snapshot.id,
                        result: eval.result,
                    },
                });

                match eval.result {
                    VerificationResult::Verified => {
                        sink.record(AuditEvent {
                            operation: poll_op,
                            at_ms: now_after,
                            kind: AuditKind::Status(StepStatus::Verified),
                        });
                        return VerificationOutcome {
                            result: VerificationResult::Verified,
                            step_status: StepStatus::Verified,
                            polls,
                            before: before.snapshot.id,
                            after: Some(after.snapshot.id),
                            reason: eval.reason,
                            side_effects: eval.side_effects,
                            diff: Some(eval.diff),
                            dispatch_uncertain,
                            adapter_error: None,
                            bound_violation: None,
                            interrupted: None,
                            suggested_recovery: None,
                        };
                    }
                    VerificationResult::Pending => {
                        last_poll_snapshot = Some(after.snapshot);
                        last_eval = Some(eval);
                    }
                    terminal => {
                        sink.record(AuditEvent {
                            operation: poll_op,
                            at_ms: now_after,
                            kind: AuditKind::Status(StepStatus::OutcomeUnknown),
                        });
                        return VerificationOutcome {
                            result: terminal,
                            step_status: StepStatus::OutcomeUnknown,
                            polls,
                            before: before.snapshot.id,
                            after: Some(after.snapshot.id),
                            reason: eval.reason,
                            side_effects: eval.side_effects,
                            diff: Some(eval.diff),
                            dispatch_uncertain,
                            adapter_error: None,
                            bound_violation: None,
                            interrupted: None,
                            suggested_recovery: suggest_recovery_post_dispatch(step, terminal),
                        };
                    }
                }
            }
        }
    }
}

fn guard_fail(
    snapshot: SnapshotId,
    checked_at_ms: u64,
    result: VerificationResult,
    reason: VerificationReason,
    diff_from_approved: Option<SnapshotDiff>,
) -> GuardReport {
    GuardReport {
        snapshot,
        checked_at_ms,
        result,
        reason: Some(reason),
        diff_from_approved,
    }
}

fn check_precondition_inner(
    step: &WorkflowStep,
    expected_scope: Scope,
    approved: Option<&Snapshot>,
    observation: &Observation,
    now_ms: u64,
    review_window_valid: bool,
) -> GuardReport {
    let snap = &observation.snapshot;
    let diff = approved.map(|prev| diff_snapshots(prev, snap));

    if !review_window_valid {
        return guard_fail(
            snap.id,
            now_ms,
            VerificationResult::Mismatch(Mismatch::StaleSnapshot),
            VerificationReason::ReviewWindowExpired,
            diff,
        );
    }

    if observation.operation.scope != expected_scope {
        return guard_fail(
            snap.id,
            now_ms,
            VerificationResult::Mismatch(Mismatch::WrongOperation),
            VerificationReason::WrongScope,
            diff,
        );
    }

    if let Some(reason) = check_freshness(snap, now_ms) {
        return guard_fail(
            snap.id,
            now_ms,
            VerificationResult::Mismatch(Mismatch::StaleSnapshot),
            reason,
            diff,
        );
    }

    if let Some(prev) = approved {
        if snap.id == prev.id {
            return guard_fail(
                snap.id,
                now_ms,
                VerificationResult::Mismatch(Mismatch::StaleSnapshot),
                VerificationReason::ReplayedSnapshot,
                diff,
            );
        }
        if snap.captured_ms < prev.captured_ms {
            return guard_fail(
                snap.id,
                now_ms,
                VerificationResult::Mismatch(Mismatch::StaleSnapshot),
                VerificationReason::ClockSkewSnapshot,
                diff,
            );
        }
        if snap.revision < prev.revision {
            return guard_fail(
                snap.id,
                now_ms,
                VerificationResult::Mismatch(Mismatch::StaleSnapshot),
                VerificationReason::RevisionRegression,
                diff,
            );
        }
    }

    if let Some((result, reason)) = check_snapshot_integrity(snap) {
        return guard_fail(snap.id, now_ms, result, reason, diff);
    }

    let expected_target = step.action.target();
    if snap.surface.target() != expected_target {
        return guard_fail(
            snap.id,
            now_ms,
            VerificationResult::Mismatch(Mismatch::ContextDrift),
            VerificationReason::TargetMismatch,
            diff,
        );
    }

    if (step.delivery == Delivery::Foreground || step.require == Precondition::Foreground)
        && snap.active != Some(expected_target)
    {
        return guard_fail(
            snap.id,
            now_ms,
            VerificationResult::Mismatch(Mismatch::ContextDrift),
            VerificationReason::NotForeground,
            diff,
        );
    }

    if let Some(prev) = approved {
        if prev.surface.target() != expected_target {
            return guard_fail(
                snap.id,
                now_ms,
                VerificationResult::Mismatch(Mismatch::ContextDrift),
                VerificationReason::TargetMismatch,
                diff,
            );
        }
        if let (
            Surface::Browser {
                page: prev_page, ..
            },
            Surface::Browser { page: cur_page, .. },
        ) = (prev.surface, snap.surface)
            && prev_page != cur_page
        {
            return guard_fail(
                snap.id,
                now_ms,
                VerificationResult::Mismatch(Mismatch::ContextDrift),
                VerificationReason::WrongPage {
                    expected: prev_page,
                    actual: cur_page,
                },
                diff,
            );
        }
        if let Some(ref d) = diff
            && d.control_structure_changed()
        {
            return guard_fail(
                snap.id,
                now_ms,
                VerificationResult::Mismatch(Mismatch::UnexpectedChange),
                VerificationReason::ControlOrderChanged,
                diff,
            );
        }
    }

    match step.require {
        Precondition::InScope | Precondition::Foreground => {}
        Precondition::Available(control_id) => {
            if !find_control(snap, control_id).is_some_and(|c| c.enabled) {
                return guard_fail(
                    snap.id,
                    now_ms,
                    VerificationResult::Mismatch(Mismatch::UnavailableControl),
                    VerificationReason::ControlUnavailable(control_id),
                    diff,
                );
            }
        }
        Precondition::Focused(control_id) => match find_control(snap, control_id) {
            Some(c) if !c.enabled => {
                return guard_fail(
                    snap.id,
                    now_ms,
                    VerificationResult::Mismatch(Mismatch::UnavailableControl),
                    VerificationReason::ControlUnavailable(control_id),
                    diff,
                );
            }
            Some(c) if !c.focused => {
                return guard_fail(
                    snap.id,
                    now_ms,
                    VerificationResult::Mismatch(Mismatch::PredicateNotMet),
                    VerificationReason::ControlNotFocused(control_id),
                    diff,
                );
            }
            Some(_) => {}
            None => {
                return guard_fail(
                    snap.id,
                    now_ms,
                    VerificationResult::Mismatch(Mismatch::UnavailableControl),
                    VerificationReason::ControlUnavailable(control_id),
                    diff,
                );
            }
        },
        Precondition::AtPage(expected_page) => match snap.surface {
            Surface::Browser { page, load, .. } => {
                if page != expected_page {
                    return guard_fail(
                        snap.id,
                        now_ms,
                        VerificationResult::Mismatch(Mismatch::ContextDrift),
                        VerificationReason::WrongPage {
                            expected: expected_page,
                            actual: page,
                        },
                        diff,
                    );
                }
                if load != LoadState::Ready {
                    return guard_fail(
                        snap.id,
                        now_ms,
                        VerificationResult::Mismatch(Mismatch::PredicateNotMet),
                        VerificationReason::PageNotReady(load),
                        diff,
                    );
                }
            }
            Surface::App(_) => {
                return guard_fail(
                    snap.id,
                    now_ms,
                    VerificationResult::Mismatch(Mismatch::ContextDrift),
                    VerificationReason::TargetMismatch,
                    diff,
                );
            }
        },
    }

    if let Some((control_id, requires_editable)) = action_target_control(step.action) {
        match find_control(snap, control_id) {
            Some(control) if !control.enabled => {
                return guard_fail(
                    snap.id,
                    now_ms,
                    VerificationResult::Mismatch(Mismatch::UnavailableControl),
                    VerificationReason::ControlUnavailable(control_id),
                    diff,
                );
            }
            Some(control) if requires_editable && !is_editable_role(control.role) => {
                return guard_fail(
                    snap.id,
                    now_ms,
                    VerificationResult::Mismatch(Mismatch::UnavailableControl),
                    VerificationReason::ControlRoleMismatch {
                        control: control_id,
                        role: control.role,
                    },
                    diff,
                );
            }
            Some(_) => {}
            None => {
                return guard_fail(
                    snap.id,
                    now_ms,
                    VerificationResult::Mismatch(Mismatch::UnavailableControl),
                    VerificationReason::ControlUnavailable(control_id),
                    diff,
                );
            }
        }
    }

    if let Some(prev) = approved {
        let state_changed = snap.revision != prev.revision
            || diff.as_ref().is_some_and(|d| {
                d.load_changed.is_some()
                    || d.slot_ready_changed.is_some()
                    || d.changed_controls.iter().any(|delta| {
                        delta.enabled_changed
                            || delta.focused_changed
                            || delta.checked_changed
                            || delta.value_matches_changed
                    })
            });
        if state_changed {
            return guard_fail(
                snap.id,
                now_ms,
                VerificationResult::Mismatch(Mismatch::UnexpectedChange),
                VerificationReason::StateChangedSinceApproval,
                diff,
            );
        }
    }

    if let (
        Action::Browser(_, BrowserAction::Click(target_id))
        | Action::App(_, AppAction::Click(target_id)),
        Expectation::Checked { control, checked },
    ) = (step.action, step.expect)
        && target_id == control
        && find_control(snap, control)
            .is_some_and(|c| c.role == Role::Toggle && c.checked == Some(checked))
    {
        return guard_fail(
            snap.id,
            now_ms,
            VerificationResult::Mismatch(Mismatch::PredicateNotMet),
            VerificationReason::ToggleAlreadyInTargetState(control),
            diff,
        );
    }

    GuardReport {
        snapshot: snap.id,
        checked_at_ms: now_ms,
        result: VerificationResult::Verified,
        reason: None,
        diff_from_approved: diff,
    }
}

fn validate_captured_observation(
    expected_op: OperationId,
    expected_target: Target,
    observation: &Observation,
    now_ms: u64,
) -> Option<(VerificationResult, VerificationReason)> {
    if observation.operation.scope != expected_op.scope {
        return Some((
            VerificationResult::Mismatch(Mismatch::WrongOperation),
            VerificationReason::WrongScope,
        ));
    }
    if observation.operation.step != expected_op.step {
        return Some((
            VerificationResult::Mismatch(Mismatch::WrongOperation),
            VerificationReason::WrongStep,
        ));
    }
    if observation.operation.sequence != expected_op.sequence {
        return Some((
            VerificationResult::Mismatch(Mismatch::WrongOperation),
            VerificationReason::OutOfOrderOperation,
        ));
    }
    if let Some(reason) = check_freshness(&observation.snapshot, now_ms) {
        return Some((
            VerificationResult::Mismatch(Mismatch::StaleSnapshot),
            reason,
        ));
    }
    if let Some(err) = check_snapshot_integrity(&observation.snapshot) {
        return Some(err);
    }
    if observation.snapshot.surface.target() != expected_target {
        return Some((
            VerificationResult::Mismatch(Mismatch::ContextDrift),
            VerificationReason::TargetMismatch,
        ));
    }
    None
}

fn validate_receipt_envelope(
    before: &Observation,
    receipt: &DispatchReceipt,
) -> Option<VerificationReason> {
    if receipt.operation.scope != before.operation.scope {
        return Some(VerificationReason::WrongScope);
    }
    if receipt.operation.step != before.operation.step {
        return Some(VerificationReason::WrongStep);
    }
    if receipt.operation.sequence < before.operation.sequence {
        return Some(VerificationReason::OutOfOrderOperation);
    }
    None
}

fn validate_consecutive_poll(prev: &Snapshot, next: &Snapshot) -> Option<VerificationReason> {
    if next.id == prev.id {
        return Some(VerificationReason::ReplayedSnapshot);
    }
    if next.captured_ms < prev.captured_ms {
        return Some(VerificationReason::ClockSkewSnapshot);
    }
    if next.revision < prev.revision {
        return Some(VerificationReason::RevisionRegression);
    }
    None
}

fn validate_post_action_envelope(
    step: &WorkflowStep,
    receipt: &DispatchReceipt,
    before: &Observation,
    after: &Observation,
    expected_after_operation: Option<OperationId>,
    now_ms: u64,
) -> Option<(VerificationResult, VerificationReason)> {
    if let Some(reason) = validate_receipt_envelope(before, receipt) {
        return Some((
            VerificationResult::Mismatch(Mismatch::WrongOperation),
            reason,
        ));
    }
    if after.operation.scope != before.operation.scope {
        return Some((
            VerificationResult::Mismatch(Mismatch::WrongOperation),
            VerificationReason::WrongScope,
        ));
    }
    if after.operation.step != before.operation.step {
        return Some((
            VerificationResult::Mismatch(Mismatch::WrongOperation),
            VerificationReason::WrongStep,
        ));
    }
    if after.operation.sequence <= before.operation.sequence {
        return Some((
            VerificationResult::Mismatch(Mismatch::WrongOperation),
            VerificationReason::OutOfOrderOperation,
        ));
    }
    if let Some(expected) = expected_after_operation {
        if after.operation.scope != expected.scope {
            return Some((
                VerificationResult::Mismatch(Mismatch::WrongOperation),
                VerificationReason::WrongScope,
            ));
        }
        if after.operation.step != expected.step {
            return Some((
                VerificationResult::Mismatch(Mismatch::WrongOperation),
                VerificationReason::WrongStep,
            ));
        }
        if after.operation.sequence != expected.sequence {
            return Some((
                VerificationResult::Mismatch(Mismatch::WrongOperation),
                VerificationReason::OutOfOrderOperation,
            ));
        }
    }

    if let Some(reason) = check_freshness(&after.snapshot, now_ms) {
        return Some((
            VerificationResult::Mismatch(Mismatch::StaleSnapshot),
            reason,
        ));
    }
    if after.snapshot.id == before.snapshot.id {
        return Some((
            VerificationResult::Mismatch(Mismatch::StaleSnapshot),
            VerificationReason::ReplayedSnapshot,
        ));
    }
    if after.snapshot.captured_ms < before.snapshot.captured_ms {
        return Some((
            VerificationResult::Mismatch(Mismatch::StaleSnapshot),
            VerificationReason::ClockSkewSnapshot,
        ));
    }
    if after.snapshot.revision < before.snapshot.revision {
        return Some((
            VerificationResult::Mismatch(Mismatch::StaleSnapshot),
            VerificationReason::RevisionRegression,
        ));
    }
    if let Some(err) = check_snapshot_integrity(&after.snapshot) {
        return Some(err);
    }

    let expected_target = step.action.target();
    if after.snapshot.surface.target() != expected_target {
        return Some((
            VerificationResult::Mismatch(Mismatch::ContextDrift),
            VerificationReason::TargetMismatch,
        ));
    }
    if step.delivery == Delivery::Foreground
        && step.expect != Expectation::Foreground
        && after.snapshot.active != Some(expected_target)
    {
        return Some((
            VerificationResult::Mismatch(Mismatch::ContextDrift),
            VerificationReason::NotForeground,
        ));
    }
    None
}

fn detect_side_effects(
    step: &WorkflowStep,
    before: &Snapshot,
    after: &Snapshot,
    diff: &SnapshotDiff,
) -> Vec<SideEffect> {
    let mut effects = Vec::new();
    let target = step.action.target();

    // Background delivery must never silently pull the target into foreground.
    if step.delivery == Delivery::Background
        && before.active != Some(target)
        && after.active == Some(target)
    {
        effects.push(SideEffect::UnexpectedForegroundTakeover);
    }

    // Unexpected page navigation.
    if let Some((_, after_page)) = diff.page_changed {
        match step.action {
            Action::Browser(_, BrowserAction::Navigate(expected_page)) => {
                if after_page != expected_page {
                    effects.push(SideEffect::UnexpectedNavigation {
                        expected: Some(expected_page),
                        actual: after_page,
                    });
                }
            }
            Action::Browser(_, BrowserAction::Click(_))
                if matches!(
                    step.expect,
                    Expectation::Changed
                        | Expectation::PageReady(_)
                        | Expectation::Available(_)
                        | Expectation::Foreground
                ) => {}
            _ => {
                effects.push(SideEffect::UnexpectedNavigation {
                    expected: None,
                    actual: after_page,
                });
            }
        }
    }

    // Unexpected slot changes.
    if let Some((_, after_slot)) = diff.slot_ready_changed {
        let expected_slot = match step.expect {
            Expectation::SlotReady(slot) => Some(slot),
            _ => match step.action {
                Action::Browser(_, BrowserAction::Copy { into, .. })
                | Action::App(_, AppAction::Copy { into, .. }) => Some(into),
                _ => None,
            },
        };
        if after_slot.is_some() && after_slot != expected_slot {
            effects.push(SideEffect::UnexpectedSlotChange {
                expected: expected_slot,
                actual: after_slot,
            });
        }
    }

    // Unexpected mutation of unrelated controls on tightly scoped actions.
    match step.action {
        Action::App(_, AppAction::FocusField(_)) => {
            for delta in &diff.changed_controls {
                if delta.checked_changed || delta.value_matches_changed {
                    effects.push(SideEffect::UnexpectedControlMutation(delta.control));
                }
            }
        }
        Action::App(_, AppAction::Copy { source, into })
        | Action::Browser(_, BrowserAction::Copy { source, into }) => {
            for delta in &diff.changed_controls {
                let source_now_matches_copied_slot = delta.control == source
                    && !delta.checked_changed
                    && find_control(before, source).is_some_and(|c| c.value_matches.is_none())
                    && find_control(after, source).is_some_and(|c| c.value_matches == Some(into));
                if (delta.checked_changed || delta.value_matches_changed)
                    && !source_now_matches_copied_slot
                {
                    effects.push(SideEffect::UnexpectedControlMutation(delta.control));
                }
            }
        }
        Action::App(_, AppAction::Insert { field, .. })
        | Action::Browser(_, BrowserAction::Fill { field, .. }) => {
            for delta in &diff.changed_controls {
                if delta.control != field && (delta.checked_changed || delta.value_matches_changed)
                {
                    effects.push(SideEffect::UnexpectedControlMutation(delta.control));
                }
            }
        }
        Action::App(_, AppAction::Click(_)) | Action::Browser(_, BrowserAction::Click(_)) => {
            if let Expectation::Checked { control, .. } = step.expect {
                for delta in &diff.changed_controls {
                    if delta.control != control
                        && (delta.checked_changed || delta.value_matches_changed)
                    {
                        effects.push(SideEffect::UnexpectedControlMutation(delta.control));
                    }
                }
            }
        }
        _ => {}
    }

    // Role identity mutation on an explicitly targeted control.
    if let Some(expected_control) = expectation_target_control(step.expect)
        && diff
            .changed_controls
            .iter()
            .any(|delta| delta.control == expected_control && delta.role_changed)
    {
        effects.push(SideEffect::ControlIdentityChanged(expected_control));
    }

    effects
}

fn evaluate_expectation(
    step: &WorkflowStep,
    receipt: &DispatchReceipt,
    before: &Snapshot,
    after: &Snapshot,
    diff: &SnapshotDiff,
) -> (VerificationResult, Option<VerificationReason>) {
    let target = step.action.target();
    let uncertain_err = match receipt.status {
        DispatchStatus::OutcomeUnknown(err) => Some(err),
        _ => None,
    };

    match step.expect {
        Expectation::Foreground => {
            if after.active == Some(target) {
                finalize_verified_with_uncertainty(
                    before.active == Some(target),
                    diff,
                    uncertain_err,
                )
            } else {
                (VerificationResult::Pending, None)
            }
        }
        Expectation::PageReady(expected_page) => match after.surface {
            Surface::Browser { page, load, .. } => {
                if page == expected_page {
                    match load {
                        LoadState::Ready => {
                            let already_met = matches!(
                                before.surface,
                                Surface::Browser {
                                    page: p,
                                    load: LoadState::Ready,
                                    ..
                                } if p == expected_page
                            );
                            finalize_verified_with_uncertainty(already_met, diff, uncertain_err)
                        }
                        LoadState::Loading => (VerificationResult::Pending, None),
                        LoadState::Failed => (
                            VerificationResult::Mismatch(Mismatch::PredicateNotMet),
                            Some(VerificationReason::PageLoadFailed),
                        ),
                    }
                } else {
                    (VerificationResult::Pending, None)
                }
            }
            Surface::App(_) => (
                VerificationResult::Mismatch(Mismatch::ContextDrift),
                Some(VerificationReason::TargetMismatch),
            ),
        },
        Expectation::Changed => {
            if !diff.has_observable_change() {
                (VerificationResult::Pending, None)
            } else if let Some(err) = uncertain_err {
                // Generic change cannot disambiguate an uncertain dispatch.
                (
                    VerificationResult::OutcomeUnknown,
                    Some(VerificationReason::DispatchUncertain(err)),
                )
            } else {
                (VerificationResult::Verified, None)
            }
        }
        Expectation::Available(control_id) => match find_control(after, control_id) {
            Some(c) if c.enabled => {
                let already_met = find_control(before, control_id).is_some_and(|b| b.enabled);
                finalize_verified_with_uncertainty(already_met, diff, uncertain_err)
            }
            Some(_) => (VerificationResult::Pending, None),
            None => {
                if control_swapped_under_same_label(before, after, diff, control_id) {
                    (
                        VerificationResult::Ambiguous,
                        Some(VerificationReason::ControlIdentityAmbiguous(control_id)),
                    )
                } else {
                    (VerificationResult::Pending, None)
                }
            }
        },
        Expectation::Focused(control_id) => match find_control(after, control_id) {
            Some(c) if c.enabled && c.focused => {
                let already_met =
                    find_control(before, control_id).is_some_and(|b| b.enabled && b.focused);
                finalize_verified_with_uncertainty(already_met, diff, uncertain_err)
            }
            Some(c) if c.enabled => (VerificationResult::Pending, None),
            Some(_) => (
                VerificationResult::Mismatch(Mismatch::UnavailableControl),
                Some(VerificationReason::ControlUnavailable(control_id)),
            ),
            None => {
                if control_swapped_under_same_label(before, after, diff, control_id) {
                    (
                        VerificationResult::Ambiguous,
                        Some(VerificationReason::ControlIdentityAmbiguous(control_id)),
                    )
                } else {
                    (
                        VerificationResult::Mismatch(Mismatch::UnavailableControl),
                        Some(VerificationReason::ControlUnavailable(control_id)),
                    )
                }
            }
        },
        Expectation::Checked { control, checked } => match find_control(after, control) {
            Some(c) if !c.enabled => (
                VerificationResult::Mismatch(Mismatch::UnavailableControl),
                Some(VerificationReason::ControlUnavailable(control)),
            ),
            Some(c) if c.checked == Some(checked) => {
                let already_met = find_control(before, control)
                    .is_some_and(|b| b.enabled && b.checked == Some(checked));
                finalize_verified_with_uncertainty(already_met, diff, uncertain_err)
            }
            Some(c) if c.checked == Some(!checked) => (VerificationResult::Pending, None),
            Some(_) => (
                VerificationResult::Mismatch(Mismatch::PredicateNotMet),
                Some(VerificationReason::ExpectationUnmet),
            ),
            None => {
                if control_swapped_under_same_label(before, after, diff, control) {
                    (
                        VerificationResult::Ambiguous,
                        Some(VerificationReason::ControlIdentityAmbiguous(control)),
                    )
                } else {
                    (
                        VerificationResult::Mismatch(Mismatch::UnavailableControl),
                        Some(VerificationReason::ControlUnavailable(control)),
                    )
                }
            }
        },
        Expectation::ValueMatches { field, value } => match find_control(after, field) {
            Some(c) if !c.enabled => (
                VerificationResult::Mismatch(Mismatch::UnavailableControl),
                Some(VerificationReason::ControlUnavailable(field)),
            ),
            Some(c) if c.value_matches == Some(value) => {
                let already_met = find_control(before, field)
                    .is_some_and(|b| b.enabled && b.value_matches == Some(value));
                finalize_verified_with_uncertainty(already_met, diff, uncertain_err)
            }
            Some(c) => {
                let before_val = find_control(before, field).and_then(|b| b.value_matches);
                if c.value_matches.is_some() && c.value_matches != before_val {
                    (
                        VerificationResult::Mismatch(Mismatch::UnexpectedChange),
                        Some(VerificationReason::ExpectationUnmet),
                    )
                } else {
                    (VerificationResult::Pending, None)
                }
            }
            None => {
                if control_swapped_under_same_label(before, after, diff, field) {
                    (
                        VerificationResult::Ambiguous,
                        Some(VerificationReason::ControlIdentityAmbiguous(field)),
                    )
                } else {
                    (
                        VerificationResult::Mismatch(Mismatch::UnavailableControl),
                        Some(VerificationReason::ControlUnavailable(field)),
                    )
                }
            }
        },
        Expectation::SlotReady(slot) => {
            if after.slot_ready == Some(slot) {
                finalize_verified_with_uncertainty(
                    before.slot_ready == Some(slot),
                    diff,
                    uncertain_err,
                )
            } else {
                (VerificationResult::Pending, None)
            }
        }
    }
}

fn finalize_verified_with_uncertainty(
    already_met_before: bool,
    diff: &SnapshotDiff,
    uncertain_err: Option<AdapterError>,
) -> (VerificationResult, Option<VerificationReason>) {
    if let Some(err) = uncertain_err
        && already_met_before
        && !diff.has_observable_change()
    {
        return (
            VerificationResult::OutcomeUnknown,
            Some(VerificationReason::DispatchUncertain(err)),
        );
    }
    (VerificationResult::Verified, None)
}

fn check_freshness(snapshot: &Snapshot, now_ms: u64) -> Option<VerificationReason> {
    if snapshot.captured_ms > now_ms {
        return Some(VerificationReason::ClockSkewSnapshot);
    }
    if !snapshot.fresh_at(now_ms) {
        return Some(VerificationReason::ExpiredSnapshot);
    }
    None
}

fn check_snapshot_integrity(
    snapshot: &Snapshot,
) -> Option<(VerificationResult, VerificationReason)> {
    if snapshot.controls.len() > MAX_CONTROLS {
        return Some((
            VerificationResult::Mismatch(Mismatch::UnexpectedChange),
            VerificationReason::TooManyControls,
        ));
    }
    if let Some(dup) = find_duplicate_control_id(&snapshot.controls) {
        return Some((
            VerificationResult::Ambiguous,
            VerificationReason::DuplicateControlId(dup),
        ));
    }
    if snapshot.controls.iter().filter(|c| c.focused).count() > 1 {
        return Some((
            VerificationResult::Ambiguous,
            VerificationReason::MultipleFocusedControls,
        ));
    }
    None
}

fn find_duplicate_control_id(controls: &[ControlState]) -> Option<ControlId> {
    let mut seen = BTreeSet::new();
    for control in controls {
        if !seen.insert(control.control) {
            return Some(control.control);
        }
    }
    None
}

fn find_control(snapshot: &Snapshot, control_id: ControlId) -> Option<ControlState> {
    snapshot
        .controls
        .iter()
        .copied()
        .find(|c| c.control == control_id)
}

fn control_swapped_under_same_label(
    before: &Snapshot,
    after: &Snapshot,
    diff: &SnapshotDiff,
    control_id: ControlId,
) -> bool {
    let Some(before_control) = find_control(before, control_id) else {
        return false;
    };
    diff.added_controls.iter().any(|&added_id| {
        find_control(after, added_id).is_some_and(|added| {
            added.label == before_control.label && added.role == before_control.role
        })
    })
}

fn action_target_control(action: Action) -> Option<(ControlId, bool)> {
    match action {
        Action::Observe(_) => None,
        Action::Browser(_, BrowserAction::SelectTab | BrowserAction::Navigate(_))
        | Action::App(_, AppAction::FocusWindow) => None,
        Action::Browser(_, BrowserAction::Click(c) | BrowserAction::Copy { source: c, .. })
        | Action::App(_, AppAction::Click(c) | AppAction::Copy { source: c, .. }) => {
            Some((c, false))
        }
        Action::Browser(_, BrowserAction::Fill { field, .. })
        | Action::App(_, AppAction::FocusField(field) | AppAction::Insert { field, .. }) => {
            Some((field, true))
        }
    }
}

fn is_editable_role(role: Role) -> bool {
    matches!(role, Role::Field | Role::Other)
}

fn expectation_target_control(expect: Expectation) -> Option<ControlId> {
    match expect {
        Expectation::Available(c)
        | Expectation::Focused(c)
        | Expectation::Checked { control: c, .. }
        | Expectation::ValueMatches { field: c, .. } => Some(c),
        Expectation::Foreground
        | Expectation::PageReady(_)
        | Expectation::Changed
        | Expectation::SlotReady(_) => None,
    }
}

fn consumed_slot(action: Action) -> Option<SlotId> {
    match action {
        Action::Browser(_, BrowserAction::Fill { value, .. })
        | Action::App(_, AppAction::Insert { value, .. }) => Some(value),
        _ => None,
    }
}

fn produced_slot(action: Action) -> Option<SlotId> {
    match action {
        Action::Browser(_, BrowserAction::Copy { into, .. })
        | Action::App(_, AppAction::Copy { into, .. }) => Some(into),
        _ => None,
    }
}

fn poll_invalidating_signal(
    scope: Scope,
    now_ms: u64,
    events: &mut Option<&mut dyn EventSource>,
) -> Option<InterruptionSignal> {
    let source = events.as_deref_mut()?;
    for _ in 0..MAX_SIGNAL_DRAIN {
        let Some(signal) = source.poll_signal(now_ms) else {
            break;
        };
        let Some(signal) = signal.for_run(scope) else {
            continue;
        };
        if signal.next_scope(scope) != Some(scope) {
            return Some(signal);
        }
    }
    None
}

fn suggest_recovery_for_rejected(
    step: &WorkflowStep,
    fault: AdapterError,
) -> Option<RecoveryPolicy> {
    match fault {
        AdapterError::FocusChanged | AdapterError::ForegroundRequired
            if step.recovery == RecoveryPolicy::RequestRefocus =>
        {
            Some(RecoveryPolicy::RequestRefocus)
        }
        AdapterError::Stale if step.recovery == RecoveryPolicy::Reobserve => {
            Some(RecoveryPolicy::Reobserve)
        }
        _ => Some(RecoveryPolicy::Halt),
    }
}

fn suggest_recovery_post_dispatch(
    step: &WorkflowStep,
    result: VerificationResult,
) -> Option<RecoveryPolicy> {
    match result {
        VerificationResult::Verified => None,
        VerificationResult::Ambiguous => Some(RecoveryPolicy::Clarify),
        VerificationResult::Mismatch(Mismatch::ContextDrift) => {
            if step.recovery == RecoveryPolicy::RequestRefocus {
                Some(RecoveryPolicy::RequestRefocus)
            } else {
                Some(RecoveryPolicy::Halt)
            }
        }
        VerificationResult::Mismatch(Mismatch::UnexpectedChange) => {
            if step.recovery == RecoveryPolicy::RequestCompensation {
                Some(RecoveryPolicy::RequestCompensation)
            } else {
                Some(RecoveryPolicy::Halt)
            }
        }
        VerificationResult::Mismatch(Mismatch::StaleSnapshot)
        | VerificationResult::OutcomeUnknown => {
            if step.recovery == RecoveryPolicy::Reobserve {
                Some(RecoveryPolicy::Reobserve)
            } else {
                Some(RecoveryPolicy::Halt)
            }
        }
        _ => Some(RecoveryPolicy::Halt),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::orchestration::{
        AppContext, AppId, BrowserContext, DispatchRequest, ExecutionBounds, Interruption,
        OriginId, OwnerId, ProcessId, SessionId, TabId, UtteranceId, WindowId, WorkflowId,
    };
    use std::cell::Cell;
    use std::collections::VecDeque;

    fn nz64(n: u64) -> std::num::NonZeroU64 {
        std::num::NonZeroU64::new(n).unwrap()
    }

    fn nz16(n: u16) -> NonZeroU16 {
        NonZeroU16::new(n).unwrap()
    }

    fn scope() -> Scope {
        Scope {
            owner: OwnerId(nz64(1)),
            workflow: WorkflowId(nz64(2)),
            generation: 1,
        }
    }

    fn browser() -> BrowserContext {
        BrowserContext {
            session: SessionId(nz64(10)),
            tab: TabId(nz64(11)),
            origin: OriginId(nz64(12)),
        }
    }

    fn app() -> AppContext {
        AppContext {
            app: AppId(nz64(20)),
            process: ProcessId(nz64(21)),
            window: WindowId(nz64(22)),
        }
    }

    fn op(step: u16, sequence: u16) -> OperationId {
        OperationId {
            scope: scope(),
            step: nz16(step),
            sequence: nz16(sequence),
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

    fn toggle(id: u64, label: u64, checked: bool) -> ControlState {
        ControlState {
            control: ControlId(nz64(id)),
            label: LabelId(nz64(label)),
            role: Role::Toggle,
            enabled: true,
            focused: false,
            checked: Some(checked),
            value_matches: None,
        }
    }

    fn browser_snapshot(
        id: u64,
        captured_ms: u64,
        page: u64,
        load: LoadState,
        active: Option<Target>,
        revision: u64,
        controls: Vec<ControlState>,
    ) -> Snapshot {
        Snapshot {
            id: SnapshotId(nz64(id)),
            captured_ms,
            surface: Surface::Browser {
                context: browser(),
                page: PageId(nz64(page)),
                load,
            },
            active,
            revision,
            slot_ready: None,
            controls,
        }
    }

    fn app_snapshot(
        id: u64,
        captured_ms: u64,
        active: Option<Target>,
        revision: u64,
        controls: Vec<ControlState>,
    ) -> Snapshot {
        Snapshot {
            id: SnapshotId(nz64(id)),
            captured_ms,
            surface: Surface::App(app()),
            active,
            revision,
            slot_ready: None,
            controls,
        }
    }

    struct StepClock {
        now: Cell<u64>,
        step_ms: u64,
    }

    impl StepClock {
        fn new(start_ms: u64, step_ms: u64) -> Self {
            Self {
                now: Cell::new(start_ms),
                step_ms,
            }
        }

        fn advance(&self, delta_ms: u64) {
            self.now.set(self.now.get().saturating_add(delta_ms));
        }

        fn set(&self, ms: u64) {
            self.now.set(ms);
        }
    }

    impl Clock for StepClock {
        fn now_ms(&self) -> u64 {
            let current = self.now.get();
            self.now.set(current.saturating_add(self.step_ms));
            current
        }
    }

    enum ScriptedRead {
        Snapshot(Snapshot),
        Raw(Observation),
        Error(AdapterError),
        AdvanceAndSnapshot(u64, Snapshot),
    }

    struct MockBrowser<'a> {
        clock: &'a StepClock,
        reads: VecDeque<ScriptedRead>,
        requests: Vec<ObserveRequest<BrowserContext>>,
    }

    impl<'a> MockBrowser<'a> {
        fn new(clock: &'a StepClock, reads: impl Into<VecDeque<ScriptedRead>>) -> Self {
            Self {
                clock,
                reads: reads.into(),
                requests: Vec::new(),
            }
        }
    }

    impl BrowserAdapter for MockBrowser<'_> {
        fn observe(
            &mut self,
            request: &ObserveRequest<BrowserContext>,
        ) -> Result<Observation, AdapterError> {
            self.requests.push(*request);
            match self.reads.pop_front().expect("unexpected browser observe") {
                ScriptedRead::Snapshot(snapshot) => Ok(Observation {
                    operation: request.operation,
                    snapshot,
                }),
                ScriptedRead::Raw(obs) => Ok(obs),
                ScriptedRead::Error(err) => Err(err),
                ScriptedRead::AdvanceAndSnapshot(delta, mut snapshot) => {
                    self.clock.advance(delta);
                    snapshot.captured_ms = self.clock.now.get();
                    Ok(Observation {
                        operation: request.operation,
                        snapshot,
                    })
                }
            }
        }

        fn dispatch(
            &mut self,
            request: &DispatchRequest<BrowserContext, BrowserAction>,
        ) -> DispatchReceipt {
            DispatchReceipt {
                operation: request.operation,
                status: DispatchStatus::Accepted,
            }
        }
    }

    struct MockApp<'a> {
        clock: &'a StepClock,
        reads: VecDeque<ScriptedRead>,
        requests: Vec<ObserveRequest<AppContext>>,
    }

    impl<'a> MockApp<'a> {
        fn new(clock: &'a StepClock, reads: impl Into<VecDeque<ScriptedRead>>) -> Self {
            Self {
                clock,
                reads: reads.into(),
                requests: Vec::new(),
            }
        }
    }

    impl DesktopAppAdapter for MockApp<'_> {
        fn observe(
            &mut self,
            request: &ObserveRequest<AppContext>,
        ) -> Result<Observation, AdapterError> {
            self.requests.push(*request);
            match self.reads.pop_front().expect("unexpected app observe") {
                ScriptedRead::Snapshot(snapshot) => Ok(Observation {
                    operation: request.operation,
                    snapshot,
                }),
                ScriptedRead::Raw(obs) => Ok(obs),
                ScriptedRead::Error(err) => Err(err),
                ScriptedRead::AdvanceAndSnapshot(delta, mut snapshot) => {
                    self.clock.advance(delta);
                    snapshot.captured_ms = self.clock.now.get();
                    Ok(Observation {
                        operation: request.operation,
                        snapshot,
                    })
                }
            }
        }

        fn dispatch(
            &mut self,
            request: &DispatchRequest<AppContext, AppAction>,
        ) -> DispatchReceipt {
            DispatchReceipt {
                operation: request.operation,
                status: DispatchStatus::Accepted,
            }
        }
    }

    struct MockEvents {
        signals: VecDeque<InterruptionSignal>,
    }

    impl MockEvents {
        fn new(signals: impl Into<VecDeque<InterruptionSignal>>) -> Self {
            Self {
                signals: signals.into(),
            }
        }
    }

    impl EventSource for MockEvents {
        fn poll_signal(&mut self, now_ms: u64) -> Option<InterruptionSignal> {
            if self.signals.front().is_some_and(|s| s.at_ms <= now_ms) {
                self.signals.pop_front()
            } else {
                None
            }
        }
    }

    #[test]
    fn snapshot_diff_detects_surface_control_order_and_attribute_changes_deterministically() {
        let slot = SlotId(nz64(99));
        let before = browser_snapshot(
            1,
            100,
            1,
            LoadState::Loading,
            Some(Target::Browser(browser())),
            10,
            vec![
                button(1, 100),
                toggle(2, 101, false),
                field(3, 102, false, None),
            ],
        );
        let mut after = browser_snapshot(
            2,
            150,
            2,
            LoadState::Ready,
            Some(Target::App(app())),
            11,
            vec![
                field(3, 102, true, Some(slot)),
                button(1, 100),
                button(4, 103),
            ],
        );
        after.slot_ready = Some(slot);

        let diff = diff_snapshots(&before, &after);
        assert!(diff.has_observable_change());
        assert!(diff.control_structure_changed());
        assert_eq!(diff.elapsed_ms, Some(50));
        assert!(diff.surface_changed);
        assert!(!diff.target_changed);
        assert_eq!(diff.page_changed, Some((PageId(nz64(1)), PageId(nz64(2)))));
        assert_eq!(
            diff.load_changed,
            Some((LoadState::Loading, LoadState::Ready))
        );
        assert_eq!(
            diff.active_changed,
            Some((Some(Target::Browser(browser())), Some(Target::App(app()))))
        );
        assert_eq!(diff.revision_changed, Some((10, 11)));
        assert_eq!(diff.slot_ready_changed, Some((None, Some(slot))));
        assert_eq!(diff.added_controls, vec![ControlId(nz64(4))]);
        assert_eq!(diff.removed_controls, vec![ControlId(nz64(2))]);
        assert!(diff.order_changed);
        assert_eq!(diff.changed_controls.len(), 1);
        assert_eq!(diff.changed_controls[0].control, ControlId(nz64(3)));
        assert!(diff.changed_controls[0].focused_changed);
        assert!(diff.changed_controls[0].value_matches_changed);
        assert!(diff.changed_controls[0].order_changed());

        let json = serde_json::to_vec(&diff).unwrap();
        let decoded: SnapshotDiff = serde_json::from_slice(&json).unwrap();
        assert_eq!(diff, decoded);
    }

    #[test]
    fn verified_success_for_browser_and_app_steps_emits_structured_trace() {
        let clock = StepClock::new(100, 0);
        let mut budget = Budget::new(ExecutionBounds::default(), 100).unwrap();
        budget.charge(Charge::StartStep, 100).unwrap();

        let toggle_id = ControlId(nz64(50));
        let step = WorkflowStep {
            action: Action::App(app(), AppAction::Click(toggle_id)),
            delivery: Delivery::Foreground,
            require: Precondition::Available(toggle_id),
            expect: Expectation::Checked {
                control: toggle_id,
                checked: true,
            },
            recovery: RecoveryPolicy::Halt,
        };

        let before_snap = app_snapshot(
            1,
            100,
            Some(Target::App(app())),
            1,
            vec![toggle(50, 500, false)],
        );
        let after_snap = app_snapshot(
            2,
            120,
            Some(Target::App(app())),
            2,
            vec![toggle(50, 500, true)],
        );

        let mut adapter = MockApp::new(
            &clock,
            [
                ScriptedRead::Snapshot(before_snap),
                ScriptedRead::Snapshot(after_snap),
            ],
        );
        let mut host = VerificationHost {
            port: SurfacePort::App(&mut adapter),
            clock: &clock,
            events: None,
        };
        let mut trace = Vec::new();
        let before = capture_observation(
            scope(),
            nz16(1),
            Target::App(app()),
            RecoveryPolicy::Halt,
            &mut host,
            &mut budget,
            &mut trace,
        )
        .unwrap();

        let guard = check_precondition(&step, scope(), &before, 100);
        assert_eq!(guard.result, VerificationResult::Verified);

        let receipt = DispatchReceipt {
            operation: before.operation,
            status: DispatchStatus::Accepted,
        };
        clock.set(120);
        let outcome = verify_after_dispatch(
            &step,
            Window::Input,
            &before,
            &receipt,
            &mut host,
            &mut budget,
            &mut trace,
        );

        assert_eq!(outcome.result, VerificationResult::Verified);
        assert_eq!(outcome.step_status, StepStatus::Verified);
        assert_eq!(outcome.polls, 1);
        assert_eq!(outcome.after, Some(SnapshotId(nz64(2))));
        assert!(outcome.side_effects.is_empty());
        assert_eq!(outcome.suggested_recovery, None);
        assert_eq!(budget.usage().polls, 1);
        assert_eq!(adapter.requests.len(), 2);

        assert!(matches!(trace[0].kind, AuditKind::Observed(id) if id == SnapshotId(nz64(1))));
        assert!(matches!(trace[1].kind, AuditKind::Observed(id) if id == SnapshotId(nz64(2))));
        assert!(matches!(
            trace[2].kind,
            AuditKind::Verification {
                result: VerificationResult::Verified,
                ..
            }
        ));
        assert!(matches!(
            trace[3].kind,
            AuditKind::Status(StepStatus::Verified)
        ));

        let roundtrip: VerificationOutcome =
            serde_json::from_slice(&serde_json::to_vec(&outcome).unwrap()).unwrap();
        assert_eq!(roundtrip, outcome);
    }

    #[test]
    fn delayed_convergence_within_bounds_and_transient_read_recovery() {
        let clock = StepClock::new(1_000, 0);
        let mut budget = Budget::new(ExecutionBounds::default(), 1_000).unwrap();
        budget.charge(Charge::StartStep, 1_000).unwrap();

        let page_from = PageId(nz64(1));
        let page_to = PageId(nz64(2));
        let step = WorkflowStep {
            action: Action::Browser(browser(), BrowserAction::Navigate(page_to)),
            delivery: Delivery::Foreground,
            require: Precondition::AtPage(page_from),
            expect: Expectation::PageReady(page_to),
            recovery: RecoveryPolicy::RetryRead,
        };

        let before = Observation {
            operation: op(1, 1),
            snapshot: browser_snapshot(
                10,
                1_000,
                1,
                LoadState::Ready,
                Some(Target::Browser(browser())),
                1,
                vec![],
            ),
        };
        let receipt = DispatchReceipt {
            operation: op(1, 1),
            status: DispatchStatus::Accepted,
        };

        let mut adapter = MockBrowser::new(
            &clock,
            [
                ScriptedRead::AdvanceAndSnapshot(
                    200,
                    browser_snapshot(
                        11,
                        1_200,
                        1,
                        LoadState::Ready,
                        Some(Target::Browser(browser())),
                        1,
                        vec![],
                    ),
                ),
                ScriptedRead::Error(AdapterError::Transient),
                ScriptedRead::AdvanceAndSnapshot(
                    300,
                    browser_snapshot(
                        12,
                        1_500,
                        2,
                        LoadState::Loading,
                        Some(Target::Browser(browser())),
                        2,
                        vec![],
                    ),
                ),
                ScriptedRead::AdvanceAndSnapshot(
                    300,
                    browser_snapshot(
                        13,
                        1_800,
                        2,
                        LoadState::Ready,
                        Some(Target::Browser(browser())),
                        3,
                        vec![],
                    ),
                ),
            ],
        );

        let mut host = VerificationHost {
            port: SurfacePort::Browser(&mut adapter),
            clock: &clock,
            events: None,
        };
        let mut trace = Vec::new();
        let outcome = verify_after_dispatch(
            &step,
            Window::Input,
            &before,
            &receipt,
            &mut host,
            &mut budget,
            &mut trace,
        );

        assert_eq!(outcome.result, VerificationResult::Verified);
        assert_eq!(outcome.step_status, StepStatus::Verified);
        assert_eq!(outcome.polls, 4);
        assert_eq!(budget.usage().polls, 4);
        assert_eq!(adapter.requests.len(), 4);
        assert!(
            trace
                .iter()
                .any(|e| e.kind == AuditKind::Fault(AdapterError::Transient))
        );
        assert_eq!(
            trace
                .iter()
                .filter(|e| matches!(
                    e.kind,
                    AuditKind::Verification {
                        result: VerificationResult::Pending,
                        ..
                    }
                ))
                .count(),
            2
        );
    }

    #[test]
    fn poll_cap_and_verification_timeout_exhaust_cleanly_with_outcome_unknown() {
        // 1. Poll cap exhaustion (max_polls = 3)
        let limits = ExecutionBounds {
            max_polls: 3,
            ..ExecutionBounds::default()
        };
        let clock = StepClock::new(100, 0);
        let mut budget = Budget::new(limits, 100).unwrap();
        budget.charge(Charge::StartStep, 100).unwrap();

        let done_btn = ControlId(nz64(77));
        let step = WorkflowStep {
            action: Action::App(app(), AppAction::Click(ControlId(nz64(1)))),
            delivery: Delivery::Foreground,
            require: Precondition::Available(ControlId(nz64(1))),
            expect: Expectation::Available(done_btn),
            recovery: RecoveryPolicy::Halt,
        };
        let before = Observation {
            operation: op(1, 1),
            snapshot: app_snapshot(1, 100, Some(Target::App(app())), 1, vec![button(1, 10)]),
        };
        let receipt = DispatchReceipt {
            operation: op(1, 1),
            status: DispatchStatus::Accepted,
        };
        let mut adapter = MockApp::new(
            &clock,
            [
                ScriptedRead::AdvanceAndSnapshot(
                    50,
                    app_snapshot(2, 150, Some(Target::App(app())), 1, vec![button(1, 10)]),
                ),
                ScriptedRead::AdvanceAndSnapshot(
                    50,
                    app_snapshot(3, 200, Some(Target::App(app())), 1, vec![button(1, 10)]),
                ),
                ScriptedRead::AdvanceAndSnapshot(
                    50,
                    app_snapshot(4, 250, Some(Target::App(app())), 1, vec![button(1, 10)]),
                ),
            ],
        );
        let mut host = VerificationHost {
            port: SurfacePort::App(&mut adapter),
            clock: &clock,
            events: None,
        };
        let mut trace = Vec::new();
        let outcome = verify_after_dispatch(
            &step,
            Window::Input,
            &before,
            &receipt,
            &mut host,
            &mut budget,
            &mut trace,
        );
        assert_eq!(outcome.result, VerificationResult::OutcomeUnknown);
        assert_eq!(outcome.step_status, StepStatus::OutcomeUnknown);
        assert_eq!(outcome.polls, 3);
        assert_eq!(outcome.bound_violation, Some(BoundViolation::Polls));
        assert_eq!(adapter.requests.len(), 3);
        assert!(
            trace
                .iter()
                .any(|e| e.kind == AuditKind::Exhausted(BoundViolation::Polls))
        );

        // 2. Verification timeout exhaustion (Window::Input = 1_800 ms)
        let clock = StepClock::new(100, 0);
        let mut budget = Budget::new(ExecutionBounds::default(), 100).unwrap();
        budget.charge(Charge::StartStep, 100).unwrap();
        let mut adapter = MockApp::new(
            &clock,
            [ScriptedRead::AdvanceAndSnapshot(
                1_800,
                app_snapshot(2, 1_900, Some(Target::App(app())), 2, vec![button(1, 10)]),
            )],
        );
        let mut host = VerificationHost {
            port: SurfacePort::App(&mut adapter),
            clock: &clock,
            events: None,
        };
        let mut trace = Vec::new();
        let outcome = verify_after_dispatch(
            &step,
            Window::Input,
            &before,
            &receipt,
            &mut host,
            &mut budget,
            &mut trace,
        );
        assert_eq!(outcome.result, VerificationResult::OutcomeUnknown);
        assert_eq!(outcome.step_status, StepStatus::OutcomeUnknown);
        assert_eq!(
            outcome.bound_violation,
            Some(BoundViolation::VerificationTimeout)
        );
        assert!(
            trace
                .iter()
                .any(|e| e.kind == AuditKind::Exhausted(BoundViolation::VerificationTimeout))
        );
    }

    #[test]
    fn observation_capture_retries_only_transient_faults_up_to_retry_bound() {
        let limits = ExecutionBounds {
            max_retries_per_step: 1,
            max_total_retries: 1,
            ..ExecutionBounds::default()
        };
        let clock = StepClock::new(100, 10);
        let mut budget = Budget::new(limits, 100).unwrap();
        budget.charge(Charge::StartStep, 100).unwrap();

        let mut adapter = MockApp::new(
            &clock,
            [
                ScriptedRead::Error(AdapterError::Transient),
                ScriptedRead::Error(AdapterError::Transient),
            ],
        );
        let mut host = VerificationHost {
            port: SurfacePort::App(&mut adapter),
            clock: &clock,
            events: None,
        };
        let mut trace = Vec::new();
        let err = capture_observation(
            scope(),
            nz16(1),
            Target::App(app()),
            RecoveryPolicy::RetryRead,
            &mut host,
            &mut budget,
            &mut trace,
        )
        .unwrap_err();
        assert_eq!(
            err,
            ObservationError::BoundExhausted(BoundViolation::StepRetries)
        );
        assert_eq!(adapter.requests.len(), 2);
        assert_ne!(adapter.requests[0].operation, adapter.requests[1].operation);

        // Non-transient fault (Protected) is never retried.
        let mut budget = Budget::new(ExecutionBounds::default(), 100).unwrap();
        budget.charge(Charge::StartStep, 100).unwrap();
        let mut adapter = MockApp::new(&clock, [ScriptedRead::Error(AdapterError::Protected)]);
        let mut host = VerificationHost {
            port: SurfacePort::App(&mut adapter),
            clock: &clock,
            events: None,
        };
        let mut trace = Vec::new();
        let err = capture_observation(
            scope(),
            nz16(1),
            Target::App(app()),
            RecoveryPolicy::RetryRead,
            &mut host,
            &mut budget,
            &mut trace,
        )
        .unwrap_err();
        assert_eq!(err, ObservationError::Adapter(AdapterError::Protected));
        assert_eq!(adapter.requests.len(), 1);
        assert_eq!(budget.usage().total_retries, 0);
    }

    #[test]
    fn stale_replayed_and_mismatched_states_are_rejected_pre_and_post_action() {
        let btn = ControlId(nz64(1));
        let step = WorkflowStep {
            action: Action::App(app(), AppAction::Click(btn)),
            delivery: Delivery::Foreground,
            require: Precondition::Available(btn),
            expect: Expectation::Changed,
            recovery: RecoveryPolicy::Reobserve,
        };

        // Expired snapshot (>= 45_000 ms)
        let stale = Observation {
            operation: op(1, 1),
            snapshot: app_snapshot(1, 10, Some(Target::App(app())), 1, vec![button(1, 10)]),
        };
        let report = check_precondition(&step, scope(), &stale, 45_010);
        assert_eq!(
            report.result,
            VerificationResult::Mismatch(Mismatch::StaleSnapshot)
        );
        assert_eq!(report.reason, Some(VerificationReason::ExpiredSnapshot));

        // Future timestamp (clock skew)
        let report = check_precondition(&step, scope(), &stale, 9);
        assert_eq!(
            report.result,
            VerificationResult::Mismatch(Mismatch::StaleSnapshot)
        );
        assert_eq!(report.reason, Some(VerificationReason::ClockSkewSnapshot));

        // Wrong scope
        let mut wrong_scope = scope();
        wrong_scope.generation = 99;
        let report = check_precondition(&step, wrong_scope, &stale, 100);
        assert_eq!(
            report.result,
            VerificationResult::Mismatch(Mismatch::WrongOperation)
        );
        assert_eq!(report.reason, Some(VerificationReason::WrongScope));

        // Approval-to-dispatch control order drift & expired review window
        let approved = app_snapshot(
            1,
            100,
            Some(Target::App(app())),
            1,
            vec![button(1, 10), button(2, 10)],
        );
        let reordered = Observation {
            operation: op(1, 2),
            snapshot: app_snapshot(
                2,
                120,
                Some(Target::App(app())),
                2,
                vec![button(2, 10), button(1, 10)],
            ),
        };
        let report = revalidate_before_dispatch(&step, scope(), &approved, &reordered, 120, true);
        assert_eq!(
            report.result,
            VerificationResult::Mismatch(Mismatch::UnexpectedChange)
        );
        assert_eq!(report.reason, Some(VerificationReason::ControlOrderChanged));

        let expired_review =
            revalidate_before_dispatch(&step, scope(), &approved, &reordered, 120, false);
        assert_eq!(
            expired_review.result,
            VerificationResult::Mismatch(Mismatch::StaleSnapshot)
        );
        assert_eq!(
            expired_review.reason,
            Some(VerificationReason::ReviewWindowExpired)
        );

        // Post-action replayed SnapshotId and revision regression
        let before = Observation {
            operation: op(1, 1),
            snapshot: app_snapshot(1, 100, Some(Target::App(app())), 5, vec![button(1, 10)]),
        };
        let receipt = DispatchReceipt {
            operation: op(1, 2),
            status: DispatchStatus::Accepted,
        };
        let replayed = Observation {
            operation: op(1, 3),
            snapshot: app_snapshot(1, 120, Some(Target::App(app())), 6, vec![button(1, 10)]),
        };
        let eval = evaluate_post_action(&step, &receipt, &before, &replayed, None, 120);
        assert_eq!(
            eval.result,
            VerificationResult::Mismatch(Mismatch::StaleSnapshot)
        );
        assert_eq!(eval.reason, Some(VerificationReason::ReplayedSnapshot));

        let regressed = Observation {
            operation: op(1, 3),
            snapshot: app_snapshot(2, 120, Some(Target::App(app())), 4, vec![button(1, 10)]),
        };
        let eval = evaluate_post_action(&step, &receipt, &before, &regressed, None, 120);
        assert_eq!(
            eval.result,
            VerificationResult::Mismatch(Mismatch::StaleSnapshot)
        );
        assert_eq!(eval.reason, Some(VerificationReason::RevisionRegression));

        // Post-action out-of-order operation sequence
        let stale_op = Observation {
            operation: op(1, 1),
            snapshot: app_snapshot(2, 120, Some(Target::App(app())), 6, vec![button(1, 10)]),
        };
        let eval = evaluate_post_action(&step, &receipt, &before, &stale_op, None, 120);
        assert_eq!(
            eval.result,
            VerificationResult::Mismatch(Mismatch::WrongOperation)
        );
        assert_eq!(eval.reason, Some(VerificationReason::OutOfOrderOperation));
    }

    #[test]
    fn context_drift_and_unexpected_side_effects_are_classified_fail_closed() {
        let field_id = ControlId(nz64(10));
        let sibling_id = ControlId(nz64(11));
        let slot = SlotId(nz64(30));

        // 1. Foreground focus drifts to another target post-action
        let step = WorkflowStep {
            action: Action::App(
                app(),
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
            recovery: RecoveryPolicy::RequestRefocus,
        };
        let before = Observation {
            operation: op(1, 1),
            snapshot: app_snapshot(
                1,
                100,
                Some(Target::App(app())),
                1,
                vec![field(10, 100, true, None), toggle(11, 101, false)],
            ),
        };
        let drifted = Observation {
            operation: op(1, 3),
            snapshot: app_snapshot(
                2,
                150,
                Some(Target::Browser(browser())),
                2,
                vec![field(10, 100, true, Some(slot)), toggle(11, 101, false)],
            ),
        };
        let receipt = DispatchReceipt {
            operation: op(1, 2),
            status: DispatchStatus::Accepted,
        };

        let clock = StepClock::new(150, 0);
        let mut budget = Budget::new(ExecutionBounds::default(), 100).unwrap();
        budget.charge(Charge::StartStep, 100).unwrap();
        let mut adapter = MockApp::new(&clock, [ScriptedRead::Snapshot(drifted.snapshot.clone())]);
        let mut host = VerificationHost {
            port: SurfacePort::App(&mut adapter),
            clock: &clock,
            events: None,
        };
        let mut trace = Vec::new();
        let outcome = verify_after_dispatch(
            &step,
            Window::Input,
            &before,
            &receipt,
            &mut host,
            &mut budget,
            &mut trace,
        );
        assert_eq!(
            outcome.result,
            VerificationResult::Mismatch(Mismatch::ContextDrift)
        );
        assert_eq!(outcome.step_status, StepStatus::OutcomeUnknown);
        assert_eq!(outcome.reason, Some(VerificationReason::NotForeground));
        assert_eq!(
            outcome.suggested_recovery,
            Some(RecoveryPolicy::RequestRefocus)
        );

        // 2. Sibling control unexpectedly mutated during Insert
        let mutated_sibling = Observation {
            operation: op(1, 3),
            snapshot: app_snapshot(
                3,
                160,
                Some(Target::App(app())),
                2,
                vec![field(10, 100, true, Some(slot)), toggle(11, 101, true)],
            ),
        };
        let eval = evaluate_post_action(&step, &receipt, &before, &mutated_sibling, None, 160);
        assert_eq!(
            eval.result,
            VerificationResult::Mismatch(Mismatch::UnexpectedChange)
        );
        assert_eq!(
            eval.side_effects,
            vec![SideEffect::UnexpectedControlMutation(sibling_id)]
        );

        // 3. Background delivery unexpectedly pulls target into foreground
        let bg_step = WorkflowStep {
            action: Action::Browser(
                browser(),
                BrowserAction::Copy {
                    source: field_id,
                    into: slot,
                },
            ),
            delivery: Delivery::Background,
            require: Precondition::Available(field_id),
            expect: Expectation::SlotReady(slot),
            recovery: RecoveryPolicy::RequestCompensation,
        };
        let bg_before = Observation {
            operation: op(1, 1),
            snapshot: browser_snapshot(
                1,
                100,
                1,
                LoadState::Ready,
                Some(Target::App(app())),
                1,
                vec![field(10, 100, false, None)],
            ),
        };
        let mut bg_after_snap = browser_snapshot(
            2,
            120,
            1,
            LoadState::Ready,
            Some(Target::Browser(browser())),
            2,
            vec![field(10, 100, false, None)],
        );
        bg_after_snap.slot_ready = Some(slot);
        let bg_after = Observation {
            operation: op(1, 3),
            snapshot: bg_after_snap,
        };
        let eval = evaluate_post_action(&bg_step, &receipt, &bg_before, &bg_after, None, 120);
        assert_eq!(
            eval.result,
            VerificationResult::Mismatch(Mismatch::UnexpectedChange)
        );
        assert_eq!(
            eval.side_effects,
            vec![SideEffect::UnexpectedForegroundTakeover]
        );
    }

    #[test]
    fn ambiguity_and_effect_uncertainty_are_classified_without_false_verification() {
        // 1. Duplicate ControlId and repeated LabelId ambiguity
        let dup_snap = app_snapshot(
            1,
            100,
            Some(Target::App(app())),
            1,
            vec![button(1, 10), button(1, 10)],
        );
        assert_eq!(
            resolve_unique_label(&dup_snap, LabelId(nz64(10))),
            Err(VerificationResult::Ambiguous)
        );
        let repeated_label_snap = app_snapshot(
            2,
            100,
            Some(Target::App(app())),
            1,
            vec![button(1, 10), button(2, 10)],
        );
        assert_eq!(
            resolve_unique_label(&repeated_label_snap, LabelId(nz64(10))),
            Err(VerificationResult::Ambiguous)
        );

        // 2. Control ID swapped under the same (label, role) post-action -> Ambiguous
        let toggle_id = ControlId(nz64(50));
        let step = WorkflowStep {
            action: Action::App(app(), AppAction::Click(toggle_id)),
            delivery: Delivery::Foreground,
            require: Precondition::Available(toggle_id),
            expect: Expectation::Checked {
                control: toggle_id,
                checked: true,
            },
            recovery: RecoveryPolicy::Clarify,
        };
        let before = Observation {
            operation: op(1, 1),
            snapshot: app_snapshot(
                1,
                100,
                Some(Target::App(app())),
                1,
                vec![toggle(50, 500, false)],
            ),
        };
        let swapped = Observation {
            operation: op(1, 3),
            snapshot: app_snapshot(
                2,
                120,
                Some(Target::App(app())),
                2,
                vec![toggle(51, 500, true)],
            ),
        };
        let accepted = DispatchReceipt {
            operation: op(1, 2),
            status: DispatchStatus::Accepted,
        };
        let eval = evaluate_post_action(&step, &accepted, &before, &swapped, None, 120);
        assert_eq!(eval.result, VerificationResult::Ambiguous);
        assert_eq!(
            eval.reason,
            Some(VerificationReason::ControlIdentityAmbiguous(toggle_id))
        );

        // 3. Uncertain dispatch: specific state transition verifies; unchanged or generic Changed stays OutcomeUnknown
        let uncertain = DispatchReceipt {
            operation: op(1, 2),
            status: DispatchStatus::OutcomeUnknown(AdapterError::Timeout),
        };
        let converged = Observation {
            operation: op(1, 3),
            snapshot: app_snapshot(
                3,
                120,
                Some(Target::App(app())),
                2,
                vec![toggle(50, 500, true)],
            ),
        };
        let eval = evaluate_post_action(&step, &uncertain, &before, &converged, None, 120);
        assert_eq!(eval.result, VerificationResult::Verified);
        assert!(eval.dispatch_uncertain);

        let generic_step = WorkflowStep {
            expect: Expectation::Changed,
            ..step
        };
        let eval = evaluate_post_action(&generic_step, &uncertain, &before, &converged, None, 120);
        assert_eq!(eval.result, VerificationResult::OutcomeUnknown);
        assert_eq!(
            eval.reason,
            Some(VerificationReason::DispatchUncertain(AdapterError::Timeout))
        );

        // Already-checked before + no observable change + uncertain dispatch -> OutcomeUnknown
        let already_checked_before = Observation {
            operation: op(1, 1),
            snapshot: app_snapshot(
                10,
                100,
                Some(Target::App(app())),
                1,
                vec![toggle(50, 500, true)],
            ),
        };
        let unchanged_after = Observation {
            operation: op(1, 3),
            snapshot: app_snapshot(
                11,
                120,
                Some(Target::App(app())),
                1,
                vec![toggle(50, 500, true)],
            ),
        };
        let eval = evaluate_post_action(
            &step,
            &uncertain,
            &already_checked_before,
            &unchanged_after,
            None,
            120,
        );
        assert_eq!(eval.result, VerificationResult::OutcomeUnknown);
    }

    #[test]
    fn cross_step_handoff_and_interruption_preemption_enforce_scope_and_order() {
        let slot = SlotId(nz64(88));
        let source = ControlId(nz64(1));
        let target_field = ControlId(nz64(2));

        let step1 = WorkflowStep {
            action: Action::Browser(browser(), BrowserAction::Copy { source, into: slot }),
            delivery: Delivery::Background,
            require: Precondition::Available(source),
            expect: Expectation::SlotReady(slot),
            recovery: RecoveryPolicy::Halt,
        };
        let step2 = WorkflowStep {
            action: Action::App(
                app(),
                AppAction::Insert {
                    field: target_field,
                    value: slot,
                },
            ),
            delivery: Delivery::Foreground,
            require: Precondition::Focused(target_field),
            expect: Expectation::ValueMatches {
                field: target_field,
                value: slot,
            },
            recovery: RecoveryPolicy::Halt,
        };

        let mut step1_snap = browser_snapshot(
            1,
            100,
            1,
            LoadState::Ready,
            Some(Target::App(app())),
            2,
            vec![field(1, 10, false, None)],
        );
        let step1_missing_slot = Observation {
            operation: op(1, 4),
            snapshot: step1_snap.clone(),
        };
        let step2_pre = Observation {
            operation: op(2, 5),
            snapshot: app_snapshot(
                2,
                130,
                Some(Target::App(app())),
                1,
                vec![field(2, 20, true, None)],
            ),
        };

        let missing =
            check_cross_step_handoff(&step1, &step1_missing_slot, &step2, &step2_pre, 130);
        assert_eq!(
            missing.result,
            VerificationResult::Mismatch(Mismatch::PredicateNotMet)
        );
        assert_eq!(
            missing.reason,
            Some(VerificationReason::SlotHandoffMissing(slot))
        );

        step1_snap.slot_ready = Some(slot);
        let step1_verified = Observation {
            operation: op(1, 4),
            snapshot: step1_snap,
        };
        let ok = check_cross_step_handoff(&step1, &step1_verified, &step2, &step2_pre, 130);
        assert_eq!(ok.result, VerificationResult::Verified);

        // Interruption preemption during verification: Stop aborts immediately before polling
        let clock = StepClock::new(200, 0);
        let mut budget = Budget::new(ExecutionBounds::default(), 100).unwrap();
        budget.charge(Charge::StartStep, 100).unwrap();

        let stop_signal = InterruptionSignal {
            scope: scope(),
            at_ms: 150,
            sequence: 1,
            kind: Interruption::Stop,
        };
        let mut events = MockEvents::new([
            InterruptionSignal {
                scope: scope(),
                at_ms: 120,
                sequence: 0,
                kind: Interruption::Enqueue(UtteranceId(nz64(9))),
            },
            stop_signal,
        ]);
        let receipt = DispatchReceipt {
            operation: op(2, 6),
            status: DispatchStatus::Accepted,
        };
        let mut adapter = MockApp::new(&clock, []);
        let mut host = VerificationHost {
            port: SurfacePort::App(&mut adapter),
            clock: &clock,
            events: Some(&mut events),
        };
        let mut trace = Vec::new();
        let outcome = verify_after_dispatch(
            &step2,
            Window::Input,
            &step2_pre,
            &receipt,
            &mut host,
            &mut budget,
            &mut trace,
        );
        assert_eq!(outcome.result, VerificationResult::OutcomeUnknown);
        assert_eq!(outcome.step_status, StepStatus::OutcomeUnknown);
        assert_eq!(outcome.polls, 0);
        assert_eq!(outcome.interrupted, Some(stop_signal));
        assert!(adapter.requests.is_empty());
    }

    #[test]
    fn rejected_dispatch_and_verify_twice_fail_closed() {
        let btn = ControlId(nz64(1));
        let step = WorkflowStep {
            action: Action::App(app(), AppAction::Click(btn)),
            delivery: Delivery::Foreground,
            require: Precondition::Available(btn),
            expect: Expectation::Changed,
            recovery: RecoveryPolicy::RequestRefocus,
        };
        let before = Observation {
            operation: op(1, 1),
            snapshot: app_snapshot(1, 100, Some(Target::App(app())), 1, vec![button(1, 10)]),
        };
        let rejected = DispatchReceipt {
            operation: op(1, 2),
            status: DispatchStatus::Rejected(AdapterError::FocusChanged),
        };
        let clock = StepClock::new(110, 0);
        let mut budget = Budget::new(ExecutionBounds::default(), 100).unwrap();
        budget.charge(Charge::StartStep, 100).unwrap();
        let mut adapter = MockApp::new(&clock, []);
        let mut host = VerificationHost {
            port: SurfacePort::App(&mut adapter),
            clock: &clock,
            events: None,
        };
        let mut trace = Vec::new();

        let outcome = verify_after_dispatch(
            &step,
            Window::Input,
            &before,
            &rejected,
            &mut host,
            &mut budget,
            &mut trace,
        );
        assert_eq!(
            outcome.result,
            VerificationResult::Mismatch(Mismatch::PredicateNotMet)
        );
        assert_eq!(outcome.step_status, StepStatus::Failed);
        assert_eq!(outcome.polls, 0);
        assert_eq!(
            outcome.suggested_recovery,
            Some(RecoveryPolicy::RequestRefocus)
        );
        assert_eq!(budget.usage().polls, 0);
        assert!(adapter.requests.is_empty());

        // Calling verify_after_dispatch twice in the same step hits BoundViolation::Order
        let accepted = DispatchReceipt {
            operation: op(1, 2),
            status: DispatchStatus::Accepted,
        };
        let mut adapter = MockApp::new(
            &clock,
            [ScriptedRead::Snapshot(app_snapshot(
                2,
                110,
                Some(Target::App(app())),
                2,
                vec![button(1, 10)],
            ))],
        );
        let mut host = VerificationHost {
            port: SurfacePort::App(&mut adapter),
            clock: &clock,
            events: None,
        };
        let first = verify_after_dispatch(
            &step,
            Window::Input,
            &before,
            &accepted,
            &mut host,
            &mut budget,
            &mut trace,
        );
        assert_eq!(first.result, VerificationResult::Verified);

        let second = verify_after_dispatch(
            &step,
            Window::Input,
            &before,
            &accepted,
            &mut host,
            &mut budget,
            &mut trace,
        );
        assert_eq!(second.result, VerificationResult::OutcomeUnknown);
        assert_eq!(second.bound_violation, Some(BoundViolation::Order));
    }

    #[test]
    fn launch_window_supports_delayed_foreground_convergence_and_enforces_4500ms_cap() {
        let step = WorkflowStep {
            action: Action::App(app(), AppAction::FocusWindow),
            delivery: Delivery::Foreground,
            require: Precondition::InScope,
            expect: Expectation::Foreground,
            recovery: RecoveryPolicy::RequestRefocus,
        };
        let before = Observation {
            operation: op(1, 1),
            snapshot: app_snapshot(1, 100, Some(Target::Browser(browser())), 1, vec![]),
        };
        let receipt = DispatchReceipt {
            operation: op(1, 2),
            status: DispatchStatus::Accepted,
        };

        // Converges at +3_000 ms (> INPUT_MS 1_800 ms, within LAUNCH_MS 4_500 ms)
        let clock = StepClock::new(100, 0);
        let mut budget = Budget::new(ExecutionBounds::default(), 100).unwrap();
        budget.charge(Charge::StartStep, 100).unwrap();
        let mut adapter = MockApp::new(
            &clock,
            [
                ScriptedRead::AdvanceAndSnapshot(
                    1_500,
                    app_snapshot(2, 1_600, Some(Target::Browser(browser())), 1, vec![]),
                ),
                ScriptedRead::AdvanceAndSnapshot(
                    1_500,
                    app_snapshot(3, 3_100, Some(Target::App(app())), 2, vec![]),
                ),
            ],
        );
        let mut host = VerificationHost {
            port: SurfacePort::App(&mut adapter),
            clock: &clock,
            events: None,
        };
        let mut trace = Vec::new();
        let ok = verify_after_dispatch(
            &step,
            Window::Launch,
            &before,
            &receipt,
            &mut host,
            &mut budget,
            &mut trace,
        );
        assert_eq!(ok.result, VerificationResult::Verified);
        assert_eq!(ok.step_status, StepStatus::Verified);
        assert_eq!(ok.polls, 2);

        // Times out at +4_500 ms
        let clock = StepClock::new(100, 0);
        let mut budget = Budget::new(ExecutionBounds::default(), 100).unwrap();
        budget.charge(Charge::StartStep, 100).unwrap();
        let mut adapter = MockApp::new(
            &clock,
            [ScriptedRead::AdvanceAndSnapshot(
                4_500,
                app_snapshot(4, 4_600, Some(Target::Browser(browser())), 1, vec![]),
            )],
        );
        let mut host = VerificationHost {
            port: SurfacePort::App(&mut adapter),
            clock: &clock,
            events: None,
        };
        let mut trace = Vec::new();
        let timed_out = verify_after_dispatch(
            &step,
            Window::Launch,
            &before,
            &receipt,
            &mut host,
            &mut budget,
            &mut trace,
        );
        assert_eq!(timed_out.result, VerificationResult::OutcomeUnknown);
        assert_eq!(
            timed_out.bound_violation,
            Some(BoundViolation::VerificationTimeout)
        );
    }

    #[test]
    fn consecutive_poll_replay_wrong_op_navigation_failure_and_role_guards() {
        // 1. Consecutive poll replay detected inside verify_after_dispatch
        let btn = ControlId(nz64(1));
        let click_step = WorkflowStep {
            action: Action::App(app(), AppAction::Click(btn)),
            delivery: Delivery::Foreground,
            require: Precondition::Available(btn),
            expect: Expectation::Changed,
            recovery: RecoveryPolicy::Reobserve,
        };
        let before = Observation {
            operation: op(1, 1),
            snapshot: app_snapshot(1, 100, Some(Target::App(app())), 1, vec![button(1, 10)]),
        };
        let receipt = DispatchReceipt {
            operation: op(1, 2),
            status: DispatchStatus::Accepted,
        };
        let clock = StepClock::new(110, 0);
        let mut budget = Budget::new(ExecutionBounds::default(), 100).unwrap();
        budget.charge(Charge::StartStep, 100).unwrap();
        let unchanged = app_snapshot(2, 110, Some(Target::App(app())), 1, vec![button(1, 10)]);
        let mut adapter = MockApp::new(
            &clock,
            [
                ScriptedRead::Snapshot(unchanged.clone()),
                ScriptedRead::Snapshot(unchanged),
            ],
        );
        let mut host = VerificationHost {
            port: SurfacePort::App(&mut adapter),
            clock: &clock,
            events: None,
        };
        let mut trace = Vec::new();
        let replay_outcome = verify_after_dispatch(
            &click_step,
            Window::Input,
            &before,
            &receipt,
            &mut host,
            &mut budget,
            &mut trace,
        );
        assert_eq!(
            replay_outcome.result,
            VerificationResult::Mismatch(Mismatch::StaleSnapshot)
        );
        assert_eq!(
            replay_outcome.reason,
            Some(VerificationReason::ReplayedSnapshot)
        );
        assert_eq!(replay_outcome.polls, 2);

        // 2. Misbehaving adapter returns wrong OperationId during verification
        let clock = StepClock::new(110, 0);
        let mut budget = Budget::new(ExecutionBounds::default(), 100).unwrap();
        budget.charge(Charge::StartStep, 100).unwrap();
        let mut adapter = MockApp::new(
            &clock,
            [ScriptedRead::Raw(Observation {
                operation: op(1, 99),
                snapshot: app_snapshot(3, 110, Some(Target::App(app())), 2, vec![button(1, 10)]),
            })],
        );
        let mut host = VerificationHost {
            port: SurfacePort::App(&mut adapter),
            clock: &clock,
            events: None,
        };
        let mut trace = Vec::new();
        let wrong_op = verify_after_dispatch(
            &click_step,
            Window::Input,
            &before,
            &receipt,
            &mut host,
            &mut budget,
            &mut trace,
        );
        assert_eq!(
            wrong_op.result,
            VerificationResult::Mismatch(Mismatch::WrongOperation)
        );
        assert_eq!(
            wrong_op.reason,
            Some(VerificationReason::OutOfOrderOperation)
        );

        // 3. Browser navigation failure (LoadState::Failed) and wrong-page navigation side effect
        let p1 = PageId(nz64(1));
        let p2 = PageId(nz64(2));
        let p3 = PageId(nz64(3));
        let nav_step = WorkflowStep {
            action: Action::Browser(browser(), BrowserAction::Navigate(p2)),
            delivery: Delivery::Foreground,
            require: Precondition::AtPage(p1),
            expect: Expectation::PageReady(p2),
            recovery: RecoveryPolicy::Halt,
        };
        let nav_before = Observation {
            operation: op(1, 1),
            snapshot: browser_snapshot(
                1,
                100,
                1,
                LoadState::Ready,
                Some(Target::Browser(browser())),
                1,
                vec![],
            ),
        };
        let nav_failed = Observation {
            operation: op(1, 3),
            snapshot: browser_snapshot(
                2,
                150,
                2,
                LoadState::Failed,
                Some(Target::Browser(browser())),
                2,
                vec![],
            ),
        };
        let eval_fail =
            evaluate_post_action(&nav_step, &receipt, &nav_before, &nav_failed, None, 150);
        assert_eq!(
            eval_fail.result,
            VerificationResult::Mismatch(Mismatch::PredicateNotMet)
        );
        assert_eq!(eval_fail.reason, Some(VerificationReason::PageLoadFailed));

        let nav_wrong_page = Observation {
            operation: op(1, 3),
            snapshot: browser_snapshot(
                3,
                150,
                3,
                LoadState::Ready,
                Some(Target::Browser(browser())),
                2,
                vec![],
            ),
        };
        let eval_wrong =
            evaluate_post_action(&nav_step, &receipt, &nav_before, &nav_wrong_page, None, 150);
        assert_eq!(
            eval_wrong.result,
            VerificationResult::Mismatch(Mismatch::UnexpectedChange)
        );
        assert_eq!(
            eval_wrong.side_effects,
            vec![SideEffect::UnexpectedNavigation {
                expected: Some(p2),
                actual: p3,
            }]
        );

        // 4. Multiple focused controls -> Ambiguous; non-editable role -> ControlRoleMismatch
        let slot = SlotId(nz64(42));
        let insert_step = WorkflowStep {
            action: Action::App(
                app(),
                AppAction::Insert {
                    field: ControlId(nz64(1)),
                    value: slot,
                },
            ),
            delivery: Delivery::Foreground,
            require: Precondition::Focused(ControlId(nz64(1))),
            expect: Expectation::ValueMatches {
                field: ControlId(nz64(1)),
                value: slot,
            },
            recovery: RecoveryPolicy::Halt,
        };
        let multi_focus = Observation {
            operation: op(1, 1),
            snapshot: app_snapshot(
                10,
                100,
                Some(Target::App(app())),
                1,
                vec![field(1, 10, true, None), field(2, 11, true, None)],
            ),
        };
        let report = check_precondition(&insert_step, scope(), &multi_focus, 100);
        assert_eq!(report.result, VerificationResult::Ambiguous);
        assert_eq!(
            report.reason,
            Some(VerificationReason::MultipleFocusedControls)
        );

        let mut focused_button = button(1, 10);
        focused_button.focused = true;
        let wrong_role = Observation {
            operation: op(1, 1),
            snapshot: app_snapshot(11, 100, Some(Target::App(app())), 1, vec![focused_button]),
        };
        let report = check_precondition(&insert_step, scope(), &wrong_role, 100);
        assert_eq!(
            report.result,
            VerificationResult::Mismatch(Mismatch::UnavailableControl)
        );
        assert_eq!(
            report.reason,
            Some(VerificationReason::ControlRoleMismatch {
                control: ControlId(nz64(1)),
                role: Role::Button,
            })
        );

        // 5. SurfacePort mismatch fails closed with OutOfScope; transient read retry succeeds
        let mut budget = Budget::new(ExecutionBounds::default(), 100).unwrap();
        budget.charge(Charge::StartStep, 100).unwrap();
        let mut app_adapter = MockApp::new(&clock, []);
        let mut host = VerificationHost {
            port: SurfacePort::App(&mut app_adapter),
            clock: &clock,
            events: None,
        };
        let mut trace = Vec::new();
        let err = capture_observation(
            scope(),
            nz16(1),
            Target::Browser(browser()),
            RecoveryPolicy::Halt,
            &mut host,
            &mut budget,
            &mut trace,
        )
        .unwrap_err();
        assert_eq!(err, ObservationError::Adapter(AdapterError::OutOfScope));

        let mut retry_adapter = MockApp::new(
            &clock,
            [
                ScriptedRead::Error(AdapterError::Transient),
                ScriptedRead::Snapshot(app_snapshot(
                    20,
                    110,
                    Some(Target::App(app())),
                    1,
                    vec![button(1, 10)],
                )),
            ],
        );
        let mut host = VerificationHost {
            port: SurfacePort::App(&mut retry_adapter),
            clock: &clock,
            events: None,
        };
        let recovered = capture_observation(
            scope(),
            nz16(1),
            Target::App(app()),
            RecoveryPolicy::RetryRead,
            &mut host,
            &mut budget,
            &mut trace,
        )
        .unwrap();
        assert_eq!(recovered.snapshot.id, SnapshotId(nz64(20)));
        assert_eq!(budget.usage().step_retries, 1);
    }

    #[test]
    fn revalidation_rejects_state_changes_and_already_ticked_toggle_and_allows_dictated_handoff() {
        let toggle_id = ControlId(nz64(50));
        let field_id = ControlId(nz64(51));
        let btn_id = ControlId(nz64(52));
        let slot = SlotId(nz64(701));

        let click_toggle = WorkflowStep {
            action: Action::App(app(), AppAction::Click(toggle_id)),
            delivery: Delivery::Foreground,
            require: Precondition::Available(toggle_id),
            expect: Expectation::Checked {
                control: toggle_id,
                checked: true,
            },
            recovery: RecoveryPolicy::Halt,
        };
        let click_btn = WorkflowStep {
            action: Action::App(app(), AppAction::Click(btn_id)),
            delivery: Delivery::Foreground,
            require: Precondition::Available(btn_id),
            expect: Expectation::Changed,
            recovery: RecoveryPolicy::Halt,
        };

        let approved_snap = app_snapshot(
            1,
            100,
            Some(Target::App(app())),
            1,
            vec![
                toggle(50, 500, false),
                field(51, 501, false, None),
                button(52, 502),
            ],
        );

        // 1. Revision increase alone invalidates approval (e.g., title/document/field text edit).
        let rev_bumped = Observation {
            operation: op(1, 2),
            snapshot: app_snapshot(
                2,
                110,
                Some(Target::App(app())),
                2,
                vec![
                    toggle(50, 500, false),
                    field(51, 501, false, None),
                    button(52, 502),
                ],
            ),
        };
        let r =
            revalidate_before_dispatch(&click_btn, scope(), &approved_snap, &rev_bumped, 110, true);
        assert_eq!(
            r.result,
            VerificationResult::Mismatch(Mismatch::UnexpectedChange)
        );
        assert_eq!(
            r.reason,
            Some(VerificationReason::StateChangedSinceApproval)
        );

        // 2. Checkbox checked change invalidates approval even without a revision bump.
        let checked_changed = Observation {
            operation: op(1, 2),
            snapshot: app_snapshot(
                3,
                110,
                Some(Target::App(app())),
                1,
                vec![
                    toggle(50, 500, true),
                    field(51, 501, false, None),
                    button(52, 502),
                ],
            ),
        };
        let r = revalidate_before_dispatch(
            &click_toggle,
            scope(),
            &approved_snap,
            &checked_changed,
            110,
            true,
        );
        assert_eq!(
            r.result,
            VerificationResult::Mismatch(Mismatch::UnexpectedChange)
        );
        assert_eq!(
            r.reason,
            Some(VerificationReason::StateChangedSinceApproval)
        );

        // 3. Field value_matches change invalidates approval even without a revision bump.
        let value_changed = Observation {
            operation: op(1, 2),
            snapshot: app_snapshot(
                4,
                110,
                Some(Target::App(app())),
                1,
                vec![
                    toggle(50, 500, false),
                    field(51, 501, false, Some(slot)),
                    button(52, 502),
                ],
            ),
        };
        let r = revalidate_before_dispatch(
            &click_btn,
            scope(),
            &approved_snap,
            &value_changed,
            110,
            true,
        );
        assert_eq!(
            r.result,
            VerificationResult::Mismatch(Mismatch::UnexpectedChange)
        );
        assert_eq!(
            r.reason,
            Some(VerificationReason::StateChangedSinceApproval)
        );

        // 4. Another control's enabled state change invalidates approval.
        let mut disabled_field = field(51, 501, false, None);
        disabled_field.enabled = false;
        let enabled_changed = Observation {
            operation: op(1, 2),
            snapshot: app_snapshot(
                5,
                110,
                Some(Target::App(app())),
                1,
                vec![toggle(50, 500, false), disabled_field, button(52, 502)],
            ),
        };
        let r = revalidate_before_dispatch(
            &click_btn,
            scope(),
            &approved_snap,
            &enabled_changed,
            110,
            true,
        );
        assert_eq!(
            r.result,
            VerificationResult::Mismatch(Mismatch::UnexpectedChange)
        );
        assert_eq!(
            r.reason,
            Some(VerificationReason::StateChangedSinceApproval)
        );

        // 5. Target control disabled + revision bump preserves UnavailableControl reason.
        let mut disabled_toggle = toggle(50, 500, false);
        disabled_toggle.enabled = false;
        let target_disabled = Observation {
            operation: op(1, 2),
            snapshot: app_snapshot(
                6,
                110,
                Some(Target::App(app())),
                2,
                vec![
                    disabled_toggle,
                    field(51, 501, false, None),
                    button(52, 502),
                ],
            ),
        };
        let r = revalidate_before_dispatch(
            &click_toggle,
            scope(),
            &approved_snap,
            &target_disabled,
            110,
            true,
        );
        assert_eq!(
            r.result,
            VerificationResult::Mismatch(Mismatch::UnavailableControl)
        );
        assert_eq!(
            r.reason,
            Some(VerificationReason::ControlUnavailable(toggle_id))
        );

        // 6. Pre-action check refuses to click a toggle that is already in the desired checked state.
        let already_ticked = check_precondition(&click_toggle, scope(), &checked_changed, 110);
        assert_eq!(
            already_ticked.result,
            VerificationResult::Mismatch(Mismatch::PredicateNotMet)
        );
        assert_eq!(
            already_ticked.reason,
            Some(VerificationReason::ToggleAlreadyInTargetState(toggle_id))
        );

        // 7. Cross-step handoff allows dictated text after FocusField (not produced by prev_step).
        let focus_step = WorkflowStep {
            action: Action::App(app(), AppAction::FocusField(field_id)),
            delivery: Delivery::Foreground,
            require: Precondition::Available(field_id),
            expect: Expectation::Focused(field_id),
            recovery: RecoveryPolicy::Halt,
        };
        let dictated_step = WorkflowStep {
            action: Action::App(
                app(),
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
        };
        let focus_verified = Observation {
            operation: op(1, 2),
            snapshot: app_snapshot(
                7,
                100,
                Some(Target::App(app())),
                2,
                vec![field(51, 501, true, None)],
            ),
        };
        let dictated_pre = Observation {
            operation: op(2, 3),
            snapshot: app_snapshot(
                8,
                110,
                Some(Target::App(app())),
                2,
                vec![field(51, 501, true, None)],
            ),
        };
        let handoff = check_cross_step_handoff(
            &focus_step,
            &focus_verified,
            &dictated_step,
            &dictated_pre,
            110,
        );
        assert_eq!(handoff.result, VerificationResult::Verified);

        // 8. Control focus change without revision bump invalidates approval before dispatch.
        let focus_moved = Observation {
            operation: op(1, 2),
            snapshot: app_snapshot(
                9,
                110,
                Some(Target::App(app())),
                1,
                vec![
                    toggle(50, 500, false),
                    field(51, 501, true, None),
                    button(52, 502),
                ],
            ),
        };
        let r = revalidate_before_dispatch(
            &click_btn,
            scope(),
            &approved_snap,
            &focus_moved,
            110,
            true,
        );
        assert_eq!(
            r.result,
            VerificationResult::Mismatch(Mismatch::UnexpectedChange)
        );
        assert_eq!(
            r.reason,
            Some(VerificationReason::StateChangedSinceApproval)
        );

        // 9. Slot readiness change without revision bump invalidates approval before dispatch.
        let mut slot_changed_snap = app_snapshot(
            10,
            110,
            Some(Target::App(app())),
            1,
            vec![
                toggle(50, 500, false),
                field(51, 501, false, None),
                button(52, 502),
            ],
        );
        slot_changed_snap.slot_ready = Some(slot);
        let slot_changed = Observation {
            operation: op(1, 2),
            snapshot: slot_changed_snap,
        };
        let r = revalidate_before_dispatch(
            &click_btn,
            scope(),
            &approved_snap,
            &slot_changed,
            110,
            true,
        );
        assert_eq!(
            r.result,
            VerificationResult::Mismatch(Mismatch::UnexpectedChange)
        );
        assert_eq!(
            r.reason,
            Some(VerificationReason::StateChangedSinceApproval)
        );

        // 10. Replayed SnapshotId before dispatch is rejected as StaleSnapshot / ReplayedSnapshot.
        let replayed = Observation {
            operation: op(1, 2),
            snapshot: approved_snap.clone(),
        };
        let r =
            revalidate_before_dispatch(&click_btn, scope(), &approved_snap, &replayed, 110, true);
        assert_eq!(
            r.result,
            VerificationResult::Mismatch(Mismatch::StaleSnapshot)
        );
        assert_eq!(r.reason, Some(VerificationReason::ReplayedSnapshot));
    }
}
