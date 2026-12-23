#![forbid(unsafe_code)]

use crate::support::orchestration::world::{
    FaultEffect, FaultSurface, FocusTheftTiming, ReviewClaim, ScheduledEffect, SimCore, TraceEntry,
    app_key, record_app_dispatch,
};
use burnos::orchestration::{
    Action, AdapterError, AppAction, AppContext, ControlId, ControlState, Delivery,
    DesktopAppAdapter, DispatchReceipt, DispatchRequest, DispatchStatus, LabelId, MAX_CONTROLS,
    Observation, ObserveRequest, Role, SlotId, Snapshot, Surface, Target,
};
use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppKind {
    Editor,
    Terminal,
    Notes,
    Mail,
    Chat,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AppDomainState {
    Editor {
        dirty: bool,
        saved_count: u64,
    },
    Terminal {
        last_exit_code: Option<i32>,
        run_count: u64,
    },
    Notes {
        dirty: bool,
        saved_count: u64,
    },
    Mail {
        sent: Vec<(String, String)>,
        drafts_saved: u64,
    },
    Chat {
        sent: Vec<(String, String)>,
    },
}

impl AppDomainState {
    pub fn default_for(kind: AppKind) -> Self {
        match kind {
            AppKind::Editor => Self::Editor {
                dirty: false,
                saved_count: 0,
            },
            AppKind::Terminal => Self::Terminal {
                last_exit_code: None,
                run_count: 0,
            },
            AppKind::Notes => Self::Notes {
                dirty: false,
                saved_count: 0,
            },
            AppKind::Mail => Self::Mail {
                sent: Vec::new(),
                drafts_saved: 0,
            },
            AppKind::Chat => Self::Chat { sent: Vec::new() },
        }
    }

    pub fn is_dirty(&self) -> bool {
        match *self {
            Self::Editor { dirty, .. } | Self::Notes { dirty, .. } => dirty,
            _ => false,
        }
    }

    pub fn saved_count(&self) -> u64 {
        match *self {
            Self::Editor { saved_count, .. } | Self::Notes { saved_count, .. } => saved_count,
            Self::Mail { drafts_saved, .. } => drafts_saved,
            _ => 0,
        }
    }

    pub fn sent_count(&self) -> u64 {
        match self {
            Self::Mail { sent, .. } | Self::Chat { sent } => sent.len() as u64,
            _ => 0,
        }
    }

    pub fn sent_messages(&self) -> &[(String, String)] {
        match self {
            Self::Mail { sent, .. } | Self::Chat { sent } => sent.as_slice(),
            _ => &[],
        }
    }

    fn mark_dirty(&mut self) {
        match self {
            Self::Editor { dirty, .. } | Self::Notes { dirty, .. } => *dirty = true,
            _ => {}
        }
    }

    fn record_save(&mut self) {
        match self {
            Self::Editor { dirty, saved_count } | Self::Notes { dirty, saved_count } => {
                *dirty = false;
                *saved_count = saved_count.saturating_add(1);
            }
            Self::Mail { drafts_saved, .. } => {
                *drafts_saved = drafts_saved.saturating_add(1);
            }
            _ => {}
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AppClickEffect {
    NoOp,
    ToggleChecked,
    SaveDocument {
        status_control: Option<ControlId>,
        status_text: String,
        disable_self: bool,
        delay_ms: u64,
    },
    RunCommand {
        output_control: ControlId,
        output_text: String,
        exit_code: i32,
        delay_ms: u64,
    },
    SendMessage {
        recipient_field: ControlId,
        body_field: ControlId,
        status_control: Option<ControlId>,
        status_text: String,
        clear_body: bool,
        delay_ms: u64,
    },
    CopyToVirtualClipboard {
        source_control: ControlId,
        delay_ms: u64,
    },
    PasteFromVirtualClipboard {
        target_field: ControlId,
        delay_ms: u64,
    },
    SetControlEnabled {
        target: ControlId,
        enabled: bool,
        delay_ms: u64,
    },
    TriggerProtectedPrompt,
}

/// Simulated desktop accessibility control.
/// `value` stays strictly in fixture state and never appears in `ControlState`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppControl {
    pub control: ControlId,
    pub label: LabelId,
    pub role: Role,
    pub enabled: bool,
    pub focused: bool,
    pub checked: Option<bool>,
    pub protected: bool,
    pub value: Option<String>,
    pub value_slot: Option<SlotId>,
    pub on_click: AppClickEffect,
}

impl AppControl {
    pub fn button(control: ControlId, label: LabelId, on_click: AppClickEffect) -> Self {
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

    pub fn field(
        control: ControlId,
        label: LabelId,
        initial: impl Into<String>,
        focused: bool,
    ) -> Self {
        Self {
            control,
            label,
            role: Role::Field,
            enabled: true,
            focused,
            checked: None,
            protected: false,
            value: Some(initial.into()),
            value_slot: None,
            on_click: AppClickEffect::NoOp,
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
            on_click: AppClickEffect::NoOp,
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
            on_click: AppClickEffect::ToggleChecked,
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
            on_click: AppClickEffect::NoOp,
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppWindowConfig {
    pub context: AppContext,
    pub kind: AppKind,
    pub name: String,
    pub title: String,
    pub running: bool,
    pub permission_granted: bool,
    pub identity_verified: bool,
    pub protected_focus: bool,
    pub background_supported: bool,
    pub controls: Vec<AppControl>,
}

#[derive(Clone, Debug)]
pub(crate) struct AppWindow {
    pub context: AppContext,
    pub running: bool,
    pub permission_granted: bool,
    pub identity_verified: bool,
    pub protected_focus: bool,
    pub background_supported: bool,
    pub revision: u64,
    pub controls: Vec<AppControl>,
    pub last_snapshot: Option<Snapshot>,
    pub last_slot_ready: Option<SlotId>,
    pub state: AppDomainState,
}

impl AppWindow {
    pub(crate) fn from_config(config: AppWindowConfig) -> Self {
        let _keep_fixture_metadata = (config.name, config.title);
        Self {
            context: config.context,
            running: config.running,
            permission_granted: config.permission_granted,
            identity_verified: config.identity_verified,
            protected_focus: config.protected_focus,
            background_supported: config.background_supported,
            revision: 1,
            controls: config.controls,
            last_snapshot: None,
            last_slot_ready: None,
            state: AppDomainState::default_for(config.kind),
        }
    }

    pub(crate) fn to_control_states(&self, slots: &BTreeMap<SlotId, String>) -> Vec<ControlState> {
        self.controls
            .iter()
            .map(|c| c.to_control_state(slots))
            .collect()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AppDeferredMutation {
    FocusWindow,
    FocusField(ControlId),
    InsertField {
        field: ControlId,
        slot: SlotId,
        text: String,
    },
    ToggleChecked(ControlId),
    SaveDocument {
        button: ControlId,
        status_control: Option<ControlId>,
        status_text: String,
        disable_self: bool,
    },
    RunCommand {
        output_control: ControlId,
        output_text: String,
        exit_code: i32,
    },
    SendMessage {
        recipient: String,
        body: String,
        body_field: ControlId,
        status_control: Option<ControlId>,
        status_text: String,
        clear_body: bool,
    },
    WriteVirtualClipboard {
        text: String,
    },
    PasteVirtualClipboard {
        target_field: ControlId,
        text: String,
    },
    SetControlEnabled {
        target: ControlId,
        enabled: bool,
    },
    TriggerProtectedPrompt,
    BumpRevision,
}

impl SimCore {
    pub(crate) fn apply_app_deferred(
        &mut self,
        context: AppContext,
        mutation: AppDeferredMutation,
    ) {
        match mutation {
            AppDeferredMutation::FocusWindow => {
                if let Some(win) = self.app_windows.get_mut(&app_key(context)) {
                    win.revision = win.revision.saturating_add(1);
                }
                self.set_focus(Some(Target::App(context)));
            }
            AppDeferredMutation::FocusField(control) => {
                if let Some(win) = self.app_windows.get_mut(&app_key(context)) {
                    for c in &mut win.controls {
                        c.focused = c.control == control;
                    }
                    win.revision = win.revision.saturating_add(1);
                }
            }
            AppDeferredMutation::InsertField { field, slot, text } => {
                if let Some(win) = self.app_windows.get_mut(&app_key(context))
                    && let Some(c) = win.controls.iter_mut().find(|c| c.control == field)
                {
                    c.value = Some(text);
                    c.value_slot = Some(slot);
                    win.state.mark_dirty();
                    win.revision = win.revision.saturating_add(1);
                }
            }
            AppDeferredMutation::ToggleChecked(control) => {
                if let Some(win) = self.app_windows.get_mut(&app_key(context))
                    && let Some(c) = win.controls.iter_mut().find(|c| c.control == control)
                {
                    c.checked = Some(!c.checked.unwrap_or(false));
                    win.revision = win.revision.saturating_add(1);
                }
            }
            AppDeferredMutation::SaveDocument {
                button,
                status_control,
                status_text,
                disable_self,
            } => {
                if let Some(win) = self.app_windows.get_mut(&app_key(context)) {
                    win.state.record_save();
                    if disable_self
                        && let Some(btn) = win.controls.iter_mut().find(|c| c.control == button)
                    {
                        btn.enabled = false;
                    }
                    if let Some(sc) = status_control
                        && let Some(ctrl) = win.controls.iter_mut().find(|c| c.control == sc)
                    {
                        ctrl.value = Some(status_text);
                        ctrl.value_slot = None;
                    }
                    win.revision = win.revision.saturating_add(1);
                }
            }
            AppDeferredMutation::RunCommand {
                output_control,
                output_text,
                exit_code,
            } => {
                if let Some(win) = self.app_windows.get_mut(&app_key(context)) {
                    if let AppDomainState::Terminal {
                        last_exit_code,
                        run_count,
                    } = &mut win.state
                    {
                        *last_exit_code = Some(exit_code);
                        *run_count = run_count.saturating_add(1);
                    }
                    if let Some(ctrl) = win
                        .controls
                        .iter_mut()
                        .find(|c| c.control == output_control)
                    {
                        ctrl.value = Some(output_text);
                        ctrl.value_slot = None;
                    }
                    win.revision = win.revision.saturating_add(1);
                }
            }
            AppDeferredMutation::SendMessage {
                recipient,
                body,
                body_field,
                status_control,
                status_text,
                clear_body,
            } => {
                if let Some(win) = self.app_windows.get_mut(&app_key(context)) {
                    match &mut win.state {
                        AppDomainState::Mail { sent, .. } | AppDomainState::Chat { sent } => {
                            sent.push((recipient, body));
                        }
                        _ => {}
                    }
                    if clear_body
                        && let Some(ctrl) =
                            win.controls.iter_mut().find(|c| c.control == body_field)
                    {
                        ctrl.value = Some(String::new());
                        ctrl.value_slot = None;
                    }
                    if let Some(sc) = status_control
                        && let Some(ctrl) = win.controls.iter_mut().find(|c| c.control == sc)
                    {
                        ctrl.value = Some(status_text);
                        ctrl.value_slot = None;
                    }
                    win.revision = win.revision.saturating_add(1);
                }
            }
            AppDeferredMutation::WriteVirtualClipboard { text } => {
                self.virtual_clipboard
                    .write(text, Some(Target::App(context)));
                if let Some(win) = self.app_windows.get_mut(&app_key(context)) {
                    win.revision = win.revision.saturating_add(1);
                }
            }
            AppDeferredMutation::PasteVirtualClipboard { target_field, text } => {
                let matched_slot = self.matching_slot(&text);
                if let Some(win) = self.app_windows.get_mut(&app_key(context))
                    && let Some(ctrl) = win.controls.iter_mut().find(|c| c.control == target_field)
                {
                    ctrl.value = Some(text);
                    ctrl.value_slot = matched_slot;
                    win.state.mark_dirty();
                    win.revision = win.revision.saturating_add(1);
                }
            }
            AppDeferredMutation::SetControlEnabled { target, enabled } => {
                if let Some(win) = self.app_windows.get_mut(&app_key(context))
                    && let Some(ctrl) = win.controls.iter_mut().find(|c| c.control == target)
                {
                    ctrl.enabled = enabled;
                    win.revision = win.revision.saturating_add(1);
                }
            }
            AppDeferredMutation::TriggerProtectedPrompt => {
                if let Some(win) = self.app_windows.get_mut(&app_key(context)) {
                    win.protected_focus = true;
                    win.revision = win.revision.saturating_add(1);
                }
            }
            AppDeferredMutation::BumpRevision => {
                if let Some(win) = self.app_windows.get_mut(&app_key(context)) {
                    win.revision = win.revision.saturating_add(1);
                }
            }
        }
    }
}

/// Deterministic in-memory multi-app adapter conforming to
/// `burnos::orchestration::DesktopAppAdapter`.
#[derive(Clone)]
pub struct FakeDesktopAppAdapter {
    pub(crate) core: Rc<RefCell<SimCore>>,
}

impl FakeDesktopAppAdapter {
    fn check_window_scope(core: &SimCore, ctx: AppContext) -> Result<&AppWindow, AdapterError> {
        let Some(win) = core.app_windows.get(&app_key(ctx)) else {
            return Err(AdapterError::OutOfScope);
        };
        if !win.identity_verified {
            return Err(AdapterError::OutOfScope);
        }
        if !win.running {
            return Err(AdapterError::Unavailable);
        }
        if !win.permission_granted {
            return Err(AdapterError::PermissionDenied);
        }
        if win.protected_focus {
            return Err(AdapterError::Protected);
        }
        if win.controls.len() > MAX_CONTROLS {
            return Err(AdapterError::TooManyControls);
        }
        Ok(win)
    }

    fn execute_app_action(
        core: &mut SimCore,
        request: &DispatchRequest<AppContext, AppAction>,
        forced_delay_ms: Option<u64>,
    ) -> Result<(), AdapterError> {
        let now_ms = core.now_ms;
        let ctx = request.target;
        match request.action {
            AppAction::FocusWindow => {
                if let Some(delay) = forced_delay_ms.filter(|&d| d > 0) {
                    core.schedule_effect(
                        now_ms.saturating_add(delay),
                        ScheduledEffect::ApplyAppMutation {
                            context: ctx,
                            mutation: AppDeferredMutation::FocusWindow,
                        },
                    );
                } else {
                    core.apply_app_deferred(ctx, AppDeferredMutation::FocusWindow);
                }
                Ok(())
            }
            AppAction::FocusField(control_id) => {
                let win = Self::check_window_scope(core, ctx)?;
                let Some(ctrl) = win.controls.iter().find(|c| c.control == control_id) else {
                    return Err(AdapterError::Stale);
                };
                if ctrl.protected {
                    return Err(AdapterError::Protected);
                }
                if ctrl.role != Role::Field {
                    return Err(AdapterError::Unsupported);
                }
                if !ctrl.enabled {
                    return Err(AdapterError::Unavailable);
                }
                if let Some(delay) = forced_delay_ms.filter(|&d| d > 0) {
                    core.schedule_effect(
                        now_ms.saturating_add(delay),
                        ScheduledEffect::ApplyAppMutation {
                            context: ctx,
                            mutation: AppDeferredMutation::FocusField(control_id),
                        },
                    );
                } else {
                    core.apply_app_deferred(ctx, AppDeferredMutation::FocusField(control_id));
                }
                Ok(())
            }
            AppAction::Insert { field, value: slot } => {
                let Some(text) = core.slots.get(&slot).cloned() else {
                    return Err(AdapterError::Unavailable);
                };
                let win = Self::check_window_scope(core, ctx)?;
                let Some(ctrl) = win.controls.iter().find(|c| c.control == field) else {
                    return Err(AdapterError::Stale);
                };
                if ctrl.protected {
                    return Err(AdapterError::Protected);
                }
                if ctrl.role != Role::Field {
                    return Err(AdapterError::Unsupported);
                }
                if !ctrl.enabled {
                    return Err(AdapterError::Unavailable);
                }
                if !ctrl.focused {
                    return Err(AdapterError::FocusChanged);
                }
                let mutation = AppDeferredMutation::InsertField { field, slot, text };
                if let Some(delay) = forced_delay_ms.filter(|&d| d > 0) {
                    core.schedule_effect(
                        now_ms.saturating_add(delay),
                        ScheduledEffect::ApplyAppMutation {
                            context: ctx,
                            mutation,
                        },
                    );
                } else {
                    core.apply_app_deferred(ctx, mutation);
                }
                Ok(())
            }
            AppAction::Copy { source, into: slot } => {
                let win = Self::check_window_scope(core, ctx)?;
                let Some(ctrl) = win.controls.iter().find(|c| c.control == source) else {
                    return Err(AdapterError::Stale);
                };
                if ctrl.protected {
                    return Err(AdapterError::Protected);
                }
                let Some(text) = ctrl.value.clone() else {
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
                            target: Target::App(ctx),
                            slot,
                            text,
                            mirror_clipboard: true,
                        },
                    );
                } else {
                    core.write_slot(slot, text.clone())?;
                    core.virtual_clipboard.write(text, Some(Target::App(ctx)));
                    if let Some(win) = core.app_windows.get_mut(&app_key(ctx)) {
                        win.last_slot_ready = Some(slot);
                        win.revision = win.revision.saturating_add(1);
                    }
                }
                Ok(())
            }
            AppAction::Click(control_id) => {
                let click_effect = {
                    let win = Self::check_window_scope(core, ctx)?;
                    let Some(ctrl) = win.controls.iter().find(|c| c.control == control_id) else {
                        return Err(AdapterError::Stale);
                    };
                    if ctrl.protected {
                        return Err(AdapterError::Protected);
                    }
                    if !ctrl.enabled {
                        return Err(AdapterError::Unavailable);
                    }
                    if matches!(ctrl.role, Role::Text | Role::Other | Role::Field) {
                        return Err(AdapterError::Unsupported);
                    }
                    ctrl.on_click.clone()
                };
                let (delay, mutation) = match click_effect {
                    AppClickEffect::NoOp => (
                        forced_delay_ms.unwrap_or(0),
                        AppDeferredMutation::BumpRevision,
                    ),
                    AppClickEffect::ToggleChecked => (
                        forced_delay_ms.unwrap_or(0),
                        AppDeferredMutation::ToggleChecked(control_id),
                    ),
                    AppClickEffect::SaveDocument {
                        status_control,
                        status_text,
                        disable_self,
                        delay_ms,
                    } => (
                        forced_delay_ms.unwrap_or(delay_ms),
                        AppDeferredMutation::SaveDocument {
                            button: control_id,
                            status_control,
                            status_text,
                            disable_self,
                        },
                    ),
                    AppClickEffect::RunCommand {
                        output_control,
                        output_text,
                        exit_code,
                        delay_ms,
                    } => (
                        forced_delay_ms.unwrap_or(delay_ms),
                        AppDeferredMutation::RunCommand {
                            output_control,
                            output_text,
                            exit_code,
                        },
                    ),
                    AppClickEffect::SendMessage {
                        recipient_field,
                        body_field,
                        status_control,
                        status_text,
                        clear_body,
                        delay_ms,
                    } => {
                        let win = Self::check_window_scope(core, ctx)?;
                        let recipient = win
                            .controls
                            .iter()
                            .find(|c| c.control == recipient_field)
                            .and_then(|c| c.value.clone())
                            .unwrap_or_default();
                        let body = win
                            .controls
                            .iter()
                            .find(|c| c.control == body_field)
                            .and_then(|c| c.value.clone())
                            .unwrap_or_default();
                        if recipient.is_empty() || body.is_empty() {
                            return Err(AdapterError::Unavailable);
                        }
                        (
                            forced_delay_ms.unwrap_or(delay_ms),
                            AppDeferredMutation::SendMessage {
                                recipient,
                                body,
                                body_field,
                                status_control,
                                status_text,
                                clear_body,
                            },
                        )
                    }
                    AppClickEffect::CopyToVirtualClipboard {
                        source_control,
                        delay_ms,
                    } => {
                        let win = Self::check_window_scope(core, ctx)?;
                        let Some(src) = win.controls.iter().find(|c| c.control == source_control)
                        else {
                            return Err(AdapterError::Stale);
                        };
                        if src.protected {
                            return Err(AdapterError::Protected);
                        }
                        let Some(text) = src.value.clone() else {
                            return Err(AdapterError::Unsupported);
                        };
                        (
                            forced_delay_ms.unwrap_or(delay_ms),
                            AppDeferredMutation::WriteVirtualClipboard { text },
                        )
                    }
                    AppClickEffect::PasteFromVirtualClipboard {
                        target_field,
                        delay_ms,
                    } => {
                        let Some(text) = core.virtual_clipboard.text().map(ToOwned::to_owned)
                        else {
                            return Err(AdapterError::Unavailable);
                        };
                        let win = Self::check_window_scope(core, ctx)?;
                        let Some(dst) = win.controls.iter().find(|c| c.control == target_field)
                        else {
                            return Err(AdapterError::Stale);
                        };
                        if dst.protected {
                            return Err(AdapterError::Protected);
                        }
                        if dst.role != Role::Field {
                            return Err(AdapterError::Unsupported);
                        }
                        if !dst.focused {
                            return Err(AdapterError::FocusChanged);
                        }
                        (
                            forced_delay_ms.unwrap_or(delay_ms),
                            AppDeferredMutation::PasteVirtualClipboard { target_field, text },
                        )
                    }
                    AppClickEffect::SetControlEnabled {
                        target,
                        enabled,
                        delay_ms,
                    } => (
                        forced_delay_ms.unwrap_or(delay_ms),
                        AppDeferredMutation::SetControlEnabled { target, enabled },
                    ),
                    AppClickEffect::TriggerProtectedPrompt => (
                        forced_delay_ms.unwrap_or(0),
                        AppDeferredMutation::TriggerProtectedPrompt,
                    ),
                };

                if delay > 0 {
                    core.schedule_effect(
                        now_ms.saturating_add(delay),
                        ScheduledEffect::ApplyAppMutation {
                            context: ctx,
                            mutation,
                        },
                    );
                } else {
                    core.apply_app_deferred(ctx, mutation);
                }
                Ok(())
            }
        }
    }
}

impl DesktopAppAdapter for FakeDesktopAppAdapter {
    fn observe(
        &mut self,
        request: &ObserveRequest<AppContext>,
    ) -> Result<Observation, AdapterError> {
        let mut core = self.core.borrow_mut();
        let now_ms = core.now_ms;
        let call_index = core.next_call_index(FaultSurface::AppObserve);
        let target = Target::App(request.target);

        let faults = core.take_matching_faults(
            FaultSurface::AppObserve,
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
                    if let Some(win) = core.app_windows.get_mut(&app_key(request.target)) {
                        win.protected_focus = true;
                        win.revision = win.revision.saturating_add(1);
                    }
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
                        core.trace.push(TraceEntry::ObserveApp {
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
                    core.trace.push(TraceEntry::ObserveApp {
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
            core.trace.push(TraceEntry::ObserveApp {
                operation: request.operation,
                target: request.target,
                at_ms: now_ms,
                snapshot: None,
                error: Some(AdapterError::Timeout),
            });
            return Err(AdapterError::Timeout);
        }

        let snapshot_data = match Self::check_window_scope(&core, request.target) {
            Ok(win) => (
                win.revision,
                win.last_slot_ready,
                win.to_control_states(&core.slots),
            ),
            Err(err) => {
                core.trace.push(TraceEntry::ObserveApp {
                    operation: request.operation,
                    target: request.target,
                    at_ms: now_ms,
                    snapshot: None,
                    error: Some(err),
                });
                return Err(err);
            }
        };

        let (revision, slot_ready, controls) = snapshot_data;
        let snapshot_id = core.alloc_snapshot_id();
        let captured_ms = match stale_age_ms {
            Some(age) => now_ms.saturating_sub(age),
            None => now_ms,
        };
        let snapshot = Snapshot {
            id: snapshot_id,
            captured_ms,
            surface: Surface::App(request.target),
            active: core.active,
            revision,
            slot_ready,
            controls,
        };

        if let Some(win) = core.app_windows.get_mut(&app_key(request.target)) {
            win.last_snapshot = Some(snapshot.clone());
            if let Some((bump_revision, hide_control, disable_control)) = post_drift {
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

        core.trace.push(TraceEntry::ObserveApp {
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

    fn dispatch(&mut self, request: &DispatchRequest<AppContext, AppAction>) -> DispatchReceipt {
        let mut core = self.core.borrow_mut();
        let now_ms = core.now_ms;
        let call_index = core.next_call_index(FaultSurface::AppDispatch);
        let target = Target::App(request.target);
        let action = Action::App(request.target, request.action);

        let faults = core.take_matching_faults(
            FaultSurface::AppDispatch,
            call_index,
            request.operation,
            target,
            Some(action),
        );

        let mut forced_delay_ms: Option<u64> = None;
        let mut during_focus_theft: Option<Option<Target>> = None;
        let mut after_focus_theft: Option<Option<Target>> = None;
        let mut outcome_unknown: Option<(AdapterError, bool)> = None;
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
                    if let Some(win) = core.app_windows.get_mut(&app_key(request.target)) {
                        win.protected_focus = true;
                        win.revision = win.revision.saturating_add(1);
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
                    return record_app_dispatch(&mut core, request, DispatchStatus::Rejected(err));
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
                _ => {}
            }
        }

        if let Some(status @ DispatchStatus::Rejected(_)) = interrupt_override {
            return record_app_dispatch(&mut core, request, status);
        }

        if now_ms >= request.deadline_ms {
            return record_app_dispatch(
                &mut core,
                request,
                DispatchStatus::Rejected(AdapterError::Timeout),
            );
        }
        if !request.within_window(now_ms) {
            return record_app_dispatch(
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
            return record_app_dispatch(&mut core, request, DispatchStatus::Rejected(err));
        }

        let (background_supported, last_snapshot, live_revision) =
            match Self::check_window_scope(&core, request.target) {
                Ok(win) => (
                    win.background_supported,
                    win.last_snapshot.clone(),
                    win.revision,
                ),
                Err(err) => {
                    return record_app_dispatch(&mut core, request, DispatchStatus::Rejected(err));
                }
            };

        match request.delivery {
            Delivery::Background => {
                if matches!(
                    request.action,
                    AppAction::FocusWindow | AppAction::FocusField(_)
                ) || !background_supported
                {
                    return record_app_dispatch(
                        &mut core,
                        request,
                        DispatchStatus::Rejected(AdapterError::ForegroundRequired),
                    );
                }
            }
            Delivery::Foreground => {
                if !matches!(request.action, AppAction::FocusWindow) && core.active != Some(target)
                {
                    return record_app_dispatch(
                        &mut core,
                        request,
                        DispatchStatus::Rejected(AdapterError::FocusChanged),
                    );
                }
            }
        }

        let Some(snap) = last_snapshot else {
            return record_app_dispatch(
                &mut core,
                request,
                DispatchStatus::Rejected(AdapterError::Stale),
            );
        };
        if snap.id != request.expected_snapshot
            || !snap.fresh_at(now_ms)
            || snap.revision != live_revision
        {
            return record_app_dispatch(
                &mut core,
                request,
                DispatchStatus::Rejected(AdapterError::Stale),
            );
        }

        if let Some(new_focus) = during_focus_theft {
            core.set_focus(new_focus);
            return record_app_dispatch(
                &mut core,
                request,
                DispatchStatus::OutcomeUnknown(AdapterError::FocusChanged),
            );
        }

        if let Some((err, apply_effect_anyway)) = outcome_unknown {
            if apply_effect_anyway {
                let _ = Self::execute_app_action(&mut core, request, forced_delay_ms);
            }
            return record_app_dispatch(&mut core, request, DispatchStatus::OutcomeUnknown(err));
        }

        if let Err(err) = Self::execute_app_action(&mut core, request, forced_delay_ms) {
            return record_app_dispatch(&mut core, request, DispatchStatus::Rejected(err));
        }

        if let Some(new_focus) = after_focus_theft {
            core.set_focus(new_focus);
        }

        let final_status = interrupt_override.unwrap_or(DispatchStatus::Accepted);
        record_app_dispatch(&mut core, request, final_status)
    }
}
