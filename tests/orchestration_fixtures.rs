#![forbid(unsafe_code)]

mod support;

use burnos::orchestration::{
    Action, AdapterError, AppAction, AppContext, AppId, AuditEvent, AuditKind, BrowserAction,
    BrowserAdapter, BrowserContext, Budget, Charge, Clock, ControlId, Delivery, DesktopAppAdapter,
    DispatchRequest, DispatchStatus, EventSource, ExecutionBounds, Expectation, Interruption,
    InterruptionSignal, LabelId, LoadState, MAX_CONTROLS, Mismatch, Observation, ObserveRequest,
    OperationId, OriginId, PageId, Precondition, ProcessId, REVIEW_MS, RecoveryPolicy, ReviewId,
    SNAPSHOT_MS, SessionId, SlotId, StepStatus, Surface, TabId, Target, VerificationResult, Window,
    WindowId, WorkflowIntent, WorkflowPlan, WorkflowStep,
};
use std::num::NonZeroU16;
use support::orchestration::{
    AppClickEffect, AppControl, AppKind, AppWindowConfig, BrowserClickEffect, BrowserElement,
    BrowserSessionConfig, BrowserTabConfig, ClockError, DeterministicClock,
    DeterministicEventSource, FaultEffect, FaultSurface, FaultTrigger, FixtureWorld,
    FocusTheftTiming, PageDefinition, ReviewBinding, ScheduledEffect, TraceEntry,
    presets::{WorkspaceIds, build_workspace_fixture},
    world::nz,
};

fn observe_browser(
    browser: &mut dyn BrowserAdapter,
    op: OperationId,
    target: BrowserContext,
    deadline_ms: u64,
) -> Result<Observation, AdapterError> {
    browser.observe(&ObserveRequest {
        operation: op,
        target,
        deadline_ms,
    })
}

fn observe_app(
    desktop: &mut dyn DesktopAppAdapter,
    op: OperationId,
    target: AppContext,
    deadline_ms: u64,
) -> Result<Observation, AdapterError> {
    desktop.observe(&ObserveRequest {
        operation: op,
        target,
        deadline_ms,
    })
}

#[test]
fn adapters_and_clock_are_object_safe_and_isolated() {
    let (world, ids) = build_workspace_fixture(1_000);
    let clock = world.clock();
    let mut events = world.events();
    let mut browser = world.browser();
    let mut desktop = world.desktop();

    let clock_ref: &dyn Clock = &clock;
    let events_ref: &mut dyn EventSource = &mut events;
    let browser_ref: &mut dyn BrowserAdapter = &mut browser;
    let desktop_ref: &mut dyn DesktopAppAdapter = &mut desktop;

    assert_eq!(clock_ref.now_ms(), 1_000);
    assert_eq!(events_ref.poll_signal(clock_ref.now_ms()), None);

    let web_obs = observe_browser(browser_ref, ids.op(1, 1), ids.browser_tab_intake, 5_000)
        .expect("browser observe succeeds");
    assert_eq!(
        web_obs.snapshot.surface,
        Surface::Browser {
            context: ids.browser_tab_intake,
            page: ids.page_intake,
            load: LoadState::Ready,
        }
    );
    assert_eq!(
        web_obs.snapshot.active,
        Some(Target::Browser(ids.browser_tab_intake))
    );

    let app_obs = observe_app(desktop_ref, ids.op(1, 2), ids.editor, 5_000)
        .expect("desktop observe succeeds");
    assert_eq!(app_obs.snapshot.surface, Surface::App(ids.editor));
    assert_eq!(
        app_obs.snapshot.active,
        Some(Target::Browser(ids.browser_tab_intake))
    );
    assert_eq!(
        world.origin_url(ids.browser_tab_intake.origin).as_deref(),
        Some("https://portal.northstar-lab.example")
    );
    assert_eq!(
        world.page_url(ids.page_intake).as_deref(),
        Some("https://portal.northstar-lab.example/forms/intake")
    );
    assert_eq!(world.label_text(ids.label_apply).as_deref(), Some("Apply"));
}

#[test]
fn browser_tabs_urls_navigation_loading_form_input_and_clicks() {
    let (world, ids) = build_workspace_fixture(1_000);
    let clock = world.clock();
    let mut browser = world.browser();

    // Observing an inactive tab must never implicitly switch focus.
    let ref_obs = observe_browser(
        &mut browser,
        ids.op(1, 1),
        ids.browser_tab_reference,
        10_000,
    )
    .expect("observe inactive tab");
    assert_eq!(
        ref_obs.snapshot.active,
        Some(Target::Browser(ids.browser_tab_intake))
    );
    assert_eq!(
        world.active_target(),
        Some(Target::Browser(ids.browser_tab_intake))
    );

    // Background SelectTab must fail closed without stealing focus.
    let bad_select = world.review_browser_dispatch(
        ids.op(1, 2),
        ids.browser_tab_reference,
        BrowserAction::SelectTab,
        Delivery::Background,
        ref_obs.snapshot.id,
        10_000,
    );
    assert_eq!(
        browser.dispatch(&bad_select).status,
        DispatchStatus::Rejected(AdapterError::ForegroundRequired)
    );
    assert_eq!(
        world.active_target(),
        Some(Target::Browser(ids.browser_tab_intake))
    );

    // Foreground SelectTab switches cleanly to the reference tab and back.
    let select_ref = world.review_browser_dispatch(
        ids.op(1, 3),
        ids.browser_tab_reference,
        BrowserAction::SelectTab,
        Delivery::Foreground,
        ref_obs.snapshot.id,
        10_000,
    );
    assert_eq!(
        browser.dispatch(&select_ref).status,
        DispatchStatus::Accepted
    );
    assert_eq!(
        world.active_browser_tab(ids.browser_tab_intake.session),
        Some(ids.browser_tab_reference.tab)
    );
    assert_eq!(
        world.active_target(),
        Some(Target::Browser(ids.browser_tab_reference))
    );

    // Switch back to intake tab.
    let intake_obs = observe_browser(&mut browser, ids.op(1, 4), ids.browser_tab_intake, 10_000)
        .expect("observe intake");
    let select_intake = world.review_browser_dispatch(
        ids.op(1, 5),
        ids.browser_tab_intake,
        BrowserAction::SelectTab,
        Delivery::Foreground,
        intake_obs.snapshot.id,
        10_000,
    );
    assert_eq!(
        browser.dispatch(&select_intake).status,
        DispatchStatus::Accepted
    );

    // Cross-origin navigation and cross-origin link clicks must fail closed (OutOfScope).
    let obs1 = observe_browser(&mut browser, ids.op(2, 1), ids.browser_tab_intake, 10_000).unwrap();
    let cross_nav = world.review_browser_dispatch(
        ids.op(2, 2),
        ids.browser_tab_intake,
        BrowserAction::Navigate(ids.page_external),
        Delivery::Foreground,
        obs1.snapshot.id,
        10_000,
    );
    assert_eq!(
        browser.dispatch(&cross_nav).status,
        DispatchStatus::Rejected(AdapterError::OutOfScope)
    );

    let cross_click = world.review_browser_dispatch(
        ids.op(2, 3),
        ids.browser_tab_intake,
        BrowserAction::Click(ids.web_external_link),
        Delivery::Foreground,
        obs1.snapshot.id,
        10_000,
    );
    assert_eq!(
        browser.dispatch(&cross_click).status,
        DispatchStatus::Rejected(AdapterError::OutOfScope)
    );

    // Protected field rejects Fill and Copy.
    let fill_protected = world.review_browser_dispatch(
        ids.op(2, 4),
        ids.browser_tab_intake,
        BrowserAction::Fill {
            field: ids.web_protected_field,
            value: ids.slot_intake_title,
        },
        Delivery::Foreground,
        obs1.snapshot.id,
        10_000,
    );
    assert_eq!(
        browser.dispatch(&fill_protected).status,
        DispatchStatus::Rejected(AdapterError::Protected)
    );

    // Submitting form before required title field is filled fails closed.
    let premature_submit = world.review_browser_dispatch(
        ids.op(2, 5),
        ids.browser_tab_intake,
        BrowserAction::Click(ids.web_submit_btn),
        Delivery::Foreground,
        obs1.snapshot.id,
        10_000,
    );
    assert_eq!(
        browser.dispatch(&premature_submit).status,
        DispatchStatus::Rejected(AdapterError::Unavailable)
    );

    // Fill title field, check agree toggle, then submit (triggers 400ms transient loading).
    let fill_title = world.review_browser_dispatch(
        ids.op(3, 1),
        ids.browser_tab_intake,
        BrowserAction::Fill {
            field: ids.web_title_field,
            value: ids.slot_intake_title,
        },
        Delivery::Foreground,
        obs1.snapshot.id,
        10_000,
    );
    assert_eq!(
        browser.dispatch(&fill_title).status,
        DispatchStatus::Accepted
    );

    let obs_after_fill =
        observe_browser(&mut browser, ids.op(3, 2), ids.browser_tab_intake, 10_000).unwrap();
    let title_ctrl = obs_after_fill
        .snapshot
        .controls
        .iter()
        .find(|c| c.control == ids.web_title_field)
        .unwrap();
    assert_eq!(title_ctrl.value_matches, Some(ids.slot_intake_title));
    assert!(title_ctrl.focused);
    assert_eq!(
        world
            .browser_field_value(ids.browser_tab_intake, ids.web_title_field)
            .as_deref(),
        Some("Case NS-2048 Intake")
    );

    let toggle_req = world.review_browser_dispatch(
        ids.op(3, 3),
        ids.browser_tab_intake,
        BrowserAction::Click(ids.web_agree_toggle),
        Delivery::Foreground,
        obs_after_fill.snapshot.id,
        10_000,
    );
    assert_eq!(
        browser.dispatch(&toggle_req).status,
        DispatchStatus::Accepted
    );

    let obs_after_toggle =
        observe_browser(&mut browser, ids.op(3, 4), ids.browser_tab_intake, 10_000).unwrap();
    let agree = obs_after_toggle
        .snapshot
        .controls
        .iter()
        .find(|c| c.control == ids.web_agree_toggle)
        .unwrap();
    assert_eq!(agree.checked, Some(true));

    let submit_req = world.review_browser_dispatch(
        ids.op(3, 5),
        ids.browser_tab_intake,
        BrowserAction::Click(ids.web_submit_btn),
        Delivery::Foreground,
        obs_after_toggle.snapshot.id,
        10_000,
    );
    assert_eq!(
        browser.dispatch(&submit_req).status,
        DispatchStatus::Accepted
    );

    // At +200ms the receipt page is still transiently loading.
    clock.advance_by(200).unwrap();
    let obs_loading =
        observe_browser(&mut browser, ids.op(3, 6), ids.browser_tab_intake, 10_000).unwrap();
    assert_eq!(
        obs_loading.snapshot.surface,
        Surface::Browser {
            context: ids.browser_tab_intake,
            page: ids.page_receipt,
            load: LoadState::Loading,
        }
    );
    assert!(obs_loading.snapshot.controls.is_empty());

    // At +400ms total, page converges to Ready with receipt controls.
    clock.advance_by(200).unwrap();
    let obs_ready =
        observe_browser(&mut browser, ids.op(3, 7), ids.browser_tab_intake, 10_000).unwrap();
    assert_eq!(
        obs_ready.snapshot.surface,
        Surface::Browser {
            context: ids.browser_tab_intake,
            page: ids.page_receipt,
            load: LoadState::Ready,
        }
    );

    // Copy receipt text into scoped slot.
    let copy_req = world.review_browser_dispatch(
        ids.op(3, 8),
        ids.browser_tab_intake,
        BrowserAction::Copy {
            source: ids.web_receipt_text,
            into: ids.slot_receipt_copy,
        },
        Delivery::Background,
        obs_ready.snapshot.id,
        10_000,
    );
    assert_eq!(browser.dispatch(&copy_req).status, DispatchStatus::Accepted);
    let obs_copied =
        observe_browser(&mut browser, ids.op(3, 9), ids.browser_tab_intake, 10_000).unwrap();
    assert_eq!(obs_copied.snapshot.slot_ready, Some(ids.slot_receipt_copy));
    assert_eq!(
        world.slot_text(ids.slot_receipt_copy).as_deref(),
        Some("Receipt NS-2048 accepted for Avery Lin")
    );

    // Navigate to a failing page -> Loading -> Failed.
    let nav_fail = world.review_browser_dispatch(
        ids.op(4, 1),
        ids.browser_tab_intake,
        BrowserAction::Navigate(ids.page_broken),
        Delivery::Foreground,
        obs_copied.snapshot.id,
        10_000,
    );
    assert_eq!(browser.dispatch(&nav_fail).status, DispatchStatus::Accepted);
    clock.advance_by(100).unwrap();
    let obs_fail_loading =
        observe_browser(&mut browser, ids.op(4, 2), ids.browser_tab_intake, 10_000).unwrap();
    assert_eq!(
        obs_fail_loading.snapshot.surface,
        Surface::Browser {
            context: ids.browser_tab_intake,
            page: ids.page_broken,
            load: LoadState::Loading,
        }
    );
    clock.advance_by(150).unwrap();
    let obs_failed =
        observe_browser(&mut browser, ids.op(4, 3), ids.browser_tab_intake, 10_000).unwrap();
    assert_eq!(
        obs_failed.snapshot.surface,
        Surface::Browser {
            context: ids.browser_tab_intake,
            page: ids.page_broken,
            load: LoadState::Failed,
        }
    );
}

