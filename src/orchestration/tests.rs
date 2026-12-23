use super::*;

#[test]
fn desktop_verification_limits_cannot_be_relaxed() {
    let limits = ExecutionBounds::default();
    assert_eq!(limits.max_polls, 5);
    assert_eq!((limits.input_ms, limits.launch_ms), (1_800, 4_500));
    assert!(Budget::new(limits, 0).is_ok());
    for invalid in [
        ExecutionBounds {
            max_polls: 6,
            ..limits
        },
        ExecutionBounds {
            input_ms: 1_801,
            ..limits
        },
        ExecutionBounds {
            launch_ms: 4_501,
            ..limits
        },
        ExecutionBounds {
            max_steps: 0,
            ..limits
        },
        ExecutionBounds {
            max_steps: 65,
            ..limits
        },
        ExecutionBounds {
            max_transitions: 257,
            ..limits
        },
        ExecutionBounds {
            max_retries_per_step: 6,
            ..limits
        },
        ExecutionBounds {
            max_total_retries: 21,
            ..limits
        },
        ExecutionBounds {
            max_recoveries: 11,
            ..limits
        },
        ExecutionBounds {
            workflow_ms: 300_001,
            ..limits
        },
        ExecutionBounds {
            step_ms: 60_001,
            ..limits
        },
        ExecutionBounds {
            step_ms: 0,
            ..limits
        },
        ExecutionBounds {
            input_ms: 0,
            ..limits
        },
    ] {
        assert_eq!(
            Budget::new(invalid, 0).unwrap_err(),
            BoundViolation::InvalidLimits
        );
    }
}

#[test]
fn charges_are_atomic_and_exhaustion_is_terminal() {
    use BoundViolation as V;
    use Charge::*;
    let limits = ExecutionBounds {
        max_steps: 2,
        max_transitions: 4,
        max_retries_per_step: 1,
        max_total_retries: 1,
        max_recoveries: 1,
        ..ExecutionBounds::default()
    };
    for (accepted, denied, error) in [
        (vec![], Retry, V::Order),
        (vec![StartStep, StartStep], StartStep, V::Steps),
        (vec![StartStep, Retry], Retry, V::StepRetries),
        (vec![StartStep, Retry, StartStep], Retry, V::TotalRetries),
        (vec![StartStep, Recovery], Recovery, V::Recoveries),
        (
            vec![StartStep, Transition, Recovery, Retry],
            Transition,
            V::Transitions,
        ),
    ] {
        let mut budget = Budget::new(limits, 0).unwrap();
        for charge in &accepted {
            budget.charge(*charge, 0).unwrap();
        }
        let before = budget.usage();
        assert_eq!(usize::from(before.transitions), accepted.len());
        assert_eq!(budget.charge(denied, 0), Err(error));
        assert_eq!(budget.usage(), before);
        assert_eq!(budget.charge(Transition, 1), Err(error));
    }
}

#[test]
fn no_retry_mode_denies_the_first_retry() {
    let mut budget = Budget::new(
        ExecutionBounds {
            max_total_retries: 0,
            ..Default::default()
        },
        0,
    )
    .unwrap();
    budget.charge(Charge::StartStep, 0).unwrap();
    assert_eq!(
        budget.charge(Charge::Retry, 0),
        Err(BoundViolation::TotalRetries)
    );
}

#[test]
fn deadlines_are_exclusive_monotonic_and_never_wrap() {
    let limits = ExecutionBounds {
        step_ms: 30,
        workflow_ms: 40,
        ..Default::default()
    };
    let mut budget = Budget::new(limits, 1).unwrap();
    assert_eq!(budget.deadline(8), Ok(41));
    assert_eq!(budget.deadline(7), Err(BoundViolation::ClockRegression));
    assert_eq!(budget.deadline(9), Err(BoundViolation::ClockRegression));
    assert_eq!(
        Budget::new(limits, u64::MAX).unwrap_err(),
        BoundViolation::ClockOverflow
    );
    let mut budget = Budget::new(limits, 1).unwrap();
    budget.charge(Charge::StartStep, 10).unwrap();
    budget.charge(Charge::Retry, 15).unwrap();
    assert_eq!(budget.deadline(39), Ok(40));
    assert_eq!(budget.deadline(40), Err(BoundViolation::StepTimeout));
    let mut budget = Budget::new(limits, 1).unwrap();
    budget.charge(Charge::StartStep, 20).unwrap();
    assert_eq!(budget.deadline(40), Ok(41));
    assert_eq!(budget.deadline(41), Err(BoundViolation::WorkflowTimeout));
}

