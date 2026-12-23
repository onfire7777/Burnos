#![forbid(unsafe_code)]

use crate::support::orchestration::{
    browser::{
        BrowserDeferredMutation, BrowserSession, BrowserSessionConfig, FakeBrowserAdapter,
        PageDefinition,
    },
    clock::{DeterministicClock, DeterministicEventSource},
    desktop::{AppDeferredMutation, AppWindow, AppWindowConfig, FakeDesktopAppAdapter},
};
use burnos::orchestration::{
    Action, AdapterError, AppAction, AppContext, AppId, BrowserAction, BrowserContext, ControlId,
    ControlState, Delivery, DispatchReceipt, DispatchRequest, DispatchStatus, InterruptionSignal,
    LabelId, LoadState, OperationId, OriginId, PageId, ProcessId, REVIEW_MS, ReviewId, SessionId,
    SlotId, SnapshotId, TabId, Target, WindowId,
};
use serde::{Deserialize, Serialize};
use std::{cell::RefCell, collections::BTreeMap, num::NonZeroU64, rc::Rc};

pub type AppContextKey = (AppId, ProcessId, WindowId);

pub fn app_key(ctx: AppContext) -> AppContextKey {
    (ctx.app, ctx.process, ctx.window)
}

pub fn nz(n: u64) -> NonZeroU64 {
    NonZeroU64::new(n).expect("fixture identifier must be non-zero")
}

/// Fixture-only virtual clipboard. Contents never enter snapshots or traces.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VirtualClipboard {
    text: Option<String>,
    source: Option<Target>,
    revision: u64,
}

impl VirtualClipboard {
    pub fn write(&mut self, text: String, source: Option<Target>) {
        self.text = Some(text);
        self.source = source;
        self.revision = self.revision.saturating_add(1);
    }

    pub fn text(&self) -> Option<&str> {
        self.text.as_deref()
    }

    pub fn source(&self) -> Option<Target> {
        self.source
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }
}

