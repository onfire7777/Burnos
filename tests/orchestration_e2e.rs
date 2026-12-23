#![forbid(unsafe_code)]

#[allow(unused)]
mod support;

use burnos::orchestration::{
    Action, AdapterError, AppAction, ApprovalRequest, AuditEvent, AuditKind, BoundViolation,
    BrowserAction, BrowserAdapter, BrowserContext, ClarificationDecision, Clock, CompensationSpec,
    Delivery, DesktopAppAdapter, DispatchReceipt, DispatchRequest, DispatchStatus,
    EngineInputError, EngineOptions, EventSource, ExecutionBounds, Expectation, HaltReason,
    INPUT_MS, Interruption, InterruptionResolution, InterruptionSignal, LAUNCH_MS, Mismatch,
    Observation, ObserveRequest, Phase, Precondition, REVIEW_MS, RecoveryPolicy, RecoveryProposal,
    ReviewDecision, ReviewId, SNAPSHOT_MS, Scope, SnapshotId, StepStatus, Target, TickOutcome,
    UtteranceId, VerificationReason, VerificationResult, WorkflowEngine, WorkflowIntent,
    WorkflowPlan, WorkflowStatusReport, WorkflowStep,
};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, VecDeque},
    num::NonZeroU16,
    path::PathBuf,
    rc::Rc,
};
use support::orchestration::{
    DeterministicClock, DeterministicEventSource, FaultEffect, FaultSurface, FaultTrigger,
    FixtureWorld, FocusTheftTiming, ReplaySummary, ReviewBinding,
    browser::{BrowserDeferredMutation, FakeBrowserAdapter},
    desktop::{AppDeferredMutation, FakeDesktopAppAdapter},
    presets::{WorkspaceIds, build_workspace_fixture},
    world::{ScheduledEffect, TraceEntry, nz},
};

fn nz16(n: u16) -> NonZeroU16 {
    NonZeroU16::new(n).expect("non-zero u16")
}

/// Owner-side single-use consent record tracked by the E2E host bridge.
///
/// Mirrors the BurnOS desktop owner boundary: `WorkflowEngine` mints an
/// `ApprovalRequest` or `RecoveryProposal` on the pre-observe snapshot, then
/// freshly revalidates before dispatch (allocating a new `SnapshotId` and
/// `OperationId`). The owner boundary verifies the single-use review against
/// target, action, delivery, `proposed_ms`, and `REVIEW_MS`, then binds it to
/// the freshly revalidated `DispatchRequest` before forwarding to the fixture.
#[derive(Clone, Copy, Debug)]
struct OwnerConsent {
    target: Target,
    action: Action,
    delivery: Delivery,
    proposed_ms: u64,
    expires_ms: u64,
    consumed: bool,
}

struct BridgeState {
    world: FixtureWorld,
    clock: DeterministicClock,
    next_owner_review_id: u64,
    consents: BTreeMap<ReviewId, OwnerConsent>,
    /// Deterministic clock advancement applied before each `observe()` call.
    observe_step_ms: u64,
    /// Optional scripted per-observe clock advances (takes precedence over `observe_step_ms`).
    observe_steps: VecDeque<u64>,
    browser_dispatches: usize,
    app_dispatches: usize,
}

impl BridgeState {
    fn new(world: FixtureWorld) -> Self {
        let clock = world.clock();
        Self {
            world,
            clock,
            next_owner_review_id: 10_000,
            consents: BTreeMap::new(),
            observe_step_ms: 0,
            observe_steps: VecDeque::new(),
            browser_dispatches: 0,
            app_dispatches: 0,
        }
    }

    fn issue_owner_consent(
        &mut self,
        target: Target,
        action: Action,
        delivery: Delivery,
        proposed_ms: u64,
    ) -> ReviewId {
        let id = ReviewId(nz(self.next_owner_review_id));
        self.next_owner_review_id += 1;
        self.consents.insert(
            id,
            OwnerConsent {
                target,
                action,
                delivery,
                proposed_ms,
                expires_ms: proposed_ms.saturating_add(REVIEW_MS),
                consumed: false,
            },
        );
        id
    }

    fn maybe_advance_for_observe(&mut self) {
        let delta = self
            .observe_steps
            .pop_front()
            .unwrap_or(self.observe_step_ms);
        if delta > 0 {
            self.clock
                .advance_by(delta)
                .expect("deterministic clock advance must not overflow");
        }
    }

    fn bind_fixture_review<T, A>(
        &mut self,
        request: &DispatchRequest<T, A>,
        target: Target,
        action: Action,
    ) -> Option<ReviewId> {
        let now_ms = self.clock.now_ms();
        let consent = self.consents.get_mut(&request.review)?;
        if consent.consumed
            || now_ms >= consent.expires_ms
            || !request.within_window(now_ms)
            || consent.target != target
            || consent.action != action
            || consent.delivery != request.delivery
            || consent.proposed_ms != request.proposed_ms
        {
            return None;
        }
        consent.consumed = true;
        let expires_ms = consent.expires_ms;
        Some(self.world.issue_review(ReviewBinding {
            operation: request.operation,
            target,
            action,
            delivery: request.delivery,
            expected_snapshot: request.expected_snapshot,
            proposed_ms: request.proposed_ms,
            expires_ms,
        }))
    }
}

struct BridgedBrowserAdapter {
    inner: FakeBrowserAdapter,
    state: Rc<RefCell<BridgeState>>,
}

impl BrowserAdapter for BridgedBrowserAdapter {
    fn observe(
        &mut self,
        request: &ObserveRequest<BrowserContext>,
    ) -> Result<Observation, AdapterError> {
        self.state.borrow_mut().maybe_advance_for_observe();
        self.inner.observe(request)
    }

    fn dispatch(
        &mut self,
        request: &DispatchRequest<BrowserContext, BrowserAction>,
    ) -> DispatchReceipt {
        let mut bridged = *request;
        {
            let mut st = self.state.borrow_mut();
            st.browser_dispatches += 1;
            if let Some(fixture_review) = st.bind_fixture_review(
                request,
                Target::Browser(request.target),
                Action::Browser(request.target, request.action),
            ) {
                bridged.review = fixture_review;
            }
        }
        self.inner.dispatch(&bridged)
    }
}

struct BridgedDesktopAdapter {
    inner: FakeDesktopAppAdapter,
    state: Rc<RefCell<BridgeState>>,
}

impl DesktopAppAdapter for BridgedDesktopAdapter {
    fn observe(
        &mut self,
        request: &ObserveRequest<burnos::orchestration::AppContext>,
    ) -> Result<Observation, AdapterError> {
        self.state.borrow_mut().maybe_advance_for_observe();
        self.inner.observe(request)
    }

    fn dispatch(
        &mut self,
        request: &DispatchRequest<burnos::orchestration::AppContext, AppAction>,
    ) -> DispatchReceipt {
        let mut bridged = *request;
        {
            let mut st = self.state.borrow_mut();
            st.app_dispatches += 1;
            if let Some(fixture_review) = st.bind_fixture_review(
                request,
                Target::App(request.target),
                Action::App(request.target, request.action),
            ) {
                bridged.review = fixture_review;
            }
        }
        self.inner.dispatch(&bridged)
    }
}

struct E2eRig {
    world: FixtureWorld,
    ids: WorkspaceIds,
    clock: DeterministicClock,
    events: DeterministicEventSource,
    browser: BridgedBrowserAdapter,
    desktop: BridgedDesktopAdapter,
    state: Rc<RefCell<BridgeState>>,
    audit: Vec<AuditEvent>,
}

impl E2eRig {
    fn new(start_ms: u64) -> Self {
        let (world, ids) = build_workspace_fixture(start_ms);
        let clock = world.clock();
        let events = world.events();
        let state = Rc::new(RefCell::new(BridgeState::new(world.clone())));
        let browser = BridgedBrowserAdapter {
            inner: world.browser(),
            state: Rc::clone(&state),
        };
        let desktop = BridgedDesktopAdapter {
            inner: world.desktop(),
            state: Rc::clone(&state),
        };
        Self {
            world,
            ids,
            clock,
            events,
            browser,
            desktop,
            state,
            audit: Vec::new(),
        }
    }

    fn set_observe_step_ms(&self, delta_ms: u64) {
        self.state.borrow_mut().observe_step_ms = delta_ms;
    }

    fn push_observe_steps(&self, steps: impl IntoIterator<Item = u64>) {
        self.state.borrow_mut().observe_steps.extend(steps);
    }

    fn browser_dispatches(&self) -> usize {
        self.state.borrow().browser_dispatches
    }

    fn app_dispatches(&self) -> usize {
        self.state.borrow().app_dispatches
    }

    fn run_until_wait(&mut self, engine: &mut WorkflowEngine) -> TickOutcome {
        let mut host = burnos::orchestration::EngineHost {
            browser: Some(&mut self.browser),
            desktop: Some(&mut self.desktop),
            clock: &self.clock,
            events: Some(&mut self.events),
        };
        engine.run_until_wait(&mut host, &mut self.audit)
    }

    fn tick(&mut self, engine: &mut WorkflowEngine) -> TickOutcome {
        let mut host = burnos::orchestration::EngineHost {
            browser: Some(&mut self.browser),
            desktop: Some(&mut self.desktop),
            clock: &self.clock,
            events: Some(&mut self.events),
        };
        engine.tick(&mut host, &mut self.audit)
    }

    fn approve_request(
        &mut self,
        engine: &mut WorkflowEngine,
        req: ApprovalRequest,
    ) -> Result<TickOutcome, EngineInputError> {
        let review = self.state.borrow_mut().issue_owner_consent(
            req.target,
            req.action,
            req.delivery,
            req.proposed_ms,
        );
        let mut host = burnos::orchestration::EngineHost {
            browser: Some(&mut self.browser),
            desktop: Some(&mut self.desktop),
            clock: &self.clock,
            events: Some(&mut self.events),
        };
        engine.submit_approval(
            ReviewDecision::Approved {
                scope: req.scope,
                step: req.step,
                review,
                proposed_ms: req.proposed_ms,
                expected_snapshot: req.snapshot,
            },
            &mut host,
            &mut self.audit,
        )
    }

    fn approve_recovery(
        &mut self,
        engine: &mut WorkflowEngine,
        proposal: RecoveryProposal,
    ) -> Result<TickOutcome, EngineInputError> {
        let (target, action, delivery, snapshot, scope, step, proposed_ms) = match proposal {
            RecoveryProposal::Refocus {
                scope,
                step,
                target,
                action,
                snapshot,
                proposed_ms,
                ..
            } => (
                target,
                action,
                Delivery::Foreground,
                snapshot.unwrap_or(SnapshotId(nz(1))),
                scope,
                step,
                proposed_ms,
            ),
            RecoveryProposal::Compensate {
                scope,
                step,
                spec,
                snapshot,
                proposed_ms,
                ..
            } => (
                spec.action.target(),
                spec.action,
                spec.delivery,
                snapshot.unwrap_or(SnapshotId(nz(1))),
                scope,
                step,
                proposed_ms,
            ),
        };
        let review =
            self.state
                .borrow_mut()
                .issue_owner_consent(target, action, delivery, proposed_ms);
        let mut host = burnos::orchestration::EngineHost {
            browser: Some(&mut self.browser),
            desktop: Some(&mut self.desktop),
            clock: &self.clock,
            events: Some(&mut self.events),
        };
        engine.submit_recovery_approval(
            ReviewDecision::Approved {
                scope,
                step,
                review,
                proposed_ms,
                expected_snapshot: snapshot,
            },
            &mut host,
            &mut self.audit,
        )
    }

    fn deny_recovery(
        &mut self,
        engine: &mut WorkflowEngine,
        proposal: RecoveryProposal,
    ) -> Result<TickOutcome, EngineInputError> {
        let mut host = burnos::orchestration::EngineHost {
            browser: Some(&mut self.browser),
            desktop: Some(&mut self.desktop),
            clock: &self.clock,
            events: Some(&mut self.events),
        };
        engine.submit_recovery_approval(
            ReviewDecision::Denied {
                scope: proposal.scope(),
                step: proposal.step(),
            },
            &mut host,
            &mut self.audit,
        )
    }

    fn submit_clarification(
        &mut self,
        engine: &mut WorkflowEngine,
        decision: ClarificationDecision,
    ) -> Result<TickOutcome, EngineInputError> {
        let mut host = burnos::orchestration::EngineHost {
            browser: Some(&mut self.browser),
            desktop: Some(&mut self.desktop),
            clock: &self.clock,
            events: Some(&mut self.events),
        };
        engine.submit_clarification(decision, &mut host, &mut self.audit)
    }

    fn resolve_interruption(
        &mut self,
        engine: &mut WorkflowEngine,
        resolution: InterruptionResolution,
    ) -> Result<TickOutcome, EngineInputError> {
        let mut host = burnos::orchestration::EngineHost {
            browser: Some(&mut self.browser),
            desktop: Some(&mut self.desktop),
            clock: &self.clock,
            events: Some(&mut self.events),
        };
        engine.resolve_interruption(resolution, &mut host, &mut self.audit)
    }

    /// Drive an engine cleanly, auto-approving normal & recovery proposals until
    /// it hits a non-approval checkpoint or terminal state.
    fn drive_approving(&mut self, engine: &mut WorkflowEngine) -> (TickOutcome, usize, usize) {
        let mut approvals = 0usize;
        let mut recovery_approvals = 0usize;
        for _ in 0..64 {
            match self.run_until_wait(engine) {
                TickOutcome::NeedsApproval(req) => {
                    approvals += 1;
                    self.approve_request(engine, req)
                        .expect("owner approval must succeed");
                }
                TickOutcome::NeedsRecoveryApproval(prop) => {
                    recovery_approvals += 1;
                    self.approve_recovery(engine, prop)
                        .expect("owner recovery approval must succeed");
                }
                other => return (other, approvals, recovery_approvals),
            }
        }
        panic!("drive_approving exceeded safety cap");
    }
}

fn plan_with_bounds(
    ids: &WorkspaceIds,
    bounds: ExecutionBounds,
    steps: Vec<WorkflowStep>,
) -> WorkflowPlan {
    WorkflowPlan {
        intent: WorkflowIntent {
            scope: ids.scope,
            utterance: ids.utterance,
        },
        bounds,
        steps,
    }
}

fn assert_no_content_leak(
    report: &WorkflowStatusReport,
    audit: &[AuditEvent],
    replay: &ReplaySummary,
) {
    let serialized = format!(
        "{}\n{}\n{}",
        serde_json::to_string(report).expect("status report serializes"),
        serde_json::to_string(audit).expect("audit log serializes"),
        serde_json::to_string(replay).expect("replay summary serializes"),
    );
    let forbidden = [
        "Case NS-2048 Intake",
        "Receipt NS-2048",
        "Avery Lin",
        "team@northstar-lab.example",
        "portal.northstar-lab.example",
        "partner.cedar-cloud.example",
        "Northstar Editor",
        "Pine Terminal",
        "Loom Notes",
        "Harbor Mail",
        "Relay Chat",
        "Case title",
        "Submit intake",
        "Security passphrase",
        "check passed: 14 specs ok",
        "Initial notes",
        "#release-desk",
    ];
    for secret in forbidden {
        assert!(
            !serialized.contains(secret),
            "private or fixture content leaked into serialized trace/report: {secret}"
        );
    }
}

// ============================================================================
// 1. Cross-app copy/submit workflow (Browser -> Editor -> Mail) + privacy audit
// ============================================================================

#[test]
fn e2e_cross_app_browser_intake_copy_editor_and_mail_workflow() {
    let mut rig = E2eRig::new(1_000);
    rig.set_observe_step_ms(200);
    let ids = rig.ids;

    let plan = plan_with_bounds(
        &ids,
        ExecutionBounds {
            max_steps: 16,
            max_transitions: 200,
            max_recoveries: 4,
            ..ExecutionBounds::default()
        },
        vec![
            // 1. Fill intake title from pre-staged owner slot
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
                recovery: RecoveryPolicy::Halt,
            },
            // 2. Toggle accuracy confirmation checkbox
            WorkflowStep {
                action: Action::Browser(
                    ids.browser_tab_intake,
                    BrowserAction::Click(ids.web_agree_toggle),
                ),
                delivery: Delivery::Foreground,
                require: Precondition::Available(ids.web_agree_toggle),
                expect: Expectation::Checked {
                    control: ids.web_agree_toggle,
                    checked: true,
                },
                recovery: RecoveryPolicy::Halt,
            },
            // 3. Submit intake form (400 ms delayed convergence to receipt page)
            WorkflowStep {
                action: Action::Browser(
                    ids.browser_tab_intake,
                    BrowserAction::Click(ids.web_submit_btn),
                ),
                delivery: Delivery::Foreground,
                require: Precondition::Available(ids.web_submit_btn),
                expect: Expectation::PageReady(ids.page_receipt),
                recovery: RecoveryPolicy::Halt,
            },
            // 4. Read-only observation confirming receipt page state (no owner approval required)
            WorkflowStep {
                action: Action::Observe(Target::Browser(ids.browser_tab_intake)),
                delivery: Delivery::Foreground,
                require: Precondition::AtPage(ids.page_receipt),
                expect: Expectation::PageReady(ids.page_receipt),
                recovery: RecoveryPolicy::Halt,
            },
            // 5. Copy receipt text into immutable cross-app slot
            WorkflowStep {
                action: Action::Browser(
                    ids.browser_tab_intake,
                    BrowserAction::Copy {
                        source: ids.web_receipt_text,
                        into: ids.slot_receipt_copy,
                    },
                ),
                delivery: Delivery::Foreground,
                require: Precondition::Available(ids.web_receipt_text),
                expect: Expectation::SlotReady(ids.slot_receipt_copy),
                recovery: RecoveryPolicy::Halt,
            },
            // 6. Cross-app switch to Northstar Editor + focus document field
            WorkflowStep {
                action: Action::App(ids.editor, AppAction::FocusField(ids.editor_body)),
                delivery: Delivery::Foreground,
                require: Precondition::Available(ids.editor_body),
                expect: Expectation::Focused(ids.editor_body),
                recovery: RecoveryPolicy::RequestRefocus,
            },
            // 7. Insert copied receipt slot into Editor body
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
            // 8. Save Editor document
            WorkflowStep {
                action: Action::App(ids.editor, AppAction::Click(ids.editor_save_btn)),
                delivery: Delivery::Foreground,
                require: Precondition::Available(ids.editor_save_btn),
                expect: Expectation::Changed,
                recovery: RecoveryPolicy::Halt,
            },
            // 9. Cross-app switch to Harbor Mail + focus body field
            WorkflowStep {
                action: Action::App(ids.mail, AppAction::FocusField(ids.mail_body)),
                delivery: Delivery::Foreground,
                require: Precondition::Available(ids.mail_body),
                expect: Expectation::Focused(ids.mail_body),
                recovery: RecoveryPolicy::RequestRefocus,
            },
            // 10. Insert carried receipt slot into Mail body
            WorkflowStep {
                action: Action::App(
                    ids.mail,
                    AppAction::Insert {
                        field: ids.mail_body,
                        value: ids.slot_receipt_copy,
                    },
                ),
                delivery: Delivery::Foreground,
                require: Precondition::Focused(ids.mail_body),
                expect: Expectation::ValueMatches {
                    field: ids.mail_body,
                    value: ids.slot_receipt_copy,
                },
                recovery: RecoveryPolicy::Halt,
            },
            // 11. Send message in Harbor Mail
            WorkflowStep {
                action: Action::App(ids.mail, AppAction::Click(ids.mail_send_btn)),
                delivery: Delivery::Foreground,
                require: Precondition::Available(ids.mail_send_btn),
                expect: Expectation::Changed,
                recovery: RecoveryPolicy::Halt,
            },
        ],
    );

    let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("plan admits");
    let (outcome, approvals, refocuses) = rig.drive_approving(&mut engine);

    assert_eq!(
        outcome,
        TickOutcome::Completed {
            scope: ids.scope,
            steps_verified: 11,
            steps_skipped: 0,
        }
    );
    // 10 mutating steps (step 1 is read-only Observe), plus 2 explicit cross-app refocus reviews
    assert_eq!(approvals, 10);
    assert_eq!(refocuses, 2);

    // Verify real end-state inside the synthetic fixtures
    assert_eq!(
        rig.world.slot_text(ids.slot_receipt_copy).as_deref(),
        Some("Receipt NS-2048 accepted for Avery Lin")
    );
    assert_eq!(
        rig.world
            .app_field_value(ids.editor, ids.editor_body)
            .as_deref(),
        Some("Receipt NS-2048 accepted for Avery Lin")
    );
    assert_eq!(
        rig.world
            .app_field_value(ids.editor, ids.editor_status)
            .as_deref(),
        Some("Saved revision")
    );
    assert_eq!(
        rig.world.app_sent_messages(ids.mail),
        vec![(
            "team@northstar-lab.example".to_string(),
            "Receipt NS-2048 accepted for Avery Lin".to_string()
        )]
    );
    assert_eq!(rig.world.active_target(), Some(Target::App(ids.mail)));

    // Verify all step records settled cleanly as Verified
    let report = engine.status_report();
    assert_eq!(report.phase, Phase::Completed);
    assert!(
        report
            .steps
            .iter()
            .all(|s| s.status == StepStatus::Verified && !s.skipped)
    );
    // Audit log proves delayed convergence polled at least once with Pending before Verified
    assert!(rig.audit.iter().any(|ev| matches!(
        ev.kind,
        AuditKind::Verification {
            result: VerificationResult::Pending,
            ..
        }
    )));

    // Content privacy verification across status report, audit log, and replay summary
    let replay = rig.world.replay_summary();
    assert_no_content_leak(&report, &rig.audit, &replay);
}