#[test]
fn one_verification_window_per_step_caps_time_and_reads() {
    use Charge::*;
    for (kind, end) in [(Window::Input, 1_810), (Window::Launch, 4_510)] {
        let mut budget = Budget::new(ExecutionBounds::default(), 0).unwrap();
        budget.charge(StartStep, 0).unwrap();
        budget.charge(Verify(kind), 10).unwrap();
        assert_eq!(budget.deadline(end - 1), Ok(end));
        assert_eq!(
            budget.charge(Poll, end),
            Err(BoundViolation::VerificationTimeout)
        );
    }
    for (extra, reason) in [
        (Poll, BoundViolation::Polls),
        (Verify(Window::Launch), BoundViolation::Order),
        (Retry, BoundViolation::Order),
    ] {
        let mut budget = Budget::new(ExecutionBounds::default(), 0).unwrap();
        budget.charge(StartStep, 0).unwrap();
        budget.charge(Verify(Window::Input), 0).unwrap();
        for _ in 0..5 {
            budget.charge(Poll, 1).unwrap();
        }
        assert_eq!(budget.charge(extra, 2), Err(reason));
        assert_eq!(budget.usage().polls, 5);
    }
}

fn roundtrip<T>(data: &T)
where
    T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let bytes = serde_json::to_vec(data).unwrap();
    let decoded = serde_json::from_slice::<T>(&bytes).unwrap();
    assert_eq!(data, &decoded);
    assert_eq!(bytes, serde_json::to_vec(&decoded).unwrap());
}

fn id(n: u64) -> std::num::NonZeroU64 {
    std::num::NonZeroU64::new(n).unwrap()
}

fn scope() -> Scope {
    Scope {
        owner: OwnerId(id(1)),
        workflow: WorkflowId(id(2)),
        generation: 3,
    }
}
fn browser() -> BrowserContext {
    BrowserContext {
        session: SessionId(id(4)),
        tab: TabId(id(5)),
        origin: OriginId(id(6)),
    }
}
fn app() -> AppContext {
    AppContext {
        app: AppId(id(7)),
        process: ProcessId(id(8)),
        window: WindowId(id(9)),
    }
}
fn intent() -> WorkflowIntent {
    WorkflowIntent {
        scope: scope(),
        utterance: UtteranceId(id(10)),
    }
}
fn steps() -> [WorkflowStep; 2] {
    let slot = SlotId(id(11));
    let source = ControlId(id(12));
    let field = ControlId(id(13));
    [
        WorkflowStep {
            action: Action::Browser(browser(), BrowserAction::Copy { source, into: slot }),
            delivery: Delivery::Background,
            require: Precondition::Available(source),
            expect: Expectation::SlotReady(slot),
            recovery: RecoveryPolicy::Reobserve,
        },
        WorkflowStep {
            action: Action::App(app(), AppAction::Insert { field, value: slot }),
            delivery: Delivery::Foreground,
            require: Precondition::Focused(field),
            expect: Expectation::ValueMatches { field, value: slot },
            recovery: RecoveryPolicy::Halt,
        },
    ]
}

#[test]
fn voice_plan_binds_the_two_surfaces_without_serializing_content() {
    let plan = WorkflowPlan {
        intent: intent(),
        bounds: ExecutionBounds::default(),
        steps: steps().to_vec(),
    };
    assert!(plan.start(5).is_ok());
    assert_eq!(plan.steps[0].action.target(), Target::Browser(browser()));
    assert_eq!(plan.steps[1].action.target(), Target::App(app()));
    roundtrip(&plan);
    let mut json = serde_json::to_value(&plan).unwrap();
    json["steps"][0]["approved"] = true.into();
    assert!(serde_json::from_value::<WorkflowPlan>(json).is_err());
    assert!(serde_json::from_str::<OwnerId>("0").is_err());
}

#[test]
fn plan_admission_rejects_empty_excess_and_impossible_steps() {
    let mut plan = WorkflowPlan {
        intent: intent(),
        bounds: ExecutionBounds::default(),
        steps: vec![],
    };
    assert!(matches!(plan.start(0), Err(PlanError::StepCount)));
    plan.steps = steps().to_vec();
    plan.bounds.max_steps = 1;
    assert!(matches!(plan.start(0), Err(PlanError::StepCount)));
    plan.bounds.max_steps = 2;
    plan.steps[1].expect = Expectation::PageReady(PageId(id(1)));
    assert!(matches!(plan.start(0), Err(PlanError::IncompatibleStep(2))));
    plan.steps = vec![steps()[0]; usize::from(MAX_STEPS) + 1];
    let bytes = serde_json::to_vec(&plan).unwrap();
    assert!(serde_json::from_slice::<WorkflowPlan>(&bytes).is_err());
}