#[test]
fn browser_dynamic_dom_click_effects_work_deterministically() {
    let world = FixtureWorld::new(500);
    let clock = world.clock();
    let mut browser = world.browser();

    let session = SessionId(nz(9));
    let origin = OriginId(nz(9));
    let tab = TabId(nz(9));
    let page = PageId(nz(9));
    let ctx = BrowserContext {
        session,
        tab,
        origin,
    };
    let btn_enable = ControlId(nz(901));
    let btn_spawn = ControlId(nz(902));
    let btn_remove = ControlId(nz(903));
    let btn_text = ControlId(nz(904));
    let target_btn = ControlId(nz(905));
    let status_ctrl = ControlId(nz(906));
    let spawned_ctrl = ControlId(nz(907));
    let lbl = LabelId(nz(90));

    let mut disabled_btn = BrowserElement::button(target_btn, lbl, BrowserClickEffect::NoOp);
    disabled_btn.enabled = false;

    world.register_page(PageDefinition {
        page,
        origin,
        url: "https://dynamic.northstar-lab.example/panel".into(),
        title: "Dynamic Panel".into(),
        load_delay_ms: 0,
        fail_load: false,
        elements: vec![
            BrowserElement::button(
                btn_enable,
                lbl,
                BrowserClickEffect::SetElementEnabled {
                    target: target_btn,
                    enabled: true,
                    delay_ms: 50,
                },
            ),
            BrowserElement::button(
                btn_spawn,
                lbl,
                BrowserClickEffect::SpawnElement {
                    element: Box::new(BrowserElement::button(
                        spawned_ctrl,
                        lbl,
                        BrowserClickEffect::NoOp,
                    )),
                    delay_ms: 0,
                },
            ),
            BrowserElement::button(
                btn_remove,
                lbl,
                BrowserClickEffect::RemoveElement {
                    target: spawned_ctrl,
                    delay_ms: 0,
                },
            ),
            BrowserElement::button(
                btn_text,
                lbl,
                BrowserClickEffect::SetElementText {
                    target: status_ctrl,
                    text: "Updated banner".into(),
                    delay_ms: 0,
                },
            ),
            disabled_btn,
            BrowserElement::text(status_ctrl, lbl, "Initial banner"),
        ],
    });
    world.add_browser_session(BrowserSessionConfig {
        session,
        available: true,
        permission_granted: true,
        active_tab: Some(tab),
        tabs: vec![BrowserTabConfig {
            tab,
            origin,
            page,
            load: LoadState::Ready,
            background_supported: false,
            protected_focus: false,
            closed: false,
            override_elements: None,
        }],
    });
    world.set_active_target(Some(Target::Browser(ctx)));

    let op = |seq: u16| OperationId {
        scope: burnos::orchestration::Scope {
            owner: burnos::orchestration::OwnerId(nz(1)),
            workflow: burnos::orchestration::WorkflowId(nz(1)),
            generation: 1,
        },
        step: NonZeroU16::new(1).unwrap(),
        sequence: NonZeroU16::new(seq).unwrap(),
    };

    let obs = observe_browser(&mut browser, op(1), ctx, 5_000).unwrap();
    let req = world.review_browser_dispatch(
        op(2),
        ctx,
        BrowserAction::Click(btn_enable),
        Delivery::Foreground,
        obs.snapshot.id,
        5_000,
    );
    assert_eq!(browser.dispatch(&req).status, DispatchStatus::Accepted);
    clock.advance_by(50).unwrap();
    let obs = observe_browser(&mut browser, op(3), ctx, 5_000).unwrap();
    assert!(
        obs.snapshot
            .controls
            .iter()
            .find(|c| c.control == target_btn)
            .unwrap()
            .enabled
    );

    let req = world.review_browser_dispatch(
        op(4),
        ctx,
        BrowserAction::Click(btn_spawn),
        Delivery::Foreground,
        obs.snapshot.id,
        5_000,
    );
    assert_eq!(browser.dispatch(&req).status, DispatchStatus::Accepted);
    let obs = observe_browser(&mut browser, op(5), ctx, 5_000).unwrap();
    assert!(
        obs.snapshot
            .controls
            .iter()
            .any(|c| c.control == spawned_ctrl)
    );

    let req = world.review_browser_dispatch(
        op(6),
        ctx,
        BrowserAction::Click(btn_remove),
        Delivery::Foreground,
        obs.snapshot.id,
        5_000,
    );
    assert_eq!(browser.dispatch(&req).status, DispatchStatus::Accepted);
    let obs = observe_browser(&mut browser, op(7), ctx, 5_000).unwrap();
    assert!(
        !obs.snapshot
            .controls
            .iter()
            .any(|c| c.control == spawned_ctrl)
    );

    let req = world.review_browser_dispatch(
        op(8),
        ctx,
        BrowserAction::Click(btn_text),
        Delivery::Foreground,
        obs.snapshot.id,
        5_000,
    );
    assert_eq!(browser.dispatch(&req).status, DispatchStatus::Accepted);
    assert_eq!(
        world.browser_field_value(ctx, status_ctrl).as_deref(),
        Some("Updated banner")
    );
}

