#![forbid(unsafe_code)]

use crate::support::orchestration::world::{
    FaultEffect, FaultSurface, FocusTheftTiming, ReviewClaim, ScheduledEffect, SimCore, TraceEntry,
    record_browser_dispatch,
};
use burnos::orchestration::{
    Action, AdapterError, BrowserAction, BrowserAdapter, BrowserContext, ControlId, ControlState,
    Delivery, DispatchReceipt, DispatchRequest, DispatchStatus, LabelId, LoadState, MAX_CONTROLS,
    Observation, ObserveRequest, OriginId, PageId, Role, SessionId, SlotId, Snapshot, Surface,
    TabId, Target,
};
use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BrowserClickEffect {
    NoOp,
    ToggleChecked,
    NavigateTo {
        page: PageId,
        delay_ms: Option<u64>,
    },
    SetElementEnabled {
        target: ControlId,
        enabled: bool,
        delay_ms: u64,
    },
    SetElementText {
        target: ControlId,
        text: String,
        delay_ms: u64,
    },
    SpawnElement {
        element: Box<BrowserElement>,
        delay_ms: u64,
    },
    RemoveElement {
        target: ControlId,
        delay_ms: u64,
    },
    SubmitForm {
        required_fields: Vec<ControlId>,
        result_page: Option<PageId>,
        status_control: Option<ControlId>,
        status_text: String,
        delay_ms: u64,
    },
}

/// Simulated DOM/UI control inside a fake browser tab.
/// `value` stays strictly in fixture state and never appears in `ControlState`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrowserElement {
    pub control: ControlId,
    pub label: LabelId,
    pub role: Role,
    pub enabled: bool,
    pub focused: bool,
    pub checked: Option<bool>,
    pub protected: bool,
    pub value: Option<String>,
    pub value_slot: Option<SlotId>,
    pub on_click: BrowserClickEffect,
}

impl BrowserElement {
    pub fn button(control: ControlId, label: LabelId, on_click: BrowserClickEffect) -> Self {
        Self {
            control,
            label,
            role: Role::Button,
            enabled: true,
            focused: false,
            checked: None,
            protected: false,
            value: None,
            value_slot: None,
            on_click,
        }
    }

    pub fn link(control: ControlId, label: LabelId, page: PageId, delay_ms: Option<u64>) -> Self {
        Self {
            control,
            label,
            role: Role::Link,
            enabled: true,
            focused: false,
            checked: None,
            protected: false,
            value: None,
            value_slot: None,
            on_click: BrowserClickEffect::NavigateTo { page, delay_ms },
        }
    }

    pub fn field(control: ControlId, label: LabelId, initial: impl Into<String>) -> Self {
        Self {
            control,
            label,
            role: Role::Field,
            enabled: true,
            focused: false,
            checked: None,
            protected: false,
            value: Some(initial.into()),
            value_slot: None,
            on_click: BrowserClickEffect::NoOp,
        }
    }

    pub fn protected_field(control: ControlId, label: LabelId) -> Self {
        Self {
            control,
            label,
            role: Role::Field,
            enabled: true,
            focused: false,
            checked: None,
            protected: true,
            value: Some(String::new()),
            value_slot: None,
            on_click: BrowserClickEffect::NoOp,
        }
    }

    pub fn toggle(control: ControlId, label: LabelId, checked: bool) -> Self {
        Self {
            control,
            label,
            role: Role::Toggle,
            enabled: true,
            focused: false,
            checked: Some(checked),
            protected: false,
            value: None,
            value_slot: None,
            on_click: BrowserClickEffect::ToggleChecked,
        }
    }

    pub fn text(control: ControlId, label: LabelId, value: impl Into<String>) -> Self {
        Self {
            control,
            label,
            role: Role::Text,
            enabled: true,
            focused: false,
            checked: None,
            protected: false,
            value: Some(value.into()),
            value_slot: None,
            on_click: BrowserClickEffect::NoOp,
        }
    }

    pub(crate) fn to_control_state(&self, slots: &BTreeMap<SlotId, String>) -> ControlState {
        let value_matches = self.value.as_deref().and_then(|val| {
            if let Some(slot) = self.value_slot
                && slots.get(&slot).map(String::as_str) == Some(val)
            {
                return Some(slot);
            }
            slots
                .iter()
                .find_map(|(sid, sval)| (sval == val).then_some(*sid))
        });
        ControlState {
            control: self.control,
            label: self.label,
            role: self.role,
            enabled: self.enabled,
            focused: self.focused,
            checked: self.checked,
            value_matches,
        }
    }
}