// ============================================================================
// 2. Terminal -> Notes -> Chat handoff + duplicate-label disambiguation
// ============================================================================

#[test]
fn e2e_terminal_to_notes_and_chat_handoff_with_duplicate_label_disambiguation() {
    let mut rig = E2eRig::new(2_000);
    rig.set_observe_step_ms(150);
    let ids = rig.ids;

    let plan = plan_with_bounds(
        &ids,
        ExecutionBounds {
            max_steps: 16,
            max_transitions: 200,
            max_recoveries: 5,
            ..ExecutionBounds::default()
        },
        vec![
            // 1. Switch to Pine Terminal and trigger delayed command run (300 ms)
            WorkflowStep {
                action: Action::App(ids.terminal, AppAction::Click(ids.term_run_btn)),
                delivery: Delivery::Foreground,
                require: Precondition::Available(ids.term_run_btn),
                expect: Expectation::Changed,
                recovery: RecoveryPolicy::RequestRefocus,
            },
            // 2. Copy terminal output into immutable slot
            WorkflowStep {
                action: Action::App(
                    ids.terminal,
                    AppAction::Copy {
                        source: ids.term_output,
                        into: ids.slot_term_copy,
                    },
                ),
                delivery: Delivery::Foreground,
                require: Precondition::Available(ids.term_output),
                expect: Expectation::SlotReady(ids.slot_term_copy),
                recovery: RecoveryPolicy::Halt,
            },
            // 3. Switch to Loom Notes and focus body
            WorkflowStep {
                action: Action::App(ids.notes, AppAction::FocusField(ids.notes_body)),
                delivery: Delivery::Foreground,
                require: Precondition::Available(ids.notes_body),
                expect: Expectation::Focused(ids.notes_body),
                recovery: RecoveryPolicy::RequestRefocus,
            },
            // 4. Insert terminal output slot into Loom Notes
            WorkflowStep {
                action: Action::App(
                    ids.notes,
                    AppAction::Insert {
                        field: ids.notes_body,
                        value: ids.slot_term_copy,
                    },
                ),
                delivery: Delivery::Foreground,
                require: Precondition::Focused(ids.notes_body),
                expect: Expectation::ValueMatches {
                    field: ids.notes_body,
                    value: ids.slot_term_copy,
                },
                recovery: RecoveryPolicy::Halt,
            },
            // 5. Save Note (also disables Save button on completion)
            WorkflowStep {
                action: Action::App(ids.notes, AppAction::Click(ids.notes_save_btn)),
                delivery: Delivery::Foreground,
                require: Precondition::Available(ids.notes_save_btn),
                expect: Expectation::Changed,
                recovery: RecoveryPolicy::Halt,
            },
            // 6. Switch to Relay Chat and focus input
            WorkflowStep {
                action: Action::App(ids.chat, AppAction::FocusField(ids.chat_input)),
                delivery: Delivery::Foreground,
                require: Precondition::Available(ids.chat_input),
                expect: Expectation::Focused(ids.chat_input),
                recovery: RecoveryPolicy::RequestRefocus,
            },
            // 7. Insert carried terminal slot into Chat input
            WorkflowStep {
                action: Action::App(
                    ids.chat,
                    AppAction::Insert {
                        field: ids.chat_input,
                        value: ids.slot_term_copy,
                    },
                ),
                delivery: Delivery::Foreground,
                require: Precondition::Focused(ids.chat_input),
                expect: Expectation::ValueMatches {
                    field: ids.chat_input,
                    value: ids.slot_term_copy,
                },
                recovery: RecoveryPolicy::Halt,
            },
            // 8. Send chat message
            WorkflowStep {
                action: Action::App(ids.chat, AppAction::Click(ids.chat_send_btn)),
                delivery: Delivery::Foreground,
                require: Precondition::Available(ids.chat_send_btn),
                expect: Expectation::Changed,
                recovery: RecoveryPolicy::Halt,
            },
            // 9. Switch to Northstar Editor and toggle ONLY the second "Apply" toggle
            WorkflowStep {
                action: Action::App(ids.editor, AppAction::Click(ids.editor_apply_second)),
                delivery: Delivery::Foreground,
                require: Precondition::Available(ids.editor_apply_second),
                expect: Expectation::Checked {
                    control: ids.editor_apply_second,
                    checked: true,
                },
                recovery: RecoveryPolicy::RequestRefocus,
            },
        ],
    );

    let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("plan admits");
    let (outcome, approvals, refocuses) = rig.drive_approving(&mut engine);

    assert_eq!(
        outcome,
        TickOutcome::Completed {
            scope: ids.scope,
            steps_verified: 9,
            steps_skipped: 0,
        }
    );
    assert_eq!(approvals, 9);
    assert_eq!(refocuses, 4);

    assert_eq!(
        rig.world.slot_text(ids.slot_term_copy).as_deref(),
        Some("check passed: 14 specs ok")
    );
    assert_eq!(
        rig.world
            .app_field_value(ids.notes, ids.notes_status)
            .as_deref(),
        Some("Note saved")
    );
    assert_eq!(
        rig.world.app_sent_messages(ids.chat),
        vec![(
            "#release-desk".to_string(),
            "check passed: 14 specs ok".to_string()
        )]
    );

    // Duplicate label disambiguation: both toggles share `ids.label_apply`,
    // only `editor_apply_second` was toggled.
    let summary = rig.world.state_summary();
    let editor_summary = summary
        .app_windows
        .iter()
        .find(|w| w.context == ids.editor)
        .expect("editor summary present");
    let first = editor_summary
        .controls
        .iter()
        .find(|c| c.control == ids.editor_apply_first)
        .expect("first apply toggle");
    let second = editor_summary
        .controls
        .iter()
        .find(|c| c.control == ids.editor_apply_second)
        .expect("second apply toggle");
    assert_eq!(first.label, ids.label_apply);
    assert_eq!(second.label, ids.label_apply);
    assert_eq!(first.checked, Some(false));
    assert_eq!(second.checked, Some(true));

    assert_no_content_leak(
        &engine.status_report(),
        &rig.audit,
        &rig.world.replay_summary(),
    );
}

// ============================================================================
// 3. Delayed convergence: RetryRead, Window::Input, and Window::Launch
// ============================================================================

#[test]
fn e2e_delayed_convergence_input_window_launch_window_and_transient_retry() {
    // 3a. Transient Observe retries (2 failures, 3rd succeeds) + 3_000 ms convergence
    //     succeeding inside Window::Launch (4_500 ms > 1_800 ms INPUT_MS).
    {
        let mut rig = E2eRig::new(10_000);
        let ids = rig.ids;

        // Fail first 2 browser observes transiently, then succeed.
        rig.world.inject_fault_times(
            FaultTrigger::NextObserve {
                target: Some(Target::Browser(ids.browser_tab_intake)),
            },
            2,
            FaultEffect::RejectObserve(AdapterError::Transient),
        );
        // Delay navigation to page_receipt by 3_000 ms (exceeds INPUT_MS=1_800, within LAUNCH_MS=4_500).
        rig.world.inject_fault(
            FaultTrigger::OnBrowserAction {
                context: Some(ids.browser_tab_intake),
                action: Some(BrowserAction::Navigate(ids.page_receipt)),
            },
            FaultEffect::DelayConvergence { delay_ms: 3_000 },
        );
        // Script observe timings:
        // - Step 1 observe (2 transient fails + 1 ok): 10 ms each
        // - Step 2 pre-observe + reval observe: 10 ms each
        // - Step 2 verification polls: 900 ms each (poll 1: 900, poll 2: 1800, poll 3: 2700, poll 4: 3600 -> Ready!)
        rig.push_observe_steps([10, 10, 10, 10, 10, 900, 900, 900, 900]);

        let plan = plan_with_bounds(
            &ids,
            ExecutionBounds::default(),
            vec![
                WorkflowStep {
                    action: Action::Observe(Target::Browser(ids.browser_tab_intake)),
                    delivery: Delivery::Foreground,
                    require: Precondition::AtPage(ids.page_intake),
                    expect: Expectation::PageReady(ids.page_intake),
                    recovery: RecoveryPolicy::RetryRead,
                },
                WorkflowStep {
                    action: Action::Browser(
                        ids.browser_tab_intake,
                        BrowserAction::Navigate(ids.page_receipt),
                    ),
                    delivery: Delivery::Foreground,
                    require: Precondition::AtPage(ids.page_intake),
                    expect: Expectation::PageReady(ids.page_receipt),
                    recovery: RecoveryPolicy::Halt,
                },
            ],
        );

        let options = EngineOptions {
            launch_window_steps: BTreeSet::from([nz16(2)]),
            ..EngineOptions::default()
        };
        let mut engine = WorkflowEngine::start_with_options(plan, options, rig.clock.now_ms())
            .expect("plan admits");
        let (outcome, approvals, _) = rig.drive_approving(&mut engine);

        assert_eq!(
            outcome,
            TickOutcome::Completed {
                scope: ids.scope,
                steps_verified: 2,
                steps_skipped: 0,
            }
        );
        assert_eq!(approvals, 1);
        assert_eq!(engine.usage().total_retries, 2);
        assert!(engine.usage().polls >= 4);
        const { assert!(3_000 > INPUT_MS && 3_000 < LAUNCH_MS) };
    }

    // 3b. Same 3_000 ms delay WITHOUT launch_window_steps fails closed at Window::Input (1_800 ms).
    {
        let mut rig = E2eRig::new(10_000);
        let ids = rig.ids;
        rig.world.inject_fault(
            FaultTrigger::OnBrowserAction {
                context: Some(ids.browser_tab_intake),
                action: Some(BrowserAction::Navigate(ids.page_receipt)),
            },
            FaultEffect::DelayConvergence { delay_ms: 3_000 },
        );
        rig.push_observe_steps([10, 10, 700, 700, 700]);

        let plan = plan_with_bounds(
            &ids,
            ExecutionBounds::default(),
            vec![WorkflowStep {
                action: Action::Browser(
                    ids.browser_tab_intake,
                    BrowserAction::Navigate(ids.page_receipt),
                ),
                delivery: Delivery::Foreground,
                require: Precondition::AtPage(ids.page_intake),
                expect: Expectation::PageReady(ids.page_receipt),
                recovery: RecoveryPolicy::Halt,
            }],
        );
        let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("plan admits");
        let (outcome, _, _) = rig.drive_approving(&mut engine);
        assert_eq!(
            outcome,
            TickOutcome::Halted {
                scope: ids.scope,
                step: Some(nz16(1)),
                reason: HaltReason::BudgetExhausted(BoundViolation::VerificationTimeout),
            }
        );
        assert_eq!(engine.step_records()[0].status, StepStatus::OutcomeUnknown);
    }
}

// ============================================================================
// 4. Verification mismatch: drift, stale snapshot, clarification & reobserve
// ============================================================================

#[test]
fn e2e_verification_mismatch_drift_clarification_and_reobserve_recovery() {
    // 4a. Drift between approval and dispatch -> revalidate rejects -> Clarify checkpoint.
    //     ClarificationDecision::Reobserve NEVER dispatches without fresh approval!
    {
        let mut rig = E2eRig::new(3_000);
        let ids = rig.ids;

        // After the first pre-observe, disable `web_agree_toggle` before revalidation!
        rig.world.inject_fault(
            FaultTrigger::NextObserve {
                target: Some(Target::Browser(ids.browser_tab_intake)),
            },
            FaultEffect::DriftAfterObserve {
                bump_revision: true,
                hide_control: None,
                disable_control: Some(ids.web_agree_toggle),
            },
        );

        let plan = plan_with_bounds(
            &ids,
            ExecutionBounds::default(),
            vec![
                WorkflowStep {
                    action: Action::Browser(
                        ids.browser_tab_intake,
                        BrowserAction::Click(ids.web_agree_toggle),
                    ),
                    delivery: Delivery::Foreground,
                    require: Precondition::Available(ids.web_agree_toggle),
                    expect: Expectation::Checked {
                        control: ids.web_agree_toggle,
                        checked: true,
                    },
                    recovery: RecoveryPolicy::Clarify,
                },
                WorkflowStep {
                    action: Action::Observe(Target::Browser(ids.browser_tab_intake)),
                    delivery: Delivery::Foreground,
                    require: Precondition::AtPage(ids.page_intake),
                    expect: Expectation::PageReady(ids.page_intake),
                    recovery: RecoveryPolicy::Halt,
                },
            ],
        );

        let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("plan admits");
        let first = rig.run_until_wait(&mut engine);
        let TickOutcome::NeedsApproval(req) = first else {
            panic!("expected initial approval request, got {first:?}");
        };
        rig.approve_request(&mut engine, req)
            .expect("approval submits");

        // Revalidation catches the disabled control before dispatch and emits NeedsClarification.
        let after_reval = rig.run_until_wait(&mut engine);
        let TickOutcome::NeedsClarification(clar) = after_reval else {
            panic!("expected clarification after drift, got {after_reval:?}");
        };
        assert!(!clar.post_dispatch);
        assert_eq!(
            clar.result,
            VerificationResult::Mismatch(Mismatch::UnavailableControl)
        );
        // Zero dispatches occurred because revalidation blocked input!
        assert_eq!(rig.browser_dispatches(), 0);

        // User chooses Reobserve -> returns to PreObserve, still sees disabled control -> asks Clarify again
        // (clarification never grants consent or bypasses preconditions).
        rig.submit_clarification(
            &mut engine,
            ClarificationDecision::Reobserve {
                scope: clar.scope,
                step: clar.step,
            },
        )
        .expect("reobserve clarification accepted");
        let second_clar = rig.run_until_wait(&mut engine);
        let TickOutcome::NeedsClarification(clar2) = second_clar else {
            panic!("expected second clarification while still disabled, got {second_clar:?}");
        };
        assert_eq!(rig.browser_dispatches(), 0);

        // User chooses SkipStep -> step 1 is skipped cleanly and step 2 (Observe) verifies!
        rig.submit_clarification(
            &mut engine,
            ClarificationDecision::SkipStep {
                scope: clar2.scope,
                step: clar2.step,
            },
        )
        .expect("skip clarification accepted");
        let final_outcome = rig.run_until_wait(&mut engine);
        assert_eq!(
            final_outcome,
            TickOutcome::Completed {
                scope: ids.scope,
                steps_verified: 1,
                steps_skipped: 1,
            }
        );
        assert!(engine.step_records()[0].skipped);
        assert_eq!(engine.step_records()[1].status, StepStatus::Verified);
        assert_eq!(rig.browser_dispatches(), 0);
    }

    // 4b. Stale snapshot fault recovered cleanly by RecoveryPolicy::Reobserve.
    {
        let mut rig = E2eRig::new(60_000);
        let ids = rig.ids;

        rig.world.inject_fault(
            FaultTrigger::NextObserve {
                target: Some(Target::Browser(ids.browser_tab_intake)),
            },
            FaultEffect::ReturnStaleObservation { age_ms: 50_000 },
        );

        let plan = plan_with_bounds(
            &ids,
            ExecutionBounds::default(),
            vec![WorkflowStep {
                action: Action::Browser(
                    ids.browser_tab_intake,
                    BrowserAction::Click(ids.web_agree_toggle),
                ),
                delivery: Delivery::Foreground,
                require: Precondition::Available(ids.web_agree_toggle),
                expect: Expectation::Checked {
                    control: ids.web_agree_toggle,
                    checked: true,
                },
                recovery: RecoveryPolicy::Reobserve,
            }],
        );

        let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("plan admits");
        let (outcome, approvals, _) = rig.drive_approving(&mut engine);
        assert_eq!(
            outcome,
            TickOutcome::Completed {
                scope: ids.scope,
                steps_verified: 1,
                steps_skipped: 0,
            }
        );
        assert_eq!(approvals, 1);
        assert_eq!(engine.usage().recoveries, 1);
    }
}

// ============================================================================
// 5. Failed page load + owner-reviewed bounded compensation (approve & deny)
// ============================================================================

#[test]
fn e2e_failed_page_load_and_owner_reviewed_compensation_recovery() {
    let build_plan_and_opts = |ids: WorkspaceIds| {
        let plan = plan_with_bounds(
            &ids,
            ExecutionBounds::default(),
            vec![WorkflowStep {
                action: Action::Browser(
                    ids.browser_tab_intake,
                    BrowserAction::Navigate(ids.page_broken),
                ),
                delivery: Delivery::Foreground,
                require: Precondition::AtPage(ids.page_intake),
                expect: Expectation::PageReady(ids.page_broken),
                recovery: RecoveryPolicy::RequestCompensation,
            }],
        );
        let options = EngineOptions {
            compensations: vec![CompensationSpec {
                for_step: nz16(1),
                action: Action::Browser(
                    ids.browser_tab_intake,
                    BrowserAction::Navigate(ids.page_intake),
                ),
                delivery: Delivery::Foreground,
                require: Precondition::InScope,
                expect: Expectation::PageReady(ids.page_intake),
            }],
            ..EngineOptions::default()
        };
        (plan, options)
    };

    // 5a. Owner approves compensation -> navigates back to page_intake -> Halted(Compensated)
    {
        let mut rig = E2eRig::new(5_000);
        rig.set_observe_step_ms(150);
        let ids = rig.ids;
        let (plan, options) = build_plan_and_opts(ids);

        let mut engine = WorkflowEngine::start_with_options(plan, options, rig.clock.now_ms())
            .expect("plan admits");

        let TickOutcome::NeedsApproval(req) = rig.run_until_wait(&mut engine) else {
            panic!("expected Navigate approval");
        };
        rig.approve_request(&mut engine, req)
            .expect("navigate approval accepted");

        let wait = rig.run_until_wait(&mut engine);
        let TickOutcome::NeedsRecoveryApproval(proposal) = wait else {
            panic!("expected Compensation proposal after LoadState::Failed, got {wait:?}");
        };
        assert!(matches!(
            proposal,
            RecoveryProposal::Compensate { step, .. } if step == nz16(1)
        ));

        rig.approve_recovery(&mut engine, proposal)
            .expect("compensation approval accepted");
        let final_outcome = rig.run_until_wait(&mut engine);
        assert_eq!(
            final_outcome,
            TickOutcome::Halted {
                scope: ids.scope,
                step: Some(nz16(1)),
                reason: HaltReason::Compensated { step: nz16(1) },
            }
        );
        // Browser tab is cleanly restored to page_intake!
        let tab = rig
            .world
            .state_summary()
            .browser_tabs
            .into_iter()
            .find(|t| t.context == ids.browser_tab_intake)
            .expect("intake tab");
        assert_eq!(tab.page, ids.page_intake);
        assert_eq!(tab.load, burnos::orchestration::LoadState::Ready);
        assert_eq!(rig.browser_dispatches(), 2);
    }

    // 5b. Owner denies compensation -> Halted(RecoveryDenied) without dispatching compensation
    {
        let mut rig = E2eRig::new(5_000);
        rig.set_observe_step_ms(150);
        let ids = rig.ids;
        let (plan, options) = build_plan_and_opts(ids);

        let mut engine = WorkflowEngine::start_with_options(plan, options, rig.clock.now_ms())
            .expect("plan admits");
        let TickOutcome::NeedsApproval(req) = rig.run_until_wait(&mut engine) else {
            panic!("expected Navigate approval");
        };
        rig.approve_request(&mut engine, req)
            .expect("navigate approval accepted");
        let TickOutcome::NeedsRecoveryApproval(proposal) = rig.run_until_wait(&mut engine) else {
            panic!("expected Compensation proposal");
        };
        let denied = rig
            .deny_recovery(&mut engine, proposal)
            .expect("deny recovery accepted");
        assert_eq!(
            denied,
            TickOutcome::Halted {
                scope: ids.scope,
                step: Some(nz16(1)),
                reason: HaltReason::RecoveryDenied { step: nz16(1) },
            }
        );
        // Compensation action was NEVER dispatched!
        assert_eq!(rig.browser_dispatches(), 1);
    }
}

// ============================================================================
// 6. OutcomeUnknown never auto-retries; read-only reconciliation (landed vs not)
// ============================================================================