#[test]
fn multi_app_focus_transitions_state_changes_and_handoff() {
    let (world, ids) = build_workspace_fixture(2_000);
    let clock = world.clock();
    let mut desktop = world.desktop();

    // 1. Pine Terminal: background copy works without stealing focus from Browser.
    let term_obs = observe_app(&mut desktop, ids.op(1, 1), ids.terminal, 20_000).unwrap();
    let bg_copy = world.review_app_dispatch(
        ids.op(1, 2),
        ids.terminal,
        AppAction::Copy {
            source: ids.term_output,
            into: ids.slot_term_copy,
        },
        Delivery::Background,
        term_obs.snapshot.id,
        20_000,
    );
    assert_eq!(desktop.dispatch(&bg_copy).status, DispatchStatus::Accepted);
    assert_eq!(
        world.active_target(),
        Some(Target::Browser(ids.browser_tab_intake))
    );
    assert_eq!(
        world.slot_text(ids.slot_term_copy).as_deref(),
        Some("bench ready: 0 warnings")
    );

    // Background FocusWindow must fail closed (ForegroundRequired).
    let term_obs2 = observe_app(&mut desktop, ids.op(1, 3), ids.terminal, 20_000).unwrap();
    let bg_focus = world.review_app_dispatch(
        ids.op(1, 4),
        ids.terminal,
        AppAction::FocusWindow,
        Delivery::Background,
        term_obs2.snapshot.id,
        20_000,
    );
    assert_eq!(
        desktop.dispatch(&bg_focus).status,
        DispatchStatus::Rejected(AdapterError::ForegroundRequired)
    );

    // Focus Terminal, run check command (300ms delay), then copy updated output to virtual clipboard.
    let focus_term = world.review_app_dispatch(
        ids.op(2, 1),
        ids.terminal,
        AppAction::FocusWindow,
        Delivery::Foreground,
        term_obs2.snapshot.id,
        20_000,
    );
    assert_eq!(
        desktop.dispatch(&focus_term).status,
        DispatchStatus::Accepted
    );
    assert_eq!(world.active_target(), Some(Target::App(ids.terminal)));

    let term_focused = observe_app(&mut desktop, ids.op(2, 2), ids.terminal, 20_000).unwrap();
    let run_cmd = world.review_app_dispatch(
        ids.op(2, 3),
        ids.terminal,
        AppAction::Click(ids.term_run_btn),
        Delivery::Foreground,
        term_focused.snapshot.id,
        20_000,
    );
    assert_eq!(desktop.dispatch(&run_cmd).status, DispatchStatus::Accepted);
    // Before 300ms convergence, output is unchanged.
    clock.advance_by(150).unwrap();
    assert_eq!(
        world
            .app_field_value(ids.terminal, ids.term_output)
            .as_deref(),
        Some("bench ready: 0 warnings")
    );
    clock.advance_by(150).unwrap();
    assert_eq!(
        world
            .app_field_value(ids.terminal, ids.term_output)
            .as_deref(),
        Some("check passed: 14 specs ok")
    );

    let term_done = observe_app(&mut desktop, ids.op(2, 4), ids.terminal, 20_000).unwrap();
    let clip_copy = world.review_app_dispatch(
        ids.op(2, 5),
        ids.terminal,
        AppAction::Click(ids.term_copy_btn),
        Delivery::Foreground,
        term_done.snapshot.id,
        20_000,
    );
    assert_eq!(
        desktop.dispatch(&clip_copy).status,
        DispatchStatus::Accepted
    );
    assert_eq!(
        world.virtual_clipboard_text().as_deref(),
        Some("check passed: 14 specs ok")
    );
    assert_eq!(
        world.virtual_clipboard_source(),
        Some(Target::App(ids.terminal))
    );

    // 2. Northstar Editor: switch focus, check duplicate Apply labels, paste virtual clipboard, save.
    let ed_obs = observe_app(&mut desktop, ids.op(3, 1), ids.editor, 20_000).unwrap();
    let duplicate_applies: Vec<_> = ed_obs
        .snapshot
        .controls
        .iter()
        .filter(|c| c.label == ids.label_apply)
        .collect();
    assert_eq!(duplicate_applies.len(), 2);
    assert_ne!(duplicate_applies[0].control, duplicate_applies[1].control);

    // Background click on Editor must fail closed (background_supported == false).
    let ed_bg = world.review_app_dispatch(
        ids.op(3, 2),
        ids.editor,
        AppAction::Click(ids.editor_apply_second),
        Delivery::Background,
        ed_obs.snapshot.id,
        20_000,
    );
    assert_eq!(
        desktop.dispatch(&ed_bg).status,
        DispatchStatus::Rejected(AdapterError::ForegroundRequired)
    );

    let focus_ed = world.review_app_dispatch(
        ids.op(3, 3),
        ids.editor,
        AppAction::FocusWindow,
        Delivery::Foreground,
        ed_obs.snapshot.id,
        20_000,
    );
    assert_eq!(desktop.dispatch(&focus_ed).status, DispatchStatus::Accepted);
    assert_eq!(world.active_target(), Some(Target::App(ids.editor)));

    // Toggle only the second duplicate "Apply" control.
    let ed_obs2 = observe_app(&mut desktop, ids.op(3, 4), ids.editor, 20_000).unwrap();
    let click_second = world.review_app_dispatch(
        ids.op(3, 5),
        ids.editor,
        AppAction::Click(ids.editor_apply_second),
        Delivery::Foreground,
        ed_obs2.snapshot.id,
        20_000,
    );
    assert_eq!(
        desktop.dispatch(&click_second).status,
        DispatchStatus::Accepted
    );
    let ed_obs3 = observe_app(&mut desktop, ids.op(3, 6), ids.editor, 20_000).unwrap();
    assert_eq!(
        ed_obs3
            .snapshot
            .controls
            .iter()
            .find(|c| c.control == ids.editor_apply_first)
            .unwrap()
            .checked,
        Some(false)
    );
    assert_eq!(
        ed_obs3
            .snapshot
            .controls
            .iter()
            .find(|c| c.control == ids.editor_apply_second)
            .unwrap()
            .checked,
        Some(true)
    );

    // Focus editor body, paste virtual clipboard, verify dirty state, then save.
    let focus_body = world.review_app_dispatch(
        ids.op(3, 7),
        ids.editor,
        AppAction::FocusField(ids.editor_body),
        Delivery::Foreground,
        ed_obs3.snapshot.id,
        20_000,
    );
    assert_eq!(
        desktop.dispatch(&focus_body).status,
        DispatchStatus::Accepted
    );

    let ed_obs4 = observe_app(&mut desktop, ids.op(3, 8), ids.editor, 20_000).unwrap();
    let paste_req = world.review_app_dispatch(
        ids.op(3, 9),
        ids.editor,
        AppAction::Click(ids.editor_paste_btn),
        Delivery::Foreground,
        ed_obs4.snapshot.id,
        20_000,
    );
    assert_eq!(
        desktop.dispatch(&paste_req).status,
        DispatchStatus::Accepted
    );
    assert_eq!(
        world
            .app_field_value(ids.editor, ids.editor_body)
            .as_deref(),
        Some("check passed: 14 specs ok")
    );
    let summary_dirty = world.state_summary();
    let ed_sum = summary_dirty
        .app_windows
        .iter()
        .find(|w| w.context == ids.editor)
        .unwrap();
    assert!(ed_sum.dirty);
    assert_eq!(ed_sum.saved_count, 0);

    let ed_obs5 = observe_app(&mut desktop, ids.op(3, 10), ids.editor, 20_000).unwrap();
    let save_ed = world.review_app_dispatch(
        ids.op(3, 11),
        ids.editor,
        AppAction::Click(ids.editor_save_btn),
        Delivery::Foreground,
        ed_obs5.snapshot.id,
        20_000,
    );
    assert_eq!(desktop.dispatch(&save_ed).status, DispatchStatus::Accepted);
    let summary_clean = world.state_summary();
    let ed_sum = summary_clean
        .app_windows
        .iter()
        .find(|w| w.context == ids.editor)
        .unwrap();
    assert!(!ed_sum.dirty);
    assert_eq!(ed_sum.saved_count, 1);

    // 3. Loom Notes: focus, insert slot, save (disables Save button on save).
    let notes_obs = observe_app(&mut desktop, ids.op(4, 1), ids.notes, 20_000).unwrap();
    let focus_notes = world.review_app_dispatch(
        ids.op(4, 2),
        ids.notes,
        AppAction::FocusWindow,
        Delivery::Foreground,
        notes_obs.snapshot.id,
        20_000,
    );
    assert_eq!(
        desktop.dispatch(&focus_notes).status,
        DispatchStatus::Accepted
    );

    let notes_obs2 = observe_app(&mut desktop, ids.op(4, 3), ids.notes, 20_000).unwrap();
    let focus_notes_field = world.review_app_dispatch(
        ids.op(4, 4),
        ids.notes,
        AppAction::FocusField(ids.notes_body),
        Delivery::Foreground,
        notes_obs2.snapshot.id,
        20_000,
    );
    assert_eq!(
        desktop.dispatch(&focus_notes_field).status,
        DispatchStatus::Accepted
    );

    let notes_obs3 = observe_app(&mut desktop, ids.op(4, 5), ids.notes, 20_000).unwrap();
    let insert_note = world.review_app_dispatch(
        ids.op(4, 6),
        ids.notes,
        AppAction::Insert {
            field: ids.notes_body,
            value: ids.slot_term_copy,
        },
        Delivery::Foreground,
        notes_obs3.snapshot.id,
        20_000,
    );
    assert_eq!(
        desktop.dispatch(&insert_note).status,
        DispatchStatus::Accepted
    );

    let notes_obs4 = observe_app(&mut desktop, ids.op(4, 7), ids.notes, 20_000).unwrap();
    let save_note = world.review_app_dispatch(
        ids.op(4, 8),
        ids.notes,
        AppAction::Click(ids.notes_save_btn),
        Delivery::Foreground,
        notes_obs4.snapshot.id,
        20_000,
    );
    assert_eq!(
        desktop.dispatch(&save_note).status,
        DispatchStatus::Accepted
    );
    let notes_obs5 = observe_app(&mut desktop, ids.op(4, 9), ids.notes, 20_000).unwrap();
    assert!(
        !notes_obs5
            .snapshot
            .controls
            .iter()
            .find(|c| c.control == ids.notes_save_btn)
            .unwrap()
            .enabled
    );

    // 4. Harbor Mail: hand off virtual clipboard to slot, focus, insert, send.
    world.handoff_clipboard_to_slot(ids.slot_mail_body).unwrap();
    let mail_obs = observe_app(&mut desktop, ids.op(5, 1), ids.mail, 20_000).unwrap();
    let focus_mail = world.review_app_dispatch(
        ids.op(5, 2),
        ids.mail,
        AppAction::FocusWindow,
        Delivery::Foreground,
        mail_obs.snapshot.id,
        20_000,
    );
    assert_eq!(
        desktop.dispatch(&focus_mail).status,
        DispatchStatus::Accepted
    );
    let mail_obs2 = observe_app(&mut desktop, ids.op(5, 3), ids.mail, 20_000).unwrap();
    let focus_mail_body = world.review_app_dispatch(
        ids.op(5, 4),
        ids.mail,
        AppAction::FocusField(ids.mail_body),
        Delivery::Foreground,
        mail_obs2.snapshot.id,
        20_000,
    );
    assert_eq!(
        desktop.dispatch(&focus_mail_body).status,
        DispatchStatus::Accepted
    );
    let mail_obs3 = observe_app(&mut desktop, ids.op(5, 5), ids.mail, 20_000).unwrap();
    let insert_mail = world.review_app_dispatch(
        ids.op(5, 6),
        ids.mail,
        AppAction::Insert {
            field: ids.mail_body,
            value: ids.slot_mail_body,
        },
        Delivery::Foreground,
        mail_obs3.snapshot.id,
        20_000,
    );
    assert_eq!(
        desktop.dispatch(&insert_mail).status,
        DispatchStatus::Accepted
    );
    let mail_obs4 = observe_app(&mut desktop, ids.op(5, 7), ids.mail, 20_000).unwrap();
    let send_mail = world.review_app_dispatch(
        ids.op(5, 8),
        ids.mail,
        AppAction::Click(ids.mail_send_btn),
        Delivery::Foreground,
        mail_obs4.snapshot.id,
        20_000,
    );
    assert_eq!(
        desktop.dispatch(&send_mail).status,
        DispatchStatus::Accepted
    );
    assert_eq!(
        world.app_sent_messages(ids.mail),
        vec![(
            "team@northstar-lab.example".into(),
            "check passed: 14 specs ok".into()
        )]
    );

    // 5. Relay Chat: focus, insert, send.
    let chat_obs = observe_app(&mut desktop, ids.op(6, 1), ids.chat, 20_000).unwrap();
    let focus_chat = world.review_app_dispatch(
        ids.op(6, 2),
        ids.chat,
        AppAction::FocusWindow,
        Delivery::Foreground,
        chat_obs.snapshot.id,
        20_000,
    );
    assert_eq!(
        desktop.dispatch(&focus_chat).status,
        DispatchStatus::Accepted
    );
    let chat_obs2 = observe_app(&mut desktop, ids.op(6, 3), ids.chat, 20_000).unwrap();
    let focus_chat_in = world.review_app_dispatch(
        ids.op(6, 4),
        ids.chat,
        AppAction::FocusField(ids.chat_input),
        Delivery::Foreground,
        chat_obs2.snapshot.id,
        20_000,
    );
    assert_eq!(
        desktop.dispatch(&focus_chat_in).status,
        DispatchStatus::Accepted
    );
    let chat_obs3 = observe_app(&mut desktop, ids.op(6, 5), ids.chat, 20_000).unwrap();
    let insert_chat = world.review_app_dispatch(
        ids.op(6, 6),
        ids.chat,
        AppAction::Insert {
            field: ids.chat_input,
            value: ids.slot_mail_body,
        },
        Delivery::Foreground,
        chat_obs3.snapshot.id,
        20_000,
    );
    assert_eq!(
        desktop.dispatch(&insert_chat).status,
        DispatchStatus::Accepted
    );
    let chat_obs4 = observe_app(&mut desktop, ids.op(6, 7), ids.chat, 20_000).unwrap();
    let send_chat = world.review_app_dispatch(
        ids.op(6, 8),
        ids.chat,
        AppAction::Click(ids.chat_send_btn),
        Delivery::Foreground,
        chat_obs4.snapshot.id,
        20_000,
    );
    assert_eq!(
        desktop.dispatch(&send_chat).status,
        DispatchStatus::Accepted
    );
    assert_eq!(
        world.app_sent_messages(ids.chat),
        vec![("#release-desk".into(), "check passed: 14 specs ok".into())]
    );
}