/// Fixture-only page definition. `url` and `title` never appear in snapshots or traces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageDefinition {
    pub page: PageId,
    pub origin: OriginId,
    pub url: String,
    pub title: String,
    pub load_delay_ms: u64,
    pub fail_load: bool,
    pub elements: Vec<BrowserElement>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrowserTabConfig {
    pub tab: TabId,
    pub origin: OriginId,
    pub page: PageId,
    pub load: LoadState,
    pub background_supported: bool,
    pub protected_focus: bool,
    pub closed: bool,
    pub override_elements: Option<Vec<BrowserElement>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrowserSessionConfig {
    pub session: SessionId,
    pub available: bool,
    pub permission_granted: bool,
    pub active_tab: Option<TabId>,
    pub tabs: Vec<BrowserTabConfig>,
}

#[derive(Clone, Debug)]
pub(crate) struct BrowserTab {
    pub session: SessionId,
    pub tab: TabId,
    pub origin: OriginId,
    pub page: PageId,
    pub load: LoadState,
    pub revision: u64,
    pub background_supported: bool,
    pub protected_focus: bool,
    pub closed: bool,
    pub controls: Vec<BrowserElement>,
    pub last_snapshot: Option<Snapshot>,
    pub last_slot_ready: Option<SlotId>,
}

impl BrowserTab {
    pub(crate) fn context(&self) -> BrowserContext {
        BrowserContext {
            session: self.session,
            tab: self.tab,
            origin: self.origin,
        }
    }

    pub(crate) fn to_control_states(&self, slots: &BTreeMap<SlotId, String>) -> Vec<ControlState> {
        self.controls
            .iter()
            .map(|c| c.to_control_state(slots))
            .collect()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct BrowserSession {
    pub id: SessionId,
    pub available: bool,
    pub permission_granted: bool,
    pub active_tab: Option<TabId>,
    pub tabs: BTreeMap<TabId, BrowserTab>,
}

impl BrowserSession {
    pub(crate) fn from_config(
        config: BrowserSessionConfig,
        pages: &BTreeMap<PageId, PageDefinition>,
    ) -> Self {
        let mut tabs = BTreeMap::new();
        for t in config.tabs {
            let controls = if let Some(elements) = t.override_elements {
                elements
            } else if t.load == LoadState::Ready {
                pages
                    .get(&t.page)
                    .map(|p| p.elements.clone())
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            tabs.insert(
                t.tab,
                BrowserTab {
                    session: config.session,
                    tab: t.tab,
                    origin: t.origin,
                    page: t.page,
                    load: t.load,
                    revision: 1,
                    background_supported: t.background_supported,
                    protected_focus: t.protected_focus,
                    closed: t.closed,
                    controls,
                    last_snapshot: None,
                    last_slot_ready: None,
                },
            );
        }
        Self {
            id: config.session,
            available: config.available,
            permission_granted: config.permission_granted,
            active_tab: config.active_tab,
            tabs,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BrowserDeferredMutation {
    SelectTab,
    FillField {
        field: ControlId,
        slot: SlotId,
        text: String,
    },
    ToggleChecked {
        control: ControlId,
    },
    SetElementEnabled {
        control: ControlId,
        enabled: bool,
    },
    SetElementText {
        control: ControlId,
        text: String,
    },
    SpawnElement(Box<BrowserElement>),
    RemoveElement(ControlId),
    BumpRevision,
    OriginRedirect {
        new_origin: OriginId,
        new_page: PageId,
    },
}

impl SimCore {
    pub(crate) fn apply_browser_deferred(
        &mut self,
        context: BrowserContext,
        mutation: BrowserDeferredMutation,
    ) {
        match mutation {
            BrowserDeferredMutation::SelectTab => {
                if let Some(session) = self.browser_sessions.get_mut(&context.session)
                    && let Some(tab) = session.tabs.get_mut(&context.tab)
                {
                    session.active_tab = Some(context.tab);
                    tab.revision = tab.revision.saturating_add(1);
                }
                self.set_focus(Some(Target::Browser(context)));
            }
            BrowserDeferredMutation::FillField { field, slot, text } => {
                if let Some(session) = self.browser_sessions.get_mut(&context.session)
                    && let Some(tab) = session.tabs.get_mut(&context.tab)
                {
                    for el in &mut tab.controls {
                        el.focused = el.control == field;
                        if el.control == field {
                            el.value = Some(text.clone());
                            el.value_slot = Some(slot);
                        }
                    }
                    tab.revision = tab.revision.saturating_add(1);
                }
            }
            BrowserDeferredMutation::ToggleChecked { control } => {
                if let Some(session) = self.browser_sessions.get_mut(&context.session)
                    && let Some(tab) = session.tabs.get_mut(&context.tab)
                    && let Some(el) = tab.controls.iter_mut().find(|c| c.control == control)
                {
                    el.checked = Some(!el.checked.unwrap_or(false));
                    tab.revision = tab.revision.saturating_add(1);
                }
            }
            BrowserDeferredMutation::SetElementEnabled { control, enabled } => {
                if let Some(session) = self.browser_sessions.get_mut(&context.session)
                    && let Some(tab) = session.tabs.get_mut(&context.tab)
                    && let Some(el) = tab.controls.iter_mut().find(|c| c.control == control)
                {
                    el.enabled = enabled;
                    tab.revision = tab.revision.saturating_add(1);
                }
            }
            BrowserDeferredMutation::SetElementText { control, text } => {
                if let Some(session) = self.browser_sessions.get_mut(&context.session)
                    && let Some(tab) = session.tabs.get_mut(&context.tab)
                    && let Some(el) = tab.controls.iter_mut().find(|c| c.control == control)
                {
                    el.value = Some(text);
                    el.value_slot = None;
                    tab.revision = tab.revision.saturating_add(1);
                }
            }
            BrowserDeferredMutation::SpawnElement(element) => {
                if let Some(session) = self.browser_sessions.get_mut(&context.session)
                    && let Some(tab) = session.tabs.get_mut(&context.tab)
                {
                    tab.controls.push(*element);
                    tab.revision = tab.revision.saturating_add(1);
                }
            }
            BrowserDeferredMutation::RemoveElement(control) => {
                if let Some(session) = self.browser_sessions.get_mut(&context.session)
                    && let Some(tab) = session.tabs.get_mut(&context.tab)
                {
                    tab.controls.retain(|c| c.control != control);
                    tab.revision = tab.revision.saturating_add(1);
                }
            }
            BrowserDeferredMutation::BumpRevision => {
                if let Some(session) = self.browser_sessions.get_mut(&context.session)
                    && let Some(tab) = session.tabs.get_mut(&context.tab)
                {
                    tab.revision = tab.revision.saturating_add(1);
                }
            }
            BrowserDeferredMutation::OriginRedirect {
                new_origin,
                new_page,
            } => {
                let elements = self
                    .browser_pages
                    .get(&new_page)
                    .map(|p| p.elements.clone())
                    .unwrap_or_default();
                if let Some(session) = self.browser_sessions.get_mut(&context.session)
                    && let Some(tab) = session.tabs.get_mut(&context.tab)
                {
                    tab.origin = new_origin;
                    tab.page = new_page;
                    tab.load = LoadState::Ready;
                    tab.controls = elements;
                    tab.revision = tab.revision.saturating_add(1);
                }
            }
        }
    }
}

/// Deterministic in-memory fake browser conforming to `burnos::orchestration::BrowserAdapter`.
#[derive(Clone)]
pub struct FakeBrowserAdapter {
    pub(crate) core: Rc<RefCell<SimCore>>,
}

impl FakeBrowserAdapter {
    fn check_tab_scope(core: &SimCore, ctx: BrowserContext) -> Result<&BrowserTab, AdapterError> {
        let Some(session) = core.browser_sessions.get(&ctx.session) else {
            return Err(AdapterError::OutOfScope);
        };
        if !session.available {
            return Err(AdapterError::Unavailable);
        }
        if !session.permission_granted {
            return Err(AdapterError::PermissionDenied);
        }
        let Some(tab) = session.tabs.get(&ctx.tab) else {
            return Err(AdapterError::OutOfScope);
        };
        if tab.closed {
            return Err(AdapterError::Unavailable);
        }
        if tab.origin != ctx.origin {
            return Err(AdapterError::OutOfScope);
        }
        if tab.protected_focus {
            return Err(AdapterError::Protected);
        }
        if tab.controls.len() > MAX_CONTROLS {
            return Err(AdapterError::TooManyControls);
        }
        Ok(tab)
    }

    fn execute_browser_action(
        core: &mut SimCore,
        request: &DispatchRequest<BrowserContext, BrowserAction>,
        forced_delay_ms: Option<u64>,
    ) -> Result<(), AdapterError> {
        let now_ms = core.now_ms;
        let ctx = request.target;
        match request.action {
            BrowserAction::SelectTab => {
                if let Some(delay) = forced_delay_ms.filter(|&d| d > 0) {
                    core.schedule_effect(
                        now_ms.saturating_add(delay),
                        ScheduledEffect::ApplyBrowserMutation {
                            context: ctx,
                            mutation: BrowserDeferredMutation::SelectTab,
                        },
                    );
                } else {
                    core.apply_browser_deferred(ctx, BrowserDeferredMutation::SelectTab);
                }
                Ok(())
            }
            BrowserAction::Navigate(page_id) => {
                let Some(def) = core.browser_pages.get(&page_id).cloned() else {
                    return Err(AdapterError::Unavailable);
                };
                if def.origin != ctx.origin {
                    return Err(AdapterError::OutOfScope);
                }
                let delay = forced_delay_ms.unwrap_or(def.load_delay_ms);
                let outcome = if def.fail_load {
                    LoadState::Failed
                } else {
                    LoadState::Ready
                };
                if delay > 0 {
                    if let Some(session) = core.browser_sessions.get_mut(&ctx.session)
                        && let Some(tab) = session.tabs.get_mut(&ctx.tab)
                    {
                        tab.page = page_id;
                        tab.load = LoadState::Loading;
                        tab.controls.clear();
                        tab.revision = tab.revision.saturating_add(1);
                    }
                    core.schedule_effect(
                        now_ms.saturating_add(delay),
                        ScheduledEffect::CompleteBrowserLoad {
                            context: ctx,
                            page: page_id,
                            outcome,
                        },
                    );
                } else if let Some(session) = core.browser_sessions.get_mut(&ctx.session)
                    && let Some(tab) = session.tabs.get_mut(&ctx.tab)
                {
                    tab.page = page_id;
                    tab.load = outcome;
                    tab.controls = if outcome == LoadState::Ready {
                        def.elements
                    } else {
                        Vec::new()
                    };
                    tab.revision = tab.revision.saturating_add(1);
                }
                Ok(())
            }
            BrowserAction::Fill { field, value: slot } => {
                let Some(text) = core.slots.get(&slot).cloned() else {
                    return Err(AdapterError::Unavailable);
                };
                let tab = Self::check_tab_scope(core, ctx)?;
                let Some(el) = tab.controls.iter().find(|c| c.control == field) else {
                    return Err(AdapterError::Stale);
                };
                if el.protected {
                    return Err(AdapterError::Protected);
                }
                if el.role != Role::Field {
                    return Err(AdapterError::Unsupported);
                }
                if !el.enabled {
                    return Err(AdapterError::Unavailable);
                }
                let mutation = BrowserDeferredMutation::FillField { field, slot, text };
                if let Some(delay) = forced_delay_ms.filter(|&d| d > 0) {
                    core.schedule_effect(
                        now_ms.saturating_add(delay),
                        ScheduledEffect::ApplyBrowserMutation {
                            context: ctx,
                            mutation,
                        },
                    );
                } else {
                    core.apply_browser_deferred(ctx, mutation);
                }
                Ok(())
            }
            BrowserAction::Copy { source, into: slot } => {
                let tab = Self::check_tab_scope(core, ctx)?;
                let Some(el) = tab.controls.iter().find(|c| c.control == source) else {
                    return Err(AdapterError::Stale);
                };
                if el.protected {
                    return Err(AdapterError::Protected);
                }
                let Some(text) = el.value.clone() else {
                    return Err(AdapterError::Unsupported);
                };
                if let Some(existing) = core.slots.get(&slot)
                    && existing != &text
                {
                    return Err(AdapterError::Unsupported);
                }
                if let Some(delay) = forced_delay_ms.filter(|&d| d > 0) {
                    core.schedule_effect(
                        now_ms.saturating_add(delay),
                        ScheduledEffect::CompleteSlotHandoff {
                            target: Target::Browser(ctx),
                            slot,
                            text,
                            mirror_clipboard: true,
                        },
                    );
                } else {
                    core.write_slot(slot, text.clone())?;
                    core.virtual_clipboard
                        .write(text, Some(Target::Browser(ctx)));
                    if let Some(session) = core.browser_sessions.get_mut(&ctx.session)
                        && let Some(tab) = session.tabs.get_mut(&ctx.tab)
                    {
                        tab.last_slot_ready = Some(slot);
                        tab.revision = tab.revision.saturating_add(1);
                    }
                }
                Ok(())
            }
            BrowserAction::Click(control_id) => {
                let (click_effect, filled_map) = {
                    let tab = Self::check_tab_scope(core, ctx)?;
                    let Some(el) = tab.controls.iter().find(|c| c.control == control_id) else {
                        return Err(AdapterError::Stale);
                    };
                    if el.protected {
                        return Err(AdapterError::Protected);
                    }
                    if !el.enabled {
                        return Err(AdapterError::Unavailable);
                    }
                    if matches!(el.role, Role::Text | Role::Other) {
                        return Err(AdapterError::Unsupported);
                    }
                    let filled: BTreeMap<ControlId, bool> = tab
                        .controls
                        .iter()
                        .map(|c| (c.control, c.value.as_deref().is_some_and(|v| !v.is_empty())))
                        .collect();
                    (el.on_click.clone(), filled)
                };
                match click_effect {
                    BrowserClickEffect::NoOp => {
                        if let Some(delay) = forced_delay_ms.filter(|&d| d > 0) {
                            core.schedule_effect(
                                now_ms.saturating_add(delay),
                                ScheduledEffect::ApplyBrowserMutation {
                                    context: ctx,
                                    mutation: BrowserDeferredMutation::BumpRevision,
                                },
                            );
                        } else {
                            core.apply_browser_deferred(ctx, BrowserDeferredMutation::BumpRevision);
                        }
                    }
                    BrowserClickEffect::ToggleChecked => {
                        let mutation = BrowserDeferredMutation::ToggleChecked {
                            control: control_id,
                        };
                        if let Some(delay) = forced_delay_ms.filter(|&d| d > 0) {
                            core.schedule_effect(
                                now_ms.saturating_add(delay),
                                ScheduledEffect::ApplyBrowserMutation {
                                    context: ctx,
                                    mutation,
                                },
                            );
                        } else {
                            core.apply_browser_deferred(ctx, mutation);
                        }
                    }
                    BrowserClickEffect::NavigateTo { page, delay_ms } => {
                        let Some(def) = core.browser_pages.get(&page).cloned() else {
                            return Err(AdapterError::Unavailable);
                        };
                        if def.origin != ctx.origin {
                            return Err(AdapterError::OutOfScope);
                        }
                        let effective_delay = forced_delay_ms
                            .unwrap_or_else(|| delay_ms.unwrap_or(def.load_delay_ms));
                        let outcome = if def.fail_load {
                            LoadState::Failed
                        } else {
                            LoadState::Ready
                        };
                        if effective_delay > 0 {
                            if let Some(session) = core.browser_sessions.get_mut(&ctx.session)
                                && let Some(tab) = session.tabs.get_mut(&ctx.tab)
                            {
                                tab.page = page;
                                tab.load = LoadState::Loading;
                                tab.controls.clear();
                                tab.revision = tab.revision.saturating_add(1);
                            }
                            core.schedule_effect(
                                now_ms.saturating_add(effective_delay),
                                ScheduledEffect::CompleteBrowserLoad {
                                    context: ctx,
                                    page,
                                    outcome,
                                },
                            );
                        } else if let Some(session) = core.browser_sessions.get_mut(&ctx.session)
                            && let Some(tab) = session.tabs.get_mut(&ctx.tab)
                        {
                            tab.page = page;
                            tab.load = outcome;
                            tab.controls = if outcome == LoadState::Ready {
                                def.elements
                            } else {
                                Vec::new()
                            };
                            tab.revision = tab.revision.saturating_add(1);
                        }
                    }
                    BrowserClickEffect::SetElementEnabled {
                        target,
                        enabled,
                        delay_ms,
                    } => {
                        let delay = forced_delay_ms.unwrap_or(delay_ms);
                        let mutation = BrowserDeferredMutation::SetElementEnabled {
                            control: target,
                            enabled,
                        };
                        if delay > 0 {
                            core.schedule_effect(
                                now_ms.saturating_add(delay),
                                ScheduledEffect::ApplyBrowserMutation {
                                    context: ctx,
                                    mutation,
                                },
                            );
                        } else {
                            core.apply_browser_deferred(ctx, mutation);
                        }
                    }
                    BrowserClickEffect::SetElementText {
                        target,
                        text,
                        delay_ms,
                    } => {
                        let delay = forced_delay_ms.unwrap_or(delay_ms);
                        let mutation = BrowserDeferredMutation::SetElementText {
                            control: target,
                            text,
                        };
                        if delay > 0 {
                            core.schedule_effect(
                                now_ms.saturating_add(delay),
                                ScheduledEffect::ApplyBrowserMutation {
                                    context: ctx,
                                    mutation,
                                },
                            );
                        } else {
                            core.apply_browser_deferred(ctx, mutation);
                        }
                    }
                    BrowserClickEffect::SpawnElement { element, delay_ms } => {
                        let delay = forced_delay_ms.unwrap_or(delay_ms);
                        let mutation = BrowserDeferredMutation::SpawnElement(element);
                        if delay > 0 {
                            core.schedule_effect(
                                now_ms.saturating_add(delay),
                                ScheduledEffect::ApplyBrowserMutation {
                                    context: ctx,
                                    mutation,
                                },
                            );
                        } else {
                            core.apply_browser_deferred(ctx, mutation);
                        }
                    }
                    BrowserClickEffect::RemoveElement { target, delay_ms } => {
                        let delay = forced_delay_ms.unwrap_or(delay_ms);
                        let mutation = BrowserDeferredMutation::RemoveElement(target);
                        if delay > 0 {
                            core.schedule_effect(
                                now_ms.saturating_add(delay),
                                ScheduledEffect::ApplyBrowserMutation {
                                    context: ctx,
                                    mutation,
                                },
                            );
                        } else {
                            core.apply_browser_deferred(ctx, mutation);
                        }
                    }
                    BrowserClickEffect::SubmitForm {
                        required_fields,
                        result_page,
                        status_control,
                        status_text,
                        delay_ms,
                    } => {
                        for req in &required_fields {
                            if !filled_map.get(req).copied().unwrap_or(false) {
                                return Err(AdapterError::Unavailable);
                            }
                        }
                        let delay = forced_delay_ms.unwrap_or(delay_ms);
                        if let Some(page) = result_page {
                            let Some(def) = core.browser_pages.get(&page).cloned() else {
                                return Err(AdapterError::Unavailable);
                            };
                            if def.origin != ctx.origin {
                                return Err(AdapterError::OutOfScope);
                            }
                            let outcome = if def.fail_load {
                                LoadState::Failed
                            } else {
                                LoadState::Ready
                            };
                            if delay > 0 {
                                if let Some(session) = core.browser_sessions.get_mut(&ctx.session)
                                    && let Some(tab) = session.tabs.get_mut(&ctx.tab)
                                {
                                    tab.page = page;
                                    tab.load = LoadState::Loading;
                                    tab.controls.clear();
                                    tab.revision = tab.revision.saturating_add(1);
                                }
                                core.schedule_effect(
                                    now_ms.saturating_add(delay),
                                    ScheduledEffect::CompleteBrowserLoad {
                                        context: ctx,
                                        page,
                                        outcome,
                                    },
                                );
                            } else if let Some(session) =
                                core.browser_sessions.get_mut(&ctx.session)
                                && let Some(tab) = session.tabs.get_mut(&ctx.tab)
                            {
                                tab.page = page;
                                tab.load = outcome;
                                tab.controls = def.elements;
                                tab.revision = tab.revision.saturating_add(1);
                            }
                        } else if let Some(target_ctrl) = status_control {
                            let mutation = BrowserDeferredMutation::SetElementText {
                                control: target_ctrl,
                                text: status_text,
                            };
                            if delay > 0 {
                                core.schedule_effect(
                                    now_ms.saturating_add(delay),
                                    ScheduledEffect::ApplyBrowserMutation {
                                        context: ctx,
                                        mutation,
                                    },
                                );
                            } else {
                                core.apply_browser_deferred(ctx, mutation);
                            }
                        }
                    }
                }
                Ok(())
            }
        }
    }
}

impl BrowserAdapter for FakeBrowserAdapter {
    fn observe(
        &mut self,
        request: &ObserveRequest<BrowserContext>,
    ) -> Result<Observation, AdapterError> {
        let mut core = self.core.borrow_mut();
        let now_ms = core.now_ms;
        let call_index = core.next_call_index(FaultSurface::BrowserObserve);
        let target = Target::Browser(request.target);

        let faults = core.take_matching_faults(
            FaultSurface::BrowserObserve,
            call_index,
            request.operation,
            target,
            Some(Action::Observe(target)),
        );

        let mut stale_age_ms: Option<u64> = None;
        let mut post_drift: Option<(bool, Option<ControlId>, Option<ControlId>)> = None;

        for (_, effect) in faults {
            match effect {
                FaultEffect::StealFocus {
                    to,
                    timing: FocusTheftTiming::BeforeObserve,
                } => {
                    core.set_focus(to);
                }
                FaultEffect::ActivateProtectedField => {
                    if let Some(session) = core.browser_sessions.get_mut(&request.target.session)
                        && let Some(tab) = session.tabs.get_mut(&request.target.tab)
                    {
                        tab.protected_focus = true;
                        tab.revision = tab.revision.saturating_add(1);
                    }
                }
                FaultEffect::BrowserOriginRedirect {
                    new_origin,
                    new_page,
                } => {
                    core.apply_browser_deferred(
                        request.target,
                        BrowserDeferredMutation::OriginRedirect {
                            new_origin,
                            new_page,
                        },
                    );
                }
                FaultEffect::TriggerInterruption {
                    mut signal,
                    offset_ms,
                    dispatch_outcome,
                } => {
                    signal.at_ms = now_ms.saturating_add(offset_ms);
                    core.push_signal(signal);
                    if matches!(
                        dispatch_outcome,
                        Some(DispatchStatus::Rejected(AdapterError::Cancelled))
                            | Some(DispatchStatus::OutcomeUnknown(AdapterError::Cancelled))
                    ) {
                        core.trace.push(TraceEntry::ObserveBrowser {
                            operation: request.operation,
                            target: request.target,
                            at_ms: now_ms,
                            snapshot: None,
                            error: Some(AdapterError::Cancelled),
                        });
                        return Err(AdapterError::Cancelled);
                    }
                }
                FaultEffect::RejectObserve(err) => {
                    core.trace.push(TraceEntry::ObserveBrowser {
                        operation: request.operation,
                        target: request.target,
                        at_ms: now_ms,
                        snapshot: None,
                        error: Some(err),
                    });
                    return Err(err);
                }
                FaultEffect::ReturnStaleObservation { age_ms } => {
                    stale_age_ms = Some(age_ms);
                }
                FaultEffect::DriftAfterObserve {
                    bump_revision,
                    hide_control,
                    disable_control,
                } => {
                    post_drift = Some((bump_revision, hide_control, disable_control));
                }
                _ => {}
            }
        }

        if now_ms >= request.deadline_ms {
            core.trace.push(TraceEntry::ObserveBrowser {
                operation: request.operation,
                target: request.target,
                at_ms: now_ms,
                snapshot: None,
                error: Some(AdapterError::Timeout),
            });
            return Err(AdapterError::Timeout);
        }

        let snapshot_data = match Self::check_tab_scope(&core, request.target) {
            Ok(tab) => (
                tab.page,
                tab.load,
                tab.revision,
                tab.last_slot_ready,
                tab.to_control_states(&core.slots),
            ),
            Err(err) => {
                core.trace.push(TraceEntry::ObserveBrowser {
                    operation: request.operation,
                    target: request.target,
                    at_ms: now_ms,
                    snapshot: None,
                    error: Some(err),
                });
                return Err(err);
            }
        };

        let (page, load, revision, slot_ready, controls) = snapshot_data;
        let snapshot_id = core.alloc_snapshot_id();
        let captured_ms = match stale_age_ms {
            Some(age) => now_ms.saturating_sub(age),
            None => now_ms,
        };
        let snapshot = Snapshot {
            id: snapshot_id,
            captured_ms,
            surface: Surface::Browser {
                context: request.target,
                page,
                load,
            },
            active: core.active,
            revision,
            slot_ready,
            controls,
        };

        if let Some(session) = core.browser_sessions.get_mut(&request.target.session)
            && let Some(tab) = session.tabs.get_mut(&request.target.tab)
        {
            tab.last_snapshot = Some(snapshot.clone());
            if let Some((bump_revision, hide_control, disable_control)) = post_drift {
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

        core.trace.push(TraceEntry::ObserveBrowser {
            operation: request.operation,
            target: request.target,
            at_ms: now_ms,
            snapshot: Some(snapshot_id),
            error: None,
        });

        Ok(Observation {
            operation: request.operation,
            snapshot,
        })
    }

    fn dispatch(
        &mut self,
        request: &DispatchRequest<BrowserContext, BrowserAction>,
    ) -> DispatchReceipt {
        let mut core = self.core.borrow_mut();
        let now_ms = core.now_ms;
        let call_index = core.next_call_index(FaultSurface::BrowserDispatch);
        let target = Target::Browser(request.target);
        let action = Action::Browser(request.target, request.action);

        let faults = core.take_matching_faults(
            FaultSurface::BrowserDispatch,
            call_index,
            request.operation,
            target,
            Some(action),
        );

        let mut forced_delay_ms: Option<u64> = None;
        let mut during_focus_theft: Option<Option<Target>> = None;
        let mut after_focus_theft: Option<Option<Target>> = None;
        let mut outcome_unknown: Option<(AdapterError, bool)> = None;
        let mut post_redirect: Option<(OriginId, PageId)> = None;
        let mut interrupt_override: Option<DispatchStatus> = None;

        for (_, effect) in faults {
            match effect {
                FaultEffect::StealFocus {
                    to,
                    timing: FocusTheftTiming::BeforeDispatch,
                } => {
                    core.set_focus(to);
                }
                FaultEffect::StealFocus {
                    to,
                    timing: FocusTheftTiming::DuringDispatch,
                } => {
                    during_focus_theft = Some(to);
                }
                FaultEffect::StealFocus {
                    to,
                    timing: FocusTheftTiming::AfterDispatch,
                } => {
                    after_focus_theft = Some(to);
                }
                FaultEffect::ActivateProtectedField => {
                    if let Some(session) = core.browser_sessions.get_mut(&request.target.session)
                        && let Some(tab) = session.tabs.get_mut(&request.target.tab)
                    {
                        tab.protected_focus = true;
                        tab.revision = tab.revision.saturating_add(1);
                    }
                }
                FaultEffect::TriggerInterruption {
                    mut signal,
                    offset_ms,
                    dispatch_outcome,
                } => {
                    signal.at_ms = now_ms.saturating_add(offset_ms);
                    core.push_signal(signal);
                    if dispatch_outcome.is_some() {
                        interrupt_override = dispatch_outcome;
                    }
                }
                FaultEffect::RejectDispatch(err) => {
                    return record_browser_dispatch(
                        &mut core,
                        request,
                        DispatchStatus::Rejected(err),
                    );
                }
                FaultEffect::DelayConvergence { delay_ms } => {
                    forced_delay_ms = Some(delay_ms);
                }
                FaultEffect::OutcomeUnknownDispatch {
                    error,
                    apply_effect_anyway,
                } => {
                    outcome_unknown = Some((error, apply_effect_anyway));
                }
                FaultEffect::BrowserOriginRedirect {
                    new_origin,
                    new_page,
                } => {
                    post_redirect = Some((new_origin, new_page));
                }
                _ => {}
            }
        }

        if let Some(status @ DispatchStatus::Rejected(_)) = interrupt_override {
            return record_browser_dispatch(&mut core, request, status);
        }

        if now_ms >= request.deadline_ms {
            return record_browser_dispatch(
                &mut core,
                request,
                DispatchStatus::Rejected(AdapterError::Timeout),
            );
        }
        if !request.within_window(now_ms) {
            return record_browser_dispatch(
                &mut core,
                request,
                DispatchStatus::Rejected(AdapterError::ReviewInvalid),
            );
        }
        if let Err(err) = core.validate_and_consume_review(ReviewClaim {
            operation: request.operation,
            target,
            action,
            delivery: request.delivery,
            expected_snapshot: request.expected_snapshot,
            review: request.review,
            proposed_ms: request.proposed_ms,
        }) {
            return record_browser_dispatch(&mut core, request, DispatchStatus::Rejected(err));
        }

        let (background_supported, last_snapshot, live_revision) =
            match Self::check_tab_scope(&core, request.target) {
                Ok(tab) => (
                    tab.background_supported,
                    tab.last_snapshot.clone(),
                    tab.revision,
                ),
                Err(err) => {
                    return record_browser_dispatch(
                        &mut core,
                        request,
                        DispatchStatus::Rejected(err),
                    );
                }
            };

        match request.delivery {
            Delivery::Background => {
                if matches!(request.action, BrowserAction::SelectTab) || !background_supported {
                    return record_browser_dispatch(
                        &mut core,
                        request,
                        DispatchStatus::Rejected(AdapterError::ForegroundRequired),
                    );
                }
            }
            Delivery::Foreground => {
                if !matches!(request.action, BrowserAction::SelectTab)
                    && core.active != Some(target)
                {
                    return record_browser_dispatch(
                        &mut core,
                        request,
                        DispatchStatus::Rejected(AdapterError::FocusChanged),
                    );
                }
            }
        }

        let Some(snap) = last_snapshot else {
            return record_browser_dispatch(
                &mut core,
                request,
                DispatchStatus::Rejected(AdapterError::Stale),
            );
        };
        if snap.id != request.expected_snapshot
            || !snap.fresh_at(now_ms)
            || snap.revision != live_revision
        {
            return record_browser_dispatch(
                &mut core,
                request,
                DispatchStatus::Rejected(AdapterError::Stale),
            );
        }

        if let Some(new_focus) = during_focus_theft {
            core.set_focus(new_focus);
            return record_browser_dispatch(
                &mut core,
                request,
                DispatchStatus::OutcomeUnknown(AdapterError::FocusChanged),
            );
        }

        if let Some((err, apply_effect_anyway)) = outcome_unknown {
            if apply_effect_anyway {
                let _ = Self::execute_browser_action(&mut core, request, forced_delay_ms);
            }
            return record_browser_dispatch(
                &mut core,
                request,
                DispatchStatus::OutcomeUnknown(err),
            );
        }

        if let Some((new_origin, new_page)) = post_redirect {
            core.apply_browser_deferred(
                request.target,
                BrowserDeferredMutation::OriginRedirect {
                    new_origin,
                    new_page,
                },
            );
            return record_browser_dispatch(
                &mut core,
                request,
                DispatchStatus::Rejected(AdapterError::OutOfScope),
            );
        }

        if let Err(err) = Self::execute_browser_action(&mut core, request, forced_delay_ms) {
            return record_browser_dispatch(&mut core, request, DispatchStatus::Rejected(err));
        }

        if let Some(new_focus) = after_focus_theft {
            core.set_focus(new_focus);
        }

        let final_status = interrupt_override.unwrap_or(DispatchStatus::Accepted);
        record_browser_dispatch(&mut core, request, final_status)
    }
}