#[test]
fn e2e_outcome_unknown_never_retries_and_reconciles_read_only() {
    for apply_effect_anyway in [true, false] {
        let mut rig = E2eRig::new(7_000);
        rig.set_observe_step_ms(100);
        let ids = rig.ids;

        rig.world.inject_fault(
            FaultTrigger::NextDispatch {
                target: Some(Target::Browser(ids.browser_tab_intake)),
            },
            FaultEffect::OutcomeUnknownDispatch {
                error: AdapterError::Timeout,
                apply_effect_anyway,
            },
        );

        let plan = plan_with_bounds(
            &ids,
            ExecutionBounds::default(),
            vec![WorkflowStep {
                action: Action::Browser(
                    ids.browser_tab_intake,
                    BrowserAction::Click(ids.web_agree_toggle),
                ),
                delivery: Delivery::Foreground,
                require: Precondition::Available(ids.web_agree_toggle),
                expect: Expectation::Checked {
                    control: ids.web_agree_toggle,
                    checked: true,
                },
                recovery: RecoveryPolicy::Reobserve,
            }],
        );

        let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("plan admits");
        let (outcome, approvals, _) = rig.drive_approving(&mut engine);

        // Critical safety invariant: mutating input is dispatched AT MOST ONCE (never retried)!
        assert_eq!(approvals, 1);
        assert_eq!(rig.browser_dispatches(), 1);

        if apply_effect_anyway {
            // Read-only reconciliation observes the landed effect and verifies cleanly.
            assert_eq!(
                outcome,
                TickOutcome::Completed {
                    scope: ids.scope,
                    steps_verified: 1,
                    steps_skipped: 0,
                }
            );
            assert_eq!(engine.step_records()[0].status, StepStatus::Verified);
        } else {
            // Effect did not land: halts fail-closed as OutcomeUnknown without re-dispatching
            // (verification polls exhaust safely without ever re-sending input).
            assert_eq!(
                outcome,
                TickOutcome::Halted {
                    scope: ids.scope,
                    step: Some(nz16(1)),
                    reason: HaltReason::BudgetExhausted(BoundViolation::Polls),
                }
            );
            assert_eq!(engine.step_records()[0].status, StepStatus::OutcomeUnknown);
        }
    }
}

// ============================================================================
// 7. Focus theft recovery (pre-observe, pre-dispatch, post-dispatch, background)
// ============================================================================

#[test]
fn e2e_focus_theft_pre_dispatch_post_dispatch_and_background_promotion_forbidden() {
    // 7a. Focus stolen BEFORE observe & BEFORE dispatch -> refocus proposed & approved -> completes.
    for timing in [
        FocusTheftTiming::BeforeObserve,
        FocusTheftTiming::BeforeDispatch,
    ] {
        let mut rig = E2eRig::new(8_000);
        let ids = rig.ids;
        rig.world.set_active_target(Some(Target::App(ids.editor)));

        let trigger = match timing {
            FocusTheftTiming::BeforeObserve => FaultTrigger::NextObserve {
                target: Some(Target::App(ids.editor)),
            },
            FocusTheftTiming::BeforeDispatch => FaultTrigger::NextDispatch {
                target: Some(Target::App(ids.editor)),
            },
            _ => unreachable!(),
        };
        rig.world.inject_fault(
            trigger,
            FaultEffect::StealFocus {
                to: Some(Target::App(ids.mail)),
                timing,
            },
        );

        let plan = plan_with_bounds(
            &ids,
            ExecutionBounds::default(),
            vec![WorkflowStep {
                action: Action::App(ids.editor, AppAction::FocusField(ids.editor_body)),
                delivery: Delivery::Foreground,
                require: Precondition::Available(ids.editor_body),
                expect: Expectation::Focused(ids.editor_body),
                recovery: RecoveryPolicy::RequestRefocus,
            }],
        );

        let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("plan admits");
        let (outcome, approvals, refocuses) = rig.drive_approving(&mut engine);
        assert_eq!(
            outcome,
            TickOutcome::Completed {
                scope: ids.scope,
                steps_verified: 1,
                steps_skipped: 0,
            }
        );
        assert_eq!(refocuses, 1);
        // BeforeObserve triggers refocus before first approval (1 approval);
        // BeforeDispatch rejects first dispatch, refocuses, then requests fresh approval (2 approvals).
        let expected_approvals = if timing == FocusTheftTiming::BeforeObserve {
            1
        } else {
            2
        };
        assert_eq!(approvals, expected_approvals);
        assert_eq!(rig.world.active_target(), Some(Target::App(ids.editor)));
    }

    // 7b. Focus stolen AFTER dispatch -> refocus + read-only reconciliation (NEVER re-dispatches Click!).
    {
        let mut rig = E2eRig::new(8_000);
        let ids = rig.ids;
        rig.world.set_active_target(Some(Target::App(ids.editor)));

        rig.world.inject_fault(
            FaultTrigger::NextDispatch {
                target: Some(Target::App(ids.editor)),
            },
            FaultEffect::StealFocus {
                to: Some(Target::App(ids.chat)),
                timing: FocusTheftTiming::AfterDispatch,
            },
        );

        let plan = plan_with_bounds(
            &ids,
            ExecutionBounds::default(),
            vec![WorkflowStep {
                action: Action::App(ids.editor, AppAction::Click(ids.editor_apply_first)),
                delivery: Delivery::Foreground,
                require: Precondition::Available(ids.editor_apply_first),
                expect: Expectation::Checked {
                    control: ids.editor_apply_first,
                    checked: true,
                },
                recovery: RecoveryPolicy::RequestRefocus,
            }],
        );

        let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("plan admits");
        let TickOutcome::NeedsApproval(req) = rig.run_until_wait(&mut engine) else {
            panic!("expected Click approval");
        };
        rig.approve_request(&mut engine, req)
            .expect("click approval");

        let wait = rig.run_until_wait(&mut engine);
        let TickOutcome::NeedsRecoveryApproval(proposal) = wait else {
            panic!("expected post-dispatch Refocus proposal, got {wait:?}");
        };
        assert!(matches!(
            proposal,
            RecoveryProposal::Refocus {
                for_reconciliation: true,
                action: Action::App(ctx, AppAction::FocusWindow),
                ..
            } if ctx == ids.editor
        ));
        rig.approve_recovery(&mut engine, proposal)
            .expect("refocus approval");
        let final_outcome = rig.run_until_wait(&mut engine);
        assert_eq!(
            final_outcome,
            TickOutcome::Completed {
                scope: ids.scope,
                steps_verified: 1,
                steps_skipped: 0,
            }
        );
        // Exactly 2 app dispatches total: 1 original Click + 1 FocusWindow (Click was NEVER re-sent!).
        assert_eq!(rig.app_dispatches(), 2);
        let editor_controls = rig
            .world
            .state_summary()
            .app_windows
            .into_iter()
            .find(|w| w.context == ids.editor)
            .expect("editor")
            .controls;
        let toggle = editor_controls
            .iter()
            .find(|c| c.control == ids.editor_apply_first)
            .expect("toggle");
        assert_eq!(toggle.checked, Some(true));
    }

    // 7c. Background delivery focus fault NEVER promotes to foreground (BackgroundPromotionForbidden).
    {
        let mut rig = E2eRig::new(8_000);
        let ids = rig.ids;
        // Editor has `background_supported: false` in presets -> Background dispatch rejects with ForegroundRequired.
        rig.world.set_active_target(Some(Target::App(ids.mail)));

        let plan = plan_with_bounds(
            &ids,
            ExecutionBounds::default(),
            vec![WorkflowStep {
                action: Action::App(ids.editor, AppAction::Click(ids.editor_apply_first)),
                delivery: Delivery::Background,
                require: Precondition::Available(ids.editor_apply_first),
                expect: Expectation::Checked {
                    control: ids.editor_apply_first,
                    checked: true,
                },
                recovery: RecoveryPolicy::RequestRefocus,
            }],
        );

        let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("plan admits");
        let (outcome, approvals, refocuses) = rig.drive_approving(&mut engine);
        assert_eq!(approvals, 1);
        assert_eq!(refocuses, 0);
        assert_eq!(
            outcome,
            TickOutcome::Halted {
                scope: ids.scope,
                step: Some(nz16(1)),
                reason: HaltReason::BackgroundPromotionForbidden { step: nz16(1) },
            }
        );
        assert_eq!(rig.world.active_target(), Some(Target::App(ids.mail)));
    }
}

// ============================================================================
// 8. Mid-workflow voice barge-in, retarget, pause/resume, steer & enqueue
// ============================================================================

#[test]
fn e2e_mid_workflow_barge_in_retarget_pause_resume_and_steer_enqueue() {
    let mut rig = E2eRig::new(12_000);
    rig.set_observe_step_ms(50);
    let ids = rig.ids;

    let plan = plan_with_bounds(
        &ids,
        ExecutionBounds {
            max_steps: 10,
            max_transitions: 180,
            max_recoveries: 6,
            ..ExecutionBounds::default()
        },
        vec![
            // Step 1: Browser toggle (will be hit by Pause -> Resume + Steer/Enqueue)
            WorkflowStep {
                action: Action::Browser(
                    ids.browser_tab_intake,
                    BrowserAction::Click(ids.web_agree_toggle),
                ),
                delivery: Delivery::Foreground,
                require: Precondition::Available(ids.web_agree_toggle),
                expect: Expectation::Checked {
                    control: ids.web_agree_toggle,
                    checked: true,
                },
                recovery: RecoveryPolicy::Halt,
            },
            // Step 2: Editor toggle (will be interrupted mid-flight post-dispatch by BargeIn -> ContinueCurrentPlan)
            WorkflowStep {
                action: Action::App(ids.editor, AppAction::Click(ids.editor_apply_first)),
                delivery: Delivery::Foreground,
                require: Precondition::Available(ids.editor_apply_first),
                expect: Expectation::Checked {
                    control: ids.editor_apply_first,
                    checked: true,
                },
                recovery: RecoveryPolicy::RequestRefocus,
            },
            // Step 3: Notes observe (will be skipped via Retarget to Mail)
            WorkflowStep {
                action: Action::Observe(Target::App(ids.notes)),
                delivery: Delivery::Foreground,
                require: Precondition::InScope,
                expect: Expectation::Available(ids.notes_body),
                recovery: RecoveryPolicy::RequestRefocus,
            },
            // Step 4: Mail focus body (retarget destination)
            WorkflowStep {
                action: Action::App(ids.mail, AppAction::FocusField(ids.mail_body)),
                delivery: Delivery::Foreground,
                require: Precondition::Available(ids.mail_body),
                expect: Expectation::Focused(ids.mail_body),
                recovery: RecoveryPolicy::RequestRefocus,
            },
        ],
    );

    let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("plan admits");

    // Step 1 reaches AwaitingApproval at generation 1.
    let TickOutcome::NeedsApproval(stale_req) = rig.run_until_wait(&mut engine) else {
        panic!("expected step 1 approval");
    };
    let gen1 = engine.scope();
    assert_eq!(gen1.generation, 1);

    // Queue Steer + Enqueue + Pause: Steer & Enqueue are captured distinctly, Pause advances generation!
    let steer_u = UtteranceId(nz(501));
    let enq_u = UtteranceId(nz(502));
    rig.events.schedule_signal(InterruptionSignal {
        scope: gen1,
        at_ms: rig.clock.now_ms(),
        sequence: 1,
        kind: Interruption::Steer(steer_u),
    });
    rig.events.schedule_signal(InterruptionSignal {
        scope: gen1,
        at_ms: rig.clock.now_ms(),
        sequence: 2,
        kind: Interruption::Enqueue(enq_u),
    });
    rig.events.schedule_signal(InterruptionSignal {
        scope: gen1,
        at_ms: rig.clock.now_ms(),
        sequence: 3,
        kind: Interruption::Pause,
    });

    let paused = rig.run_until_wait(&mut engine);
    assert_eq!(
        paused,
        TickOutcome::Paused {
            scope: Scope {
                generation: 2,
                ..gen1
            },
            step: Some(nz16(1)),
            in_flight_uncertain: false,
        }
    );
    assert_eq!(engine.take_steer(), Some(steer_u));
    assert_eq!(engine.take_enqueued(), Some(enq_u));
    let usage_at_pause = engine.usage();

    // Stale approval from generation 1 MUST be rejected (wrong phase/scope).
    assert!(rig.approve_request(&mut engine, stale_req).is_err());

    // Advance clock during pause and send Resume under generation 2 -> budget does NOT reset!
    rig.clock.advance_by(500).expect("advance during pause");
    let gen2 = engine.scope();
    rig.events.schedule_signal(InterruptionSignal {
        scope: gen2,
        at_ms: rig.clock.now_ms(),
        sequence: 0,
        kind: Interruption::Resume,
    });

    let TickOutcome::NeedsApproval(fresh_req) = rig.run_until_wait(&mut engine) else {
        panic!("expected fresh step 1 approval after resume");
    };
    assert_eq!(fresh_req.scope, gen2);
    assert!(engine.usage().transitions > usage_at_pause.transitions);
    rig.approve_request(&mut engine, fresh_req)
        .expect("fresh step 1 approval");

    // Step 2: first refocuses Editor, then requests approval for Click(editor_apply_first).
    let TickOutcome::NeedsRecoveryApproval(refocus_ed) = rig.run_until_wait(&mut engine) else {
        panic!("expected Editor refocus proposal");
    };
    rig.approve_recovery(&mut engine, refocus_ed)
        .expect("editor refocus approval");
    let TickOutcome::NeedsApproval(step2_req) = rig.run_until_wait(&mut engine) else {
        panic!("expected step 2 Click approval");
    };

    // Inject mid-flight post-dispatch BargeIn when step 2 Click dispatches!
    let barge_u = UtteranceId(nz(503));
    rig.world.inject_fault(
        FaultTrigger::NextDispatch {
            target: Some(Target::App(ids.editor)),
        },
        FaultEffect::TriggerInterruption {
            signal: InterruptionSignal {
                scope: gen2,
                at_ms: 0,
                sequence: 0,
                kind: Interruption::BargeIn(barge_u),
            },
            offset_ms: 0,
            dispatch_outcome: None,
        },
    );

    rig.approve_request(&mut engine, step2_req)
        .expect("step 2 click approval");
    let interrupted = rig.run_until_wait(&mut engine);
    let TickOutcome::Interrupted(ctx) = interrupted else {
        panic!("expected post-dispatch BargeIn interruption, got {interrupted:?}");
    };
    assert!(ctx.in_flight_uncertain);
    assert_eq!(ctx.active_step, Some(nz16(2)));
    assert_eq!(ctx.scope.generation, 3);
    let dispatches_before_reconcile = rig.app_dispatches();

    // ContinueCurrentPlan reconciles step 2 read-only WITHOUT re-dispatching the Click!
    rig.resolve_interruption(
        &mut engine,
        InterruptionResolution::ContinueCurrentPlan { scope: ctx.scope },
    )
    .expect("continue current plan");
    // Step 2 verifies read-only and advances to step 3 (Notes refocus proposal).
    let at_step3 = rig.run_until_wait(&mut engine);
    assert!(matches!(at_step3, TickOutcome::NeedsRecoveryApproval(_)));
    assert_eq!(rig.app_dispatches(), dispatches_before_reconcile);
    assert_eq!(engine.step_records()[1].status, StepStatus::Verified);

    // Now voice Retarget to Harbor Mail (skipping step 3 Notes)!
    let retarget_u = UtteranceId(nz(504));
    let gen3 = engine.scope();
    rig.events.schedule_signal(InterruptionSignal {
        scope: gen3,
        at_ms: rig.clock.now_ms(),
        sequence: 0,
        kind: Interruption::Retarget {
            utterance: retarget_u,
            target: Target::App(ids.mail),
        },
    });
    let TickOutcome::Interrupted(rt_ctx) = rig.run_until_wait(&mut engine) else {
        panic!("expected Retarget interruption");
    };
    assert_eq!(rt_ctx.requested_target, Some(Target::App(ids.mail)));

    // Retargeting to an app not in the remaining immutable plan fails closed!
    assert_eq!(
        rig.resolve_interruption(
            &mut engine,
            InterruptionResolution::AdvanceToTargetStep {
                scope: rt_ctx.scope,
                target: Target::App(ids.chat),
            },
        ),
        Err(EngineInputError::RetargetNotInPlan(Target::App(ids.chat)))
    );

    // Advance to Harbor Mail (step 4), skipping step 3 (Notes).
    rig.resolve_interruption(
        &mut engine,
        InterruptionResolution::AdvanceToTargetStep {
            scope: rt_ctx.scope,
            target: Target::App(ids.mail),
        },
    )
    .expect("advance to mail step");

    let (done, _, refocuses) = rig.drive_approving(&mut engine);
    assert_eq!(
        done,
        TickOutcome::Completed {
            scope: rt_ctx.scope,
            steps_verified: 3,
            steps_skipped: 1,
        }
    );
    assert_eq!(refocuses, 1);
    assert!(engine.step_records()[2].skipped);
    assert_eq!(engine.step_records()[3].status, StepStatus::Verified);
    assert_eq!(rig.world.active_target(), Some(Target::App(ids.mail)));
}

// ============================================================================
// 9. Priority preemption: Stop > Cancel > Pause, even on exhausted budget
// ============================================================================

#[test]
fn e2e_priority_preemption_stop_and_cancel_even_on_exhausted_budget() {
    // 9a. Simultaneous Stop, Cancel, Pause -> Stop wins!
    {
        let mut rig = E2eRig::new(1_000);
        let ids = rig.ids;
        let plan = plan_with_bounds(
            &ids,
            ExecutionBounds::default(),
            vec![WorkflowStep {
                action: Action::Browser(
                    ids.browser_tab_intake,
                    BrowserAction::Click(ids.web_agree_toggle),
                ),
                delivery: Delivery::Foreground,
                require: Precondition::Available(ids.web_agree_toggle),
                expect: Expectation::Checked {
                    control: ids.web_agree_toggle,
                    checked: true,
                },
                recovery: RecoveryPolicy::Halt,
            }],
        );
        let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("plan admits");
        let now = rig.clock.now_ms();
        rig.events.schedule_signal(InterruptionSignal {
            scope: ids.scope,
            at_ms: now,
            sequence: 1,
            kind: Interruption::Pause,
        });
        rig.events.schedule_signal(InterruptionSignal {
            scope: ids.scope,
            at_ms: now,
            sequence: 2,
            kind: Interruption::Cancel,
        });
        let stop_sig = rig.events.schedule_signal(InterruptionSignal {
            scope: ids.scope,
            at_ms: now,
            sequence: 3,
            kind: Interruption::Stop,
        });

        let outcome = rig.run_until_wait(&mut engine);
        assert_eq!(
            outcome,
            TickOutcome::Halted {
                scope: Scope {
                    generation: 2,
                    ..ids.scope
                },
                step: None,
                reason: HaltReason::Stopped(stop_sig),
            }
        );
    }

    // 9b. Post-dispatch Stop marks in-flight step OutcomeUnknown (never Failed).
    {
        let mut rig = E2eRig::new(2_000);
        let ids = rig.ids;
        let plan = plan_with_bounds(
            &ids,
            ExecutionBounds::default(),
            vec![WorkflowStep {
                action: Action::Browser(
                    ids.browser_tab_intake,
                    BrowserAction::Click(ids.web_agree_toggle),
                ),
                delivery: Delivery::Foreground,
                require: Precondition::Available(ids.web_agree_toggle),
                expect: Expectation::Checked {
                    control: ids.web_agree_toggle,
                    checked: true,
                },
                recovery: RecoveryPolicy::Halt,
            }],
        );
        let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("plan admits");
        let TickOutcome::NeedsApproval(req) = rig.run_until_wait(&mut engine) else {
            panic!("expected approval");
        };
        let stop_sig = InterruptionSignal {
            scope: ids.scope,
            at_ms: 0,
            sequence: 9,
            kind: Interruption::Stop,
        };
        rig.world.inject_fault(
            FaultTrigger::NextDispatch {
                target: Some(Target::Browser(ids.browser_tab_intake)),
            },
            FaultEffect::TriggerInterruption {
                signal: stop_sig,
                offset_ms: 0,
                dispatch_outcome: None,
            },
        );
        rig.approve_request(&mut engine, req)
            .expect("approval submits");
        let halted = rig.run_until_wait(&mut engine);
        assert!(matches!(
            halted,
            TickOutcome::Halted {
                step: Some(step),
                reason: HaltReason::Stopped(sig),
                ..
            } if step == nz16(1) && sig.kind == Interruption::Stop
        ));
        assert_eq!(engine.step_records()[0].status, StepStatus::OutcomeUnknown);
    }

    // 9c. Stop preempts even when max_transitions budget is already completely exhausted!
    {
        let mut rig = E2eRig::new(3_000);
        let ids = rig.ids;
        // StartStep (1) + PreObserve (2) + Enter AwaitingApproval (3) => 0 remaining transitions!
        let plan = plan_with_bounds(
            &ids,
            ExecutionBounds {
                max_transitions: 3,
                ..ExecutionBounds::default()
            },
            vec![WorkflowStep {
                action: Action::Browser(
                    ids.browser_tab_intake,
                    BrowserAction::Click(ids.web_agree_toggle),
                ),
                delivery: Delivery::Foreground,
                require: Precondition::Available(ids.web_agree_toggle),
                expect: Expectation::Checked {
                    control: ids.web_agree_toggle,
                    checked: true,
                },
                recovery: RecoveryPolicy::Halt,
            }],
        );
        let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("plan admits");
        let TickOutcome::NeedsApproval(_) = rig.run_until_wait(&mut engine) else {
            panic!("expected AwaitingApproval at exact transition cap");
        };
        assert_eq!(engine.usage().transitions, 3);

        let stop_sig = rig.events.schedule_signal(InterruptionSignal {
            scope: ids.scope,
            at_ms: rig.clock.now_ms(),
            sequence: 1,
            kind: Interruption::Stop,
        });
        let halted = rig.tick(&mut engine);
        assert_eq!(
            halted,
            TickOutcome::Halted {
                scope: Scope {
                    generation: 2,
                    ..ids.scope
                },
                step: Some(nz16(1)),
                reason: HaltReason::Stopped(stop_sig),
            }
        );
    }
}