#[test]
fn clock_scheduler_and_priority_first_event_source() {
    let clock = DeterministicClock::standalone(100);
    assert_eq!(clock.now_ms(), 100);
    assert_eq!(clock.advance_to(99), Err(ClockError::Regression));
    assert_eq!(clock.advance_by(u64::MAX), Err(ClockError::Overflow));
    assert_eq!(clock.advance_to(250), Ok(250));
    assert_eq!(clock.step_next_scheduled(), None);

    let (world, ids) = build_workspace_fixture(500);
    let clock = world.clock();
    let mut events = world.events();

    // Schedule out-of-order signals across timestamps and priorities.
    events.schedule_signal(InterruptionSignal {
        scope: ids.scope,
        at_ms: 500,
        sequence: 0,
        kind: Interruption::Resume,
    });
    events.schedule_signal(InterruptionSignal {
        scope: ids.scope,
        at_ms: 510,
        sequence: 0,
        kind: Interruption::Pause,
    });
    events.schedule_signal(InterruptionSignal {
        scope: ids.scope,
        at_ms: 520,
        sequence: 0,
        kind: Interruption::Cancel,
    });
    events.schedule_signal(InterruptionSignal {
        scope: ids.scope,
        at_ms: 530,
        sequence: 0,
        kind: Interruption::Stop,
    });
    events.schedule_signal(InterruptionSignal {
        scope: ids.scope,
        at_ms: 600,
        sequence: 0,
        kind: Interruption::Steer(ids.utterance),
    });
    assert_eq!(events.pending_count(), 5);

    // At 500ms only Resume is ready.
    assert_eq!(events.poll_signal(500).unwrap().kind, Interruption::Resume);
    assert_eq!(events.poll_signal(500), None);

    // At 530ms, Stop (530ms) preempts Cancel (520ms) and Pause (510ms); Steer (600ms) is not ready.
    clock.advance_to(530).unwrap();
    let s1 = events.poll_signal(clock.now_ms()).unwrap();
    let s2 = events.poll_signal(clock.now_ms()).unwrap();
    let s3 = events.poll_signal(clock.now_ms()).unwrap();
    assert_eq!(s1.kind, Interruption::Stop);
    assert_eq!(s2.kind, Interruption::Cancel);
    assert_eq!(s3.kind, Interruption::Pause);
    assert_eq!(events.poll_signal(clock.now_ms()), None);

    // Verify generation invalidation on Stop.
    let next_scope = s1.next_scope(ids.scope).unwrap();
    assert_eq!(next_scope.generation, ids.scope.generation + 1);
    assert_eq!(s2.next_scope(next_scope), None);

    // At 600ms, Steer becomes ready.
    clock.advance_to(600).unwrap();
    assert_eq!(
        events.poll_signal(clock.now_ms()).unwrap().kind,
        Interruption::Steer(ids.utterance)
    );
    assert_eq!(events.pending_count(), 0);

    // Scheduled EmitSignal and browser protected focus toggle.
    let (world2, ids2) = build_workspace_fixture(100);
    let clock2 = world2.clock();
    let mut events2 = world2.events();
    let mut browser2 = world2.browser();
    world2.schedule(
        150,
        ScheduledEffect::EmitSignal(InterruptionSignal {
            scope: ids2.scope,
            at_ms: 150,
            sequence: 0,
            kind: Interruption::Pause,
        }),
    );
    world2.schedule(
        150,
        ScheduledEffect::SetBrowserProtectedFocus {
            context: ids2.browser_tab_intake,
            protected: true,
        },
    );
    clock2.advance_to(150).unwrap();
    assert_eq!(
        events2.poll_signal(clock2.now_ms()).unwrap().kind,
        Interruption::Pause
    );
    assert_eq!(
        observe_browser(&mut browser2, ids2.op(1, 1), ids2.browser_tab_intake, 5_000),
        Err(AdapterError::Protected)
    );
    world2.schedule(
        180,
        ScheduledEffect::SetBrowserProtectedFocus {
            context: ids2.browser_tab_intake,
            protected: false,
        },
    );
    clock2.advance_to(180).unwrap();
    assert!(observe_browser(&mut browser2, ids2.op(1, 2), ids2.browser_tab_intake, 5_000).is_ok());

    // Standalone event source also respects priority order and sequence tie-breaking.
    let mut standalone = DeterministicEventSource::standalone();
    standalone.schedule_signal(InterruptionSignal {
        scope: ids.scope,
        at_ms: 10,
        sequence: 5,
        kind: Interruption::Enqueue(ids.utterance),
    });
    standalone.schedule_signal(InterruptionSignal {
        scope: ids.scope,
        at_ms: 10,
        sequence: 2,
        kind: Interruption::BargeIn(ids.utterance),
    });
    assert_eq!(
        standalone.poll_signal(10).unwrap().kind,
        Interruption::BargeIn(ids.utterance)
    );
    assert_eq!(
        standalone.poll_signal(10).unwrap().kind,
        Interruption::Enqueue(ids.utterance)
    );
}

#[test]
fn fault_delayed_state_convergence_and_app_launch() {
    let (world, ids) = build_workspace_fixture(1_000);
    let clock = world.clock();
    let mut browser = world.browser();
    let mut desktop = world.desktop();

    // Register a not-yet-running app and schedule its launch convergence for +1_200ms.
    let launching_app = AppContext {
        app: AppId(nz(88)),
        process: ProcessId(nz(8801)),
        window: WindowId(nz(8802)),
    };
    world.add_app_window(AppWindowConfig {
        context: launching_app,
        kind: AppKind::Notes,
        name: "Cedar Scratchpad".into(),
        title: "Cedar Scratchpad".into(),
        running: false,
        permission_granted: true,
        identity_verified: true,
        protected_focus: false,
        background_supported: false,
        controls: vec![AppControl::field(
            ControlId(nz(881)),
            ids.label_apply,
            "",
            false,
        )],
    });
    world.schedule(
        2_200,
        ScheduledEffect::CompleteAppLaunch {
            context: launching_app,
            focus: true,
        },
    );
    assert_eq!(clock.pending_scheduled_count(), 1);

    let mut budget = Budget::new(ExecutionBounds::default(), clock.now_ms()).unwrap();
    budget.charge(Charge::StartStep, clock.now_ms()).unwrap();
    budget
        .charge(Charge::Verify(Window::Launch), clock.now_ms())
        .unwrap();

    // Poll 1 at 1_500ms -> still Unavailable.
    clock.advance_to(1_500).unwrap();
    budget.charge(Charge::Poll, clock.now_ms()).unwrap();
    assert_eq!(
        observe_app(&mut desktop, ids.op(1, 1), launching_app, 10_000),
        Err(AdapterError::Unavailable)
    );

    // Step directly to next scheduled event (2_200ms) -> app is running and focused.
    assert_eq!(clock.step_next_scheduled(), Some(2_200));
    budget.charge(Charge::Poll, clock.now_ms()).unwrap();
    let obs = observe_app(&mut desktop, ids.op(1, 2), launching_app, 10_000).unwrap();
    assert_eq!(obs.snapshot.active, Some(Target::App(launching_app)));
    budget.charge(Charge::FinishStep, clock.now_ms()).unwrap();

    // Delayed convergence fault hook on a browser Fill action.
    world.set_active_target(Some(Target::Browser(ids.browser_tab_intake)));
    let web_obs =
        observe_browser(&mut browser, ids.op(2, 1), ids.browser_tab_intake, 10_000).unwrap();
    world.inject_fault(
        FaultTrigger::OnBrowserAction {
            context: Some(ids.browser_tab_intake),
            action: Some(BrowserAction::Fill {
                field: ids.web_title_field,
                value: ids.slot_intake_title,
            }),
        },
        FaultEffect::DelayConvergence { delay_ms: 500 },
    );
    let fill_req = world.review_browser_dispatch(
        ids.op(2, 2),
        ids.browser_tab_intake,
        BrowserAction::Fill {
            field: ids.web_title_field,
            value: ids.slot_intake_title,
        },
        Delivery::Foreground,
        web_obs.snapshot.id,
        10_000,
    );
    assert_eq!(browser.dispatch(&fill_req).status, DispatchStatus::Accepted);

    // Immediately after dispatch, field has NOT converged yet.
    let mid = observe_browser(&mut browser, ids.op(2, 3), ids.browser_tab_intake, 10_000).unwrap();
    assert_eq!(
        mid.snapshot
            .controls
            .iter()
            .find(|c| c.control == ids.web_title_field)
            .unwrap()
            .value_matches,
        None
    );

    clock.advance_by(500).unwrap();
    let done = observe_browser(&mut browser, ids.op(2, 4), ids.browser_tab_intake, 10_000).unwrap();
    assert_eq!(
        done.snapshot
            .controls
            .iter()
            .find(|c| c.control == ids.web_title_field)
            .unwrap()
            .value_matches,
        Some(ids.slot_intake_title)
    );
}

#[test]
fn fault_stale_observations_and_post_observe_drift() {
    let (world, ids) = build_workspace_fixture(50_000);
    let clock = world.clock();
    let mut browser = world.browser();
    let mut desktop = world.desktop();

    // 1. ReturnStaleObservation returns an already-expired snapshot (age == SNAPSHOT_MS).
    world.inject_fault(
        FaultTrigger::NextObserve {
            target: Some(Target::Browser(ids.browser_tab_intake)),
        },
        FaultEffect::ReturnStaleObservation {
            age_ms: SNAPSHOT_MS,
        },
    );
    let stale_obs =
        observe_browser(&mut browser, ids.op(1, 1), ids.browser_tab_intake, 100_000).unwrap();
    assert!(!stale_obs.snapshot.fresh_at(clock.now_ms()));
    let req = world.review_browser_dispatch(
        ids.op(1, 2),
        ids.browser_tab_intake,
        BrowserAction::Click(ids.web_agree_toggle),
        Delivery::Foreground,
        stale_obs.snapshot.id,
        100_000,
    );
    assert_eq!(
        browser.dispatch(&req).status,
        DispatchStatus::Rejected(AdapterError::Stale)
    );

    // 2. DriftAfterObserve mutates live DOM immediately after observe -> dispatch rejected as Stale.
    world.inject_fault(
        FaultTrigger::NextObserve {
            target: Some(Target::Browser(ids.browser_tab_intake)),
        },
        FaultEffect::DriftAfterObserve {
            bump_revision: true,
            hide_control: None,
            disable_control: Some(ids.web_agree_toggle),
        },
    );
    let drifted =
        observe_browser(&mut browser, ids.op(1, 3), ids.browser_tab_intake, 100_000).unwrap();
    assert!(drifted.snapshot.fresh_at(clock.now_ms()));
    let req2 = world.review_browser_dispatch(
        ids.op(1, 4),
        ids.browser_tab_intake,
        BrowserAction::Click(ids.web_agree_toggle),
        Delivery::Foreground,
        drifted.snapshot.id,
        100_000,
    );
    assert_eq!(
        browser.dispatch(&req2).status,
        DispatchStatus::Rejected(AdapterError::Stale)
    );

    // 3. Scheduled desktop drift invalidates snapshot before dispatch.
    world.set_active_target(Some(Target::App(ids.editor)));
    let ed_obs = observe_app(&mut desktop, ids.op(2, 1), ids.editor, 200_000).unwrap();
    world.schedule(
        50_100,
        ScheduledEffect::MutateAppDrift {
            context: ids.editor,
            bump_revision: true,
            hide_control: Some(ids.editor_apply_first),
            disable_control: None,
        },
    );
    clock.advance_to(50_100).unwrap();
    let ed_req = world.review_app_dispatch(
        ids.op(2, 2),
        ids.editor,
        AppAction::Click(ids.editor_apply_second),
        Delivery::Foreground,
        ed_obs.snapshot.id,
        200_000,
    );
    assert_eq!(
        desktop.dispatch(&ed_req).status,
        DispatchStatus::Rejected(AdapterError::Stale)
    );

    // 4. Scheduled browser tab drift invalidates snapshot before dispatch.
    world.set_active_target(Some(Target::Browser(ids.browser_tab_reference)));
    let ref_obs = observe_browser(
        &mut browser,
        ids.op(3, 1),
        ids.browser_tab_reference,
        200_000,
    )
    .unwrap();
    world.schedule(
        clock.now_ms() + 10,
        ScheduledEffect::MutateTabDrift {
            context: ids.browser_tab_reference,
            bump_revision: true,
            hide_control: None,
            disable_control: Some(ids.web_back_link),
        },
    );
    clock.advance_by(10).unwrap();
    let stale_ref_req = world.review_browser_dispatch(
        ids.op(3, 2),
        ids.browser_tab_reference,
        BrowserAction::Click(ids.web_back_link),
        Delivery::Foreground,
        ref_obs.snapshot.id,
        200_000,
    );
    assert_eq!(
        browser.dispatch(&stale_ref_req).status,
        DispatchStatus::Rejected(AdapterError::Stale)
    );

    // 5. Natural snapshot age expiration after SNAPSHOT_MS.
    world.set_active_target(Some(Target::App(ids.editor)));
    let fresh_ed = observe_app(&mut desktop, ids.op(2, 3), ids.editor, 200_000).unwrap();
    clock.advance_by(SNAPSHOT_MS).unwrap();
    let expired_snap_req = world.review_app_dispatch(
        ids.op(2, 4),
        ids.editor,
        AppAction::Click(ids.editor_apply_second),
        Delivery::Foreground,
        fresh_ed.snapshot.id,
        200_000,
    );
    assert_eq!(
        desktop.dispatch(&expired_snap_req).status,
        DispatchStatus::Rejected(AdapterError::Stale)
    );
}

