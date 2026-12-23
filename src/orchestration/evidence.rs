//! Local, content-free evidence. Never convert a dispatch receipt into proof
//! of a state change, or copy a native snapshot into conversation history.
use super::{
    Action, AppContext, BrowserContext, ControlId, LabelId, PageId, RecoveryPolicy, Scope, SlotId,
    SnapshotId, Target, plan::bounded,
};
use serde::{Deserialize, Serialize};
use std::num::NonZeroU16;

/// Record before dispatch. Sequence is unique within a run (e.g. the charged
/// transition number). Every retry or separate recovery effect gets a new ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperationId {
    pub scope: Scope,
    pub step: NonZeroU16,
    pub sequence: NonZeroU16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoadState {
    Loading,
    Ready,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Surface {
    Browser {
        context: BrowserContext,
        page: PageId,
        load: LoadState,
    },
    App(AppContext),
}

impl Surface {
    pub fn target(self) -> Target {
        match self {
            Self::Browser { context, .. } => Target::Browser(context),
            Self::App(window) => Target::App(window),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Button,
    Link,
    Field,
    Toggle,
    Text,
    Other,
}

/// Public controls in discovery order. Repeated labels are allowed; control
/// identities are unique per snapshot. A truncated preview is not a match.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlState {
    pub control: ControlId,
    pub label: LabelId,
    pub role: Role,
    pub enabled: bool,
    pub focused: bool,
    pub checked: Option<bool>,
    pub value_matches: Option<SlotId>,
}

pub const MAX_CONTROLS: usize = 128;
pub const SNAPSHOT_MS: u64 = 45_000;

/// The actual observed surface and actual active target, not echoes of a request.
/// Revision changes on document, title, field-text or identity changes even with
/// identical labels.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub id: SnapshotId,
    pub captured_ms: u64,
    pub surface: Surface,
    pub active: Option<Target>,
    pub revision: u64,
    pub slot_ready: Option<SlotId>,
    #[serde(deserialize_with = "bounded::<MAX_CONTROLS, _, _>")]
    pub controls: Vec<ControlState>,
}

impl Snapshot {
    /// Age only. A new list or target/control change invalidates it sooner.
    pub fn fresh_at(&self, now_ms: u64) -> bool {
        now_ms
            .checked_sub(self.captured_ms)
            .is_some_and(|age| age < SNAPSHOT_MS)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Observation {
    pub operation: OperationId,
    pub snapshot: Snapshot,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdapterError {
    Unavailable,
    Unsupported,
    Transient,
    PermissionDenied,
    Protected,
    OutOfScope,
    Stale,
    FocusChanged,
    ForegroundRequired,
    ReviewInvalid,
    TooManyControls,
    Cancelled,
    Timeout,
}

impl RecoveryPolicy {
    /// Eligibility only; still charge a retry and check interruption and time.
    /// An uncertain effect may be observed, but never repeated automatically.
    pub fn allows_retry(self, action: Action, fault: AdapterError) -> bool {
        self == Self::RetryRead
            && matches!(action, Action::Observe(_))
            && fault == AdapterError::Transient
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchStatus {
    /// The adapter can establish that no input was sent.
    Rejected(AdapterError),
    Accepted,
    /// Includes timeout or interruption after input might have been sent.
    OutcomeUnknown(AdapterError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mismatch {
    WrongOperation,
    StaleSnapshot,
    ContextDrift,
    UnavailableControl,
    UnexpectedChange,
    PredicateNotMet,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationResult {
    Pending,
    Verified,
    Ambiguous,
    Mismatch(Mismatch),
    OutcomeUnknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Proposed,
    Running,
    Verified,
    Failed,
    OutcomeUnknown,
}

/// One record at a time. The caller owns bounded retention, not this module.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuditEvent {
    pub operation: OperationId,
    pub at_ms: u64,
    pub kind: AuditKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum AuditKind {
    Status(StepStatus),
    Observed(SnapshotId),
    Dispatched(DispatchStatus),
    Verification {
        before: SnapshotId,
        after: SnapshotId,
        result: VerificationResult,
    },
    Recovery(RecoveryPolicy),
    Fault(AdapterError),
    Exhausted(super::BoundViolation),
}