/// Owner-held review record. Single-use and bound to exact dispatch fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReviewBinding {
    pub operation: OperationId,
    pub target: Target,
    pub action: Action,
    pub delivery: Delivery,
    pub expected_snapshot: SnapshotId,
    pub proposed_ms: u64,
    pub expires_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ReviewClaim {
    pub operation: OperationId,
    pub target: Target,
    pub action: Action,
    pub delivery: Delivery,
    pub expected_snapshot: SnapshotId,
    pub review: ReviewId,
    pub proposed_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ReviewRecord {
    pub binding: ReviewBinding,
    pub consumed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FaultSurface {
    BrowserObserve,
    BrowserDispatch,
    AppObserve,
    AppDispatch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FocusTheftTiming {
    BeforeObserve,
    BeforeDispatch,
    DuringDispatch,
    AfterDispatch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultTrigger {
    NextObserve {
        target: Option<Target>,
    },
    NextDispatch {
        target: Option<Target>,
    },
    OnOperation(OperationId),
    OnCallIndex {
        surface: FaultSurface,
        call_index: u64,
    },
    OnBrowserAction {
        context: Option<BrowserContext>,
        action: Option<BrowserAction>,
    },
    OnAppAction {
        context: Option<AppContext>,
        action: Option<AppAction>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultEffect {
    DelayConvergence {
        delay_ms: u64,
    },
    ReturnStaleObservation {
        age_ms: u64,
    },
    DriftAfterObserve {
        bump_revision: bool,
        hide_control: Option<ControlId>,
        disable_control: Option<ControlId>,
    },
    StealFocus {
        to: Option<Target>,
        timing: FocusTheftTiming,
    },
    RejectObserve(AdapterError),
    RejectDispatch(AdapterError),
    OutcomeUnknownDispatch {
        error: AdapterError,
        apply_effect_anyway: bool,
    },
    TriggerInterruption {
        signal: InterruptionSignal,
        offset_ms: u64,
        dispatch_outcome: Option<DispatchStatus>,
    },
    BrowserOriginRedirect {
        new_origin: OriginId,
        new_page: PageId,
    },
    ActivateProtectedField,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FaultRule {
    pub id: u64,
    pub trigger: FaultTrigger,
    pub remaining: u32,
    pub effect: FaultEffect,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FaultTraceKind {
    DelayConvergence,
    ReturnStaleObservation,
    DriftAfterObserve,
    StealFocus,
    RejectObserve(AdapterError),
    RejectDispatch(AdapterError),
    OutcomeUnknownDispatch(AdapterError),
    TriggerInterruption,
    BrowserOriginRedirect,
    ActivateProtectedField,
}

impl FaultEffect {
    pub(crate) fn trace_kind(&self) -> FaultTraceKind {
        match *self {
            Self::DelayConvergence { .. } => FaultTraceKind::DelayConvergence,
            Self::ReturnStaleObservation { .. } => FaultTraceKind::ReturnStaleObservation,
            Self::DriftAfterObserve { .. } => FaultTraceKind::DriftAfterObserve,
            Self::StealFocus { .. } => FaultTraceKind::StealFocus,
            Self::RejectObserve(err) => FaultTraceKind::RejectObserve(err),
            Self::RejectDispatch(err) => FaultTraceKind::RejectDispatch(err),
            Self::OutcomeUnknownDispatch { error, .. } => {
                FaultTraceKind::OutcomeUnknownDispatch(error)
            }
            Self::TriggerInterruption { .. } => FaultTraceKind::TriggerInterruption,
            Self::BrowserOriginRedirect { .. } => FaultTraceKind::BrowserOriginRedirect,
            Self::ActivateProtectedField => FaultTraceKind::ActivateProtectedField,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScheduledEffect {
    CompleteBrowserLoad {
        context: BrowserContext,
        page: PageId,
        outcome: LoadState,
    },
    ApplyBrowserMutation {
        context: BrowserContext,
        mutation: BrowserDeferredMutation,
    },
    CompleteAppLaunch {
        context: AppContext,
        focus: bool,
    },
    ApplyAppMutation {
        context: AppContext,
        mutation: AppDeferredMutation,
    },
    SetFocus {
        to: Option<Target>,
    },
    SetAppProtectedFocus {
        context: AppContext,
        protected: bool,
    },
    SetBrowserProtectedFocus {
        context: BrowserContext,
        protected: bool,
    },
    MutateTabDrift {
        context: BrowserContext,
        bump_revision: bool,
        hide_control: Option<ControlId>,
        disable_control: Option<ControlId>,
    },
    MutateAppDrift {
        context: AppContext,
        bump_revision: bool,
        hide_control: Option<ControlId>,
        disable_control: Option<ControlId>,
    },
    CompleteSlotHandoff {
        target: Target,
        slot: SlotId,
        text: String,
        mirror_clipboard: bool,
    },
    EmitSignal(InterruptionSignal),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduledTraceKind {
    CompleteBrowserLoad,
    ApplyBrowserMutation,
    CompleteAppLaunch,
    ApplyAppMutation,
    SetFocus,
    SetAppProtectedFocus,
    SetBrowserProtectedFocus,
    MutateTabDrift,
    MutateAppDrift,
    CompleteSlotHandoff,
    EmitSignal,
}

impl ScheduledEffect {
    fn trace_kind(&self) -> ScheduledTraceKind {
        match self {
            Self::CompleteBrowserLoad { .. } => ScheduledTraceKind::CompleteBrowserLoad,
            Self::ApplyBrowserMutation { .. } => ScheduledTraceKind::ApplyBrowserMutation,
            Self::CompleteAppLaunch { .. } => ScheduledTraceKind::CompleteAppLaunch,
            Self::ApplyAppMutation { .. } => ScheduledTraceKind::ApplyAppMutation,
            Self::SetFocus { .. } => ScheduledTraceKind::SetFocus,
            Self::SetAppProtectedFocus { .. } => ScheduledTraceKind::SetAppProtectedFocus,
            Self::SetBrowserProtectedFocus { .. } => ScheduledTraceKind::SetBrowserProtectedFocus,
            Self::MutateTabDrift { .. } => ScheduledTraceKind::MutateTabDrift,
            Self::MutateAppDrift { .. } => ScheduledTraceKind::MutateAppDrift,
            Self::CompleteSlotHandoff { .. } => ScheduledTraceKind::CompleteSlotHandoff,
            Self::EmitSignal(_) => ScheduledTraceKind::EmitSignal,
        }
    }
}

/// Content-free deterministic trace entry. Contains only typed IDs, enums, and timestamps.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum TraceEntry {
    ObserveBrowser {
        operation: OperationId,
        target: BrowserContext,
        at_ms: u64,
        snapshot: Option<SnapshotId>,
        error: Option<AdapterError>,
    },
    DispatchBrowser {
        operation: OperationId,
        target: BrowserContext,
        action: BrowserAction,
        delivery: Delivery,
        expected_snapshot: SnapshotId,
        at_ms: u64,
        status: DispatchStatus,
    },
    ObserveApp {
        operation: OperationId,
        target: AppContext,
        at_ms: u64,
        snapshot: Option<SnapshotId>,
        error: Option<AdapterError>,
    },
    DispatchApp {
        operation: OperationId,
        target: AppContext,
        action: AppAction,
        delivery: Delivery,
        expected_snapshot: SnapshotId,
        at_ms: u64,
        status: DispatchStatus,
    },
    SignalPolled {
        signal: InterruptionSignal,
        at_ms: u64,
    },
    ScheduledApplied {
        seq: u64,
        at_ms: u64,
        kind: ScheduledTraceKind,
    },
    FaultTriggered {
        rule_id: u64,
        at_ms: u64,
        kind: FaultTraceKind,
    },
    FocusChanged {
        from: Option<Target>,
        to: Option<Target>,
        at_ms: u64,
    },
}

/// Content-free browser tab summary for deterministic replay comparison.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserTabSummary {
    pub context: BrowserContext,
    pub page: PageId,
    pub load: LoadState,
    pub revision: u64,
    pub protected_focus: bool,
    pub closed: bool,
    pub slot_ready: Option<SlotId>,
    pub controls: Vec<ControlState>,
}

/// Content-free app window summary for deterministic replay comparison.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppWindowSummary {
    pub context: AppContext,
    pub running: bool,
    pub permission_granted: bool,
    pub identity_verified: bool,
    pub protected_focus: bool,
    pub revision: u64,
    pub slot_ready: Option<SlotId>,
    pub dirty: bool,
    pub saved_count: u64,
    pub sent_count: u64,
    pub controls: Vec<ControlState>,
}

/// Content-free world state snapshot for replay verification.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorldStateSummary {
    pub now_ms: u64,
    pub active: Option<Target>,
    pub browser_tabs: Vec<BrowserTabSummary>,
    pub app_windows: Vec<AppWindowSummary>,
    pub ready_slots: Vec<SlotId>,
    pub clipboard_revision: u64,
    pub pending_scheduled: usize,
    pub pending_signals: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplaySummary {
    pub state: WorldStateSummary,
    pub trace: Vec<TraceEntry>,
    pub digest: String,
}

pub(crate) struct SimCore {
    pub now_ms: u64,
    pub next_snapshot_id: u64,
    pub next_review_id: u64,
    pub next_scheduled_seq: u64,
    pub next_signal_seq: u64,
    pub next_fault_rule_id: u64,
    pub active: Option<Target>,
    pub call_counts: BTreeMap<FaultSurface, u64>,
    pub browser_sessions: BTreeMap<SessionId, BrowserSession>,
    pub browser_pages: BTreeMap<PageId, PageDefinition>,
    pub browser_origins: BTreeMap<OriginId, String>,
    pub app_windows: BTreeMap<AppContextKey, AppWindow>,
    pub labels: BTreeMap<LabelId, String>,
    pub slots: BTreeMap<SlotId, String>,
    pub virtual_clipboard: VirtualClipboard,
    pub reviews: BTreeMap<ReviewId, ReviewRecord>,
    pub scheduled: BTreeMap<(u64, u64), ScheduledEffect>,
    pub signals: Vec<InterruptionSignal>,
    pub faults: Vec<FaultRule>,
    pub trace: Vec<TraceEntry>,
}

impl SimCore {
    pub(crate) fn new(start_ms: u64) -> Self {
        Self {
            now_ms: start_ms,
            next_snapshot_id: 1,
            next_review_id: 1,
            next_scheduled_seq: 1,
            next_signal_seq: 1,
            next_fault_rule_id: 1,
            active: None,
            call_counts: BTreeMap::new(),
            browser_sessions: BTreeMap::new(),
            browser_pages: BTreeMap::new(),
            browser_origins: BTreeMap::new(),
            app_windows: BTreeMap::new(),
            labels: BTreeMap::new(),
            slots: BTreeMap::new(),
            virtual_clipboard: VirtualClipboard::default(),
            reviews: BTreeMap::new(),
            scheduled: BTreeMap::new(),
            signals: Vec::new(),
            faults: Vec::new(),
            trace: Vec::new(),
        }
    }

    pub(crate) fn alloc_snapshot_id(&mut self) -> SnapshotId {
        let id = SnapshotId(nz(self.next_snapshot_id));
        self.next_snapshot_id = self
            .next_snapshot_id
            .checked_add(1)
            .expect("snapshot id overflow");
        id
    }

    pub(crate) fn alloc_review_id(&mut self) -> ReviewId {
        let id = ReviewId(nz(self.next_review_id));
        self.next_review_id = self
            .next_review_id
            .checked_add(1)
            .expect("review id overflow");
        id
    }

    pub(crate) fn next_call_index(&mut self, surface: FaultSurface) -> u64 {
        let entry = self.call_counts.entry(surface).or_insert(0);
        *entry = entry.checked_add(1).expect("call count overflow");
        *entry
    }

    pub(crate) fn set_focus(&mut self, to: Option<Target>) {
        if self.active != to {
            let from = self.active;
            self.active = to;
            self.trace.push(TraceEntry::FocusChanged {
                from,
                to,
                at_ms: self.now_ms,
            });
        }
    }

    pub(crate) fn schedule_effect(&mut self, at_ms: u64, effect: ScheduledEffect) -> u64 {
        let seq = self.next_scheduled_seq;
        self.next_scheduled_seq = self
            .next_scheduled_seq
            .checked_add(1)
            .expect("scheduled seq overflow");
        self.scheduled.insert((at_ms, seq), effect);
        seq
    }

    pub(crate) fn push_signal(&mut self, mut signal: InterruptionSignal) -> InterruptionSignal {
        if signal.sequence == 0 {
            signal.sequence = self.next_signal_seq;
            self.next_signal_seq = self
                .next_signal_seq
                .checked_add(1)
                .expect("signal seq overflow");
        } else if signal.sequence >= self.next_signal_seq {
            self.next_signal_seq = signal.sequence.saturating_add(1);
        }
        self.signals.push(signal);
        signal
    }

    pub(crate) fn write_slot(&mut self, slot: SlotId, text: String) -> Result<(), AdapterError> {
        if let Some(existing) = self.slots.get(&slot) {
            if existing != &text {
                return Err(AdapterError::Unsupported);
            }
            return Ok(());
        }
        self.slots.insert(slot, text);
        Ok(())
    }

    pub(crate) fn matching_slot(&self, text: &str) -> Option<SlotId> {
        self.slots
            .iter()
            .find_map(|(slot_id, slot_val)| (slot_val == text).then_some(*slot_id))
    }

    pub(crate) fn validate_and_consume_review(
        &mut self,
        claim: ReviewClaim,
    ) -> Result<(), AdapterError> {
        let now_ms = self.now_ms;
        let Some(record) = self.reviews.get_mut(&claim.review) else {
            return Err(AdapterError::ReviewInvalid);
        };
        if record.consumed {
            return Err(AdapterError::ReviewInvalid);
        }
        let b = record.binding;
        if now_ms >= b.expires_ms {
            record.consumed = true;
            return Err(AdapterError::ReviewInvalid);
        }
        if b.operation != claim.operation
            || b.target != claim.target
            || b.action != claim.action
            || b.delivery != claim.delivery
            || b.expected_snapshot != claim.expected_snapshot
            || b.proposed_ms != claim.proposed_ms
        {
            return Err(AdapterError::ReviewInvalid);
        }
        record.consumed = true;
        Ok(())
    }

    pub(crate) fn take_matching_faults(
        &mut self,
        surface: FaultSurface,
        call_index: u64,
        operation: OperationId,
        target: Target,
        action: Option<Action>,
    ) -> Vec<(u64, FaultEffect)> {
        let mut fired = Vec::new();
        let is_observe = matches!(
            surface,
            FaultSurface::BrowserObserve | FaultSurface::AppObserve
        );
        for rule in &mut self.faults {
            if rule.remaining == 0 {
                continue;
            }
            let matches = match rule.trigger {
                FaultTrigger::NextObserve { target: filter } => {
                    is_observe && filter.is_none_or(|t| t == target)
                }
                FaultTrigger::NextDispatch { target: filter } => {
                    !is_observe && filter.is_none_or(|t| t == target)
                }
                FaultTrigger::OnOperation(op) => op == operation,
                FaultTrigger::OnCallIndex {
                    surface: s,
                    call_index: idx,
                } => s == surface && idx == call_index,
                FaultTrigger::OnBrowserAction {
                    context: ctx_filter,
                    action: act_filter,
                } => {
                    if let (Target::Browser(ctx), Some(Action::Browser(_, act))) = (target, action)
                    {
                        ctx_filter.is_none_or(|c| c == ctx) && act_filter.is_none_or(|a| a == act)
                    } else {
                        false
                    }
                }
                FaultTrigger::OnAppAction {
                    context: ctx_filter,
                    action: act_filter,
                } => {
                    if let (Target::App(ctx), Some(Action::App(_, act))) = (target, action) {
                        ctx_filter.is_none_or(|c| c == ctx) && act_filter.is_none_or(|a| a == act)
                    } else {
                        false
                    }
                }
            };
            if matches {
                rule.remaining -= 1;
                fired.push((rule.id, rule.effect));
            }
        }
        for &(rule_id, effect) in &fired {
            self.trace.push(TraceEntry::FaultTriggered {
                rule_id,
                at_ms: self.now_ms,
                kind: effect.trace_kind(),
            });
        }
        fired
    }

    pub(crate) fn process_due_scheduled(&mut self, up_to_ms: u64) {
        loop {
            let next_key = match self.scheduled.keys().next().copied() {
                Some((at_ms, seq)) if at_ms <= up_to_ms => (at_ms, seq),
                _ => break,
            };
            let effect = self
                .scheduled
                .remove(&next_key)
                .expect("scheduled key must exist");
            let (at_ms, seq) = next_key;
            if at_ms > self.now_ms {
                self.now_ms = at_ms;
            }
            let kind = effect.trace_kind();
            self.apply_scheduled_effect(effect);
            self.trace
                .push(TraceEntry::ScheduledApplied { seq, at_ms, kind });
        }
        if up_to_ms > self.now_ms {
            self.now_ms = up_to_ms;
        }
    }

    fn apply_scheduled_effect(&mut self, effect: ScheduledEffect) {
        match effect {
            ScheduledEffect::CompleteBrowserLoad {
                context,
                page,
                outcome,
            } => {
                let page_def = self.browser_pages.get(&page).cloned();
                if let Some(session) = self.browser_sessions.get_mut(&context.session)
                    && let Some(tab) = session.tabs.get_mut(&context.tab)
                {
                    tab.page = page;
                    tab.load = outcome;
                    if outcome == LoadState::Ready
                        && let Some(def) = page_def
                    {
                        tab.controls = def.elements;
                    } else if outcome == LoadState::Failed {
                        tab.controls.clear();
                    }
                    tab.revision = tab.revision.saturating_add(1);
                }
            }
            ScheduledEffect::ApplyBrowserMutation { context, mutation } => {
                self.apply_browser_deferred(context, mutation);
            }
            ScheduledEffect::CompleteAppLaunch { context, focus } => {
                if let Some(win) = self.app_windows.get_mut(&app_key(context)) {
                    win.running = true;
                    win.revision = win.revision.saturating_add(1);
                }
                if focus {
                    self.set_focus(Some(Target::App(context)));
                }
            }
            ScheduledEffect::ApplyAppMutation { context, mutation } => {
                self.apply_app_deferred(context, mutation);
            }
            ScheduledEffect::SetFocus { to } => {
                self.set_focus(to);
            }
            ScheduledEffect::SetAppProtectedFocus { context, protected } => {
                if let Some(win) = self.app_windows.get_mut(&app_key(context)) {
                    win.protected_focus = protected;
                    win.revision = win.revision.saturating_add(1);
                }
            }
            ScheduledEffect::SetBrowserProtectedFocus { context, protected } => {
                if let Some(session) = self.browser_sessions.get_mut(&context.session)
                    && let Some(tab) = session.tabs.get_mut(&context.tab)
                {
                    tab.protected_focus = protected;
                    tab.revision = tab.revision.saturating_add(1);
                }
            }
            ScheduledEffect::MutateTabDrift {
                context,
                bump_revision,
                hide_control,
                disable_control,
            } => {
                if let Some(session) = self.browser_sessions.get_mut(&context.session)
                    && let Some(tab) = session.tabs.get_mut(&context.tab)
                {
                    if let Some(cid) = hide_control {
                        tab.controls.retain(|c| c.control != cid);
                    }
                    if let Some(cid) = disable_control
                        && let Some(ctrl) = tab.controls.iter_mut().find(|c| c.control == cid)
                    {
                        ctrl.enabled = false;
                    }
                    if bump_revision {
                        tab.revision = tab.revision.saturating_add(1);
                    }
                }
            }
            ScheduledEffect::MutateAppDrift {
                context,
                bump_revision,
                hide_control,
                disable_control,
            } => {
                if let Some(win) = self.app_windows.get_mut(&app_key(context)) {
                    if let Some(cid) = hide_control {
                        win.controls.retain(|c| c.control != cid);
                    }
                    if let Some(cid) = disable_control
                        && let Some(ctrl) = win.controls.iter_mut().find(|c| c.control == cid)
                    {
                        ctrl.enabled = false;
                    }
                    if bump_revision {
                        win.revision = win.revision.saturating_add(1);
                    }
                }
            }
            ScheduledEffect::CompleteSlotHandoff {
                target,
                slot,
                text,
                mirror_clipboard,
            } => {
                if self.write_slot(slot, text.clone()).is_ok() {
                    if mirror_clipboard {
                        self.virtual_clipboard.write(text, Some(target));
                    }
                    match target {
                        Target::Browser(ctx) => {
                            if let Some(session) = self.browser_sessions.get_mut(&ctx.session)
                                && let Some(tab) = session.tabs.get_mut(&ctx.tab)
                            {
                                tab.last_slot_ready = Some(slot);
                                tab.revision = tab.revision.saturating_add(1);
                            }
                        }
                        Target::App(ctx) => {
                            if let Some(win) = self.app_windows.get_mut(&app_key(ctx)) {
                                win.last_slot_ready = Some(slot);
                                win.revision = win.revision.saturating_add(1);
                            }
                        }
                    }
                }
            }
            ScheduledEffect::EmitSignal(signal) => {
                self.push_signal(signal);
            }
        }
    }

    pub(crate) fn state_summary(&self) -> WorldStateSummary {
        let mut browser_tabs = Vec::new();
        for session in self.browser_sessions.values() {
            for tab in session.tabs.values() {
                browser_tabs.push(BrowserTabSummary {
                    context: tab.context(),
                    page: tab.page,
                    load: tab.load,
                    revision: tab.revision,
                    protected_focus: tab.protected_focus,
                    closed: tab.closed,
                    slot_ready: tab.last_slot_ready,
                    controls: tab.to_control_states(&self.slots),
                });
            }
        }
        let mut app_windows = Vec::new();
        for win in self.app_windows.values() {
            app_windows.push(AppWindowSummary {
                context: win.context,
                running: win.running,
                permission_granted: win.permission_granted,
                identity_verified: win.identity_verified,
                protected_focus: win.protected_focus,
                revision: win.revision,
                slot_ready: win.last_slot_ready,
                dirty: win.state.is_dirty(),
                saved_count: win.state.saved_count(),
                sent_count: win.state.sent_count(),
                controls: win.to_control_states(&self.slots),
            });
        }
        WorldStateSummary {
            now_ms: self.now_ms,
            active: self.active,
            browser_tabs,
            app_windows,
            ready_slots: self.slots.keys().copied().collect(),
            clipboard_revision: self.virtual_clipboard.revision(),
            pending_scheduled: self.scheduled.len(),
            pending_signals: self.signals.len(),
        }
    }
}

/// Shared deterministic host connecting fake browser, multi-app desktop, clock,
/// scheduler, event source, scoped slots, virtual clipboard, and fault hooks.
#[derive(Clone)]
pub struct FixtureWorld {
    pub(crate) core: Rc<RefCell<SimCore>>,
}

impl FixtureWorld {
    pub fn new(start_ms: u64) -> Self {
        Self {
            core: Rc::new(RefCell::new(SimCore::new(start_ms))),
        }
    }

    pub fn clock(&self) -> DeterministicClock {
        DeterministicClock {
            core: Rc::clone(&self.core),
        }
    }

    pub fn events(&self) -> DeterministicEventSource {
        DeterministicEventSource {
            core: Rc::clone(&self.core),
        }
    }

    pub fn browser(&self) -> FakeBrowserAdapter {
        FakeBrowserAdapter {
            core: Rc::clone(&self.core),
        }
    }

    pub fn desktop(&self) -> FakeDesktopAppAdapter {
        FakeDesktopAppAdapter {
            core: Rc::clone(&self.core),
        }
    }

    pub fn register_label(&self, label: LabelId, text: impl Into<String>) {
        self.core.borrow_mut().labels.insert(label, text.into());
    }

    pub fn label_text(&self, label: LabelId) -> Option<String> {
        self.core.borrow().labels.get(&label).cloned()
    }

    pub fn register_origin(&self, origin: OriginId, url: impl Into<String>) {
        self.core
            .borrow_mut()
            .browser_origins
            .insert(origin, url.into());
    }

    pub fn origin_url(&self, origin: OriginId) -> Option<String> {
        self.core.borrow().browser_origins.get(&origin).cloned()
    }

    pub fn register_page(&self, page: PageDefinition) {
        self.core.borrow_mut().browser_pages.insert(page.page, page);
    }

    pub fn page_url(&self, page: PageId) -> Option<String> {
        self.core
            .borrow()
            .browser_pages
            .get(&page)
            .map(|p| p.url.clone())
    }

    pub fn add_browser_session(&self, config: BrowserSessionConfig) {
        let mut core = self.core.borrow_mut();
        let session = BrowserSession::from_config(config, &core.browser_pages);
        core.browser_sessions.insert(session.id, session);
    }

    pub fn add_app_window(&self, config: AppWindowConfig) {
        let mut core = self.core.borrow_mut();
        let win = AppWindow::from_config(config);
        core.app_windows.insert(app_key(win.context), win);
    }

    pub fn set_active_target(&self, target: Option<Target>) {
        self.core.borrow_mut().set_focus(target);
    }

    pub fn active_browser_tab(&self, session: SessionId) -> Option<TabId> {
        self.core
            .borrow()
            .browser_sessions
            .get(&session)
            .and_then(|s| s.active_tab)
    }

    pub fn active_target(&self) -> Option<Target> {
        self.core.borrow().active
    }

    pub fn put_slot(&self, slot: SlotId, text: impl Into<String>) {
        self.core.borrow_mut().slots.insert(slot, text.into());
    }

    pub fn slot_text(&self, slot: SlotId) -> Option<String> {
        self.core.borrow().slots.get(&slot).cloned()
    }

    pub fn set_virtual_clipboard(&self, text: impl Into<String>, source: Option<Target>) {
        self.core
            .borrow_mut()
            .virtual_clipboard
            .write(text.into(), source);
    }

    pub fn virtual_clipboard_text(&self) -> Option<String> {
        self.core
            .borrow()
            .virtual_clipboard
            .text()
            .map(ToOwned::to_owned)
    }

    pub fn virtual_clipboard_source(&self) -> Option<Target> {
        self.core.borrow().virtual_clipboard.source()
    }

    /// Owner-side handoff from the fixture virtual clipboard into an immutable slot.
    pub fn handoff_clipboard_to_slot(&self, slot: SlotId) -> Result<(), AdapterError> {
        let mut core = self.core.borrow_mut();
        let Some(text) = core.virtual_clipboard.text().map(ToOwned::to_owned) else {
            return Err(AdapterError::Unavailable);
        };
        core.write_slot(slot, text)
    }

    pub fn issue_review(&self, binding: ReviewBinding) -> ReviewId {
        let mut core = self.core.borrow_mut();
        let id = core.alloc_review_id();
        core.reviews.insert(
            id,
            ReviewRecord {
                binding,
                consumed: false,
            },
        );
        id
    }

    /// Issue a fresh single-use review bound to a browser dispatch request.
    pub fn review_browser_dispatch(
        &self,
        operation: OperationId,
        target: BrowserContext,
        action: BrowserAction,
        delivery: Delivery,
        expected_snapshot: SnapshotId,
        deadline_ms: u64,
    ) -> DispatchRequest<BrowserContext, BrowserAction> {
        let proposed_ms = self.core.borrow().now_ms;
        let review = self.issue_review(ReviewBinding {
            operation,
            target: Target::Browser(target),
            action: Action::Browser(target, action),
            delivery,
            expected_snapshot,
            proposed_ms,
            expires_ms: proposed_ms.saturating_add(REVIEW_MS),
        });
        DispatchRequest {
            operation,
            target,
            action,
            delivery,
            expected_snapshot,
            review,
            proposed_ms,
            deadline_ms,
        }
    }

    /// Issue a fresh single-use review bound to an app dispatch request.
    pub fn review_app_dispatch(
        &self,
        operation: OperationId,
        target: AppContext,
        action: AppAction,
        delivery: Delivery,
        expected_snapshot: SnapshotId,
        deadline_ms: u64,
    ) -> DispatchRequest<AppContext, AppAction> {
        let proposed_ms = self.core.borrow().now_ms;
        let review = self.issue_review(ReviewBinding {
            operation,
            target: Target::App(target),
            action: Action::App(target, action),
            delivery,
            expected_snapshot,
            proposed_ms,
            expires_ms: proposed_ms.saturating_add(REVIEW_MS),
        });
        DispatchRequest {
            operation,
            target,
            action,
            delivery,
            expected_snapshot,
            review,
            proposed_ms,
            deadline_ms,
        }
    }

    pub fn inject_fault(&self, trigger: FaultTrigger, effect: FaultEffect) -> u64 {
        self.inject_fault_times(trigger, 1, effect)
    }

    pub fn inject_fault_times(
        &self,
        trigger: FaultTrigger,
        remaining: u32,
        effect: FaultEffect,
    ) -> u64 {
        let mut core = self.core.borrow_mut();
        let id = core.next_fault_rule_id;
        core.next_fault_rule_id = core
            .next_fault_rule_id
            .checked_add(1)
            .expect("fault id overflow");
        core.faults.push(FaultRule {
            id,
            trigger,
            remaining,
            effect,
        });
        id
    }

    pub fn schedule(&self, at_ms: u64, effect: ScheduledEffect) -> u64 {
        self.core.borrow_mut().schedule_effect(at_ms, effect)
    }

    pub fn app_field_value(&self, ctx: AppContext, control: ControlId) -> Option<String> {
        let core = self.core.borrow();
        core.app_windows
            .get(&app_key(ctx))?
            .controls
            .iter()
            .find(|c| c.control == control)
            .and_then(|c| c.value.clone())
    }

    pub fn browser_field_value(&self, ctx: BrowserContext, control: ControlId) -> Option<String> {
        let core = self.core.borrow();
        core.browser_sessions
            .get(&ctx.session)?
            .tabs
            .get(&ctx.tab)?
            .controls
            .iter()
            .find(|c| c.control == control)
            .and_then(|c| c.value.clone())
    }

    pub fn app_sent_messages(&self, ctx: AppContext) -> Vec<(String, String)> {
        let core = self.core.borrow();
        core.app_windows
            .get(&app_key(ctx))
            .map(|w| w.state.sent_messages().to_vec())
            .unwrap_or_default()
    }

    pub fn trace(&self) -> Vec<TraceEntry> {
        self.core.borrow().trace.clone()
    }

    pub fn state_summary(&self) -> WorldStateSummary {
        self.core.borrow().state_summary()
    }

    pub fn replay_summary(&self) -> ReplaySummary {
        let state = self.state_summary();
        let trace = self.trace();
        let bytes = serde_json::to_vec(&(&state, &trace)).expect("replay summary serializes");
        let digest = burnos::hash_bytes(&bytes);
        ReplaySummary {
            state,
            trace,
            digest,
        }
    }
}

pub(crate) fn record_browser_dispatch(
    core: &mut SimCore,
    request: &DispatchRequest<BrowserContext, BrowserAction>,
    status: DispatchStatus,
) -> DispatchReceipt {
    core.trace.push(TraceEntry::DispatchBrowser {
        operation: request.operation,
        target: request.target,
        action: request.action,
        delivery: request.delivery,
        expected_snapshot: request.expected_snapshot,
        at_ms: core.now_ms,
        status,
    });
    DispatchReceipt {
        operation: request.operation,
        status,
    }
}

pub(crate) fn record_app_dispatch(
    core: &mut SimCore,
    request: &DispatchRequest<AppContext, AppAction>,
    status: DispatchStatus,
) -> DispatchReceipt {
    core.trace.push(TraceEntry::DispatchApp {
        operation: request.operation,
        target: request.target,
        action: request.action,
        delivery: request.delivery,
        expected_snapshot: request.expected_snapshot,
        at_ms: core.now_ms,
        status,
    });
    DispatchReceipt {
        operation: request.operation,
        status,
    }
}