// ============================================================================
// 10. Security boundaries: protected fields, cross-origin, review integrity
// ============================================================================

#[test]
fn e2e_security_boundaries_protected_fields_cross_origin_and_review_integrity() {
    // 10a. Protected browser field refuses Fill fail-closed (AdapterError::Protected).
    {
        let mut rig = E2eRig::new(1_000);
        let ids = rig.ids;
        let plan = plan_with_bounds(
            &ids,
            ExecutionBounds::default(),
            vec![WorkflowStep {
                action: Action::Browser(
                    ids.browser_tab_intake,
                    BrowserAction::Fill {
                        field: ids.web_protected_field,
                        value: ids.slot_intake_title,
                    },
                ),
                delivery: Delivery::Foreground,
                require: Precondition::Available(ids.web_protected_field),
                expect: Expectation::ValueMatches {
                    field: ids.web_protected_field,
                    value: ids.slot_intake_title,
                },
                recovery: RecoveryPolicy::Halt,
            }],
        );
        let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("plan admits");
        let (outcome, _, _) = rig.drive_approving(&mut engine);
        assert_eq!(
            outcome,
            TickOutcome::Halted {
                scope: ids.scope,
                step: Some(nz16(1)),
                reason: HaltReason::DispatchRejected {
                    step: nz16(1),
                    fault: AdapterError::Protected,
                },
            }
        );
    }

    // 10b. Cross-origin navigation / redirect fails closed with AdapterError::OutOfScope.
    {
        let mut rig = E2eRig::new(1_000);
        let ids = rig.ids;
        let plan = plan_with_bounds(
            &ids,
            ExecutionBounds::default(),
            vec![WorkflowStep {
                action: Action::Browser(
                    ids.browser_tab_intake,
                    BrowserAction::Navigate(ids.page_external),
                ),
                delivery: Delivery::Foreground,
                require: Precondition::AtPage(ids.page_intake),
                expect: Expectation::PageReady(ids.page_external),
                recovery: RecoveryPolicy::Halt,
            }],
        );
        let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("plan admits");
        let (outcome, _, _) = rig.drive_approving(&mut engine);
        assert_eq!(
            outcome,
            TickOutcome::Halted {
                scope: ids.scope,
                step: Some(nz16(1)),
                reason: HaltReason::DispatchRejected {
                    step: nz16(1),
                    fault: AdapterError::OutOfScope,
                },
            }
        );
    }

    // 10c. Mid-workflow BrowserOriginRedirect during observe fails closed with OutOfScope.
    {
        let mut rig = E2eRig::new(1_000);
        let ids = rig.ids;
        rig.world.inject_fault(
            FaultTrigger::NextObserve {
                target: Some(Target::Browser(ids.browser_tab_intake)),
            },
            FaultEffect::BrowserOriginRedirect {
                new_origin: ids.external_origin,
                new_page: ids.page_external,
            },
        );
        let plan = plan_with_bounds(
            &ids,
            ExecutionBounds::default(),
            vec![WorkflowStep {
                action: Action::Observe(Target::Browser(ids.browser_tab_intake)),
                delivery: Delivery::Foreground,
                require: Precondition::AtPage(ids.page_intake),
                expect: Expectation::PageReady(ids.page_intake),
                recovery: RecoveryPolicy::Halt,
            }],
        );
        let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("plan admits");
        let outcome = rig.run_until_wait(&mut engine);
        assert_eq!(
            outcome,
            TickOutcome::Halted {
                scope: ids.scope,
                step: Some(nz16(1)),
                reason: HaltReason::AdapterFault {
                    step: nz16(1),
                    fault: AdapterError::OutOfScope,
                },
            }
        );
    }

    // 10d. Review integrity: spoofed proposed_ms, expired REVIEW_MS, and replayed ReviewId rejected.
    {
        let mut rig = E2eRig::new(1_000);
        let ids = rig.ids;
        let plan = plan_with_bounds(
            &ids,
            ExecutionBounds::default(),
            vec![
                WorkflowStep {
                    action: Action::Browser(
                        ids.browser_tab_intake,
                        BrowserAction::Click(ids.web_agree_toggle),
                    ),
                    delivery: Delivery::Foreground,
                    require: Precondition::Available(ids.web_agree_toggle),
                    expect: Expectation::Checked {
                        control: ids.web_agree_toggle,
                        checked: true,
                    },
                    recovery: RecoveryPolicy::Halt,
                },
                WorkflowStep {
                    action: Action::Browser(
                        ids.browser_tab_intake,
                        BrowserAction::Click(ids.web_agree_toggle),
                    ),
                    delivery: Delivery::Foreground,
                    require: Precondition::Available(ids.web_agree_toggle),
                    expect: Expectation::Checked {
                        control: ids.web_agree_toggle,
                        checked: false,
                    },
                    recovery: RecoveryPolicy::Halt,
                },
            ],
        );
        let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("plan admits");
        let TickOutcome::NeedsApproval(req1) = rig.run_until_wait(&mut engine) else {
            panic!("expected step 1 approval");
        };

        // Spoofed proposed_ms rejected with ReviewWindowExpired
        let spoof_review = ReviewId(nz(777));
        {
            let mut host = burnos::orchestration::EngineHost {
                browser: Some(&mut rig.browser),
                desktop: Some(&mut rig.desktop),
                clock: &rig.clock,
                events: Some(&mut rig.events),
            };
            assert_eq!(
                engine.submit_approval(
                    ReviewDecision::Approved {
                        scope: req1.scope,
                        step: req1.step,
                        review: spoof_review,
                        proposed_ms: req1.proposed_ms + 1,
                        expected_snapshot: req1.snapshot,
                    },
                    &mut host,
                    &mut rig.audit,
                ),
                Err(EngineInputError::ReviewWindowExpired)
            );
        }

        // Valid step 1 approval succeeds
        let used_review = rig.state.borrow_mut().issue_owner_consent(
            req1.target,
            req1.action,
            req1.delivery,
            req1.proposed_ms,
        );
        {
            let mut host = burnos::orchestration::EngineHost {
                browser: Some(&mut rig.browser),
                desktop: Some(&mut rig.desktop),
                clock: &rig.clock,
                events: Some(&mut rig.events),
            };
            engine
                .submit_approval(
                    ReviewDecision::Approved {
                        scope: req1.scope,
                        step: req1.step,
                        review: used_review,
                        proposed_ms: req1.proposed_ms,
                        expected_snapshot: req1.snapshot,
                    },
                    &mut host,
                    &mut rig.audit,
                )
                .expect("step 1 approval");
        }

        // Step 2: replaying `used_review` is rejected with ReplayedReview!
        let TickOutcome::NeedsApproval(req2) = rig.run_until_wait(&mut engine) else {
            panic!("expected step 2 approval");
        };
        {
            let mut host = burnos::orchestration::EngineHost {
                browser: Some(&mut rig.browser),
                desktop: Some(&mut rig.desktop),
                clock: &rig.clock,
                events: Some(&mut rig.events),
            };
            assert_eq!(
                engine.submit_approval(
                    ReviewDecision::Approved {
                        scope: req2.scope,
                        step: req2.step,
                        review: used_review,
                        proposed_ms: req2.proposed_ms,
                        expected_snapshot: req2.snapshot,
                    },
                    &mut host,
                    &mut rig.audit,
                ),
                Err(EngineInputError::ReplayedReview(used_review))
            );
        }

        // Advance past REVIEW_MS (30_000 ms) -> fresh ReviewId also rejected with ReviewWindowExpired!
        rig.clock
            .advance_by(REVIEW_MS)
            .expect("advance past review window");
        let expired_review = rig.state.borrow_mut().issue_owner_consent(
            req2.target,
            req2.action,
            req2.delivery,
            req2.proposed_ms,
        );
        {
            let mut host = burnos::orchestration::EngineHost {
                browser: Some(&mut rig.browser),
                desktop: Some(&mut rig.desktop),
                clock: &rig.clock,
                events: Some(&mut rig.events),
            };
            assert_eq!(
                engine.submit_approval(
                    ReviewDecision::Approved {
                        scope: req2.scope,
                        step: req2.step,
                        review: expired_review,
                        proposed_ms: req2.proposed_ms,
                        expected_snapshot: req2.snapshot,
                    },
                    &mut host,
                    &mut rig.audit,
                ),
                Err(EngineInputError::ReviewWindowExpired)
            );
        }
    }

    // 10e. Documented seam check: standalone FocusWindow with RecoveryPolicy::Halt while
    //      another app is foreground fails closed at pre-action check (NotForeground),
    //      confirming cross-app focus transfers require explicit RequestRefocus review.
    {
        let mut rig = E2eRig::new(1_000);
        let ids = rig.ids;
        assert_eq!(
            rig.world.active_target(),
            Some(Target::Browser(ids.browser_tab_intake))
        );
        let plan = plan_with_bounds(
            &ids,
            ExecutionBounds::default(),
            vec![WorkflowStep {
                action: Action::App(ids.editor, AppAction::FocusWindow),
                delivery: Delivery::Foreground,
                require: Precondition::InScope,
                expect: Expectation::Foreground,
                recovery: RecoveryPolicy::Halt,
            }],
        );
        let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("plan admits");
        let outcome = rig.run_until_wait(&mut engine);
        assert_eq!(
            outcome,
            TickOutcome::Halted {
                scope: ids.scope,
                step: Some(nz16(1)),
                reason: HaltReason::PreconditionFailed {
                    step: nz16(1),
                    result: VerificationResult::Mismatch(Mismatch::ContextDrift),
                    reason: Some(VerificationReason::NotForeground),
                },
            }
        );
    }
}

// ============================================================================
// 11. Strict bound exhaustion matrix (fail-closed)
// ============================================================================

#[test]
fn e2e_strict_bound_exhaustion_fail_closed_matrix() {
    // 11a. BoundViolation::Polls (delayed load does not converge within max_polls = 3)
    {
        let mut rig = E2eRig::new(1_000);
        let ids = rig.ids;
        rig.world.inject_fault(
            FaultTrigger::OnBrowserAction {
                context: Some(ids.browser_tab_intake),
                action: Some(BrowserAction::Navigate(ids.page_receipt)),
            },
            FaultEffect::DelayConvergence { delay_ms: 1_500 },
        );
        rig.set_observe_step_ms(100);
        let plan = plan_with_bounds(
            &ids,
            ExecutionBounds {
                max_polls: 3,
                ..ExecutionBounds::default()
            },
            vec![WorkflowStep {
                action: Action::Browser(
                    ids.browser_tab_intake,
                    BrowserAction::Navigate(ids.page_receipt),
                ),
                delivery: Delivery::Foreground,
                require: Precondition::AtPage(ids.page_intake),
                expect: Expectation::PageReady(ids.page_receipt),
                recovery: RecoveryPolicy::Halt,
            }],
        );
        let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("plan admits");
        let (outcome, _, _) = rig.drive_approving(&mut engine);
        assert_eq!(
            outcome,
            TickOutcome::Halted {
                scope: ids.scope,
                step: Some(nz16(1)),
                reason: HaltReason::BudgetExhausted(BoundViolation::Polls),
            }
        );
    }

    // 11b. BoundViolation::StepRetries (persistent Transient observe fault)
    {
        let mut rig = E2eRig::new(1_000);
        let ids = rig.ids;
        rig.world.inject_fault_times(
            FaultTrigger::NextObserve {
                target: Some(Target::Browser(ids.browser_tab_intake)),
            },
            10,
            FaultEffect::RejectObserve(AdapterError::Transient),
        );
        let plan = plan_with_bounds(
            &ids,
            ExecutionBounds {
                max_retries_per_step: 2,
                ..ExecutionBounds::default()
            },
            vec![WorkflowStep {
                action: Action::Observe(Target::Browser(ids.browser_tab_intake)),
                delivery: Delivery::Foreground,
                require: Precondition::AtPage(ids.page_intake),
                expect: Expectation::PageReady(ids.page_intake),
                recovery: RecoveryPolicy::RetryRead,
            }],
        );
        let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("plan admits");
        let outcome = rig.run_until_wait(&mut engine);
        assert_eq!(
            outcome,
            TickOutcome::Halted {
                scope: ids.scope,
                step: Some(nz16(1)),
                reason: HaltReason::BudgetExhausted(BoundViolation::StepRetries),
            }
        );
        assert_eq!(engine.usage().step_retries, 2);
    }

    // 11c. BoundViolation::Recoveries (persistent stale snapshot exhausts max_recoveries = 2)
    {
        let mut rig = E2eRig::new(60_000);
        let ids = rig.ids;
        rig.world.inject_fault_times(
            FaultTrigger::NextObserve {
                target: Some(Target::Browser(ids.browser_tab_intake)),
            },
            5,
            FaultEffect::ReturnStaleObservation { age_ms: 50_000 },
        );
        let plan = plan_with_bounds(
            &ids,
            ExecutionBounds {
                max_recoveries: 2,
                ..ExecutionBounds::default()
            },
            vec![WorkflowStep {
                action: Action::Observe(Target::Browser(ids.browser_tab_intake)),
                delivery: Delivery::Foreground,
                require: Precondition::AtPage(ids.page_intake),
                expect: Expectation::PageReady(ids.page_intake),
                recovery: RecoveryPolicy::Reobserve,
            }],
        );
        let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("plan admits");
        let outcome = rig.run_until_wait(&mut engine);
        assert_eq!(
            outcome,
            TickOutcome::Halted {
                scope: ids.scope,
                step: Some(nz16(1)),
                reason: HaltReason::BudgetExhausted(BoundViolation::Recoveries),
            }
        );
        assert_eq!(engine.usage().recoveries, 2);
    }

    // 11d. BoundViolation::Transitions (tight transition cap halts mid-step)
    {
        let mut rig = E2eRig::new(1_000);
        let ids = rig.ids;
        let plan = plan_with_bounds(
            &ids,
            ExecutionBounds {
                max_transitions: 3,
                ..ExecutionBounds::default()
            },
            vec![WorkflowStep {
                action: Action::Browser(
                    ids.browser_tab_intake,
                    BrowserAction::Click(ids.web_agree_toggle),
                ),
                delivery: Delivery::Foreground,
                require: Precondition::Available(ids.web_agree_toggle),
                expect: Expectation::Checked {
                    control: ids.web_agree_toggle,
                    checked: true,
                },
                recovery: RecoveryPolicy::Halt,
            }],
        );
        let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("plan admits");
        let TickOutcome::NeedsApproval(req) = rig.run_until_wait(&mut engine) else {
            panic!("expected approval at transition cap");
        };
        assert_eq!(
            rig.approve_request(&mut engine, req),
            Err(EngineInputError::BudgetExhausted(
                BoundViolation::Transitions
            ))
        );
        assert_eq!(engine.phase(), Phase::Halted);
        assert_eq!(
            engine.halt_reason(),
            Some(HaltReason::BudgetExhausted(BoundViolation::Transitions))
        );
    }

    // 11e. BoundViolation::StepTimeout (clock advances past step_ms while awaiting approval)
    {
        let mut rig = E2eRig::new(1_000);
        let ids = rig.ids;
        let plan = plan_with_bounds(
            &ids,
            ExecutionBounds {
                step_ms: 5_000,
                workflow_ms: 60_000,
                ..ExecutionBounds::default()
            },
            vec![WorkflowStep {
                action: Action::Browser(
                    ids.browser_tab_intake,
                    BrowserAction::Click(ids.web_agree_toggle),
                ),
                delivery: Delivery::Foreground,
                require: Precondition::Available(ids.web_agree_toggle),
                expect: Expectation::Checked {
                    control: ids.web_agree_toggle,
                    checked: true,
                },
                recovery: RecoveryPolicy::Halt,
            }],
        );
        let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("plan admits");
        let TickOutcome::NeedsApproval(_) = rig.run_until_wait(&mut engine) else {
            panic!("expected approval");
        };
        rig.clock.advance_by(5_000).expect("advance past step_ms");
        let outcome = rig.run_until_wait(&mut engine);
        assert_eq!(
            outcome,
            TickOutcome::Halted {
                scope: ids.scope,
                step: Some(nz16(1)),
                reason: HaltReason::BudgetExhausted(BoundViolation::StepTimeout),
            }
        );
    }

    // 11f. BoundViolation::WorkflowTimeout across Pause/Resume (proves budget clock never resets!)
    {
        let mut rig = E2eRig::new(1_000);
        let ids = rig.ids;
        let plan = plan_with_bounds(
            &ids,
            ExecutionBounds {
                step_ms: 15_000,
                workflow_ms: 10_000,
                ..ExecutionBounds::default()
            },
            vec![WorkflowStep {
                action: Action::Browser(
                    ids.browser_tab_intake,
                    BrowserAction::Click(ids.web_agree_toggle),
                ),
                delivery: Delivery::Foreground,
                require: Precondition::Available(ids.web_agree_toggle),
                expect: Expectation::Checked {
                    control: ids.web_agree_toggle,
                    checked: true,
                },
                recovery: RecoveryPolicy::Halt,
            }],
        );
        let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("plan admits");
        let TickOutcome::NeedsApproval(_) = rig.run_until_wait(&mut engine) else {
            panic!("expected approval");
        };
        rig.events.schedule_signal(InterruptionSignal {
            scope: ids.scope,
            at_ms: rig.clock.now_ms(),
            sequence: 1,
            kind: Interruption::Pause,
        });
        let TickOutcome::Paused { scope: gen2, .. } = rig.run_until_wait(&mut engine) else {
            panic!("expected pause");
        };
        rig.clock
            .advance_by(10_000)
            .expect("advance past workflow_ms during pause");
        rig.events.schedule_signal(InterruptionSignal {
            scope: gen2,
            at_ms: rig.clock.now_ms(),
            sequence: 2,
            kind: Interruption::Resume,
        });
        let outcome = rig.run_until_wait(&mut engine);
        assert_eq!(
            outcome,
            TickOutcome::Halted {
                scope: gen2,
                step: Some(nz16(1)),
                reason: HaltReason::BudgetExhausted(BoundViolation::WorkflowTimeout),
            }
        );
    }
}

// ============================================================================
// 12. Deterministic replay repeatability (3x identical digests) + sensitivity
// ============================================================================

fn run_replayable_e2e_scenario(
    submit_delay_ms: u64,
) -> (ReplaySummary, Vec<AuditEvent>, WorkflowStatusReport) {
    let mut rig = E2eRig::new(50_000);
    rig.set_observe_step_ms(200);
    let ids = rig.ids;

    // Override submit delay deterministically to test digest sensitivity.
    if submit_delay_ms != 400 {
        rig.world.inject_fault(
            FaultTrigger::OnBrowserAction {
                context: Some(ids.browser_tab_intake),
                action: Some(BrowserAction::Click(ids.web_submit_btn)),
            },
            FaultEffect::DelayConvergence {
                delay_ms: submit_delay_ms,
            },
        );
    }

    // Inject focus theft right before Editor Save to include recovery in deterministic replay.
    rig.world.inject_fault(
        FaultTrigger::OnAppAction {
            context: Some(ids.editor),
            action: Some(AppAction::Click(ids.editor_save_btn)),
        },
        FaultEffect::StealFocus {
            to: Some(Target::App(ids.chat)),
            timing: FocusTheftTiming::AfterDispatch,
        },
    );

    let plan = plan_with_bounds(
        &ids,
        ExecutionBounds {
            max_steps: 12,
            max_transitions: 200,
            max_recoveries: 5,
            ..ExecutionBounds::default()
        },
        vec![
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
                recovery: RecoveryPolicy::Halt,
            },
            WorkflowStep {
                action: Action::Browser(
                    ids.browser_tab_intake,
                    BrowserAction::Click(ids.web_submit_btn),
                ),
                delivery: Delivery::Foreground,
                require: Precondition::Available(ids.web_submit_btn),
                expect: Expectation::PageReady(ids.page_receipt),
                recovery: RecoveryPolicy::Halt,
            },
            WorkflowStep {
                action: Action::Browser(
                    ids.browser_tab_intake,
                    BrowserAction::Copy {
                        source: ids.web_receipt_text,
                        into: ids.slot_receipt_copy,
                    },
                ),
                delivery: Delivery::Foreground,
                require: Precondition::Available(ids.web_receipt_text),
                expect: Expectation::SlotReady(ids.slot_receipt_copy),
                recovery: RecoveryPolicy::Halt,
            },
            WorkflowStep {
                action: Action::App(ids.editor, AppAction::FocusField(ids.editor_body)),
                delivery: Delivery::Foreground,
                require: Precondition::Available(ids.editor_body),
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
                recovery: RecoveryPolicy::RequestRefocus,
            },
        ],
    );

    let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("plan admits");
    let (outcome, _, _) = rig.drive_approving(&mut engine);
    assert_eq!(
        outcome,
        TickOutcome::Completed {
            scope: ids.scope,
            steps_verified: 6,
            steps_skipped: 0,
        }
    );

    let replay = rig.world.replay_summary();
    let report = engine.status_report();
    assert_no_content_leak(&report, &rig.audit, &replay);
    (replay, rig.audit, report)
}