#[test]
fn fault_focus_theft_across_all_timings() {
    let (world, ids) = build_workspace_fixture(1_000);
    let clock = world.clock();
    let mut desktop = world.desktop();

    world.set_active_target(Some(Target::App(ids.editor)));

    // 1. BeforeObserve focus theft -> observe sees active == Some(mail).
    world.inject_fault(
        FaultTrigger::NextObserve {
            target: Some(Target::App(ids.editor)),
        },
        FaultEffect::StealFocus {
            to: Some(Target::App(ids.mail)),
            timing: FocusTheftTiming::BeforeObserve,
        },
    );
    let obs = observe_app(&mut desktop, ids.op(1, 1), ids.editor, 10_000).unwrap();
    assert_eq!(obs.snapshot.active, Some(Target::App(ids.mail)));

    // Restore editor focus, observe cleanly, then inject BeforeDispatch theft -> Rejected(FocusChanged).
    world.set_active_target(Some(Target::App(ids.editor)));
    let obs_ok = observe_app(&mut desktop, ids.op(1, 2), ids.editor, 10_000).unwrap();
    world.inject_fault(
        FaultTrigger::NextDispatch {
            target: Some(Target::App(ids.editor)),
        },
        FaultEffect::StealFocus {
            to: Some(Target::App(ids.chat)),
            timing: FocusTheftTiming::BeforeDispatch,
        },
    );
    let click_req = world.review_app_dispatch(
        ids.op(1, 3),
        ids.editor,
        AppAction::Click(ids.editor_apply_first),
        Delivery::Foreground,
        obs_ok.snapshot.id,
        10_000,
    );
    assert_eq!(
        desktop.dispatch(&click_req).status,
        DispatchStatus::Rejected(AdapterError::FocusChanged)
    );
    // Verify no mutation happened.
    let verify_unchanged = observe_app(&mut desktop, ids.op(1, 4), ids.editor, 10_000).unwrap();
    assert_eq!(
        verify_unchanged
            .snapshot
            .controls
            .iter()
            .find(|c| c.control == ids.editor_apply_first)
            .unwrap()
            .checked,
        Some(false)
    );

    // 3. DuringDispatch theft -> OutcomeUnknown(FocusChanged).
    world.set_active_target(Some(Target::App(ids.editor)));
    let obs_during = observe_app(&mut desktop, ids.op(2, 1), ids.editor, 10_000).unwrap();
    world.inject_fault(
        FaultTrigger::NextDispatch {
            target: Some(Target::App(ids.editor)),
        },
        FaultEffect::StealFocus {
            to: None,
            timing: FocusTheftTiming::DuringDispatch,
        },
    );
    let during_req = world.review_app_dispatch(
        ids.op(2, 2),
        ids.editor,
        AppAction::Click(ids.editor_apply_first),
        Delivery::Foreground,
        obs_during.snapshot.id,
        10_000,
    );
    assert_eq!(
        desktop.dispatch(&during_req).status,
        DispatchStatus::OutcomeUnknown(AdapterError::FocusChanged)
    );
    assert_eq!(world.active_target(), None);

    // 4. AfterDispatch theft -> Accepted, then post-observe sees active != editor.
    world.set_active_target(Some(Target::App(ids.editor)));
    let obs_after = observe_app(&mut desktop, ids.op(3, 1), ids.editor, 10_000).unwrap();
    world.inject_fault(
        FaultTrigger::NextDispatch {
            target: Some(Target::App(ids.editor)),
        },
        FaultEffect::StealFocus {
            to: Some(Target::App(ids.mail)),
            timing: FocusTheftTiming::AfterDispatch,
        },
    );
    let after_req = world.review_app_dispatch(
        ids.op(3, 2),
        ids.editor,
        AppAction::Click(ids.editor_apply_first),
        Delivery::Foreground,
        obs_after.snapshot.id,
        10_000,
    );
    assert_eq!(
        desktop.dispatch(&after_req).status,
        DispatchStatus::Accepted
    );
    let verify_after = observe_app(&mut desktop, ids.op(3, 3), ids.editor, 10_000).unwrap();
    assert_eq!(verify_after.snapshot.active, Some(Target::App(ids.mail)));

    // 5. Scheduled external focus theft to unknown window (`None`).
    world.schedule(1_200, ScheduledEffect::SetFocus { to: None });
    clock.advance_to(1_200).unwrap();
    assert_eq!(world.active_target(), None);
}