fn operation() -> OperationId {
    OperationId {
        scope: scope(),
        step: 1.try_into().unwrap(),
        sequence: 2.try_into().unwrap(),
    }
}
fn observation() -> Observation {
    let target = Target::Browser(browser());
    Observation {
        operation: operation(),
        snapshot: Snapshot {
            id: SnapshotId(id(1)),
            captured_ms: 10,
            surface: Surface::Browser {
                context: browser(),
                page: PageId(id(2)),
                load: LoadState::Ready,
            },
            active: Some(target),
            revision: 4,
            slot_ready: None,
            controls: vec![ControlState {
                control: ControlId(id(3)),
                label: LabelId(id(4)),
                role: Role::Button,
                enabled: true,
                focused: false,
                checked: None,
                value_matches: None,
            }],
        },
    }
}

#[test]
fn scoped_observations_are_bounded_ordered_and_expire() {
    let mut seen = observation();
    assert_eq!(seen.snapshot.surface.target(), Target::Browser(browser()));
    assert!(!seen.snapshot.fresh_at(9));
    assert!(seen.snapshot.fresh_at(45_009));
    assert!(!seen.snapshot.fresh_at(45_010));
    let mut second = seen.snapshot.controls[0];
    second.control = ControlId(id(5));
    seen.snapshot.controls.push(second);
    roundtrip(&seen);
    seen.snapshot.controls.resize(MAX_CONTROLS + 1, second);
    assert!(serde_json::from_value::<Observation>(serde_json::to_value(&seen).unwrap()).is_err());
    seen.snapshot.controls.clear();
    seen.snapshot.surface = Surface::App(app());
    assert_eq!(seen.snapshot.surface.target(), Target::App(app()));
    roundtrip(&seen);
}

#[test]
fn audit_distinguishes_dispatch_from_observed_result_and_final_outcome() {
    let trace = [
        AuditKind::Status(StepStatus::Proposed),
        AuditKind::Status(StepStatus::Running),
        AuditKind::Dispatched(DispatchStatus::Accepted),
        AuditKind::Verification {
            before: SnapshotId(id(1)),
            after: SnapshotId(id(2)),
            result: VerificationResult::Mismatch(Mismatch::ContextDrift),
        },
        AuditKind::Status(StepStatus::OutcomeUnknown),
    ]
    .map(|kind| AuditEvent {
        operation: operation(),
        at_ms: 10,
        kind,
    });
    roundtrip(&trace);
    let bytes = serde_json::to_string(&trace).unwrap();
    assert!(bytes.contains("outcome_unknown"));
    assert!(!bytes.contains("verified"));
}

#[test]
fn automatic_retries_are_for_transient_observation_failures_only() {
    let read = Action::Observe(Target::App(app()));
    let retry = RecoveryPolicy::RetryRead;
    assert!(retry.allows_retry(read, AdapterError::Transient));
    for step in steps() {
        assert!(!retry.allows_retry(step.action, AdapterError::Transient));
    }
    for fault in [
        AdapterError::Timeout,
        AdapterError::Protected,
        AdapterError::PermissionDenied,
        AdapterError::OutOfScope,
    ] {
        assert!(!retry.allows_retry(read, fault));
    }
    assert!(!RecoveryPolicy::Halt.allows_retry(read, AdapterError::Transient));
}

fn signal(kind: Interruption) -> InterruptionSignal {
    InterruptionSignal {
        scope: scope(),
        at_ms: 10,
        sequence: 4,
        kind,
    }
}

#[test]
fn stop_preempts_ready_events_and_stale_signals_cannot_resume() {
    let mut events = [
        signal(Interruption::Resume),
        signal(Interruption::Pause),
        signal(Interruption::Cancel),
        signal(Interruption::Stop),
    ];
    events[0].at_ms = 1;
    events.sort_by_key(InterruptionSignal::priority_key);
    assert_eq!(events[0].kind, Interruption::Stop);
    assert_eq!(events[1].kind, Interruption::Cancel);
    let next = events[0].next_scope(scope()).unwrap();
    assert_eq!(next.generation, 4);
    assert_eq!(signal(Interruption::Resume).next_scope(next), None);
    let mut last = signal(Interruption::Stop);
    last.scope.generation = u64::MAX;
    assert_eq!(last.next_scope(last.scope), None);
    roundtrip(&events);
}

