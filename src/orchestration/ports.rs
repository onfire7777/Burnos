//! Narrow, object-safe ports for deterministic hosts. Calls represent single
//! bounded exchanges, not loops. A host must enforce the absolute deadlines,
//! check generation at the effect boundary and discard late callbacks.
use super::{
    AdapterError, AppAction, AppContext, BrowserAction, BrowserContext, Delivery, DispatchStatus,
    Observation, OperationId, ReviewId, Scope, SnapshotId, Target, UtteranceId,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObserveRequest<T> {
    pub operation: OperationId,
    pub target: T,
    pub deadline_ms: u64,
}

pub const REVIEW_MS: u64 = 30_000;

/// A reference to an owner-held review, NOT a grant. Only the desktop owner
/// can consume a fresh, single-use review for the exact operation, snapshot,
/// action (including slot contents), delivery mode and target. Recheck all of
/// these and the native identity immediately before input. Never replay.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DispatchRequest<T, A> {
    pub operation: OperationId,
    pub target: T,
    pub action: A,
    pub delivery: Delivery,
    pub expected_snapshot: SnapshotId,
    pub review: ReviewId,
    pub proposed_ms: u64,
    pub deadline_ms: u64,
}

impl<T, A> DispatchRequest<T, A> {
    /// Timing gate only. A shorter owner expiry always wins.
    pub fn within_window(&self, now_ms: u64) -> bool {
        now_ms < self.deadline_ms
            && now_ms
                .checked_sub(self.proposed_ms)
                .is_some_and(|age| age < REVIEW_MS)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DispatchReceipt {
    pub operation: OperationId,
    pub status: DispatchStatus,
}

/// Observe only the specified session, tab and reviewed origin. Return faults
/// rather than switching tabs implicitly, following a redirect or exposing private data.
pub trait BrowserAdapter {
    fn observe(
        &mut self,
        request: &ObserveRequest<BrowserContext>,
    ) -> Result<Observation, AdapterError>;
    fn dispatch(
        &mut self,
        request: &DispatchRequest<BrowserContext, BrowserAction>,
    ) -> DispatchReceipt;
}

/// No desktop-wide fallback. Fail closed on protected or unknown focus, excessive
/// control counts and unprovable identity. Never promote background input to foreground.
pub trait DesktopAppAdapter {
    fn observe(
        &mut self,
        request: &ObserveRequest<AppContext>,
    ) -> Result<Observation, AdapterError>;
    fn dispatch(&mut self, request: &DispatchRequest<AppContext, AppAction>) -> DispatchReceipt;
}

/// Monotonic milliseconds from the same epoch as signals and observations.
/// Scheduling and clock advancement belong to the host, not a polling loop.
pub trait Clock {
    fn now_ms(&self) -> u64;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Interruption {
    Stop,
    Cancel,
    Pause,
    Resume,
    BargeIn(UtteranceId),
    Retarget {
        utterance: UtteranceId,
        target: Target,
    },
    Steer(UtteranceId),
    Enqueue(UtteranceId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InterruptionSignal {
    pub scope: Scope,
    pub at_ms: u64,
    pub sequence: u64,
    pub kind: Interruption,
}

impl InterruptionSignal {
    /// Lowest key first among *all ready* signals. Sequence breaks ties.
    pub fn priority_key(&self) -> (u8, u64, u64) {
        let rank = match self.kind {
            Interruption::Stop => 0,
            Interruption::Cancel => 1,
            _ => 2,
        };
        (rank, self.at_ms, self.sequence)
    }

    /// Accept this signal for `current`, or None when it is stale. Stop and
    /// cancel end the whole run, so one sent just before a pause or redirect
    /// advanced the generation still applies. Everything else must match exactly.
    pub fn for_run(mut self, current: Scope) -> Option<Self> {
        if matches!(self.kind, Interruption::Stop | Interruption::Cancel)
            && self.scope.owner == current.owner
            && self.scope.workflow == current.workflow
        {
            self.scope = current;
        }
        (self.scope == current).then_some(self)
    }

    /// Invalidate outstanding callbacks, not the run's budget. None means stale
    /// scope or overflow: never dispatch. A next scope does not imply a resume;
    /// stop/cancel are terminal. Pending steering is not an immediate redirect.
    pub fn next_scope(&self, mut current: Scope) -> Option<Scope> {
        if current != self.scope {
            return None;
        }
        match self.kind {
            Interruption::Stop
            | Interruption::Cancel
            | Interruption::Pause
            | Interruption::BargeIn(_)
            | Interruption::Retarget { .. } => {
                current.generation = current.generation.checked_add(1)?;
            }
            Interruption::Resume | Interruption::Steer(_) | Interruption::Enqueue(_) => {}
        }
        Some(current)
    }
}

/// Pop at most one ready signal without blocking, ordered by `priority_key`.
/// Bound every drain by remaining transitions; never wait for an empty queue.
pub trait EventSource {
    fn poll_signal(&mut self, now_ms: u64) -> Option<InterruptionSignal>;
}