#[test]
fn fault_action_rejections_reviews_and_uncertain_outcomes() {
    let (world, ids) = build_workspace_fixture(1_000);
    let clock = world.clock();
    let mut browser = world.browser();
    let mut desktop = world.desktop();

    // Transient observe fault (eligible for RecoveryPolicy::RetryRead on Observe only).
    world.inject_fault(
        FaultTrigger::OnCallIndex {
            surface: FaultSurface::BrowserObserve,
            call_index: 1,
        },
        FaultEffect::RejectObserve(AdapterError::Transient),
    );
    assert_eq!(
        observe_browser(&mut browser, ids.op(1, 1), ids.browser_tab_intake, 5_000),
        Err(AdapterError::Transient)
    );
    assert!(RecoveryPolicy::RetryRead.allows_retry(
        Action::Observe(Target::Browser(ids.browser_tab_intake)),
        AdapterError::Transient
    ));
    let obs = observe_browser(&mut browser, ids.op(1, 2), ids.browser_tab_intake, 5_000).unwrap();

    // Review validation: unknown review, tampered fields, replay rejection, shorter owner expiry, REVIEW_MS expiry.
    let missing_review = DispatchRequest {
        operation: ids.op(1, 3),
        target: ids.browser_tab_intake,
        action: BrowserAction::Click(ids.web_agree_toggle),
        delivery: Delivery::Foreground,
        expected_snapshot: obs.snapshot.id,
        review: ReviewId(nz(999)),
        proposed_ms: clock.now_ms(),
        deadline_ms: 5_000,
    };
    assert_eq!(
        browser.dispatch(&missing_review).status,
        DispatchStatus::Rejected(AdapterError::ReviewInvalid)
    );

    let mut tampered = world.review_browser_dispatch(
        ids.op(1, 4),
        ids.browser_tab_intake,
        BrowserAction::Click(ids.web_agree_toggle),
        Delivery::Foreground,
        obs.snapshot.id,
        5_000,
    );
    tampered.action = BrowserAction::Click(ids.web_submit_btn);
    assert_eq!(
        browser.dispatch(&tampered).status,
        DispatchStatus::Rejected(AdapterError::ReviewInvalid)
    );

    let valid_once = world.review_browser_dispatch(
        ids.op(1, 5),
        ids.browser_tab_intake,
        BrowserAction::Click(ids.web_agree_toggle),
        Delivery::Foreground,
        obs.snapshot.id,
        5_000,
    );
    assert_eq!(
        browser.dispatch(&valid_once).status,
        DispatchStatus::Accepted
    );
    // Replaying the exact same consumed review must fail closed.
    assert_eq!(
        browser.dispatch(&valid_once).status,
        DispatchStatus::Rejected(AdapterError::ReviewInvalid)
    );

    // Shorter owner expiry overrides REVIEW_MS.
    let obs2 = observe_browser(&mut browser, ids.op(2, 1), ids.browser_tab_intake, 50_000).unwrap();
    let short_review_id = world.issue_review(ReviewBinding {
        operation: ids.op(2, 2),
        target: Target::Browser(ids.browser_tab_intake),
        action: Action::Browser(
            ids.browser_tab_intake,
            BrowserAction::Click(ids.web_agree_toggle),
        ),
        delivery: Delivery::Foreground,
        expected_snapshot: obs2.snapshot.id,
        proposed_ms: clock.now_ms(),
        expires_ms: clock.now_ms() + 100,
    });
    clock.advance_by(100).unwrap();
    let short_req = DispatchRequest {
        operation: ids.op(2, 2),
        target: ids.browser_tab_intake,
        action: BrowserAction::Click(ids.web_agree_toggle),
        delivery: Delivery::Foreground,
        expected_snapshot: obs2.snapshot.id,
        review: short_review_id,
        proposed_ms: 1_000,
        deadline_ms: 50_000,
    };
    assert!(short_req.within_window(clock.now_ms()));
    assert_eq!(
        browser.dispatch(&short_req).status,
        DispatchStatus::Rejected(AdapterError::ReviewInvalid)
    );

    // Full REVIEW_MS window expiry.
    let expiring = world.review_browser_dispatch(
        ids.op(2, 3),
        ids.browser_tab_intake,
        BrowserAction::Click(ids.web_agree_toggle),
        Delivery::Foreground,
        obs2.snapshot.id,
        100_000,
    );
    clock.advance_by(REVIEW_MS).unwrap();
    assert_eq!(
        browser.dispatch(&expiring).status,
        DispatchStatus::Rejected(AdapterError::ReviewInvalid)
    );

    // Timeout on observe and dispatch.
    assert_eq!(
        observe_browser(
            &mut browser,
            ids.op(2, 4),
            ids.browser_tab_intake,
            clock.now_ms()
        ),
        Err(AdapterError::Timeout)
    );
    let obs3 =
        observe_browser(&mut browser, ids.op(2, 5), ids.browser_tab_intake, 100_000).unwrap();
    let timed_out = world.review_browser_dispatch(
        ids.op(2, 6),
        ids.browser_tab_intake,
        BrowserAction::Click(ids.web_agree_toggle),
        Delivery::Foreground,
        obs3.snapshot.id,
        clock.now_ms(),
    );
    assert_eq!(
        browser.dispatch(&timed_out).status,
        DispatchStatus::Rejected(AdapterError::Timeout)
    );

    // OutcomeUnknownDispatch: once WITHOUT applying effect, once WITH applying effect.
    world.inject_fault(
        FaultTrigger::OnOperation(ids.op(3, 1)),
        FaultEffect::OutcomeUnknownDispatch {
            error: AdapterError::Timeout,
            apply_effect_anyway: false,
        },
    );
    let unk_no = world.review_browser_dispatch(
        ids.op(3, 1),
        ids.browser_tab_intake,
        BrowserAction::Click(ids.web_agree_toggle),
        Delivery::Foreground,
        obs3.snapshot.id,
        100_000,
    );
    assert_eq!(
        browser.dispatch(&unk_no).status,
        DispatchStatus::OutcomeUnknown(AdapterError::Timeout)
    );
    let after_no =
        observe_browser(&mut browser, ids.op(3, 2), ids.browser_tab_intake, 100_000).unwrap();
    let checked_before = after_no
        .snapshot
        .controls
        .iter()
        .find(|c| c.control == ids.web_agree_toggle)
        .unwrap()
        .checked;

    world.inject_fault(
        FaultTrigger::OnOperation(ids.op(3, 3)),
        FaultEffect::OutcomeUnknownDispatch {
            error: AdapterError::Timeout,
            apply_effect_anyway: true,
        },
    );
    let unk_yes = world.review_browser_dispatch(
        ids.op(3, 3),
        ids.browser_tab_intake,
        BrowserAction::Click(ids.web_agree_toggle),
        Delivery::Foreground,
        after_no.snapshot.id,
        100_000,
    );
    assert_eq!(
        browser.dispatch(&unk_yes).status,
        DispatchStatus::OutcomeUnknown(AdapterError::Timeout)
    );
    let after_yes =
        observe_browser(&mut browser, ids.op(3, 4), ids.browser_tab_intake, 100_000).unwrap();
    let checked_after = after_yes
        .snapshot
        .controls
        .iter()
        .find(|c| c.control == ids.web_agree_toggle)
        .unwrap()
        .checked;
    assert_ne!(checked_before, checked_after);

    // BrowserOriginRedirect fault causes OutOfScope on dispatch and subsequent observes.
    world.inject_fault(
        FaultTrigger::OnOperation(ids.op(4, 1)),
        FaultEffect::BrowserOriginRedirect {
            new_origin: ids.external_origin,
            new_page: ids.page_external,
        },
    );
    let redir_req = world.review_browser_dispatch(
        ids.op(4, 1),
        ids.browser_tab_intake,
        BrowserAction::Click(ids.web_agree_toggle),
        Delivery::Foreground,
        after_yes.snapshot.id,
        100_000,
    );
    assert_eq!(
        browser.dispatch(&redir_req).status,
        DispatchStatus::Rejected(AdapterError::OutOfScope)
    );
    assert_eq!(
        observe_browser(&mut browser, ids.op(4, 2), ids.browser_tab_intake, 100_000),
        Err(AdapterError::OutOfScope)
    );

    // TooManyControls, PermissionDenied, unverified identity (OutOfScope), Protected, Unsupported.
    let bloated_ctx = AppContext {
        app: AppId(nz(70)),
        process: ProcessId(nz(7001)),
        window: WindowId(nz(7002)),
    };
    let too_many: Vec<AppControl> = (1..=(MAX_CONTROLS as u64 + 1))
        .map(|i| {
            AppControl::button(
                ControlId(nz(10_000 + i)),
                ids.label_apply,
                AppClickEffect::NoOp,
            )
        })
        .collect();
    world.add_app_window(AppWindowConfig {
        context: bloated_ctx,
        kind: AppKind::Editor,
        name: "Crowded".into(),
        title: "Crowded".into(),
        running: true,
        permission_granted: true,
        identity_verified: true,
        protected_focus: false,
        background_supported: false,
        controls: too_many,
    });
    assert_eq!(
        observe_app(&mut desktop, ids.op(5, 1), bloated_ctx, 100_000),
        Err(AdapterError::TooManyControls)
    );

    let denied_ctx = AppContext {
        app: AppId(nz(71)),
        process: ProcessId(nz(7101)),
        window: WindowId(nz(7102)),
    };
    world.add_app_window(AppWindowConfig {
        context: denied_ctx,
        kind: AppKind::Editor,
        name: "Denied".into(),
        title: "Denied".into(),
        running: true,
        permission_granted: false,
        identity_verified: true,
        protected_focus: false,
        background_supported: false,
        controls: Vec::new(),
    });
    assert_eq!(
        observe_app(&mut desktop, ids.op(5, 2), denied_ctx, 100_000),
        Err(AdapterError::PermissionDenied)
    );

    let unverified_ctx = AppContext {
        app: AppId(nz(72)),
        process: ProcessId(nz(7201)),
        window: WindowId(nz(7202)),
    };
    world.add_app_window(AppWindowConfig {
        context: unverified_ctx,
        kind: AppKind::Editor,
        name: "Unverified".into(),
        title: "Unverified".into(),
        running: true,
        permission_granted: true,
        identity_verified: false,
        protected_focus: false,
        background_supported: false,
        controls: Vec::new(),
    });
    assert_eq!(
        observe_app(&mut desktop, ids.op(5, 3), unverified_ctx, 100_000),
        Err(AdapterError::OutOfScope)
    );

    // Protected prompt trigger & Insert on unfocused field (FocusChanged) & clicking Role::Text (Unsupported).
    world.set_active_target(Some(Target::App(ids.editor)));
    let ed = observe_app(&mut desktop, ids.op(6, 1), ids.editor, 100_000).unwrap();

    let insert_unfocused = world.review_app_dispatch(
        ids.op(6, 2),
        ids.editor,
        AppAction::Insert {
            field: ids.editor_body,
            value: ids.slot_intake_title,
        },
        Delivery::Foreground,
        ed.snapshot.id,
        100_000,
    );
    assert_eq!(
        desktop.dispatch(&insert_unfocused).status,
        DispatchStatus::Rejected(AdapterError::FocusChanged)
    );

    let click_text = world.review_app_dispatch(
        ids.op(6, 3),
        ids.editor,
        AppAction::Click(ids.editor_status),
        Delivery::Foreground,
        ed.snapshot.id,
        100_000,
    );
    assert_eq!(
        desktop.dispatch(&click_text).status,
        DispatchStatus::Rejected(AdapterError::Unsupported)
    );

    let trigger_vault = world.review_app_dispatch(
        ids.op(6, 4),
        ids.editor,
        AppAction::Click(ids.editor_vault_btn),
        Delivery::Foreground,
        ed.snapshot.id,
        100_000,
    );
    assert_eq!(
        desktop.dispatch(&trigger_vault).status,
        DispatchStatus::Accepted
    );
    assert_eq!(
        observe_app(&mut desktop, ids.op(6, 5), ids.editor, 100_000),
        Err(AdapterError::Protected)
    );

    // Clear protected focus via scheduler and confirm recovery.
    world.schedule(
        clock.now_ms() + 50,
        ScheduledEffect::SetAppProtectedFocus {
            context: ids.editor,
            protected: false,
        },
    );
    clock.advance_by(50).unwrap();
    assert!(observe_app(&mut desktop, ids.op(6, 6), ids.editor, 100_000).is_ok());

    // Protected app control, ActivateProtectedField fault, and SetControlEnabled click effect.
    let sec_ctx = AppContext {
        app: AppId(nz(73)),
        process: ProcessId(nz(7301)),
        window: WindowId(nz(7302)),
    };
    let sec_pw = ControlId(nz(7303));
    let sec_enable_btn = ControlId(nz(7304));
    let mut sec_target_btn =
        AppControl::button(ControlId(nz(7305)), ids.label_apply, AppClickEffect::NoOp);
    sec_target_btn.enabled = false;
    world.add_app_window(AppWindowConfig {
        context: sec_ctx,
        kind: AppKind::Editor,
        name: "Vault Editor".into(),
        title: "Vault Editor".into(),
        running: true,
        permission_granted: true,
        identity_verified: true,
        protected_focus: false,
        background_supported: false,
        controls: vec![
            AppControl::protected_field(sec_pw, ids.label_apply),
            AppControl::button(
                sec_enable_btn,
                ids.label_apply,
                AppClickEffect::SetControlEnabled {
                    target: ControlId(nz(7305)),
                    enabled: true,
                    delay_ms: 0,
                },
            ),
            sec_target_btn,
        ],
    });
    world.set_active_target(Some(Target::App(sec_ctx)));
    let sec_obs = observe_app(&mut desktop, ids.op(7, 1), sec_ctx, 200_000).unwrap();
    let focus_pw = world.review_app_dispatch(
        ids.op(7, 2),
        sec_ctx,
        AppAction::FocusField(sec_pw),
        Delivery::Foreground,
        sec_obs.snapshot.id,
        200_000,
    );
    assert_eq!(
        desktop.dispatch(&focus_pw).status,
        DispatchStatus::Rejected(AdapterError::Protected)
    );
    let enable_req = world.review_app_dispatch(
        ids.op(7, 3),
        sec_ctx,
        AppAction::Click(sec_enable_btn),
        Delivery::Foreground,
        sec_obs.snapshot.id,
        200_000,
    );
    assert_eq!(
        desktop.dispatch(&enable_req).status,
        DispatchStatus::Accepted
    );
    let sec_obs2 = observe_app(&mut desktop, ids.op(7, 4), sec_ctx, 200_000).unwrap();
    assert!(
        sec_obs2
            .snapshot
            .controls
            .iter()
            .find(|c| c.control == ControlId(nz(7305)))
            .unwrap()
            .enabled
    );
    world.inject_fault(
        FaultTrigger::NextObserve {
            target: Some(Target::App(sec_ctx)),
        },
        FaultEffect::ActivateProtectedField,
    );
    assert_eq!(
        observe_app(&mut desktop, ids.op(7, 5), sec_ctx, 200_000),
        Err(AdapterError::Protected)
    );

    // Scripted RejectDispatch fault blocks without mutating state.
    let ed_clean = observe_app(&mut desktop, ids.op(6, 7), ids.editor, 100_000).unwrap();
    world.inject_fault(
        FaultTrigger::OnAppAction {
            context: Some(ids.editor),
            action: Some(AppAction::Click(ids.editor_save_btn)),
        },
        FaultEffect::RejectDispatch(AdapterError::Unavailable),
    );
    let blocked_save = world.review_app_dispatch(
        ids.op(6, 8),
        ids.editor,
        AppAction::Click(ids.editor_save_btn),
        Delivery::Foreground,
        ed_clean.snapshot.id,
        100_000,
    );
    assert_eq!(
        desktop.dispatch(&blocked_save).status,
        DispatchStatus::Rejected(AdapterError::Unavailable)
    );
}