#[test]
fn only_stop_and_cancel_carry_over_to_a_later_generation_of_the_same_run() {
    let utterance = intent().utterance;
    let mut later = scope();
    later.generation += 2;
    for kind in [Interruption::Stop, Interruption::Cancel] {
        let accepted = signal(kind).for_run(later).unwrap();
        assert_eq!((accepted.scope, accepted.kind), (later, kind));
        assert_eq!(signal(kind).for_run(scope()), Some(signal(kind)));
        for other in [
            Scope {
                owner: OwnerId(id(98)),
                ..later
            },
            Scope {
                workflow: WorkflowId(id(98)),
                ..later
            },
        ] {
            assert_eq!(signal(kind).for_run(other), None);
        }
    }
    for kind in [
        Interruption::Pause,
        Interruption::Resume,
        Interruption::BargeIn(utterance),
        Interruption::Retarget {
            utterance,
            target: Target::App(app()),
        },
        Interruption::Steer(utterance),
        Interruption::Enqueue(utterance),
    ] {
        assert_eq!(signal(kind).for_run(scope()), Some(signal(kind)));
        assert_eq!(signal(kind).for_run(later), None);
    }
}

#[test]
fn redirect_invalidates_callbacks_but_queueing_does_not() {
    let utterance = intent().utterance;
    for kind in [
        Interruption::BargeIn(utterance),
        Interruption::Retarget {
            utterance,
            target: Target::App(app()),
        },
        Interruption::Pause,
    ] {
        let event = signal(kind);
        assert_ne!(event.next_scope(scope()).unwrap(), scope());
        roundtrip(&event);
    }
    for kind in [
        Interruption::Steer(utterance),
        Interruption::Enqueue(utterance),
    ] {
        assert_eq!(signal(kind).next_scope(scope()), Some(scope()));
    }
}

#[test]
fn ports_are_object_safe_and_requests_bind_operation_target_and_deadline() {
    struct Probe;
    impl Clock for Probe {
        fn now_ms(&self) -> u64 {
            10
        }
    }
    impl EventSource for Probe {
        fn poll_signal(&mut self, now_ms: u64) -> Option<InterruptionSignal> {
            (now_ms >= 10).then(|| signal(Interruption::Cancel))
        }
    }
    impl BrowserAdapter for Probe {
        fn observe(
            &mut self,
            request: &ObserveRequest<BrowserContext>,
        ) -> Result<Observation, AdapterError> {
            assert_eq!(request.target, browser());
            Ok(observation())
        }
        fn dispatch(
            &mut self,
            request: &DispatchRequest<BrowserContext, BrowserAction>,
        ) -> DispatchReceipt {
            DispatchReceipt {
                operation: request.operation,
                status: DispatchStatus::OutcomeUnknown(AdapterError::Timeout),
            }
        }
    }
    impl DesktopAppAdapter for Probe {
        fn observe(&mut self, _: &ObserveRequest<AppContext>) -> Result<Observation, AdapterError> {
            Err(AdapterError::Protected)
        }
        fn dispatch(
            &mut self,
            request: &DispatchRequest<AppContext, AppAction>,
        ) -> DispatchReceipt {
            DispatchReceipt {
                operation: request.operation,
                status: DispatchStatus::Rejected(AdapterError::ForegroundRequired),
            }
        }
    }
    let clock: &dyn Clock = &Probe;
    let source: &mut dyn EventSource = &mut Probe;
    assert_eq!(
        source.poll_signal(clock.now_ms()).unwrap().kind,
        Interruption::Cancel
    );
    let web: &mut dyn BrowserAdapter = &mut Probe;
    let desktop: &mut dyn DesktopAppAdapter = &mut Probe;
    let read = ObserveRequest {
        operation: operation(),
        target: browser(),
        deadline_ms: 40,
    };
    let seen = web.observe(&read).unwrap();
    roundtrip(&read);
    let request = DispatchRequest {
        operation: operation(),
        target: browser(),
        action: BrowserAction::Click(ControlId(id(3))),
        delivery: Delivery::Foreground,
        expected_snapshot: seen.snapshot.id,
        review: ReviewId(id(9)),
        proposed_ms: 10,
        deadline_ms: 40_000,
    };
    assert!(!request.within_window(9));
    assert!(request.within_window(30_009));
    assert!(!request.within_window(30_010));
    roundtrip(&request);
    let receipt = web.dispatch(&request);
    assert_eq!(receipt.operation, read.operation);
    assert_eq!(
        receipt.status,
        DispatchStatus::OutcomeUnknown(AdapterError::Timeout)
    );
    roundtrip(&receipt);
    let read = ObserveRequest {
        operation: operation(),
        target: app(),
        deadline_ms: 40,
    };
    assert_eq!(desktop.observe(&read), Err(AdapterError::Protected));
    let request = DispatchRequest {
        operation: operation(),
        target: app(),
        action: AppAction::Click(ControlId(id(4))),
        delivery: Delivery::Background,
        expected_snapshot: SnapshotId(id(5)),
        review: ReviewId(id(6)),
        proposed_ms: 10,
        deadline_ms: 40,
    };
    assert!(!request.within_window(40));
    assert_eq!(
        desktop.dispatch(&request).status,
        DispatchStatus::Rejected(AdapterError::ForegroundRequired)
    );
}