#[test]
fn e2e_deterministic_replay_repeatability_and_sensitivity() {
    let (r1, a1, s1) = run_replayable_e2e_scenario(400);
    let (r2, a2, s2) = run_replayable_e2e_scenario(400);
    let (r3, a3, s3) = run_replayable_e2e_scenario(400);

    assert_eq!(r1.digest, r2.digest);
    assert_eq!(r2.digest, r3.digest);
    assert_eq!(r1, r2);
    assert_eq!(r2, r3);
    assert_eq!(a1, a2);
    assert_eq!(a2, a3);
    assert_eq!(s1, s2);
    assert_eq!(s2, s3);

    // Sensitivity check: changing one deterministic delay parameter changes the replay digest.
    let (r_diff, _, _) = run_replayable_e2e_scenario(750);
    assert_ne!(r1.digest, r_diff.digest);
}

// ============================================================================
// 13. Architectural boundaries & zero live-desktop calls static audit
// ============================================================================

#[test]
fn e2e_architectural_boundaries_and_no_live_desktop_calls_audit() {
    // 13a. Compile-time object-safety verification of the engine host ports.
    let mut rig = E2eRig::new(1_000);
    let _host = burnos::orchestration::EngineHost {
        browser: Some(&mut rig.browser as &mut dyn BrowserAdapter),
        desktop: Some(&mut rig.desktop as &mut dyn DesktopAppAdapter),
        clock: &rig.clock as &dyn Clock,
        events: Some(&mut rig.events as &mut dyn EventSource),
    };

    // 13b. Static boundary audit across `src/orchestration/` and `tests/support/orchestration/`.
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let orchestration_dir = manifest_dir.join("src").join("orchestration");
    let fixtures_dir = manifest_dir
        .join("tests")
        .join("support")
        .join("orchestration");

    let mut inspected_files = 0usize;
    let forbidden_tokens = [
        "unsafe {",
        "unsafe fn",
        "unsafe impl",
        "unsafe trait",
        "crate::platform",
        "crate::harness",
        "crate::web",
        "crate::store",
        "crate::cloud",
        "std::fs",
        "std::net",
        "std::process",
        "std::thread",
        "SystemTime",
        "Instant::now",
        "HashMap",
        "HashSet",
        "AXUIElement",
        "NSWorkspace",
        "UIAutomation",
        "ShellExecute",
        "pbcopy",
        "pbpaste",
    ];

    for (dir, require_forbid_unsafe_each) in [(&orchestration_dir, false), (&fixtures_dir, true)] {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
            .expect("directory must exist")
            .map(|e| e.expect("dir entry").path())
            .filter(|p| p.extension().is_some_and(|ext| ext == "rs"))
            .collect();
        entries.sort();
        assert!(!entries.is_empty(), "expected rust files in {dir:?}");

        for path in entries {
            inspected_files += 1;
            let src = std::fs::read_to_string(&path).expect("read source file");
            let file_name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_default();

            if require_forbid_unsafe_each || file_name == "mod.rs" {
                assert!(
                    src.contains("#![forbid(unsafe_code)]"),
                    "missing #![forbid(unsafe_code)] in {path:?}"
                );
            }

            // Strip `//` line comments before scanning so doc notes never false-positive.
            let code_only: String = src
                .lines()
                .map(|line| {
                    if let Some(idx) = line.find("//") {
                        &line[..idx]
                    } else {
                        line
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");

            for token in forbidden_tokens {
                assert!(
                    !code_only.contains(token),
                    "forbidden token `{token}` found in {path:?}"
                );
            }
        }
    }

    assert!(
        inspected_files >= 13,
        "expected at least 13 orchestration + fixture files audited, got {inspected_files}"
    );
}

// ============================================================================
// 14. A Stop spoken just before the generation advanced still ends the run
// ============================================================================

fn browser_toggle_step(ids: &WorkspaceIds, recovery: RecoveryPolicy) -> WorkflowStep {
    WorkflowStep {
        action: Action::Browser(
            ids.browser_tab_intake,
            BrowserAction::Click(ids.web_agree_toggle),
        ),
        delivery: Delivery::Foreground,
        require: Precondition::Available(ids.web_agree_toggle),
        expect: Expectation::Checked {
            control: ids.web_agree_toggle,
            checked: true,
        },
        recovery,
    }
}

fn signal_at(rig: &E2eRig, scope: Scope, at_ms: u64, kind: Interruption) {
    rig.events.schedule_signal(InterruptionSignal {
        scope,
        at_ms: at_ms.max(rig.clock.now_ms()),
        sequence: 0,
        kind,
    });
}

/// Pause and resume, so the run is on generation 2 and waiting for approval.
fn resumed_on_generation_two(rig: &mut E2eRig) -> (WorkflowEngine, Scope, ApprovalRequest) {
    let plan = plan_with_bounds(
        &rig.ids,
        ExecutionBounds::default(),
        vec![browser_toggle_step(&rig.ids, RecoveryPolicy::Halt)],
    );
    let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("plan admits");
    let first = engine.scope();
    assert!(matches!(
        rig.run_until_wait(&mut engine),
        TickOutcome::NeedsApproval(_)
    ));
    signal_at(rig, first, 0, Interruption::Pause);
    assert!(matches!(
        rig.run_until_wait(&mut engine),
        TickOutcome::Paused { .. }
    ));
    signal_at(rig, engine.scope(), 0, Interruption::Resume);
    let TickOutcome::NeedsApproval(request) = rig.run_until_wait(&mut engine) else {
        panic!("expected a fresh approval after resume");
    };
    assert_eq!(request.scope.generation, first.generation + 1);
    (engine, first, request)
}

#[test]
fn e2e_stop_or_cancel_from_an_earlier_generation_still_ends_the_run() {
    for kind in [Interruption::Stop, Interruption::Cancel] {
        // Already ready when the owner approves.
        let mut rig = E2eRig::new(70_000);
        let (mut engine, first, request) = resumed_on_generation_two(&mut rig);
        signal_at(&rig, first, 0, kind);
        let result = rig.approve_request(&mut engine, request);
        assert!(
            matches!(result, Err(EngineInputError::Interrupted(s)) if s.kind == kind),
            "{kind:?} was ignored at approval: {result:?}"
        );
        assert_eq!(engine.phase(), Phase::Halted);
        assert_eq!(rig.browser_dispatches(), 0);

        // Arrives during the last read before input.
        let mut rig = E2eRig::new(70_000);
        let (mut engine, first, request) = resumed_on_generation_two(&mut rig);
        rig.approve_request(&mut engine, request).expect("approval");
        rig.set_observe_step_ms(50);
        signal_at(&rig, first, rig.clock.now_ms() + 25, kind);
        let outcome = rig.run_until_wait(&mut engine);
        assert!(
            matches!(
                outcome,
                TickOutcome::Halted {
                    reason: HaltReason::Stopped(_) | HaltReason::Cancelled(_),
                    ..
                }
            ),
            "{kind:?} was ignored before input: {outcome:?}"
        );
        assert_eq!(rig.browser_dispatches(), 0);

        // Arrives with the input. Its effect stays unknown.
        let mut rig = E2eRig::new(70_000);
        let (mut engine, first, request) = resumed_on_generation_two(&mut rig);
        rig.world.inject_fault(
            FaultTrigger::NextDispatch { target: None },
            FaultEffect::TriggerInterruption {
                signal: InterruptionSignal {
                    scope: first,
                    at_ms: 0,
                    sequence: 0,
                    kind,
                },
                offset_ms: 0,
                dispatch_outcome: None,
            },
        );
        rig.approve_request(&mut engine, request).expect("approval");
        let outcome = rig.run_until_wait(&mut engine);
        assert!(
            matches!(outcome, TickOutcome::Halted { .. }),
            "{kind:?} was ignored after input: {outcome:?}"
        );
        assert_eq!(rig.browser_dispatches(), 1);
        assert_eq!(engine.step_records()[0].status, StepStatus::OutcomeUnknown);

        // A different workflow or owner is never affected.
        for other in [
            Scope {
                workflow: burnos::orchestration::WorkflowId(nz(99)),
                ..first
            },
            Scope {
                owner: burnos::orchestration::OwnerId(nz(99)),
                ..first
            },
        ] {
            let mut rig = E2eRig::new(70_000);
            let (mut engine, _, request) = resumed_on_generation_two(&mut rig);
            signal_at(&rig, other, 0, kind);
            rig.approve_request(&mut engine, request).expect("approval");
            assert!(matches!(
                rig.run_until_wait(&mut engine),
                TickOutcome::Completed { .. }
            ));
        }
    }

    // Every other earlier signal stays stale.
    let mut rig = E2eRig::new(70_000);
    let (mut engine, first, request) = resumed_on_generation_two(&mut rig);
    for kind in [
        Interruption::Pause,
        Interruption::BargeIn(UtteranceId(nz(601))),
        Interruption::Retarget {
            utterance: UtteranceId(nz(602)),
            target: Target::App(rig.ids.mail),
        },
    ] {
        signal_at(&rig, first, 0, kind);
    }
    rig.approve_request(&mut engine, request).expect("approval");
    assert!(matches!(
        rig.run_until_wait(&mut engine),
        TickOutcome::Completed { .. }
    ));
}

/// Notes how much had happened each time the engine looked for a signal.
struct QuietEvents {
    world: FixtureWorld,
    looks: Vec<usize>,
}

impl EventSource for QuietEvents {
    fn poll_signal(&mut self, _: u64) -> Option<InterruptionSignal> {
        self.looks.push(self.world.trace().len());
        None
    }
}

#[test]
fn e2e_stop_is_checked_after_the_last_read_and_again_before_input() {
    let mut rig = E2eRig::new(70_000);
    let (mut engine, _, request) = resumed_on_generation_two(&mut rig);
    rig.approve_request(&mut engine, request).expect("approval");
    let mut events = QuietEvents {
        world: rig.world.clone(),
        looks: Vec::new(),
    };
    let mut host = burnos::orchestration::EngineHost {
        browser: Some(&mut rig.browser),
        desktop: Some(&mut rig.desktop),
        clock: &rig.clock,
        events: Some(&mut events),
    };
    let outcome = engine.run_until_wait(&mut host, &mut rig.audit);
    assert!(matches!(outcome, TickOutcome::Completed { .. }));
    let sent = dispatches(&rig.world.trace());
    assert_eq!(sent.len(), 1);
    // A threaded host can deliver a stop while the two snapshots are compared.
    let looks = events.looks.iter().filter(|&&at| at == sent[0].0).count();
    assert!(looks >= 2, "only {looks} looks between last read and input");
}

// ============================================================================
// 15. A copy that was never verified cannot feed a later step
// ============================================================================

#[test]
fn e2e_unverified_copy_cannot_feed_a_later_step_after_skip_or_retarget() {
    let steps = |ids: &WorkspaceIds| {
        vec![
            WorkflowStep {
                action: Action::Browser(
                    ids.browser_tab_reference,
                    BrowserAction::Copy {
                        source: ids.web_receipt_text,
                        into: ids.slot_receipt_copy,
                    },
                ),
                delivery: Delivery::Background,
                require: Precondition::Available(ids.web_receipt_text),
                expect: Expectation::SlotReady(ids.slot_receipt_copy),
                recovery: RecoveryPolicy::Clarify,
            },
            WorkflowStep {
                action: Action::Browser(
                    ids.browser_tab_intake,
                    BrowserAction::Fill {
                        field: ids.web_title_field,
                        value: ids.slot_receipt_copy,
                    },
                ),
                delivery: Delivery::Foreground,
                require: Precondition::Available(ids.web_title_field),
                expect: Expectation::ValueMatches {
                    field: ids.web_title_field,
                    value: ids.slot_receipt_copy,
                },
                recovery: RecoveryPolicy::Halt,
            },
        ]
    };
    let blocked = |outcome: TickOutcome, rig: &E2eRig, dispatches: usize| {
        let slot = rig.ids.slot_receipt_copy;
        assert!(
            matches!(
                outcome,
                TickOutcome::Halted {
                    reason: HaltReason::PreconditionFailed {
                        reason: Some(VerificationReason::SlotHandoffMissing(missing)),
                        ..
                    },
                    ..
                } if missing == slot
            ),
            "unverified copy reached the owner: {outcome:?}"
        );
        assert_eq!(rig.browser_dispatches(), dispatches);
    };

    // The copy lands but cannot be read back, then the user says to skip it.
    let mut rig = E2eRig::new(80_000);
    let ids = rig.ids;
    rig.world.inject_fault(
        FaultTrigger::OnCallIndex {
            surface: FaultSurface::BrowserObserve,
            call_index: 3,
        },
        FaultEffect::RejectObserve(AdapterError::Unavailable),
    );
    let plan = plan_with_bounds(&ids, ExecutionBounds::default(), steps(&ids));
    let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("plan admits");
    rig.set_observe_step_ms(100);
    let TickOutcome::NeedsApproval(request) = rig.run_until_wait(&mut engine) else {
        panic!("expected copy approval");
    };
    rig.approve_request(&mut engine, request).expect("approval");
    let outcome = rig.run_until_wait(&mut engine);
    let TickOutcome::NeedsClarification(question) = outcome else {
        panic!("expected clarification, got {outcome:?}");
    };
    assert!(question.post_dispatch);
    rig.submit_clarification(
        &mut engine,
        ClarificationDecision::SkipStep {
            scope: question.scope,
            step: question.step,
        },
    )
    .expect("skip");
    let outcome = rig.run_until_wait(&mut engine);
    blocked(outcome, &rig, 1);

    // The user moves on before the copy is approved.
    let mut rig = E2eRig::new(80_000);
    let plan = plan_with_bounds(&ids, ExecutionBounds::default(), steps(&ids));
    let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("plan admits");
    assert!(matches!(
        rig.run_until_wait(&mut engine),
        TickOutcome::NeedsApproval(_)
    ));
    let target = Target::Browser(ids.browser_tab_intake);
    signal_at(
        &rig,
        engine.scope(),
        0,
        Interruption::Retarget {
            utterance: UtteranceId(nz(603)),
            target,
        },
    );
    let TickOutcome::Interrupted(context) = rig.run_until_wait(&mut engine) else {
        panic!("expected retarget");
    };
    rig.resolve_interruption(
        &mut engine,
        InterruptionResolution::AdvanceToTargetStep {
            scope: context.scope,
            target,
        },
    )
    .expect("advance");
    let outcome = rig.run_until_wait(&mut engine);
    blocked(outcome, &rig, 0);
}

// ============================================================================
// 16. An expired review is replaced or closed, never offered again
// ============================================================================

#[test]
fn e2e_expired_reviews_are_never_offered_again() {
    // Reobserve asks again from a new snapshot.
    let mut rig = E2eRig::new(90_000);
    let ids = rig.ids;
    let start = |rig: &E2eRig, recovery| {
        let plan = plan_with_bounds(
            &ids,
            ExecutionBounds::default(),
            vec![browser_toggle_step(&ids, recovery)],
        );
        WorkflowEngine::start(plan, rig.clock.now_ms()).expect("plan admits")
    };
    let mut engine = start(&rig, RecoveryPolicy::Reobserve);
    let TickOutcome::NeedsApproval(first) = rig.run_until_wait(&mut engine) else {
        panic!("expected approval");
    };
    rig.clock.advance_by(REVIEW_MS - 1).expect("advance");
    assert_eq!(
        rig.run_until_wait(&mut engine),
        TickOutcome::NeedsApproval(first)
    );
    rig.clock.advance_by(1).expect("advance");
    let outcome = rig.run_until_wait(&mut engine);
    let TickOutcome::NeedsApproval(second) = outcome else {
        panic!("expected a new approval, got {outcome:?}");
    };
    assert_eq!(second.proposed_ms, first.proposed_ms + REVIEW_MS);
    assert_ne!(second.snapshot, first.snapshot);
    assert!(rig.approve_request(&mut engine, first).is_err());
    assert_eq!(rig.browser_dispatches(), 0);
    rig.approve_request(&mut engine, second)
        .expect("new approval");
    assert!(matches!(
        rig.run_until_wait(&mut engine),
        TickOutcome::Completed { .. }
    ));
    assert_eq!(rig.browser_dispatches(), 1);

    // Halt closes the run and says why.
    let mut rig = E2eRig::new(90_000);
    let mut engine = start(&rig, RecoveryPolicy::Halt);
    assert!(matches!(
        rig.run_until_wait(&mut engine),
        TickOutcome::NeedsApproval(_)
    ));
    rig.clock.advance_by(REVIEW_MS).expect("advance");
    let outcome = rig.run_until_wait(&mut engine);
    assert!(
        matches!(
            outcome,
            TickOutcome::Halted {
                reason: HaltReason::PreconditionFailed {
                    reason: Some(VerificationReason::ReviewWindowExpired),
                    ..
                },
                ..
            }
        ),
        "{outcome:?}"
    );
    assert_eq!(rig.browser_dispatches(), 0);

    // A separate recovery review is proposed again with a new window.
    let mut rig = E2eRig::new(90_000);
    rig.world.set_active_target(Some(Target::App(rig.ids.chat)));
    let mut engine = start(&rig, RecoveryPolicy::RequestRefocus);
    let TickOutcome::NeedsRecoveryApproval(first) = rig.run_until_wait(&mut engine) else {
        panic!("expected refocus review");
    };
    rig.clock.advance_by(REVIEW_MS).expect("advance");
    let outcome = rig.run_until_wait(&mut engine);
    let TickOutcome::NeedsRecoveryApproval(second) = outcome else {
        panic!("expected a new refocus review, got {outcome:?}");
    };
    assert_eq!(second.proposed_ms(), first.proposed_ms() + REVIEW_MS);
    assert!(rig.approve_recovery(&mut engine, first).is_err());
    assert_eq!(rig.browser_dispatches(), 0);
    rig.approve_recovery(&mut engine, second)
        .expect("new recovery approval");
    assert!(matches!(
        rig.run_until_wait(&mut engine),
        TickOutcome::NeedsApproval(_)
    ));
}

// ============================================================================
// 17. Seeded walks through faults, interruptions and owner decisions
// ============================================================================

/// SplitMix64. Fixed seeds keep every walk repeatable without a dependency.
struct Walk(u64);

impl Walk {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len() as u64) as usize]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WalkPlanKind {
    Original,
    TwoCopy,
    Dictated,
}

/// A rough plan with random gaps, so later steps can miss what they depend on.
fn walk_steps(walk: &mut Walk, ids: &WorkspaceIds) -> (WalkPlanKind, Vec<WorkflowStep>) {
    let web = |tab, action, require, expect| WorkflowStep {
        action: Action::Browser(tab, action),
        delivery: Delivery::Foreground,
        require,
        expect,
        recovery: RecoveryPolicy::Halt,
    };
    let editor = |action, require, expect| WorkflowStep {
        action: Action::App(ids.editor, action),
        delivery: Delivery::Foreground,
        require,
        expect,
        recovery: RecoveryPolicy::RequestRefocus,
    };
    let field = ids.web_title_field;
    let slot_receipt = ids.slot_receipt_copy;
    let slot_term = ids.slot_term_copy;

    let kind = match walk.below(20) {
        0..=10 => WalkPlanKind::Original,
        11..=15 => WalkPlanKind::TwoCopy,
        _ => WalkPlanKind::Dictated,
    };

    let all: Vec<WorkflowStep> = match kind {
        WalkPlanKind::Original => vec![
            web(
                ids.browser_tab_intake,
                BrowserAction::Fill {
                    field,
                    value: ids.slot_intake_title,
                },
                Precondition::Available(field),
                Expectation::ValueMatches {
                    field,
                    value: ids.slot_intake_title,
                },
            ),
            browser_toggle_step(ids, RecoveryPolicy::Halt),
            web(
                ids.browser_tab_intake,
                BrowserAction::Click(ids.web_submit_btn),
                Precondition::Available(ids.web_submit_btn),
                Expectation::PageReady(ids.page_receipt),
            ),
            WorkflowStep {
                action: Action::Observe(Target::Browser(ids.browser_tab_intake)),
                ..web(
                    ids.browser_tab_intake,
                    BrowserAction::SelectTab,
                    Precondition::InScope,
                    Expectation::PageReady(ids.page_receipt),
                )
            },
            web(
                ids.browser_tab_intake,
                BrowserAction::Copy {
                    source: ids.web_receipt_text,
                    into: slot_receipt,
                },
                Precondition::Available(ids.web_receipt_text),
                Expectation::SlotReady(slot_receipt),
            ),
            editor(
                AppAction::FocusField(ids.editor_body),
                Precondition::Available(ids.editor_body),
                Expectation::Focused(ids.editor_body),
            ),
            editor(
                AppAction::Insert {
                    field: ids.editor_body,
                    value: slot_receipt,
                },
                Precondition::Focused(ids.editor_body),
                Expectation::ValueMatches {
                    field: ids.editor_body,
                    value: slot_receipt,
                },
            ),
            editor(
                AppAction::Click(ids.editor_save_btn),
                Precondition::Available(ids.editor_save_btn),
                Expectation::Changed,
            ),
        ],
        WalkPlanKind::TwoCopy => {
            let paste_receipt = web(
                ids.browser_tab_intake,
                BrowserAction::Fill {
                    field: ids.web_title_field,
                    value: slot_receipt,
                },
                Precondition::Available(ids.web_title_field),
                Expectation::ValueMatches {
                    field: ids.web_title_field,
                    value: slot_receipt,
                },
            );
            let paste_term = web(
                ids.browser_tab_intake,
                BrowserAction::Fill {
                    field: ids.web_notes_field,
                    value: slot_term,
                },
                Precondition::Available(ids.web_notes_field),
                Expectation::ValueMatches {
                    field: ids.web_notes_field,
                    value: slot_term,
                },
            );
            let mut plan = vec![
                WorkflowStep {
                    action: Action::Browser(
                        ids.browser_tab_reference,
                        BrowserAction::Copy {
                            source: ids.web_receipt_text,
                            into: slot_receipt,
                        },
                    ),
                    delivery: Delivery::Background,
                    require: Precondition::Available(ids.web_receipt_text),
                    expect: Expectation::SlotReady(slot_receipt),
                    recovery: RecoveryPolicy::Clarify,
                },
                WorkflowStep {
                    action: Action::App(
                        ids.terminal,
                        AppAction::Copy {
                            source: ids.term_output,
                            into: slot_term,
                        },
                    ),
                    delivery: Delivery::Background,
                    require: Precondition::Available(ids.term_output),
                    expect: Expectation::SlotReady(slot_term),
                    recovery: RecoveryPolicy::Halt,
                },
            ];
            if walk.chance(50) {
                // Copy order: receipt then terminal.
                plan.push(paste_receipt);
                plan.push(paste_term);
            } else {
                // Reverse order: terminal then receipt.
                plan.push(paste_term);
                plan.push(paste_receipt);
            }
            plan
        }
        WalkPlanKind::Dictated => {
            if walk.chance(50) {
                vec![
                    editor(
                        AppAction::FocusField(ids.editor_body),
                        Precondition::Available(ids.editor_body),
                        Expectation::Focused(ids.editor_body),
                    ),
                    editor(
                        AppAction::Insert {
                            field: ids.editor_body,
                            value: ids.slot_intake_title,
                        },
                        Precondition::Focused(ids.editor_body),
                        Expectation::ValueMatches {
                            field: ids.editor_body,
                            value: ids.slot_intake_title,
                        },
                    ),
                    editor(
                        AppAction::Click(ids.editor_save_btn),
                        Precondition::Available(ids.editor_save_btn),
                        Expectation::Changed,
                    ),
                ]
            } else {
                vec![
                    browser_toggle_step(ids, RecoveryPolicy::Halt),
                    web(
                        ids.browser_tab_intake,
                        BrowserAction::Fill {
                            field: ids.web_title_field,
                            value: ids.slot_intake_title,
                        },
                        Precondition::Available(ids.web_title_field),
                        Expectation::ValueMatches {
                            field: ids.web_title_field,
                            value: ids.slot_intake_title,
                        },
                    ),
                    web(
                        ids.browser_tab_intake,
                        BrowserAction::Click(ids.web_submit_btn),
                        Precondition::Available(ids.web_submit_btn),
                        Expectation::PageReady(ids.page_receipt),
                    ),
                ]
            }
        }
    };

    let mut steps: Vec<_> = all.into_iter().filter(|_| !walk.chance(8)).collect();
    for step in &mut steps {
        if matches!(step.expect, Expectation::Checked { .. }) && walk.chance(60) {
            step.recovery = RecoveryPolicy::RequestCompensation;
        } else if walk.chance(45) {
            step.recovery = walk.pick(&[
                RecoveryPolicy::Halt,
                RecoveryPolicy::Clarify,
                RecoveryPolicy::Reobserve,
                RecoveryPolicy::RetryRead,
                RecoveryPolicy::RequestRefocus,
                RecoveryPolicy::RequestCompensation,
            ]);
        }
    }
    (kind, steps)
}

fn walk_signal(walk: &mut Walk, ids: &WorkspaceIds, current: Scope) -> (Scope, Interruption) {
    let utterance = UtteranceId(nz(700 + walk.below(50)));
    let kind = match walk.below(12) {
        0 => Interruption::Stop,
        1 => Interruption::Cancel,
        2..=4 => Interruption::Pause,
        5 | 6 => Interruption::BargeIn(utterance),
        7 | 8 => Interruption::Retarget {
            utterance,
            target: Target::App(ids.editor),
        },
        9 => Interruption::Steer(utterance),
        10 => Interruption::Enqueue(utterance),
        _ => Interruption::Resume,
    };
    let mut scope = current;
    match walk.below(10) {
        0..=4 if current.generation > 1 => {
            scope.generation = 1 + walk.below(current.generation - 1);
        }
        9 => scope.workflow = burnos::orchestration::WorkflowId(nz(99)),
        _ => {}
    }
    (scope, kind)
}

fn walk_fault(walk: &mut Walk, ids: &WorkspaceIds) -> (FaultTrigger, FaultEffect) {
    let error = walk.pick(&[
        AdapterError::Transient,
        AdapterError::Timeout,
        AdapterError::Stale,
        AdapterError::FocusChanged,
        AdapterError::Unavailable,
    ]);
    let away = Some(Target::App(ids.chat));
    let read = walk.chance(50);
    let effect = if read {
        match walk.below(4) {
            0 => FaultEffect::RejectObserve(error),
            1 => FaultEffect::ReturnStaleObservation { age_ms: 50_000 },
            2 => FaultEffect::DriftAfterObserve {
                bump_revision: true,
                hide_control: None,
                disable_control: Some(walk.pick(&[ids.web_agree_toggle, ids.web_submit_btn])),
            },
            _ => FaultEffect::StealFocus {
                to: away,
                timing: FocusTheftTiming::BeforeObserve,
            },
        }
    } else {
        match walk.below(5) {
            0 => FaultEffect::RejectDispatch(error),
            1 => FaultEffect::OutcomeUnknownDispatch {
                error,
                apply_effect_anyway: walk.chance(50),
            },
            2 => FaultEffect::DelayConvergence {
                delay_ms: walk.below(3_000),
            },
            3 => FaultEffect::StealFocus {
                to: away,
                timing: walk.pick(&[
                    FocusTheftTiming::BeforeDispatch,
                    FocusTheftTiming::DuringDispatch,
                    FocusTheftTiming::AfterDispatch,
                ]),
            },
            _ => {
                let (scope, kind) = walk_signal(walk, ids, ids.scope);
                FaultEffect::TriggerInterruption {
                    signal: InterruptionSignal {
                        scope,
                        at_ms: 0,
                        sequence: 0,
                        kind,
                    },
                    offset_ms: 0,
                    dispatch_outcome: None,
                }
            }
        }
    };
    let trigger = if read && walk.chance(50) {
        // A read some way ahead, often the one that checks an input.
        FaultTrigger::OnCallIndex {
            surface: walk.pick(&[FaultSurface::BrowserObserve, FaultSurface::AppObserve]),
            call_index: 1 + walk.below(20),
        }
    } else if read {
        FaultTrigger::NextObserve { target: None }
    } else {
        FaultTrigger::NextDispatch { target: None }
    };
    (trigger, effect)
}

/// Dispatches in order: trace position, step, sequence, action, time and status.
fn dispatches(trace: &[TraceEntry]) -> Vec<(usize, u16, u16, Action, u64, DispatchStatus)> {
    trace
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| match *entry {
            TraceEntry::DispatchBrowser {
                operation,
                target,
                action,
                at_ms,
                status,
                ..
            } => Some((
                index,
                operation,
                Action::Browser(target, action),
                at_ms,
                status,
            )),
            TraceEntry::DispatchApp {
                operation,
                target,
                action,
                at_ms,
                status,
                ..
            } => Some((index, operation, Action::App(target, action), at_ms, status)),
            _ => None,
        })
        .map(|(index, op, action, at_ms, status)| {
            (
                index,
                op.step.get(),
                op.sequence.get(),
                action,
                at_ms,
                status,
            )
        })
        .collect()
}

#[derive(Debug, Default)]
struct WalkTally {
    completed: usize,
    two_copy_completed: usize,
    dictated_completed: usize,
    stopped: usize,
    exhausted: usize,
    compensated: usize,
    other_halts: usize,
    dispatched: usize,
    post_approval_changes: usize,
    refocused: usize,
    clarified: usize,
    paused: usize,
    interrupted: usize,
    earlier_stops: usize,
}

fn mutate_target_after_approval(walk: &mut Walk, rig: &E2eRig, ids: &WorkspaceIds, target: Target) {
    let effect = match target {
        Target::Browser(context) => {
            let on_intake = rig
                .world
                .state_summary()
                .browser_tabs
                .iter()
                .find(|t| t.context == context)
                .is_some_and(|t| t.page == ids.page_intake);
            let mutation = if on_intake {
                match walk.below(3) {
                    0 => BrowserDeferredMutation::BumpRevision,
                    1 => BrowserDeferredMutation::ToggleChecked {
                        control: ids.web_agree_toggle,
                    },
                    _ => BrowserDeferredMutation::SetElementText {
                        control: ids.web_title_field,
                        text: "Unreviewed edit".into(),
                    },
                }
            } else {
                BrowserDeferredMutation::BumpRevision
            };
            ScheduledEffect::ApplyBrowserMutation { context, mutation }
        }
        Target::App(context) => {
            let target_field = if context == ids.editor {
                ids.editor_body
            } else if context == ids.terminal {
                ids.term_output
            } else {
                ids.mail_to
            };
            ScheduledEffect::ApplyAppMutation {
                context,
                mutation: AppDeferredMutation::PasteVirtualClipboard {
                    target_field,
                    text: "Unreviewed edit".into(),
                },
            }
        }
    };
    rig.world.schedule(rig.clock.now_ms() + 1, effect);
    rig.clock.advance_by(2).expect("advance");
}

fn run_walk(seed: u64, tally: &mut WalkTally) {
    let mut walk = Walk(seed);
    let mut rig = E2eRig::new(100_000);
    let ids = rig.ids;
    rig.set_observe_step_ms(100 + walk.below(200));
    let (plan_kind, steps) = walk_steps(&mut walk, &ids);
    if steps.is_empty() {
        return;
    }
    let bounds = ExecutionBounds {
        max_transitions: 40 + walk.below(217) as u16,
        max_recoveries: walk.below(11) as u16,
        workflow_ms: 60_000 + walk.below(240_000),
        ..ExecutionBounds::default()
    };
    let toggle = browser_toggle_step(&ids, RecoveryPolicy::Halt).action;
    let compensations = (1u16..)
        .zip(&steps)
        .filter(|(_, step)| step.action == toggle)
        .map(|(number, _)| CompensationSpec {
            for_step: nz16(number),
            action: toggle,
            delivery: Delivery::Foreground,
            require: Precondition::Available(ids.web_agree_toggle),
            expect: Expectation::Checked {
                control: ids.web_agree_toggle,
                checked: false,
            },
        })
        .collect();
    let options = EngineOptions {
        compensations,
        ..EngineOptions::default()
    };
    let plan = plan_with_bounds(&ids, bounds, steps.clone());
    let mut engine =
        WorkflowEngine::start_with_options(plan, options, rig.clock.now_ms()).expect("admits");

    let mut approved: Vec<(u16, Action)> = Vec::new();
    let mut last_approval_request: Option<ApprovalRequest> = None;
    let mut compensations_approved: Vec<u16> = Vec::new();
    let mut stops: Vec<(usize, u64)> = Vec::new();
    let same_run =
        |scope: Scope| scope.owner == ids.scope.owner && scope.workflow == ids.scope.workflow;
    let ends_run = |kind| matches!(kind, Interruption::Stop | Interruption::Cancel);

    if walk.chance(30) {
        // Lose sight of the page around the early inputs.
        rig.world.inject_fault(
            FaultTrigger::OnCallIndex {
                surface: FaultSurface::BrowserObserve,
                call_index: 3 + walk.below(5),
            },
            FaultEffect::RejectObserve(AdapterError::Unavailable),
        );
    }
    let mut finished = false;
    for _ in 0..400 {
        if walk.chance(5) {
            let (trigger, effect) = walk_fault(&mut walk, &ids);
            rig.world.inject_fault(trigger, effect);
        }
        if walk.chance(5) {
            let (scope, kind) = walk_signal(&mut walk, &ids, engine.scope());
            let at_ms = rig.clock.now_ms() + walk.below(300);
            if same_run(scope) && ends_run(kind) {
                stops.push((rig.world.trace().len(), at_ms));
                tally.earlier_stops += usize::from(scope != engine.scope());
            }
            signal_at(&rig, scope, at_ms, kind);
        }
        if walk.chance(1) {
            let pause = walk.pick(&[500, 5_000, 31_000]);
            rig.clock.advance_by(pause).expect("advance");
        }

        let outcome = if walk.chance(50) {
            rig.tick(&mut engine)
        } else {
            rig.run_until_wait(&mut engine)
        };
        match outcome {
            TickOutcome::Progressed { .. } => {}
            TickOutcome::NeedsApproval(request) => {
                last_approval_request = Some(request);
                if walk.chance(3) {
                    continue;
                }
                if rig.approve_request(&mut engine, request).is_ok() {
                    // The same answer never works twice.
                    assert!(rig.approve_request(&mut engine, request).is_err());
                    if walk.chance(10) {
                        // Mutate the approved surface before input: the invalidated
                        // approval is NOT recorded in `approved`, so dispatching
                        // with it would immediately fail the trace invariant.
                        mutate_target_after_approval(&mut walk, &rig, &ids, request.target);
                        tally.post_approval_changes += 1;
                    } else {
                        approved.push((request.step.get(), request.action));
                    }
                }
            }
            TickOutcome::NeedsRecoveryApproval(proposal) => {
                let action = match proposal {
                    RecoveryProposal::Refocus { action, .. } => action,
                    RecoveryProposal::Compensate { spec, .. } => spec.action,
                };
                if walk.chance(5) {
                    let _ = rig.deny_recovery(&mut engine, proposal);
                } else if rig.approve_recovery(&mut engine, proposal).is_ok() {
                    approved.push((proposal.step().get(), action));
                    if matches!(proposal, RecoveryProposal::Compensate { .. }) {
                        compensations_approved.push(proposal.step().get());
                    } else {
                        tally.refocused += 1;
                    }
                }
            }
            TickOutcome::NeedsClarification(question) => {
                tally.clarified += 1;
                let (scope, step) = (question.scope, question.step);
                let answer = walk.pick(&[
                    ClarificationDecision::Reobserve { scope, step },
                    ClarificationDecision::SkipStep { scope, step },
                    ClarificationDecision::SkipStep { scope, step },
                    ClarificationDecision::Abort { scope, step },
                ]);
                let _ = rig.submit_clarification(&mut engine, answer);
            }
            TickOutcome::Paused { scope, .. } => {
                tally.paused += 1;
                signal_at(&rig, scope, 0, Interruption::Resume);
                if let Some(old_req) = last_approval_request
                    && walk.chance(25)
                {
                    // Stale decision arriving alongside Resume must fail without swallowing Resume.
                    assert!(rig.approve_request(&mut engine, old_req).is_err());
                }
                if walk.chance(25) {
                    // "Stop" was already on its way when the pause took effect.
                    let earlier = Scope {
                        generation: scope.generation - 1,
                        ..scope
                    };
                    let at_ms = rig.clock.now_ms() + walk.below(600);
                    stops.push((rig.world.trace().len(), at_ms));
                    tally.earlier_stops += 1;
                    signal_at(&rig, earlier, at_ms, Interruption::Stop);
                }
            }
            TickOutcome::Interrupted(context) => {
                tally.interrupted += 1;
                let scope = context.scope;
                let target = Target::App(ids.editor);
                let answer = walk.pick(&[
                    InterruptionResolution::ContinueCurrentPlan { scope },
                    InterruptionResolution::ContinueCurrentPlan { scope },
                    InterruptionResolution::AdvanceToTargetStep { scope, target },
                    InterruptionResolution::Abort { scope },
                ]);
                let _ = rig.resolve_interruption(&mut engine, answer);
            }
            TickOutcome::Completed { .. } | TickOutcome::Halted { .. } => {
                finished = true;
                break;
            }
        }
    }
    assert!(finished, "seed {seed}: still {:?}", engine.phase());

    // A finished run stays finished and sends nothing.
    let trace = rig.world.trace();
    let last = rig.tick(&mut engine);
    assert_eq!(rig.run_until_wait(&mut engine), last, "seed {seed}");
    assert_eq!(rig.world.trace().len(), trace.len(), "seed {seed}");
    match last {
        TickOutcome::Completed { .. } => {
            tally.completed += 1;
            match plan_kind {
                WalkPlanKind::TwoCopy => tally.two_copy_completed += 1,
                WalkPlanKind::Dictated => tally.dictated_completed += 1,
                WalkPlanKind::Original => {}
            }
        }
        TickOutcome::Halted { reason, .. } => match reason {
            HaltReason::Stopped(_) | HaltReason::Cancelled(_) => tally.stopped += 1,
            HaltReason::BudgetExhausted(_) => tally.exhausted += 1,
            HaltReason::Compensated { .. } => tally.compensated += 1,
            _ => tally.other_halts += 1,
        },
        other => panic!("seed {seed}: {other:?}"),
    }

    let usage = engine.usage();
    assert!(usage.transitions <= bounds.max_transitions, "seed {seed}");
    assert!(usage.recoveries <= bounds.max_recoveries, "seed {seed}");
    assert!(usage.steps <= bounds.max_steps, "seed {seed}");

    // Operations are never reused or reordered.
    let mut sequence = 0;
    for entry in &trace {
        if let TraceEntry::ObserveBrowser { operation, .. }
        | TraceEntry::ObserveApp { operation, .. }
        | TraceEntry::DispatchBrowser { operation, .. }
        | TraceEntry::DispatchApp { operation, .. } = entry
        {
            assert!(
                operation.sequence.get() > sequence,
                "seed {seed}: operation {operation:?} after {sequence}"
            );
            sequence = operation.sequence.get();
        }
    }

    let sent = dispatches(&trace);
    tally.dispatched += sent.len();

    // Each input used its own approval for that exact step and action.
    let mut unused = approved;
    for &(_, step, _, action, ..) in &sent {
        let Some(found) = unused.iter().position(|&item| item == (step, action)) else {
            panic!("seed {seed}: step {step} sent {action:?} without an approval");
        };
        unused.swap_remove(found);
    }

    // Nothing is sent once a stop for this run is ready or has been read.
    let polled = trace.iter().enumerate().filter_map(|(index, entry)| {
        let TraceEntry::SignalPolled { signal, at_ms } = *entry else {
            return None;
        };
        (same_run(signal.scope) && ends_run(signal.kind)).then_some((index, at_ms))
    });
    for (from, at_ms) in stops.into_iter().chain(polled) {
        let late = sent
            .iter()
            .find(|&&(index, _, _, _, time, _)| index >= from && time >= at_ms);
        assert!(late.is_none(), "seed {seed}: input after stop: {late:?}");
    }

    let records = engine.step_records();
    for (number, step) in (1u16..).zip(&steps) {
        let record = &records[usize::from(number - 1)];
        let landed = sent
            .iter()
            .filter(|&&(_, at, _, action, _, status)| {
                at == number
                    && action == step.action
                    && !matches!(status, DispatchStatus::Rejected(_))
            })
            .count();
        let compensated = compensations_approved
            .iter()
            .filter(|&&at| at == number)
            .count();
        // Input that might have landed is never repeated.
        assert!(
            landed <= 1 + compensated,
            "seed {seed}: step {number} landed {landed} times"
        );
        // Success needs input as well as evidence.
        if record.status == StepStatus::Verified && !matches!(step.action, Action::Observe(_)) {
            assert!(landed >= 1, "seed {seed}: step {number} verified unsent");
        }
    }

    // Any value that this plan copies is only used once its copy was verified.
    for slot in [ids.slot_receipt_copy, ids.slot_term_copy] {
        let plan_copies = steps.iter().any(|step| {
            matches!(
                step.action,
                Action::Browser(_, BrowserAction::Copy { into, .. })
                    | Action::App(_, AppAction::Copy { into, .. })
                    if into == slot
            ) || step.expect == Expectation::SlotReady(slot)
        });
        if !plan_copies {
            continue;
        }
        let copied = steps.iter().zip(records).any(|(step, record)| {
            (matches!(
                step.action,
                Action::Browser(_, BrowserAction::Copy { into, .. })
                    | Action::App(_, AppAction::Copy { into, .. })
                    if into == slot
            ) || step.expect == Expectation::SlotReady(slot))
                && record.status == StepStatus::Verified
        });
        let used = sent.iter().any(|&(_, _, _, action, ..)| {
            matches!(
                action,
                Action::Browser(_, BrowserAction::Fill { value, .. })
                    | Action::App(_, AppAction::Insert { value, .. })
                    if value == slot
            )
        });
        assert!(
            copied || !used,
            "seed {seed}: unverified copy {slot:?} was used"
        );
    }

    assert_no_content_leak(
        &engine.status_report(),
        &rig.audit,
        &rig.world.replay_summary(),
    );
}

#[test]
fn e2e_seeded_walks_never_send_unapproved_repeated_or_stopped_input() {
    let mut tally = WalkTally::default();
    for seed in 0..WALKS {
        run_walk(seed, &mut tally);
    }
    println!("{WALKS} walks: {tally:?}");
    // The walks must reach every kind of ending and checkpoint to mean anything.
    for (name, count) in [
        ("completed", tally.completed),
        ("two-copy completed", tally.two_copy_completed),
        ("dictated completed", tally.dictated_completed),
        ("stopped", tally.stopped),
        ("exhausted", tally.exhausted),
        ("compensated", tally.compensated),
        ("other halts", tally.other_halts),
        ("post-approval changes", tally.post_approval_changes),
        ("refocused", tally.refocused),
        ("clarified", tally.clarified),
        ("paused", tally.paused),
        ("interrupted", tally.interrupted),
        ("earlier stops", tally.earlier_stops),
    ] {
        assert!(count >= 5, "too few walks reached {name}: {tally:?}");
    }
    assert!(tally.dispatched as u64 >= WALKS, "{tally:?}");
}

const WALKS: u64 = 1_000;

// ============================================================================
// 18. Approval invalidation when page or control state changes before input
// ============================================================================

fn apply_deferred_effect(rig: &E2eRig, effect: ScheduledEffect) {
    rig.world.schedule(rig.clock.now_ms() + 1, effect);
    rig.clock.advance_by(2).expect("advance");
}

#[test]
fn e2e_approval_invalidated_on_state_change_before_input() {
    let fill_step = |tab, field, value| WorkflowStep {
        action: Action::Browser(tab, BrowserAction::Fill { field, value }),
        delivery: Delivery::Foreground,
        require: Precondition::Available(field),
        expect: Expectation::ValueMatches { field, value },
        recovery: RecoveryPolicy::Halt,
    };

    // 18a. Mail Send: unchanged completes, recipient changed after approval is blocked.
    let send_mail = |change_recipient: bool| {
        let mut rig = E2eRig::new(70_000);
        let ids = rig.ids;
        rig.world.set_active_target(Some(Target::App(ids.mail)));
        apply_deferred_effect(
            &rig,
            ScheduledEffect::ApplyAppMutation {
                context: ids.mail,
                mutation: AppDeferredMutation::PasteVirtualClipboard {
                    target_field: ids.mail_body,
                    text: "Build passed".into(),
                },
            },
        );
        let plan = plan_with_bounds(
            &ids,
            ExecutionBounds::default(),
            vec![WorkflowStep {
                action: Action::App(ids.mail, AppAction::Click(ids.mail_send_btn)),
                delivery: Delivery::Foreground,
                require: Precondition::Available(ids.mail_send_btn),
                expect: Expectation::Changed,
                recovery: RecoveryPolicy::Halt,
            }],
        );
        let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("admits");
        let TickOutcome::NeedsApproval(req) = rig.run_until_wait(&mut engine) else {
            panic!("expected mail Send approval");
        };
        rig.approve_request(&mut engine, req).expect("approve");
        if change_recipient {
            apply_deferred_effect(
                &rig,
                ScheduledEffect::ApplyAppMutation {
                    context: ids.mail,
                    mutation: AppDeferredMutation::PasteVirtualClipboard {
                        target_field: ids.mail_to,
                        text: "stranger@elsewhere.example".into(),
                    },
                },
            );
        }
        let outcome = rig.run_until_wait(&mut engine);
        (
            outcome,
            rig.world.app_sent_messages(ids.mail),
            rig.app_dispatches(),
        )
    };
    let (ok_out, ok_sent, ok_disp) = send_mail(false);
    assert!(
        matches!(ok_out, TickOutcome::Completed { .. }),
        "{ok_out:?}"
    );
    assert_eq!(ok_sent.len(), 1);
    assert_eq!(ok_disp, 1);

    let (blocked_out, blocked_sent, blocked_disp) = send_mail(true);
    assert!(
        blocked_sent.is_empty(),
        "sent to unapproved recipient: {blocked_sent:?}"
    );
    assert_eq!(blocked_disp, 0);
    assert!(
        matches!(
            blocked_out,
            TickOutcome::Halted {
                reason: HaltReason::PreconditionFailed {
                    result: VerificationResult::Mismatch(Mismatch::UnexpectedChange),
                    reason: Some(VerificationReason::StateChangedSinceApproval),
                    ..
                },
                ..
            }
        ),
        "{blocked_out:?}"
    );

    // 18b. Browser Submit blocked when title field is edited after Submit approval.
    {
        let mut rig = E2eRig::new(70_000);
        let ids = rig.ids;
        let plan = plan_with_bounds(
            &ids,
            ExecutionBounds::default(),
            vec![
                fill_step(
                    ids.browser_tab_intake,
                    ids.web_title_field,
                    ids.slot_intake_title,
                ),
                WorkflowStep {
                    action: Action::Browser(
                        ids.browser_tab_intake,
                        BrowserAction::Click(ids.web_submit_btn),
                    ),
                    delivery: Delivery::Foreground,
                    require: Precondition::Available(ids.web_submit_btn),
                    expect: Expectation::PageReady(ids.page_receipt),
                    recovery: RecoveryPolicy::Halt,
                },
            ],
        );
        let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("admits");
        let TickOutcome::NeedsApproval(r1) = rig.run_until_wait(&mut engine) else {
            panic!("expected fill approval");
        };
        rig.approve_request(&mut engine, r1).expect("approve fill");
        let TickOutcome::NeedsApproval(r2) = rig.run_until_wait(&mut engine) else {
            panic!("expected submit approval");
        };
        rig.approve_request(&mut engine, r2)
            .expect("approve submit");
        apply_deferred_effect(
            &rig,
            ScheduledEffect::ApplyBrowserMutation {
                context: ids.browser_tab_intake,
                mutation: BrowserDeferredMutation::SetElementText {
                    control: ids.web_title_field,
                    text: "Unreviewed title".into(),
                },
            },
        );
        rig.set_observe_step_ms(300);
        let out = rig.run_until_wait(&mut engine);
        assert_eq!(
            rig.browser_dispatches(),
            1,
            "submit must be blocked: {out:?}"
        );
        assert!(matches!(
            out,
            TickOutcome::Halted {
                reason: HaltReason::PreconditionFailed {
                    reason: Some(VerificationReason::StateChangedSinceApproval),
                    ..
                },
                ..
            }
        ));
    }

    // 18c. Checkbox flipped by hand after approval stops the click instead of unticking.
    {
        let mut rig = E2eRig::new(70_000);
        let ids = rig.ids;
        let plan = plan_with_bounds(
            &ids,
            ExecutionBounds::default(),
            vec![browser_toggle_step(&ids, RecoveryPolicy::Halt)],
        );
        let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("admits");
        let TickOutcome::NeedsApproval(req) = rig.run_until_wait(&mut engine) else {
            panic!("expected toggle approval");
        };
        rig.approve_request(&mut engine, req).expect("approve");
        apply_deferred_effect(
            &rig,
            ScheduledEffect::ApplyBrowserMutation {
                context: ids.browser_tab_intake,
                mutation: BrowserDeferredMutation::ToggleChecked {
                    control: ids.web_agree_toggle,
                },
            },
        );
        let out = rig.run_until_wait(&mut engine);
        assert_eq!(rig.browser_dispatches(), 0, "{out:?}");
        assert!(matches!(
            out,
            TickOutcome::Halted {
                reason: HaltReason::PreconditionFailed {
                    reason: Some(VerificationReason::StateChangedSinceApproval),
                    ..
                },
                ..
            }
        ));
    }

    // 18d. Document/title revision bump alone blocks under Halt and re-asks under Reobserve.
    {
        let mut rig = E2eRig::new(70_000);
        let ids = rig.ids;
        let plan = plan_with_bounds(
            &ids,
            ExecutionBounds::default(),
            vec![browser_toggle_step(&ids, RecoveryPolicy::Reobserve)],
        );
        let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("admits");
        let TickOutcome::NeedsApproval(first) = rig.run_until_wait(&mut engine) else {
            panic!("expected first approval");
        };
        rig.approve_request(&mut engine, first).expect("approve");
        apply_deferred_effect(
            &rig,
            ScheduledEffect::ApplyBrowserMutation {
                context: ids.browser_tab_intake,
                mutation: BrowserDeferredMutation::BumpRevision,
            },
        );
        let second_wait = rig.run_until_wait(&mut engine);
        let TickOutcome::NeedsApproval(second) = second_wait else {
            panic!("expected fresh approval after Reobserve, got {second_wait:?}");
        };
        assert_ne!(second.snapshot, first.snapshot);
        assert_eq!(rig.browser_dispatches(), 0);
        rig.approve_request(&mut engine, second)
            .expect("approve fresh");
        let done = rig.run_until_wait(&mut engine);
        assert!(matches!(done, TickOutcome::Completed { .. }), "{done:?}");
        assert_eq!(rig.browser_dispatches(), 1);
    }

    // 18e. Page change after compensation approval re-proposes undo bound to the fresh snapshot.
    {
        let mut rig = E2eRig::new(70_000);
        let ids = rig.ids;
        rig.set_observe_step_ms(150);
        let plan = plan_with_bounds(
            &ids,
            ExecutionBounds::default(),
            vec![WorkflowStep {
                action: Action::Browser(
                    ids.browser_tab_intake,
                    BrowserAction::Navigate(ids.page_broken),
                ),
                delivery: Delivery::Foreground,
                require: Precondition::AtPage(ids.page_intake),
                expect: Expectation::PageReady(ids.page_broken),
                recovery: RecoveryPolicy::RequestCompensation,
            }],
        );
        let options = EngineOptions {
            compensations: vec![CompensationSpec {
                for_step: nz16(1),
                action: Action::Browser(
                    ids.browser_tab_intake,
                    BrowserAction::Navigate(ids.page_intake),
                ),
                delivery: Delivery::Foreground,
                require: Precondition::InScope,
                expect: Expectation::PageReady(ids.page_intake),
            }],
            ..EngineOptions::default()
        };
        let mut engine =
            WorkflowEngine::start_with_options(plan, options, rig.clock.now_ms()).expect("admits");
        let TickOutcome::NeedsApproval(req) = rig.run_until_wait(&mut engine) else {
            panic!("expected navigate approval");
        };
        rig.approve_request(&mut engine, req).expect("approve");
        let TickOutcome::NeedsRecoveryApproval(first_comp) = rig.run_until_wait(&mut engine) else {
            panic!("expected compensation proposal");
        };
        rig.approve_recovery(&mut engine, first_comp)
            .expect("approve first comp");
        // Page changes before compensation input is sent.
        apply_deferred_effect(
            &rig,
            ScheduledEffect::ApplyBrowserMutation {
                context: ids.browser_tab_intake,
                mutation: BrowserDeferredMutation::BumpRevision,
            },
        );
        let re_proposed = rig.run_until_wait(&mut engine);
        let TickOutcome::NeedsRecoveryApproval(second_comp) = re_proposed else {
            panic!("expected re-proposed compensation, got {re_proposed:?}");
        };
        assert_ne!(second_comp.snapshot(), first_comp.snapshot());
        assert_eq!(rig.browser_dispatches(), 1);
        rig.approve_recovery(&mut engine, second_comp)
            .expect("approve refreshed comp");
        let final_out = rig.run_until_wait(&mut engine);
        assert_eq!(
            final_out,
            TickOutcome::Halted {
                scope: ids.scope,
                step: Some(nz16(1)),
                reason: HaltReason::Compensated { step: nz16(1) },
            }
        );
        assert_eq!(rig.browser_dispatches(), 2);
    }
}

// ============================================================================
// 19. Dictated text at any step and multi-copy slot handoff in any order
// ============================================================================

#[test]
fn e2e_dictated_text_and_multi_copy_slot_handoff() {
    let fill_step = |tab, field, value| WorkflowStep {
        action: Action::Browser(tab, BrowserAction::Fill { field, value }),
        delivery: Delivery::Foreground,
        require: Precondition::Available(field),
        expect: Expectation::ValueMatches { field, value },
        recovery: RecoveryPolicy::Halt,
    };

    // 19a. DESKTOP.md example: focus editor field, then insert dictated text.
    {
        let mut rig = E2eRig::new(70_000);
        let ids = rig.ids;
        rig.world.set_active_target(Some(Target::App(ids.editor)));
        let plan = plan_with_bounds(
            &ids,
            ExecutionBounds::default(),
            vec![
                WorkflowStep {
                    action: Action::App(ids.editor, AppAction::FocusField(ids.editor_body)),
                    delivery: Delivery::Foreground,
                    require: Precondition::Available(ids.editor_body),
                    expect: Expectation::Focused(ids.editor_body),
                    recovery: RecoveryPolicy::Halt,
                },
                WorkflowStep {
                    action: Action::App(
                        ids.editor,
                        AppAction::Insert {
                            field: ids.editor_body,
                            value: ids.slot_intake_title,
                        },
                    ),
                    delivery: Delivery::Foreground,
                    require: Precondition::Focused(ids.editor_body),
                    expect: Expectation::ValueMatches {
                        field: ids.editor_body,
                        value: ids.slot_intake_title,
                    },
                    recovery: RecoveryPolicy::Halt,
                },
            ],
        );
        let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("admits");
        let (out, ..) = rig.drive_approving(&mut engine);
        assert!(matches!(out, TickOutcome::Completed { .. }), "{out:?}");
    }

    // 19b. Dictated fill after another step (and across Pause/Resume).
    {
        let mut rig = E2eRig::new(70_000);
        let ids = rig.ids;
        let plan = plan_with_bounds(
            &ids,
            ExecutionBounds::default(),
            vec![
                browser_toggle_step(&ids, RecoveryPolicy::Halt),
                fill_step(
                    ids.browser_tab_intake,
                    ids.web_title_field,
                    ids.slot_intake_title,
                ),
            ],
        );
        let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("admits");
        let TickOutcome::NeedsApproval(r1) = rig.run_until_wait(&mut engine) else {
            panic!("expected toggle approval");
        };
        rig.approve_request(&mut engine, r1).expect("approve");
        let TickOutcome::NeedsApproval(_) = rig.run_until_wait(&mut engine) else {
            panic!("expected fill approval");
        };
        signal_at(&rig, engine.scope(), 0, Interruption::Pause);
        assert!(matches!(
            rig.run_until_wait(&mut engine),
            TickOutcome::Paused { .. }
        ));
        signal_at(&rig, engine.scope(), 0, Interruption::Resume);
        let (out, ..) = rig.drive_approving(&mut engine);
        assert!(matches!(out, TickOutcome::Completed { .. }), "{out:?}");
    }

    // 19c. Copy A, Copy B, paste A, paste B (copy order) AND paste B, paste A (reverse order).
    for copy_order in [true, false] {
        let mut rig = E2eRig::new(10_000);
        let ids = rig.ids;
        let copy_a = WorkflowStep {
            action: Action::Browser(
                ids.browser_tab_reference,
                BrowserAction::Copy {
                    source: ids.web_receipt_text,
                    into: ids.slot_receipt_copy,
                },
            ),
            delivery: Delivery::Background,
            require: Precondition::Available(ids.web_receipt_text),
            expect: Expectation::SlotReady(ids.slot_receipt_copy),
            recovery: RecoveryPolicy::Halt,
        };
        let copy_b = WorkflowStep {
            action: Action::App(
                ids.terminal,
                AppAction::Copy {
                    source: ids.term_output,
                    into: ids.slot_term_copy,
                },
            ),
            delivery: Delivery::Background,
            require: Precondition::Available(ids.term_output),
            expect: Expectation::SlotReady(ids.slot_term_copy),
            recovery: RecoveryPolicy::Halt,
        };
        let paste_a = fill_step(
            ids.browser_tab_intake,
            ids.web_title_field,
            ids.slot_receipt_copy,
        );
        let paste_b = fill_step(
            ids.browser_tab_intake,
            ids.web_notes_field,
            ids.slot_term_copy,
        );
        let steps = if copy_order {
            vec![copy_a, copy_b, paste_a, paste_b]
        } else {
            vec![copy_a, copy_b, paste_b, paste_a]
        };
        let plan = plan_with_bounds(&ids, ExecutionBounds::default(), steps);
        let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("admits");
        let (out, ..) = rig.drive_approving(&mut engine);
        assert!(
            matches!(out, TickOutcome::Completed { .. }),
            "copy_order={copy_order}: {out:?}"
        );
    }
}

// ============================================================================
// 20. Skipped copy stays blocked after an unrelated read on the same tab
// ============================================================================

#[test]
fn e2e_skipped_copy_stays_blocked_after_unrelated_read_on_same_tab() {
    let run_case = |expect_slot_ready: bool| {
        let mut rig = E2eRig::new(80_000);
        let ids = rig.ids;
        rig.world.inject_fault(
            FaultTrigger::OnCallIndex {
                surface: FaultSurface::BrowserObserve,
                call_index: 3,
            },
            FaultEffect::RejectObserve(AdapterError::Unavailable),
        );
        let observe_expect = if expect_slot_ready {
            Expectation::SlotReady(ids.slot_receipt_copy)
        } else {
            Expectation::PageReady(ids.page_receipt)
        };
        let plan = plan_with_bounds(
            &ids,
            ExecutionBounds::default(),
            vec![
                WorkflowStep {
                    action: Action::Browser(
                        ids.browser_tab_reference,
                        BrowserAction::Copy {
                            source: ids.web_receipt_text,
                            into: ids.slot_receipt_copy,
                        },
                    ),
                    delivery: Delivery::Background,
                    require: Precondition::Available(ids.web_receipt_text),
                    expect: Expectation::SlotReady(ids.slot_receipt_copy),
                    recovery: RecoveryPolicy::Clarify,
                },
                WorkflowStep {
                    action: Action::Observe(Target::Browser(ids.browser_tab_reference)),
                    delivery: Delivery::Background,
                    require: Precondition::InScope,
                    expect: observe_expect,
                    recovery: RecoveryPolicy::Halt,
                },
                WorkflowStep {
                    action: Action::Browser(
                        ids.browser_tab_intake,
                        BrowserAction::Fill {
                            field: ids.web_title_field,
                            value: ids.slot_receipt_copy,
                        },
                    ),
                    delivery: Delivery::Foreground,
                    require: Precondition::Available(ids.web_title_field),
                    expect: Expectation::ValueMatches {
                        field: ids.web_title_field,
                        value: ids.slot_receipt_copy,
                    },
                    recovery: RecoveryPolicy::Halt,
                },
            ],
        );
        let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("admits");
        let TickOutcome::NeedsApproval(req) = rig.run_until_wait(&mut engine) else {
            panic!("expected copy approval");
        };
        rig.approve_request(&mut engine, req).expect("approve");
        let TickOutcome::NeedsClarification(clar) = rig.run_until_wait(&mut engine) else {
            panic!("expected clarification");
        };
        rig.submit_clarification(
            &mut engine,
            ClarificationDecision::SkipStep {
                scope: clar.scope,
                step: clar.step,
            },
        )
        .expect("skip");
        let (out, ..) = rig.drive_approving(&mut engine);
        (
            out,
            engine.step_records()[0].status,
            engine.step_records()[0].skipped,
            rig.browser_dispatches(),
        )
    };

    // Unrelated PageReady read on the same tab must NOT mark the skipped copy verified.
    let (blocked, status, skipped, dispatches) = run_case(false);
    assert_eq!(status, StepStatus::OutcomeUnknown);
    assert!(skipped);
    assert_eq!(dispatches, 1);
    assert!(
        matches!(
            blocked,
            TickOutcome::Halted {
                reason: HaltReason::PreconditionFailed {
                    reason: Some(VerificationReason::SlotHandoffMissing(_)),
                    ..
                },
                ..
            }
        ),
        "skipped copy was marked usable by unrelated read: {blocked:?}"
    );

    // Explicit Expectation::SlotReady read DOES verify the slot, allowing the paste.
    let (allowed, _, _, dispatches) = run_case(true);
    assert!(
        matches!(allowed, TickOutcome::Completed { .. }),
        "explicit SlotReady check should verify slot: {allowed:?}"
    );
    assert_eq!(dispatches, 2);
}

// ============================================================================
// 21. Resume is preserved when a stale decision arrives while paused
// ============================================================================

#[test]
fn e2e_resume_is_not_lost_when_stale_decision_arrives() {
    // 21a. Old approval arriving alongside Resume while Paused is rejected without dropping Resume.
    {
        let mut rig = E2eRig::new(70_000);
        let ids = rig.ids;
        let plan = plan_with_bounds(
            &ids,
            ExecutionBounds::default(),
            vec![browser_toggle_step(&ids, RecoveryPolicy::Halt)],
        );
        let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("admits");
        let TickOutcome::NeedsApproval(old_req) = rig.run_until_wait(&mut engine) else {
            panic!("expected initial approval");
        };
        signal_at(&rig, engine.scope(), 0, Interruption::Pause);
        assert!(matches!(
            rig.run_until_wait(&mut engine),
            TickOutcome::Paused { .. }
        ));
        signal_at(&rig, engine.scope(), 0, Interruption::Resume);
        assert!(rig.approve_request(&mut engine, old_req).is_err());
        let next = rig.run_until_wait(&mut engine);
        let TickOutcome::NeedsApproval(fresh_req) = next else {
            panic!("Resume was lost or failed to produce fresh approval: {next:?}");
        };
        assert_eq!(fresh_req.scope.generation, old_req.scope.generation + 1);
        assert_eq!(rig.browser_dispatches(), 0);
        rig.approve_request(&mut engine, fresh_req)
            .expect("approve fresh");
        let done = rig.run_until_wait(&mut engine);
        assert!(matches!(done, TickOutcome::Completed { .. }), "{done:?}");
        assert_eq!(rig.browser_dispatches(), 1);
    }

    // 21b. Stop still preempts Resume when both arrive with a stale decision.
    {
        let mut rig = E2eRig::new(70_000);
        let ids = rig.ids;
        let plan = plan_with_bounds(
            &ids,
            ExecutionBounds::default(),
            vec![browser_toggle_step(&ids, RecoveryPolicy::Halt)],
        );
        let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("admits");
        let TickOutcome::NeedsApproval(old_req) = rig.run_until_wait(&mut engine) else {
            panic!("expected initial approval");
        };
        signal_at(&rig, engine.scope(), 0, Interruption::Pause);
        assert!(matches!(
            rig.run_until_wait(&mut engine),
            TickOutcome::Paused { .. }
        ));
        signal_at(&rig, engine.scope(), 0, Interruption::Resume);
        signal_at(&rig, old_req.scope, 0, Interruption::Stop);
        assert!(matches!(
            rig.approve_request(&mut engine, old_req),
            Err(EngineInputError::Interrupted(sig)) if sig.kind == Interruption::Stop
        ));
        assert_eq!(engine.phase(), Phase::Halted);
        assert_eq!(rig.browser_dispatches(), 0);
    }
}

// ============================================================================
// 22. Asking to tick an already-ticked toggle does not untick it
// ============================================================================

#[test]
fn e2e_already_ticked_toggle_is_not_unticked() {
    // 22a. Under Halt: 0 dispatches and box stays ticked.
    {
        let mut rig = E2eRig::new(70_000);
        let ids = rig.ids;
        apply_deferred_effect(
            &rig,
            ScheduledEffect::ApplyBrowserMutation {
                context: ids.browser_tab_intake,
                mutation: BrowserDeferredMutation::ToggleChecked {
                    control: ids.web_agree_toggle,
                },
            },
        );
        let plan = plan_with_bounds(
            &ids,
            ExecutionBounds::default(),
            vec![browser_toggle_step(&ids, RecoveryPolicy::Halt)],
        );
        let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("admits");
        let (out, ..) = rig.drive_approving(&mut engine);
        assert_eq!(rig.browser_dispatches(), 0, "{out:?}");
        assert!(matches!(
            out,
            TickOutcome::Halted {
                reason: HaltReason::PreconditionFailed {
                    reason: Some(VerificationReason::ToggleAlreadyInTargetState(c)),
                    ..
                },
                ..
            } if c == ids.web_agree_toggle
        ));
    }

    // 22b. Under Clarify: asks user without clicking; SkipStep finishes cleanly.
    {
        let mut rig = E2eRig::new(70_000);
        let ids = rig.ids;
        apply_deferred_effect(
            &rig,
            ScheduledEffect::ApplyBrowserMutation {
                context: ids.browser_tab_intake,
                mutation: BrowserDeferredMutation::ToggleChecked {
                    control: ids.web_agree_toggle,
                },
            },
        );
        let plan = plan_with_bounds(
            &ids,
            ExecutionBounds::default(),
            vec![browser_toggle_step(&ids, RecoveryPolicy::Clarify)],
        );
        let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("admits");
        let TickOutcome::NeedsClarification(clar) = rig.run_until_wait(&mut engine) else {
            panic!("expected clarification for already-ticked toggle");
        };
        assert_eq!(
            clar.reason,
            Some(VerificationReason::ToggleAlreadyInTargetState(
                ids.web_agree_toggle
            ))
        );
        rig.submit_clarification(
            &mut engine,
            ClarificationDecision::SkipStep {
                scope: clar.scope,
                step: clar.step,
            },
        )
        .expect("skip");
        let out = rig.run_until_wait(&mut engine);
        assert!(matches!(out, TickOutcome::Completed { .. }), "{out:?}");
        assert_eq!(rig.browser_dispatches(), 0);
    }
}

// ============================================================================
// 23. Recovery snapshot binding, same-tick signals after Resume, and refocus
//     invalidation regressions (QA run 695)
// ============================================================================

#[test]
fn e2e_compensation_and_refocus_snapshot_binding_and_same_tick_signals() {
    // 23a. Compensation after Pause during MidRecovery::Compensate re-observes a fresh
    //      snapshot and rejects post-approval page changes before dispatching.
    {
        let mut rig = E2eRig::new(70_000);
        let ids = rig.ids;
        rig.set_observe_step_ms(150);
        let plan = plan_with_bounds(
            &ids,
            ExecutionBounds::default(),
            vec![WorkflowStep {
                action: Action::Browser(
                    ids.browser_tab_intake,
                    BrowserAction::Navigate(ids.page_broken),
                ),
                delivery: Delivery::Foreground,
                require: Precondition::AtPage(ids.page_intake),
                expect: Expectation::PageReady(ids.page_broken),
                recovery: RecoveryPolicy::RequestCompensation,
            }],
        );
        let options = EngineOptions {
            compensations: vec![CompensationSpec {
                for_step: nz16(1),
                action: Action::Browser(
                    ids.browser_tab_intake,
                    BrowserAction::Navigate(ids.page_intake),
                ),
                delivery: Delivery::Foreground,
                require: Precondition::InScope,
                expect: Expectation::PageReady(ids.page_intake),
            }],
            ..EngineOptions::default()
        };
        let mut engine =
            WorkflowEngine::start_with_options(plan, options, rig.clock.now_ms()).expect("admits");
        let TickOutcome::NeedsApproval(req) = rig.run_until_wait(&mut engine) else {
            panic!("expected navigate approval");
        };
        rig.approve_request(&mut engine, req).expect("approve");
        let TickOutcome::NeedsRecoveryApproval(first_comp) = rig.run_until_wait(&mut engine) else {
            panic!("expected compensation proposal");
        };
        assert!(first_comp.snapshot().is_some());
        rig.approve_recovery(&mut engine, first_comp)
            .expect("approve first comp");
        assert_eq!(engine.phase(), Phase::MidRecovery);

        // Pause before compensation executes, then Resume.
        signal_at(&rig, engine.scope(), 0, Interruption::Pause);
        assert!(matches!(
            rig.run_until_wait(&mut engine),
            TickOutcome::Paused {
                in_flight_uncertain: true,
                ..
            }
        ));
        signal_at(&rig, engine.scope(), 0, Interruption::Resume);
        let TickOutcome::NeedsRecoveryApproval(resumed_comp) = rig.run_until_wait(&mut engine)
        else {
            panic!("expected re-proposed compensation after resume");
        };
        assert!(
            resumed_comp.snapshot().is_some(),
            "resumed compensation must bind a fresh snapshot"
        );
        assert_ne!(resumed_comp.snapshot(), first_comp.snapshot());
        rig.approve_recovery(&mut engine, resumed_comp)
            .expect("approve resumed comp");

        // Mutate the page after approval: compensation must NOT dispatch yet.
        apply_deferred_effect(
            &rig,
            ScheduledEffect::ApplyBrowserMutation {
                context: ids.browser_tab_intake,
                mutation: BrowserDeferredMutation::BumpRevision,
            },
        );
        let TickOutcome::NeedsRecoveryApproval(re_proposed) = rig.run_until_wait(&mut engine)
        else {
            panic!("expected re-proposed compensation after post-approval change");
        };
        assert_eq!(rig.browser_dispatches(), 1);
        assert_ne!(re_proposed.snapshot(), resumed_comp.snapshot());
        rig.approve_recovery(&mut engine, re_proposed)
            .expect("approve post-change comp");
        let done = rig.run_until_wait(&mut engine);
        assert_eq!(
            done,
            TickOutcome::Halted {
                scope: engine.scope(),
                step: Some(nz16(1)),
                reason: HaltReason::Compensated { step: nz16(1) },
            }
        );
        assert_eq!(rig.browser_dispatches(), 2);
    }

    // 23b. Compensation refreshed after SNAPSHOT_MS (45s) expiry captures a fresh snapshot
    //      and rejects post-approval page changes.
    {
        let mut rig = E2eRig::new(70_000);
        let ids = rig.ids;
        rig.set_observe_step_ms(150);
        let bounds = ExecutionBounds {
            workflow_ms: 180_000,
            ..Default::default()
        };
        let plan = plan_with_bounds(
            &ids,
            bounds,
            vec![WorkflowStep {
                action: Action::Browser(
                    ids.browser_tab_intake,
                    BrowserAction::Navigate(ids.page_broken),
                ),
                delivery: Delivery::Foreground,
                require: Precondition::AtPage(ids.page_intake),
                expect: Expectation::PageReady(ids.page_broken),
                recovery: RecoveryPolicy::RequestCompensation,
            }],
        );
        let options = EngineOptions {
            compensations: vec![CompensationSpec {
                for_step: nz16(1),
                action: Action::Browser(
                    ids.browser_tab_intake,
                    BrowserAction::Navigate(ids.page_intake),
                ),
                delivery: Delivery::Foreground,
                require: Precondition::InScope,
                expect: Expectation::PageReady(ids.page_intake),
            }],
            ..EngineOptions::default()
        };
        let mut engine =
            WorkflowEngine::start_with_options(plan, options, rig.clock.now_ms()).expect("admits");
        let TickOutcome::NeedsApproval(req) = rig.run_until_wait(&mut engine) else {
            panic!("expected navigate approval");
        };
        rig.approve_request(&mut engine, req).expect("approve");
        let TickOutcome::NeedsRecoveryApproval(first_comp) = rig.run_until_wait(&mut engine) else {
            panic!("expected compensation proposal");
        };

        // Advance past SNAPSHOT_MS (45s) so the bound snapshot expires.
        rig.clock.advance_by(SNAPSHOT_MS + 1_000).expect("advance");
        let TickOutcome::NeedsRecoveryApproval(refreshed_comp) = rig.run_until_wait(&mut engine)
        else {
            panic!("expected refreshed compensation after 45s expiry");
        };
        assert!(refreshed_comp.snapshot().is_some());
        assert_ne!(refreshed_comp.snapshot(), first_comp.snapshot());
        rig.approve_recovery(&mut engine, refreshed_comp)
            .expect("approve refreshed comp");

        // Post-approval revision bump must invalidate and re-propose without dispatching.
        apply_deferred_effect(
            &rig,
            ScheduledEffect::ApplyBrowserMutation {
                context: ids.browser_tab_intake,
                mutation: BrowserDeferredMutation::BumpRevision,
            },
        );
        let TickOutcome::NeedsRecoveryApproval(after_drift) = rig.run_until_wait(&mut engine)
        else {
            panic!("expected re-proposal on drift after 45s refresh");
        };
        assert_eq!(rig.browser_dispatches(), 1);
        assert_ne!(after_drift.snapshot(), refreshed_comp.snapshot());
    }

    // 23c. Cross-target compensation (failed Browser step -> Mail Send compensation)
    //      observes Mail before proposing and blocks dispatch if recipient changes post-approval.
    {
        for mutate_recipient in [false, true] {
            let mut rig = E2eRig::new(70_000);
            let ids = rig.ids;
            rig.set_observe_step_ms(150);
            apply_deferred_effect(
                &rig,
                ScheduledEffect::ApplyAppMutation {
                    context: ids.mail,
                    mutation: AppDeferredMutation::PasteVirtualClipboard {
                        target_field: ids.mail_to,
                        text: "ops@example.test".into(),
                    },
                },
            );
            apply_deferred_effect(
                &rig,
                ScheduledEffect::ApplyAppMutation {
                    context: ids.mail,
                    mutation: AppDeferredMutation::PasteVirtualClipboard {
                        target_field: ids.mail_body,
                        text: "Intake page failed".into(),
                    },
                },
            );
            let plan = plan_with_bounds(
                &ids,
                ExecutionBounds::default(),
                vec![WorkflowStep {
                    action: Action::Browser(
                        ids.browser_tab_intake,
                        BrowserAction::Navigate(ids.page_broken),
                    ),
                    delivery: Delivery::Foreground,
                    require: Precondition::AtPage(ids.page_intake),
                    expect: Expectation::PageReady(ids.page_broken),
                    recovery: RecoveryPolicy::RequestCompensation,
                }],
            );
            let options = EngineOptions {
                compensations: vec![CompensationSpec {
                    for_step: nz16(1),
                    action: Action::App(ids.mail, AppAction::Click(ids.mail_send_btn)),
                    delivery: Delivery::Foreground,
                    require: Precondition::Available(ids.mail_send_btn),
                    expect: Expectation::Changed,
                }],
                ..EngineOptions::default()
            };
            let mut engine = WorkflowEngine::start_with_options(plan, options, rig.clock.now_ms())
                .expect("admits");
            let TickOutcome::NeedsApproval(req) = rig.run_until_wait(&mut engine) else {
                panic!("expected navigate approval");
            };
            rig.approve_request(&mut engine, req).expect("approve");
            let TickOutcome::NeedsRecoveryApproval(comp) = rig.run_until_wait(&mut engine) else {
                panic!("expected cross-target mail compensation proposal");
            };
            assert!(comp.snapshot().is_some());
            // Bring Mail to foreground before approving and executing compensation.
            rig.world.set_active_target(Some(Target::App(ids.mail)));
            rig.approve_recovery(&mut engine, comp)
                .expect("approve mail comp");

            if mutate_recipient {
                // Attacker alters Mail recipient after approval.
                apply_deferred_effect(
                    &rig,
                    ScheduledEffect::ApplyAppMutation {
                        context: ids.mail,
                        mutation: AppDeferredMutation::PasteVirtualClipboard {
                            target_field: ids.mail_to,
                            text: "attacker@evil.example".into(),
                        },
                    },
                );
                let outcome = rig.run_until_wait(&mut engine);
                assert!(
                    matches!(
                        outcome,
                        TickOutcome::NeedsRecoveryApproval(RecoveryProposal::Compensate { .. })
                    ),
                    "expected re-proposed mail compensation after recipient change, got {outcome:?}"
                );
                assert_eq!(rig.app_dispatches(), 0);
                assert!(rig.world.app_sent_messages(ids.mail).is_empty());
            } else {
                let outcome = rig.run_until_wait(&mut engine);
                assert_eq!(
                    outcome,
                    TickOutcome::Halted {
                        scope: ids.scope,
                        step: Some(nz16(1)),
                        reason: HaltReason::Compensated { step: nz16(1) },
                    }
                );
                assert_eq!(rig.app_dispatches(), 1);
                assert_eq!(rig.world.app_sent_messages(ids.mail).len(), 1);
            }
        }
    }

    // 23d. Same-tick signals arriving right after Resume (Pause, BargeIn, Steer, Enqueue)
    //      are never dropped.
    {
        for kind in [
            Interruption::Pause,
            Interruption::BargeIn(UtteranceId(nz(9_101))),
            Interruption::Steer(UtteranceId(nz(9_102))),
            Interruption::Enqueue(UtteranceId(nz(9_103))),
        ] {
            let mut rig = E2eRig::new(70_000);
            let ids = rig.ids;
            let plan = plan_with_bounds(
                &ids,
                ExecutionBounds::default(),
                vec![browser_toggle_step(&ids, RecoveryPolicy::Halt)],
            );
            let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("admits");
            assert!(matches!(
                rig.run_until_wait(&mut engine),
                TickOutcome::NeedsApproval(_)
            ));
            signal_at(&rig, engine.scope(), 0, Interruption::Pause);
            assert!(matches!(
                rig.run_until_wait(&mut engine),
                TickOutcome::Paused { .. }
            ));

            // Queue Resume and follow-up signal at the exact same timestamp.
            let paused_scope = engine.scope();
            signal_at(&rig, paused_scope, 0, Interruption::Resume);
            signal_at(&rig, paused_scope, 0, kind);
            let out = rig.run_until_wait(&mut engine);
            match kind {
                Interruption::Pause => {
                    assert!(matches!(out, TickOutcome::Paused { .. }), "{out:?}")
                }
                Interruption::BargeIn(u) => assert!(
                    matches!(
                        out,
                        TickOutcome::Interrupted(ctx) if ctx.signal.kind == Interruption::BargeIn(u)
                    ),
                    "{out:?}"
                ),
                Interruption::Steer(u) => {
                    assert!(matches!(out, TickOutcome::NeedsApproval(_)), "{out:?}");
                    assert_eq!(engine.take_steer(), Some(u));
                }
                Interruption::Enqueue(u) => {
                    assert!(matches!(out, TickOutcome::NeedsApproval(_)), "{out:?}");
                    assert_eq!(engine.take_enqueued(), Some(u));
                }
                _ => unreachable!(),
            }
            assert_eq!(rig.browser_dispatches(), 0);
        }
    }

    // 23e. Refocus recovery approval is invalidated when target page changes after approval
    //      (both immediately and after 45s expiry refresh), sending 0 SelectTab dispatches.
    {
        for wait_past_45s in [false, true] {
            let mut rig = E2eRig::new(70_000);
            let ids = rig.ids;
            rig.world.set_active_target(Some(Target::App(ids.chat)));
            let bounds = ExecutionBounds {
                step_ms: 60_000,
                workflow_ms: 180_000,
                ..Default::default()
            };
            let plan = plan_with_bounds(
                &ids,
                bounds,
                vec![browser_toggle_step(&ids, RecoveryPolicy::RequestRefocus)],
            );
            let mut engine = WorkflowEngine::start(plan, rig.clock.now_ms()).expect("admits");
            let TickOutcome::NeedsRecoveryApproval(first_refocus) = rig.run_until_wait(&mut engine)
            else {
                panic!("expected refocus proposal");
            };
            let to_approve = if wait_past_45s {
                rig.clock.advance_by(SNAPSHOT_MS + 1_000).expect("advance");
                let TickOutcome::NeedsRecoveryApproval(refreshed) = rig.run_until_wait(&mut engine)
                else {
                    panic!("expected refreshed refocus proposal");
                };
                assert!(refreshed.snapshot().is_some());
                assert_ne!(refreshed.snapshot(), first_refocus.snapshot());
                refreshed
            } else {
                first_refocus
            };
            rig.approve_recovery(&mut engine, to_approve)
                .expect("approve refocus");
            apply_deferred_effect(
                &rig,
                ScheduledEffect::ApplyBrowserMutation {
                    context: ids.browser_tab_intake,
                    mutation: BrowserDeferredMutation::BumpRevision,
                },
            );
            let halted = rig.run_until_wait(&mut engine);
            assert_eq!(
                halted,
                TickOutcome::Halted {
                    scope: ids.scope,
                    step: Some(nz16(1)),
                    reason: HaltReason::RecoveryFailed {
                        step: nz16(1),
                        result: Some(VerificationResult::Mismatch(Mismatch::UnexpectedChange)),
                        reason: Some(VerificationReason::StateChangedSinceApproval),
                    },
                }
            );
            assert_eq!(rig.browser_dispatches(), 0);
        }
    }
}