#[test]
fn fault_mid_flight_interruption_triggers() {
    let (world, ids) = build_workspace_fixture(1_000);
    let clock = world.clock();
    let mut events = world.events();
    let mut browser = world.browser();
    let mut desktop = world.desktop();

    // 1. Mid-flight Cancel triggered on browser observe.
    world.inject_fault(
        FaultTrigger::NextObserve {
            target: Some(Target::Browser(ids.browser_tab_intake)),
        },
        FaultEffect::TriggerInterruption {
            signal: InterruptionSignal {
                scope: ids.scope,
                at_ms: 0,
                sequence: 0,
                kind: Interruption::Cancel,
            },
            offset_ms: 0,
            dispatch_outcome: Some(DispatchStatus::Rejected(AdapterError::Cancelled)),
        },
    );
    assert_eq!(
        observe_browser(&mut browser, ids.op(1, 1), ids.browser_tab_intake, 10_000),
        Err(AdapterError::Cancelled)
    );
    let sig = events
        .poll_signal(clock.now_ms())
        .expect("cancel signal ready");
    assert_eq!(sig.kind, Interruption::Cancel);

    // 2. Mid-flight Stop triggered during app dispatch with OutcomeUnknown(Cancelled).
    world.set_active_target(Some(Target::App(ids.editor)));
    let ed_obs = observe_app(&mut desktop, ids.op(2, 1), ids.editor, 10_000).unwrap();
    world.inject_fault(
        FaultTrigger::NextDispatch {
            target: Some(Target::App(ids.editor)),
        },
        FaultEffect::TriggerInterruption {
            signal: InterruptionSignal {
                scope: ids.scope,
                at_ms: 0,
                sequence: 0,
                kind: Interruption::Stop,
            },
            offset_ms: 0,
            dispatch_outcome: Some(DispatchStatus::OutcomeUnknown(AdapterError::Cancelled)),
        },
    );
    let req = world.review_app_dispatch(
        ids.op(2, 2),
        ids.editor,
        AppAction::Click(ids.editor_save_btn),
        Delivery::Foreground,
        ed_obs.snapshot.id,
        10_000,
    );
    assert_eq!(
        desktop.dispatch(&req).status,
        DispatchStatus::OutcomeUnknown(AdapterError::Cancelled)
    );
    let stop_sig = events
        .poll_signal(clock.now_ms())
        .expect("stop signal ready");
    assert_eq!(stop_sig.kind, Interruption::Stop);
    let next_scope = stop_sig.next_scope(ids.scope).unwrap();
    assert_eq!(next_scope.generation, ids.scope.generation + 1);

    // 3. Delayed mid-flight Retarget triggered on browser dispatch without blocking dispatch itself.
    world.set_active_target(Some(Target::Browser(ids.browser_tab_intake)));
    let web_obs =
        observe_browser(&mut browser, ids.op(3, 1), ids.browser_tab_intake, 10_000).unwrap();
    world.inject_fault(
        FaultTrigger::NextDispatch {
            target: Some(Target::Browser(ids.browser_tab_intake)),
        },
        FaultEffect::TriggerInterruption {
            signal: InterruptionSignal {
                scope: next_scope,
                at_ms: 0,
                sequence: 0,
                kind: Interruption::Retarget {
                    utterance: ids.utterance,
                    target: Target::App(ids.mail),
                },
            },
            offset_ms: 75,
            dispatch_outcome: None,
        },
    );
    let click_req = world.review_browser_dispatch(
        ids.op(3, 2),
        ids.browser_tab_intake,
        BrowserAction::Click(ids.web_agree_toggle),
        Delivery::Foreground,
        web_obs.snapshot.id,
        10_000,
    );
    assert_eq!(
        browser.dispatch(&click_req).status,
        DispatchStatus::Accepted
    );
    assert_eq!(events.poll_signal(clock.now_ms()), None);
    clock.advance_by(75).unwrap();
    assert_eq!(
        events.poll_signal(clock.now_ms()).unwrap().kind,
        Interruption::Retarget {
            utterance: ids.utterance,
            target: Target::App(ids.mail),
        }
    );
}

#[test]
fn traces_and_snapshots_never_leak_fixture_contents() {
    let (world, ids) = build_workspace_fixture(1_000);
    let clock = world.clock();
    let mut browser = world.browser();
    let mut desktop = world.desktop();

    let secret_slot = SlotId(nz(999));
    world.put_slot(secret_slot, "PRIVATE_SLOT_TOKEN_7741");
    world.set_virtual_clipboard(
        "PRIVATE_CLIPBOARD_TOKEN_8852",
        Some(Target::App(ids.terminal)),
    );

    let obs_web =
        observe_browser(&mut browser, ids.op(1, 1), ids.browser_tab_intake, 10_000).unwrap();
    let fill_req = world.review_browser_dispatch(
        ids.op(1, 2),
        ids.browser_tab_intake,
        BrowserAction::Fill {
            field: ids.web_title_field,
            value: secret_slot,
        },
        Delivery::Foreground,
        obs_web.snapshot.id,
        10_000,
    );
    let receipt_web = browser.dispatch(&fill_req);
    let obs_web2 =
        observe_browser(&mut browser, ids.op(1, 3), ids.browser_tab_intake, 10_000).unwrap();

    let obs_ed = observe_app(&mut desktop, ids.op(2, 1), ids.editor, 10_000).unwrap();
    let focus_ed = world.review_app_dispatch(
        ids.op(2, 2),
        ids.editor,
        AppAction::FocusWindow,
        Delivery::Foreground,
        obs_ed.snapshot.id,
        10_000,
    );
    let receipt_ed = desktop.dispatch(&focus_ed);
    let obs_ed2 = observe_app(&mut desktop, ids.op(2, 3), ids.editor, 10_000).unwrap();

    let audit = [
        AuditEvent {
            operation: ids.op(1, 2),
            at_ms: clock.now_ms(),
            kind: AuditKind::Dispatched(receipt_web.status),
        },
        AuditEvent {
            operation: ids.op(1, 3),
            at_ms: clock.now_ms(),
            kind: AuditKind::Verification {
                before: obs_web.snapshot.id,
                after: obs_web2.snapshot.id,
                result: VerificationResult::Verified,
            },
        },
    ];

    let serialized = serde_json::to_string(&(
        &obs_web,
        &receipt_web,
        &obs_web2,
        &obs_ed,
        &receipt_ed,
        &obs_ed2,
        &audit,
        world.replay_summary(),
    ))
    .unwrap();

    for forbidden in [
        "PRIVATE_SLOT_TOKEN_7741",
        "PRIVATE_CLIPBOARD_TOKEN_8852",
        "portal.northstar-lab.example",
        "cedar-cloud.example",
        "Case NS-2048 Intake",
        "Northstar Editor",
        "Pine Terminal",
        "Harbor Mail",
        "Submit intake",
        "Case title",
        "Apply",
        "Avery Lin",
        "team@northstar-lab.example",
    ] {
        assert!(
            !serialized.contains(forbidden),
            "trace/snapshot leaked fixture content: {forbidden}"
        );
    }
}

struct ScenarioRun {
    observations: Vec<Observation>,
    audit: Vec<AuditEvent>,
    replay: support::orchestration::ReplaySummary,
}