#[test]
fn admission_rejects_disjoint_field_pins_and_background_takeover() {
    let mut plan = WorkflowPlan {
        intent: intent(),
        bounds: ExecutionBounds::default(),
        steps: steps().to_vec(),
    };
    // A different focused field cannot guard the insertion target.
    plan.steps[1].require = Precondition::Focused(ControlId(id(99)));
    assert!(matches!(plan.start(0), Err(PlanError::IncompatibleStep(2))));
    plan.steps[1] = WorkflowStep {
        action: Action::App(app(), AppAction::FocusWindow),
        delivery: Delivery::Background,
        require: Precondition::InScope,
        expect: Expectation::Foreground,
        recovery: RecoveryPolicy::Halt,
    };
    assert!(matches!(plan.start(0), Err(PlanError::IncompatibleStep(2))));
    plan.steps[1].delivery = Delivery::Foreground;
    assert!(plan.start(0).is_ok());
}

#[test]
fn page_and_slot_expectations_must_match_the_action() {
    let mut plan = WorkflowPlan {
        intent: intent(),
        bounds: ExecutionBounds::default(),
        steps: steps().to_vec(),
    };
    let page = PageId(id(12));
    plan.steps[0].action = Action::Browser(browser(), BrowserAction::Navigate(page));
    plan.steps[0].require = Precondition::InScope;
    plan.steps[0].expect = Expectation::PageReady(PageId(id(13)));
    assert!(matches!(plan.start(0), Err(PlanError::IncompatibleStep(1))));
    plan.steps[0].expect = Expectation::PageReady(page);
    assert!(plan.start(0).is_ok());
    let field = ControlId(id(14));
    let value = SlotId(id(15));
    plan.steps[0].action = Action::Browser(browser(), BrowserAction::Fill { field, value });
    plan.steps[0].require = Precondition::Available(field);
    plan.steps[0].expect = Expectation::ValueMatches {
        field,
        value: SlotId(id(16)),
    };
    assert!(matches!(plan.start(0), Err(PlanError::IncompatibleStep(1))));
    plan.steps[0].expect = Expectation::ValueMatches { field, value };
    assert!(plan.start(0).is_ok());
    roundtrip(&plan);
}

#[test]
fn finishing_before_a_pause_releases_only_step_local_deadlines() {
    use Charge::*;
    let mut budget = Budget::new(
        ExecutionBounds {
            workflow_ms: 10_000,
            step_ms: 3_000,
            ..Default::default()
        },
        0,
    )
    .unwrap();
    for (at, charge) in [StartStep, Retry, Verify(Window::Input), Poll, FinishStep]
        .into_iter()
        .enumerate()
    {
        budget.charge(charge, at as u64).unwrap();
    }
    assert_eq!(budget.deadline(5_000), Ok(10_000));
    budget.charge(StartStep, 9_000).unwrap();
    assert_eq!(
        budget.usage(),
        Usage {
            steps: 2,
            transitions: 6,
            total_retries: 1,
            ..Default::default()
        }
    );
    assert_eq!(
        budget.deadline(10_000),
        Err(BoundViolation::WorkflowTimeout)
    );
}

#[test]
fn no_post_step_work_without_a_new_step() {
    use Charge::*;
    for charge in [Retry, Recovery, Poll, Verify(Window::Input), FinishStep] {
        let mut budget = Budget::new(ExecutionBounds::default(), 0).unwrap();
        budget.charge(StartStep, 0).unwrap();
        budget.charge(FinishStep, 1).unwrap();
        assert_eq!(budget.charge(charge, 2), Err(BoundViolation::Order));
    }
}
