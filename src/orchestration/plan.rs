//! Plans reference immutable, owner-scoped entries, never utterance text, URLs,
//! native handles, field values, selectors or executable strings.
use super::{BoundViolation, Budget, ExecutionBounds, MAX_STEPS};
use serde::{Deserialize, Serialize, de};
use std::{marker::PhantomData, num::NonZeroU64};

macro_rules! handles {
    ($($id:ident),+ $(,)?) => {$(
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $id(pub NonZeroU64);
    )+};
}
handles!(
    OwnerId,
    WorkflowId,
    UtteranceId,
    AppId,
    ProcessId,
    WindowId,
    SessionId,
    TabId,
    OriginId,
    PageId,
    ControlId,
    SlotId,
    SnapshotId,
    ReviewId,
    LabelId
);

/// Every lookup, callback and pending effect belongs to this exact generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scope {
    pub owner: OwnerId,
    pub workflow: WorkflowId,
    pub generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowIntent {
    pub scope: Scope,
    pub utterance: UtteranceId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppContext {
    pub app: AppId,
    pub process: ProcessId,
    pub window: WindowId,
}

/// An already scoped tab. New origins require a new target and review.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserContext {
    pub session: SessionId,
    pub tab: TabId,
    pub origin: OriginId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Target {
    Browser(BrowserContext),
    App(AppContext),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    Foreground,
    /// Failure never implies permission to take the foreground.
    Background,
}

/// Slots are scoped, immutable handoffs, not a clipboard. The owner must
/// separately establish direct user provenance and public text for a fill.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum BrowserAction {
    SelectTab,
    Navigate(PageId),
    Click(ControlId),
    Fill { field: ControlId, value: SlotId },
    Copy { source: ControlId, into: SlotId },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum AppAction {
    FocusWindow,
    FocusField(ControlId),
    Click(ControlId),
    Insert { field: ControlId, value: SlotId },
    Copy { source: ControlId, into: SlotId },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Observe(Target),
    Browser(BrowserContext, BrowserAction),
    App(AppContext, AppAction),
}

impl Action {
    pub fn target(self) -> Target {
        match self {
            Self::Observe(target) => target,
            Self::Browser(tab, _) => Target::Browser(tab),
            Self::App(window, _) => Target::App(window),
        }
    }
}

/// Additional constraint; never replaces mandatory freshness, scope, focus,
/// protected-field, identity and owner checks at the action boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Precondition {
    InScope,
    Foreground,
    Available(ControlId),
    Focused(ControlId),
    AtPage(PageId),
}

/// Observable predicates only. A change cannot prove a remote save or submission.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Expectation {
    Foreground,
    PageReady(PageId),
    Changed,
    Available(ControlId),
    Focused(ControlId),
    Checked { control: ControlId, checked: bool },
    ValueMatches { field: ControlId, value: SlotId },
    SlotReady(SlotId),
}

/// Refocus and compensation are new proposals, never implied approvals.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryPolicy {
    Halt,
    Clarify,
    Reobserve,
    RetryRead,
    RequestRefocus,
    RequestCompensation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowStep {
    pub action: Action,
    pub delivery: Delivery,
    pub require: Precondition,
    pub expect: Expectation,
    pub recovery: RecoveryPolicy,
}

impl WorkflowStep {
    fn compatible(&self) -> bool {
        if matches!(self.action.target(), Target::App(_))
            && (matches!(self.require, Precondition::AtPage(_))
                || matches!(self.expect, Expectation::PageReady(_)))
        {
            return false;
        }
        if self.delivery == Delivery::Background
            && (matches!(
                self.action,
                Action::App(_, AppAction::FocusWindow | AppAction::FocusField(_))
                    | Action::Browser(_, BrowserAction::SelectTab)
            ) || matches!(self.expect, Expectation::Foreground))
        {
            return false;
        }
        match self.action {
            Action::App(_, AppAction::Copy { into, .. })
            | Action::Browser(_, BrowserAction::Copy { into, .. }) => {
                self.expect == Expectation::SlotReady(into)
            }
            Action::App(_, AppAction::Insert { field, value }) => {
                self.require == Precondition::Focused(field)
                    && self.expect == Expectation::ValueMatches { field, value }
            }
            Action::Browser(_, BrowserAction::Fill { field, value }) => {
                matches!(self.require, Precondition::Available(id) | Precondition::Focused(id) if id == field)
                    && self.expect == Expectation::ValueMatches { field, value }
            }
            Action::Browser(_, BrowserAction::Navigate(page)) => {
                self.expect == Expectation::PageReady(page)
            }
            Action::App(_, AppAction::FocusWindow)
            | Action::Browser(_, BrowserAction::SelectTab) => {
                self.expect == Expectation::Foreground
            }
            Action::App(_, AppAction::FocusField(control)) => {
                self.expect == Expectation::Focused(control)
            }
            _ => true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowPlan {
    pub intent: WorkflowIntent,
    pub bounds: ExecutionBounds,
    #[serde(deserialize_with = "bounded::<{ MAX_STEPS as usize }, _, _>")]
    pub steps: Vec<WorkflowStep>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanError {
    Bounds(BoundViolation),
    StepCount,
    /// One-based position in the spoken plan.
    IncompatibleStep(u16),
}

impl WorkflowPlan {
    /// Structural admission only. Keep the admitted plan immutable; do not
    /// restart its budget on pause, clarification, redirect or recovery.
    pub fn start(&self, now_ms: u64) -> Result<Budget, PlanError> {
        let budget = Budget::new(self.bounds, now_ms).map_err(PlanError::Bounds)?;
        if self.steps.is_empty() || self.steps.len() > usize::from(self.bounds.max_steps) {
            return Err(PlanError::StepCount);
        }
        for (index, step) in (1u16..).zip(&self.steps) {
            if !step.compatible() {
                return Err(PlanError::IncompatibleStep(index));
            }
        }
        Ok(budget)
    }
}

// Stop during decoding rather than allocating an arbitrary vector first. Ignore
// untrusted size hints. Both element types are fixed-size, nonrecursive records.
pub(super) fn bounded<'de, const N: usize, T: Deserialize<'de>, D: de::Deserializer<'de>>(
    input: D,
) -> Result<Vec<T>, D::Error> {
    struct Rows<T, const N: usize>(PhantomData<T>);
    impl<'de, T: Deserialize<'de>, const N: usize> de::Visitor<'de> for Rows<T, N> {
        type Value = Vec<T>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "at most {N} rows")
        }
        fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<T>, A::Error> {
            let mut rows = Vec::new();
            while let Some(item) = seq.next_element()? {
                if rows.len() == N {
                    return Err(de::Error::invalid_length(N + 1, &self));
                }
                rows.push(item);
            }
            Ok(rows)
        }
    }
    input.deserialize_seq(Rows::<T, N>(PhantomData))
}