fn execute_end_to_end_scenario(extra_load_delay_ms: u64) -> ScenarioRun {
    let (world, ids) = build_workspace_fixture(1_000);
    let clock = world.clock();
    let mut events = world.events();
    let mut browser = world.browser();
    let mut desktop = world.desktop();

    let plan = WorkflowPlan {
        intent: WorkflowIntent {
            scope: ids.scope,
            utterance: ids.utterance,
        },
        bounds: ExecutionBounds::default(),
        steps: vec![
            WorkflowStep {
                action: Action::Browser(
                    ids.browser_tab_intake,
                    BrowserAction::Fill {
                        field: ids.web_title_field,
                        value: ids.slot_intake_title,
                    },
                ),
                delivery: Delivery::Foreground,
                require: Precondition::Available(ids.web_title_field),
                expect: Expectation::ValueMatches {
                    field: ids.web_title_field,
                    value: ids.slot_intake_title,
                },
                recovery: RecoveryPolicy::Reobserve,
            },
            WorkflowStep {
                action: Action::Browser(
                    ids.browser_tab_intake,
                    BrowserAction::Click(ids.web_submit_btn),
                ),
                delivery: Delivery::Foreground,
                require: Precondition::Available(ids.web_submit_btn),
                expect: Expectation::Changed,
                recovery: RecoveryPolicy::Reobserve,
            },
            WorkflowStep {
                action: Action::Browser(
                    ids.browser_tab_intake,
                    BrowserAction::Copy {
                        source: ids.web_receipt_text,
                        into: ids.slot_receipt_copy,
                    },
                ),
                delivery: Delivery::Background,
                require: Precondition::Available(ids.web_receipt_text),
                expect: Expectation::SlotReady(ids.slot_receipt_copy),
                recovery: RecoveryPolicy::Halt,
            },
            WorkflowStep {
                action: Action::App(ids.editor, AppAction::FocusWindow),
                delivery: Delivery::Foreground,
                require: Precondition::InScope,
                expect: Expectation::Foreground,
                recovery: RecoveryPolicy::RequestRefocus,
            },
            WorkflowStep {
                action: Action::App(ids.editor, AppAction::FocusField(ids.editor_body)),
                delivery: Delivery::Foreground,
                require: Precondition::Foreground,
                expect: Expectation::Focused(ids.editor_body),
                recovery: RecoveryPolicy::RequestRefocus,
            },
            WorkflowStep {
                action: Action::App(
                    ids.editor,
                    AppAction::Insert {
                        field: ids.editor_body,
                        value: ids.slot_receipt_copy,
                    },
                ),
                delivery: Delivery::Foreground,
                require: Precondition::Focused(ids.editor_body),
                expect: Expectation::ValueMatches {
                    field: ids.editor_body,
                    value: ids.slot_receipt_copy,
                },
                recovery: RecoveryPolicy::Halt,
            },
            WorkflowStep {
                action: Action::App(ids.editor, AppAction::Click(ids.editor_save_btn)),
                delivery: Delivery::Foreground,
                require: Precondition::Available(ids.editor_save_btn),
                expect: Expectation::Changed,
                recovery: RecoveryPolicy::Halt,
            },
        ],
    };

    let mut budget = plan.start(clock.now_ms()).expect("valid plan admits");
    let mut observations = Vec::new();
    let mut audit = Vec::new();

    // Script deterministic faults:
    // 1) Transient fault on first browser observe -> retry read succeeds.
    world.inject_fault(
        FaultTrigger::OnCallIndex {
            surface: FaultSurface::BrowserObserve,
            call_index: 1,
        },
        FaultEffect::RejectObserve(AdapterError::Transient),
    );
    // 2) Optional extra convergence delay on submit.
    if extra_load_delay_ms > 0 {
        world.inject_fault(
            FaultTrigger::OnBrowserAction {
                context: Some(ids.browser_tab_intake),
                action: Some(BrowserAction::Click(ids.web_submit_btn)),
            },
            FaultEffect::DelayConvergence {
                delay_ms: 400 + extra_load_delay_ms,
            },
        );
    }
    // 3) Focus theft before editor Insert -> caught as FocusChanged, followed by refocus recovery.
    world.inject_fault(
        FaultTrigger::OnAppAction {
            context: Some(ids.editor),
            action: Some(AppAction::Insert {
                field: ids.editor_body,
                value: ids.slot_receipt_copy,
            }),
        },
        FaultEffect::StealFocus {
            to: Some(Target::App(ids.mail)),
            timing: FocusTheftTiming::BeforeDispatch,
        },
    );
    // 4) Non-preempting Steer signal delivered right after editor save.
    world.inject_fault(
        FaultTrigger::OnAppAction {
            context: Some(ids.editor),
            action: Some(AppAction::Click(ids.editor_save_btn)),
        },
        FaultEffect::TriggerInterruption {
            signal: InterruptionSignal {
                scope: ids.scope,
                at_ms: 0,
                sequence: 0,
                kind: Interruption::Steer(ids.utterance),
            },
            offset_ms: 10,
            dispatch_outcome: None,
        },
    );

    let mut seq: u16 = 1;
    let mut next_op = |step: u16| -> OperationId {
        let op = ids.op(step, seq);
        seq += 1;
        op
    };

    // Step 1: Observe (retry once on Transient), then Fill intake title.
    budget.charge(Charge::StartStep, clock.now_ms()).unwrap();
    let deadline = budget.deadline(clock.now_ms()).unwrap();
    let first_obs_op = next_op(1);
    let err =
        observe_browser(&mut browser, first_obs_op, ids.browser_tab_intake, deadline).unwrap_err();
    assert_eq!(err, AdapterError::Transient);
    audit.push(AuditEvent {
        operation: first_obs_op,
        at_ms: clock.now_ms(),
        kind: AuditKind::Fault(err),
    });
    budget.charge(Charge::Retry, clock.now_ms()).unwrap();
    clock.advance_by(20).unwrap();
    let deadline = budget.deadline(clock.now_ms()).unwrap();
    let s1_before =
        observe_browser(&mut browser, next_op(1), ids.browser_tab_intake, deadline).unwrap();
    observations.push(s1_before.clone());

    let fill_op = next_op(1);
    let fill_req = world.review_browser_dispatch(
        fill_op,
        ids.browser_tab_intake,
        BrowserAction::Fill {
            field: ids.web_title_field,
            value: ids.slot_intake_title,
        },
        Delivery::Foreground,
        s1_before.snapshot.id,
        deadline,
    );
    let r = browser.dispatch(&fill_req);
    assert_eq!(r.status, DispatchStatus::Accepted);
    audit.push(AuditEvent {
        operation: fill_op,
        at_ms: clock.now_ms(),
        kind: AuditKind::Dispatched(r.status),
    });
    budget
        .charge(Charge::Verify(Window::Input), clock.now_ms())
        .unwrap();
    budget.charge(Charge::Poll, clock.now_ms()).unwrap();
    let s1_after = observe_browser(
        &mut browser,
        next_op(1),
        ids.browser_tab_intake,
        budget.deadline(clock.now_ms()).unwrap(),
    )
    .unwrap();
    observations.push(s1_after.clone());
    audit.push(AuditEvent {
        operation: fill_op,
        at_ms: clock.now_ms(),
        kind: AuditKind::Verification {
            before: s1_before.snapshot.id,
            after: s1_after.snapshot.id,
            result: VerificationResult::Verified,
        },
    });
    budget.charge(Charge::FinishStep, clock.now_ms()).unwrap();

    // Step 2: Submit form and poll across transient Loading -> Ready.
    budget.charge(Charge::StartStep, clock.now_ms()).unwrap();
    let submit_op = next_op(2);
    let submit_req = world.review_browser_dispatch(
        submit_op,
        ids.browser_tab_intake,
        BrowserAction::Click(ids.web_submit_btn),
        Delivery::Foreground,
        s1_after.snapshot.id,
        budget.deadline(clock.now_ms()).unwrap(),
    );
    let r = browser.dispatch(&submit_req);
    assert_eq!(r.status, DispatchStatus::Accepted);
    budget
        .charge(Charge::Verify(Window::Input), clock.now_ms())
        .unwrap();
    clock.advance_by(200).unwrap();
    budget.charge(Charge::Poll, clock.now_ms()).unwrap();
    let s2_loading = observe_browser(
        &mut browser,
        next_op(2),
        ids.browser_tab_intake,
        budget.deadline(clock.now_ms()).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        s2_loading.snapshot.surface,
        Surface::Browser {
            load: LoadState::Loading,
            ..
        }
    ));
    observations.push(s2_loading);

    clock.advance_by(200 + extra_load_delay_ms).unwrap();
    budget.charge(Charge::Poll, clock.now_ms()).unwrap();
    let s2_ready = observe_browser(
        &mut browser,
        next_op(2),
        ids.browser_tab_intake,
        budget.deadline(clock.now_ms()).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        s2_ready.snapshot.surface,
        Surface::Browser {
            load: LoadState::Ready,
            ..
        }
    ));
    observations.push(s2_ready.clone());
    budget.charge(Charge::FinishStep, clock.now_ms()).unwrap();

    // Step 3: Copy receipt to slot.
    budget.charge(Charge::StartStep, clock.now_ms()).unwrap();
    let copy_op = next_op(3);
    let copy_req = world.review_browser_dispatch(
        copy_op,
        ids.browser_tab_intake,
        BrowserAction::Copy {
            source: ids.web_receipt_text,
            into: ids.slot_receipt_copy,
        },
        Delivery::Background,
        s2_ready.snapshot.id,
        budget.deadline(clock.now_ms()).unwrap(),
    );
    assert_eq!(browser.dispatch(&copy_req).status, DispatchStatus::Accepted);
    let s3_after = observe_browser(
        &mut browser,
        next_op(3),
        ids.browser_tab_intake,
        budget.deadline(clock.now_ms()).unwrap(),
    )
    .unwrap();
    assert_eq!(s3_after.snapshot.slot_ready, Some(ids.slot_receipt_copy));
    observations.push(s3_after);
    budget.charge(Charge::FinishStep, clock.now_ms()).unwrap();

    // Step 4 & 5: Focus Editor window & body field.
    budget.charge(Charge::StartStep, clock.now_ms()).unwrap();
    let ed_pre = observe_app(
        &mut desktop,
        next_op(4),
        ids.editor,
        budget.deadline(clock.now_ms()).unwrap(),
    )
    .unwrap();
    let focus_win_req = world.review_app_dispatch(
        next_op(4),
        ids.editor,
        AppAction::FocusWindow,
        Delivery::Foreground,
        ed_pre.snapshot.id,
        budget.deadline(clock.now_ms()).unwrap(),
    );
    assert_eq!(
        desktop.dispatch(&focus_win_req).status,
        DispatchStatus::Accepted
    );
    let ed_win = observe_app(
        &mut desktop,
        next_op(4),
        ids.editor,
        budget.deadline(clock.now_ms()).unwrap(),
    )
    .unwrap();
    observations.push(ed_win.clone());
    budget.charge(Charge::FinishStep, clock.now_ms()).unwrap();

    budget.charge(Charge::StartStep, clock.now_ms()).unwrap();
    let focus_field_req = world.review_app_dispatch(
        next_op(5),
        ids.editor,
        AppAction::FocusField(ids.editor_body),
        Delivery::Foreground,
        ed_win.snapshot.id,
        budget.deadline(clock.now_ms()).unwrap(),
    );
    assert_eq!(
        desktop.dispatch(&focus_field_req).status,
        DispatchStatus::Accepted
    );
    let ed_field = observe_app(
        &mut desktop,
        next_op(5),
        ids.editor,
        budget.deadline(clock.now_ms()).unwrap(),
    )
    .unwrap();
    observations.push(ed_field.clone());
    budget.charge(Charge::FinishStep, clock.now_ms()).unwrap();

    // Step 6: Insert hits focus theft -> recovery refocus -> fresh observe -> Insert succeeds.
    budget.charge(Charge::StartStep, clock.now_ms()).unwrap();
    let blocked_insert_op = next_op(6);
    let blocked_insert = world.review_app_dispatch(
        blocked_insert_op,
        ids.editor,
        AppAction::Insert {
            field: ids.editor_body,
            value: ids.slot_receipt_copy,
        },
        Delivery::Foreground,
        ed_field.snapshot.id,
        budget.deadline(clock.now_ms()).unwrap(),
    );
    let r = desktop.dispatch(&blocked_insert);
    assert_eq!(
        r.status,
        DispatchStatus::Rejected(AdapterError::FocusChanged)
    );
    audit.push(AuditEvent {
        operation: blocked_insert_op,
        at_ms: clock.now_ms(),
        kind: AuditKind::Verification {
            before: ed_field.snapshot.id,
            after: ed_field.snapshot.id,
            result: VerificationResult::Mismatch(Mismatch::ContextDrift),
        },
    });

    budget.charge(Charge::Recovery, clock.now_ms()).unwrap();
    audit.push(AuditEvent {
        operation: blocked_insert_op,
        at_ms: clock.now_ms(),
        kind: AuditKind::Recovery(RecoveryPolicy::RequestRefocus),
    });
    let refocus_req = world.review_app_dispatch(
        next_op(6),
        ids.editor,
        AppAction::FocusWindow,
        Delivery::Foreground,
        ed_field.snapshot.id,
        budget.deadline(clock.now_ms()).unwrap(),
    );
    assert_eq!(
        desktop.dispatch(&refocus_req).status,
        DispatchStatus::Accepted
    );
    let ed_refocused = observe_app(
        &mut desktop,
        next_op(6),
        ids.editor,
        budget.deadline(clock.now_ms()).unwrap(),
    )
    .unwrap();
    let insert_req = world.review_app_dispatch(
        next_op(6),
        ids.editor,
        AppAction::Insert {
            field: ids.editor_body,
            value: ids.slot_receipt_copy,
        },
        Delivery::Foreground,
        ed_refocused.snapshot.id,
        budget.deadline(clock.now_ms()).unwrap(),
    );
    assert_eq!(
        desktop.dispatch(&insert_req).status,
        DispatchStatus::Accepted
    );
    let ed_inserted = observe_app(
        &mut desktop,
        next_op(6),
        ids.editor,
        budget.deadline(clock.now_ms()).unwrap(),
    )
    .unwrap();
    observations.push(ed_inserted.clone());
    budget.charge(Charge::FinishStep, clock.now_ms()).unwrap();

    // Step 7: Save editor, poll triggered Steer signal after +10ms.
    budget.charge(Charge::StartStep, clock.now_ms()).unwrap();
    let save_op = next_op(7);
    let save_req = world.review_app_dispatch(
        save_op,
        ids.editor,
        AppAction::Click(ids.editor_save_btn),
        Delivery::Foreground,
        ed_inserted.snapshot.id,
        budget.deadline(clock.now_ms()).unwrap(),
    );
    assert_eq!(desktop.dispatch(&save_req).status, DispatchStatus::Accepted);
    clock.advance_by(10).unwrap();
    let steer = events
        .poll_signal(clock.now_ms())
        .expect("mid-flight steer signal ready");
    assert_eq!(steer.kind, Interruption::Steer(ids.utterance));
    assert_eq!(steer.next_scope(ids.scope), Some(ids.scope));

    let ed_saved = observe_app(
        &mut desktop,
        next_op(7),
        ids.editor,
        budget.deadline(clock.now_ms()).unwrap(),
    )
    .unwrap();
    observations.push(ed_saved);
    audit.push(AuditEvent {
        operation: save_op,
        at_ms: clock.now_ms(),
        kind: AuditKind::Status(StepStatus::Verified),
    });
    budget.charge(Charge::FinishStep, clock.now_ms()).unwrap();

    ScenarioRun {
        observations,
        audit,
        replay: world.replay_summary(),
    }
}

#[test]
fn deterministic_replay_produces_identical_snapshots_traces_and_digests() {
    let run1 = execute_end_to_end_scenario(0);
    let run2 = execute_end_to_end_scenario(0);
    let run3 = execute_end_to_end_scenario(0);

    assert_eq!(run1.observations, run2.observations);
    assert_eq!(run2.observations, run3.observations);
    assert_eq!(run1.audit, run2.audit);
    assert_eq!(run2.audit, run3.audit);
    assert_eq!(run1.replay, run2.replay);
    assert_eq!(run2.replay, run3.replay);
    assert_eq!(
        serde_json::to_vec(&run1.replay).unwrap(),
        serde_json::to_vec(&run2.replay).unwrap()
    );
    assert!(!run1.replay.trace.is_empty());
    assert!(
        run1.replay
            .trace
            .iter()
            .any(|e| matches!(e, TraceEntry::FaultTriggered { .. }))
    );
    assert!(
        run1.replay
            .trace
            .iter()
            .any(|e| matches!(e, TraceEntry::ScheduledApplied { .. }))
    );
    assert!(
        run1.replay
            .trace
            .iter()
            .any(|e| matches!(e, TraceEntry::SignalPolled { .. }))
    );

    // Changing a single scripted parameter must change the replay digest.
    let varied = execute_end_to_end_scenario(50);
    assert_ne!(run1.replay.digest, varied.replay.digest);
    assert_ne!(run1.replay.state.now_ms, varied.replay.state.now_ms);
}

#[test]
fn presets_workspace_ids_cover_browser_and_multi_app_surfaces() {
    let (_world, ids): (FixtureWorld, WorkspaceIds) = build_workspace_fixture(0);
    assert_ne!(ids.browser_tab_intake, ids.browser_tab_reference);
    assert_ne!(ids.editor, ids.terminal);
    assert_ne!(ids.terminal, ids.notes);
    assert_ne!(ids.notes, ids.mail);
    assert_ne!(ids.mail, ids.chat);
}
