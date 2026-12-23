//! Adversarial privacy diagnostics and macOS/Windows cross-platform parity suite
//! for the BurnOS 2.0 model-provider continuity layer (`t_d34bffe9`).

use burnos::continuity::context::StubContextWindow;
use burnos::continuity::mnemosyne::{StubMnemosyneAdapter, StubSyntheticTransport};
use burnos::continuity::orchestrator::ContinuityOrchestrator;
use burnos::continuity::provider::{
    ContinuityProviderRouter, MAX_HOSTED_PROMPT_BYTES, MacOsTransportError, MockBehavior,
    PlatformTransportError, ScriptedMockProvider, VirtualClockSleeper, WindowsTransportError,
};
use burnos::continuity::types::{BURNOS_OWNER_ID, BURNOS_TENANT_ID};
use burnos::continuity::{
    BaselinePrivacyGuard, CircuitState, ContextBudget, ContextError, ContextMode, ContextSnapshot,
    ContextTurn, ContextView, ConversationId, CorrectionReceipt, DegradedState, ExportTarget,
    FallbackPolicy, LocalContextWindow, MemoryCid, MemoryOrigin, MemoryRecord, ModelRole,
    PlatformProfile, PrivacyDecision, PrivacyGuard, PrivacyLevel, PrivacyTag,
    ProviderContinuityRouter, ProviderErrorKind, ProviderId, ProviderRoute, RetractionReason,
    RetryPolicy, SessionGrantId, TokenEstimator, TurnId, TurnStatus, VirtualClock,
    WhitespaceTokenEstimator,
};
use std::sync::Arc;

struct ParityContext {
    conversation: ConversationId,
    budget: ContextBudget,
    turns: Vec<ContextTurn>,
    recaps: Vec<String>,
}

impl ParityContext {
    fn new(conversation: ConversationId) -> Self {
        Self {
            conversation,
            budget: ContextBudget::for_mode(ContextMode::Standard),
            turns: Vec::new(),
            recaps: Vec::new(),
        }
    }
}

impl LocalContextWindow for ParityContext {
    fn conversation_id(&self) -> ConversationId {
        self.conversation
    }

    fn budget(&self) -> ContextBudget {
        self.budget
    }

    fn set_mode(&mut self, mode: ContextMode) {
        self.budget = ContextBudget::for_mode(mode);
    }

    fn append_turn(
        &mut self,
        turn: ContextTurn,
        _guard: &dyn PrivacyGuard,
    ) -> Result<TurnId, ContextError> {
        let id = turn.id;
        self.turns.push(turn);
        Ok(id)
    }

    fn amend_turn(
        &mut self,
        _target: TurnId,
        _new_user_text: String,
        _new_assistant_text: Option<String>,
        _now_secs: u64,
        _guard: &dyn PrivacyGuard,
    ) -> Result<TurnId, ContextError> {
        Err(ContextError::Unimplemented("parity fixture"))
    }

    fn tombstone_turn(
        &mut self,
        _target: TurnId,
        _reason: RetractionReason,
        _now_secs: u64,
    ) -> Result<(), ContextError> {
        Err(ContextError::Unimplemented("parity fixture"))
    }

    fn apply_memory_correction(
        &mut self,
        _receipt: &CorrectionReceipt,
        _now_secs: u64,
    ) -> Result<usize, ContextError> {
        Err(ContextError::Unimplemented("parity fixture"))
    }

    fn compact(
        &mut self,
        _focus_topic: Option<&str>,
        _estimator: &dyn TokenEstimator,
    ) -> Result<usize, ContextError> {
        Ok(0)
    }

    fn export_view(
        &self,
        target: ExportTarget,
        guard: &dyn PrivacyGuard,
        estimator: &dyn TokenEstimator,
    ) -> Result<ContextView, ContextError> {
        let mut kept = Vec::new();
        let mut filtered_count = 0usize;
        for turn in &self.turns {
            if !turn.status.is_active() || turn.privacy.level == PrivacyLevel::SensitiveBlocked {
                filtered_count += 1;
                continue;
            }
            if guard.inspect(&turn.user_text, target) != PrivacyDecision::Allow
                || guard.inspect(&turn.assistant_text, target) != PrivacyDecision::Allow
            {
                filtered_count += 1;
                continue;
            }
            if let ExportTarget::HostedProvider { grant } = target {
                if turn.privacy.level != PrivacyLevel::Ordinary {
                    filtered_count += 1;
                    continue;
                }
                let grant_ok = match (turn.hosted_grant, turn.privacy.allowed_hosted_grant) {
                    (Some(a), Some(b)) => a == grant && b == grant,
                    (Some(a), None) => a == grant,
                    (None, Some(b)) => b == grant,
                    (None, None) => false,
                };
                if !grant_ok {
                    filtered_count += 1;
                    continue;
                }
            }
            kept.push(turn.clone());
        }
        let recap_excerpts = match target {
            ExportTarget::HostedProvider { .. } => Vec::new(),
            _ => self.recaps.clone(),
        };
        let estimated_tokens = kept
            .iter()
            .map(|t| {
                estimator.estimate_tokens(&t.user_text)
                    + estimator.estimate_tokens(&t.assistant_text)
            })
            .sum::<usize>()
            + recap_excerpts
                .iter()
                .map(|r| estimator.estimate_tokens(r))
                .sum::<usize>();
        Ok(ContextView {
            conversation: self.conversation,
            turns: kept,
            recap_excerpts,
            estimated_tokens,
            compacted_count: 0,
            filtered_count,
        })
    }

    fn snapshot(&self, _platform: PlatformProfile) -> Result<ContextSnapshot, ContextError> {
        Err(ContextError::Unimplemented("parity fixture"))
    }

    fn restore(&mut self, _snapshot: &ContextSnapshot) -> Result<(), ContextError> {
        Err(ContextError::Unimplemented("parity fixture"))
    }

    fn active_turn_count(&self) -> usize {
        self.turns.iter().filter(|t| t.status.is_active()).count()
    }

    fn all_turns(&self) -> &[ContextTurn] {
        &self.turns
    }
}

fn synthetic_memory(hex_char: char, text: &str) -> MemoryRecord {
    MemoryRecord {
        cid: MemoryCid::parse(hex_char.to_string().repeat(64)).unwrap(),
        text: text.into(),
        created_at: "2026-12-21T19:00:00Z".into(),
        origin: MemoryOrigin::UserStatement,
        trust_tier: 0,
        sensitivity: 0,
        tenant_id: BURNOS_TENANT_ID.into(),
        user_id: BURNOS_OWNER_ID.into(),
        branch: "main".into(),
        provenance: Vec::new(),
    }
}

fn synthetic_turn(
    conversation: ConversationId,
    seq: u64,
    user: &str,
    assistant: &str,
    privacy: PrivacyTag,
    hosted_grant: Option<SessionGrantId>,
) -> ContextTurn {
    ContextTurn {
        id: TurnId(seq),
        conversation,
        sequence: seq,
        user_text: user.into(),
        assistant_text: assistant.into(),
        created_at_secs: 1_700_000_000 + seq,
        this_launch: true,
        allow_memory_lookup: true,
        source_cids: Vec::new(),
        status: TurnStatus::Active,
        privacy,
        hosted_grant,
        pending_observation: None,
    }
}

#[test]
fn privacy_blocked_prompts_responses_errors_and_tampered_handoffs_never_leak_or_fallback() {
    let conv = ConversationId::new(99).unwrap();
    let guard = BaselinePrivacyGuard;
    let estimator = WhitespaceTokenEstimator;
    let clock = VirtualClock::from_millis(500_000);
    let grant = SessionGrantId(70);
    let ctx = ParityContext::new(conv);

    let local_route = ProviderRoute {
        provider: ProviderId::LocalBundled,
        model_id: "qwen3-0.6b".into(),
        role: ModelRole::Chat,
        grant: None,
        platform: PlatformProfile::MacOs,
    };
    let openai_route = ProviderRoute {
        provider: ProviderId::HostedOpenAi,
        model_id: "gpt-4o-mini".into(),
        role: ModelRole::Chat,
        grant: Some(grant),
        platform: PlatformProfile::MacOs,
    };

    let (openai, openai_handle) = ScriptedMockProvider::with_handle(ProviderId::HostedOpenAi);
    let (local, local_handle) = ScriptedMockProvider::with_handle(ProviderId::LocalBundled);

    let mut router = ContinuityProviderRouter::new(
        RetryPolicy::default(),
        FallbackPolicy::ExplicitLocalFallback { local_route },
    );
    router.register_provider(Box::new(openai));
    router.register_provider(Box::new(local));

    let (_dec, handoff) = router
        .switch_route(ModelRole::Chat, openai_route, &ctx, &[], &guard, &estimator)
        .unwrap();

    // 1) Sensitive prompts fail closed with PrivacyBlocked: ZERO calls to primary or fallback,
    // circuit remains Closed, and secret token never appears in diagnostics.
    let secret_prompts = [
        ("Use sk-proj-syntheticsecret987654", "syntheticsecret987654"),
        ("AWS key AKIAIOSFODNN7EXAMPLE", "AKIAIOSFODNN7EXAMPLE"),
        (
            "Connect postgres://alice:fictionalpass@localhost/db",
            "fictionalpass",
        ),
        (
            "Token eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.signature12345",
            "signature12345",
        ),
        ("my password is velvet-lantern", "velvet-lantern"),
        ("API_\x1b[31mKEY\x1b[0m=hidden-token-77", "hidden-token-77"),
        ("-----BEGIN RSA PRIVATE KEY-----", "PRIVATE KEY"),
    ];

    for (prompt, needle) in secret_prompts {
        let err = router
            .dispatch(&handoff, prompt, 256, &clock, &guard)
            .unwrap_err();
        assert_eq!(err.kind, ProviderErrorKind::PrivacyBlocked);
        assert!(!err.safe_summary.contains(needle));
        assert_eq!(openai_handle.call_count(), 0);
        assert_eq!(local_handle.call_count(), 0);
        assert_eq!(
            router.circuit_state(&ProviderId::HostedOpenAi, &clock),
            CircuitState::Closed
        );
        match router.degraded_state() {
            DegradedState::Unavailable {
                reason,
                voice_notice,
            } => {
                assert_eq!(*reason, ProviderErrorKind::PrivacyBlocked);
                assert!(!voice_notice.contains(needle));
            }
            other => panic!("expected Unavailable(PrivacyBlocked), got {other:?}"),
        }
    }

    // 2) Tampered hosted handoffs smuggling a MemoryRecord, LocalOnly turn, or other-grant turn
    // fail closed BEFORE reaching the provider.
    let mut tampered_memory = handoff.clone();
    tampered_memory
        .memory_bindings
        .push(synthetic_memory('e', "Private Mnemosyne fact."));
    let err = router
        .dispatch(&tampered_memory, "Hello.", 128, &clock, &guard)
        .unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::PrivacyBlocked);
    assert_eq!(openai_handle.call_count(), 0);
    assert_eq!(local_handle.call_count(), 0);

    let mut tampered_turn = handoff.clone();
    tampered_turn.context_view.turns.push(synthetic_turn(
        conv,
        5,
        "LocalOnly private draft.",
        "Kept private.",
        PrivacyTag::local_only(),
        None,
    ));
    let err = router
        .dispatch(&tampered_turn, "Hello.", 128, &clock, &guard)
        .unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::PrivacyBlocked);
    assert_eq!(openai_handle.call_count(), 0);

    // 3) Provider response echoing a credential is blocked and suppressed (no retry, no fallback).
    openai_handle.enqueue(MockBehavior::reply(
        "Your header was Authorization: Bearer sk-live-leakedreply12345",
    ));
    let err = router
        .dispatch(&handoff, "Say hello safely.", 128, &clock, &guard)
        .unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::PrivacyBlocked);
    assert!(!err.safe_summary.contains("leakedreply12345"));
    assert_eq!(openai_handle.call_count(), 1);
    assert_eq!(local_handle.call_count(), 0);
    assert_eq!(
        router.circuit_state(&ProviderId::HostedOpenAi, &clock),
        CircuitState::Closed
    );

    // 4) Provider error string containing leaked credentials is scrubbed before surfacing.
    router.set_fallback_policy(FallbackPolicy::FailClosed);
    openai_handle.enqueue(MockBehavior::fail(
        ProviderErrorKind::HardOutage,
        "connect failed https://bob:supersecretpw@proxy.example/v1 sk-test-abcdef999999",
    ));
    let err = router
        .dispatch(&handoff, "Check weather.", 128, &clock, &guard)
        .unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::HardOutage);
    assert!(!err.safe_summary.contains("supersecretpw"));
    assert!(!err.safe_summary.contains("abcdef999999"));
    match router.degraded_state() {
        DegradedState::Unavailable { voice_notice, .. } => {
            assert!(!voice_notice.contains("supersecretpw"));
            assert!(!voice_notice.contains("abcdef999999"));
        }
        other => panic!("expected Unavailable, got {other:?}"),
    }
}

#[test]
fn oversized_hosted_prompt_and_malformed_stream_fall_back_to_explicit_local_safely() {
    let conv = ConversationId::new(100).unwrap();
    let guard = BaselinePrivacyGuard;
    let estimator = WhitespaceTokenEstimator;
    let clock = VirtualClock::from_millis(600_000);
    let grant = SessionGrantId(71);
    let ctx = ParityContext::new(conv);

    let local_route = ProviderRoute {
        provider: ProviderId::LocalBundled,
        model_id: "qwen3-0.6b".into(),
        role: ModelRole::Chat,
        grant: None,
        platform: PlatformProfile::Windows,
    };
    let openai_route = ProviderRoute {
        provider: ProviderId::HostedOpenAi,
        model_id: "gpt-4o-mini".into(),
        role: ModelRole::Chat,
        grant: Some(grant),
        platform: PlatformProfile::Windows,
    };

    let (openai, openai_handle) = ScriptedMockProvider::with_handle(ProviderId::HostedOpenAi);
    let (local, local_handle) = ScriptedMockProvider::with_handle(ProviderId::LocalBundled);
    local_handle.set_default(MockBehavior::reply("Handled locally."));

    let mut router = ContinuityProviderRouter::new(
        RetryPolicy::default(),
        FallbackPolicy::ExplicitLocalFallback { local_route },
    );
    router.register_provider(Box::new(openai));
    router.register_provider(Box::new(local));

    let (_dec, handoff) = router
        .switch_route(ModelRole::Chat, openai_route, &ctx, &[], &guard, &estimator)
        .unwrap();

    // 1) Hosted prompt exceeding MAX_HOSTED_PROMPT_BYTES triggers CapabilityMismatch on hosted
    // and falls back cleanly to explicit local model without calling OpenAI.
    let huge_prompt = "synthetic ".repeat((MAX_HOSTED_PROMPT_BYTES / 10) + 20);
    let resp = router
        .dispatch(&handoff, &huge_prompt, 256, &clock, &guard)
        .unwrap();
    assert_eq!(resp.provider, ProviderId::LocalBundled);
    assert_eq!(openai_handle.call_count(), 0);
    assert_eq!(local_handle.call_count(), 1);
    assert!(matches!(
        resp.degraded,
        DegradedState::FallenBack {
            from: ProviderId::HostedOpenAi,
            to: ProviderId::LocalBundled,
            reason: ProviderErrorKind::CapabilityMismatch,
            ..
        }
    ));

    // 2) Corrupted/empty/NUL-byte stream from OpenAI classifies as MalformedStream and falls back.
    openai_handle.enqueue(MockBehavior::reply("broken\0payload"));
    let resp2 = router
        .dispatch(&handoff, "Normal short prompt.", 256, &clock, &guard)
        .unwrap();
    assert_eq!(resp2.provider, ProviderId::LocalBundled);
    assert!(matches!(
        resp2.degraded,
        DegradedState::FallenBack {
            reason: ProviderErrorKind::MalformedStream,
            ..
        }
    ));
}

#[derive(Debug, PartialEq, Eq)]
struct ParitySummary {
    local_turn_count: usize,
    local_memory_count: usize,
    hosted_turn_count: usize,
    hosted_memory_count: usize,
    retry_backoff_ms: u64,
    recovered_after_retry: bool,
    primary_calls_after_open_circuit: usize,
    fallback_calls_during_outage: usize,
    recovered_to_primary: bool,
    restored_local_turn_count: usize,
    restored_local_memory_count: usize,
}

fn run_full_platform_parity_scenario(platform: PlatformProfile) -> ParitySummary {
    let eol = platform.line_ending();
    let conv = ConversationId::new(55).unwrap();
    let guard = BaselinePrivacyGuard;
    let estimator = WhitespaceTokenEstimator;
    let clock = Arc::new(VirtualClock::from_millis(1_000_000));
    let grant = SessionGrantId(88);

    let mut ctx = ParityContext::new(conv);
    ctx.turns.push(synthetic_turn(
        conv,
        1,
        &format!("Line one{eol}Line two local context."),
        &format!("Understood.{eol}Ready."),
        PrivacyTag::local_only(),
        None,
    ));
    let hosted_tag = PrivacyTag {
        allowed_hosted_grant: Some(grant),
        ..Default::default()
    };
    ctx.turns.push(synthetic_turn(
        conv,
        2,
        &format!("Hosted question{eol}with platform line ending."),
        "Hosted answer.",
        hosted_tag,
        Some(grant),
    ));
    ctx.recaps.push(format!("Recap line 1{eol}Recap line 2"));
    let memories = vec![synthetic_memory('f', "User works on audio tooling.")];

    let policy = RetryPolicy {
        max_attempts: 2,
        initial_backoff_ms: 250,
        max_backoff_ms: 1_000,
        backoff_multiplier: 2,
        circuit_failure_threshold: 2,
        circuit_cooldown_ms: 10_000,
    };

    let (timeout_fault, outage_fault, tls_fault) = match platform {
        PlatformProfile::MacOs => (
            PlatformTransportError::MacOs(MacOsTransportError::TimedOut),
            PlatformTransportError::MacOs(MacOsTransportError::CannotConnectToHost),
            PlatformTransportError::MacOs(MacOsTransportError::SecureConnectionFailed),
        ),
        PlatformProfile::Windows => (
            PlatformTransportError::Windows(WindowsTransportError::Timeout),
            PlatformTransportError::Windows(WindowsTransportError::CannotConnect),
            PlatformTransportError::Windows(WindowsTransportError::SecureFailure),
        ),
    };

    let (openai, openai_handle) = ScriptedMockProvider::with_handle(ProviderId::HostedOpenAi);
    let (local, local_handle) = ScriptedMockProvider::with_handle(ProviderId::LocalBundled);
    let openai = openai.with_virtual_clock(clock.clone());

    // Script:
    // 1) Transient OS timeout -> retries -> succeeds
    // 2) Prolonged OS outage (connect + TLS failure) -> trips Open circuit -> falls back to local
    // 3) After cooldown, HalfOpen probe succeeds -> recovers to primary
    openai_handle.enqueue_all([
        MockBehavior::TransportFault {
            fault: timeout_fault,
            latency_ms: 100,
        },
        MockBehavior::reply_with_latency("Hosted recovered after OS timeout.", 20),
        MockBehavior::TransportFault {
            fault: outage_fault,
            latency_ms: 50,
        },
        MockBehavior::TransportFault {
            fault: tls_fault,
            latency_ms: 50,
        },
        MockBehavior::reply("Hosted healthy again after cooldown."),
    ]);
    local_handle.set_default(MockBehavior::reply("Local offline response."));

    let local_route = ProviderRoute {
        provider: ProviderId::LocalBundled,
        model_id: "qwen3-0.6b".into(),
        role: ModelRole::Chat,
        grant: None,
        platform,
    };
    let openai_route = ProviderRoute {
        provider: ProviderId::HostedOpenAi,
        model_id: "gpt-4o-mini".into(),
        role: ModelRole::Chat,
        grant: Some(grant),
        platform,
    };

    let mut router = ContinuityProviderRouter::new(
        policy,
        FallbackPolicy::ExplicitLocalFallback {
            local_route: local_route.clone(),
        },
    )
    .with_sleeper(Box::new(VirtualClockSleeper::new(clock.clone())));
    router.register_provider(Box::new(openai));
    router.register_provider(Box::new(local));

    // Step 1: Start local.
    let (dec_local, _handoff_local) = router
        .switch_route(
            ModelRole::Chat,
            local_route.clone(),
            &ctx,
            &memories,
            &guard,
            &estimator,
        )
        .unwrap();

    // Step 2: Switch mid-conversation to hosted.
    let (dec_hosted, handoff_hosted) = router
        .switch_route(
            ModelRole::Chat,
            openai_route,
            &ctx,
            &memories,
            &guard,
            &estimator,
        )
        .unwrap();

    // Step 3: Transient OS timeout -> bounded retry -> recovers.
    let r1 = router
        .dispatch(
            &handoff_hosted,
            "Transient spike check.",
            128,
            &*clock,
            &guard,
        )
        .unwrap();
    assert_eq!(r1.provider, ProviderId::HostedOpenAi);
    let retry_backoff_ms = router.last_dispatch_trace().total_backoff_ms;
    let recovered_after_retry = router.last_dispatch_trace().recovered_after_retry;

    // Step 4: Two HardOutage OS faults trip circuit Open and trigger fallback.
    let r2 = router
        .dispatch(&handoff_hosted, "Outage turn one.", 128, &*clock, &guard)
        .unwrap();
    assert_eq!(r2.provider, ProviderId::LocalBundled);
    let r3 = router
        .dispatch(&handoff_hosted, "Outage turn two.", 128, &*clock, &guard)
        .unwrap();
    assert_eq!(r3.provider, ProviderId::LocalBundled);
    assert!(matches!(
        router.circuit_state(&ProviderId::HostedOpenAi, &*clock),
        CircuitState::Open { .. }
    ));

    // Step 5: Open circuit short-circuits primary cleanly.
    let calls_before = openai_handle.call_count();
    let r4 = router
        .dispatch(&handoff_hosted, "While circuit open.", 128, &*clock, &guard)
        .unwrap();
    assert_eq!(r4.provider, ProviderId::LocalBundled);
    let primary_calls_after_open_circuit = openai_handle.call_count() - calls_before;
    let fallback_calls_during_outage = local_handle.call_count();

    // Step 6: Cooldown elapses -> HalfOpen probe recovers back to primary.
    clock.advance_millis(10_000);
    let r5 = router
        .dispatch(&handoff_hosted, "Recovery probe.", 128, &*clock, &guard)
        .unwrap();
    let recovered_to_primary = r5.provider == ProviderId::HostedOpenAi
        && r5.degraded == DegradedState::Healthy
        && router.circuit_state(&ProviderId::HostedOpenAi, &*clock) == CircuitState::Closed;

    // Step 7: Switch back to local restores all local turns + Mnemosyne bindings.
    let (dec_restored, _handoff_restored) = router
        .switch_route(
            ModelRole::Chat,
            local_route,
            &ctx,
            &memories,
            &guard,
            &estimator,
        )
        .unwrap();

    ParitySummary {
        local_turn_count: dec_local.preserved_turn_count,
        local_memory_count: dec_local.preserved_memory_bindings,
        hosted_turn_count: dec_hosted.preserved_turn_count,
        hosted_memory_count: dec_hosted.preserved_memory_bindings,
        retry_backoff_ms,
        recovered_after_retry,
        primary_calls_after_open_circuit,
        fallback_calls_during_outage,
        recovered_to_primary,
        restored_local_turn_count: dec_restored.preserved_turn_count,
        restored_local_memory_count: dec_restored.preserved_memory_bindings,
    }
}

#[test]
fn macos_and_windows_profiles_exhibit_identical_continuity_and_outage_parity() {
    let mac = run_full_platform_parity_scenario(PlatformProfile::MacOs);
    let win = run_full_platform_parity_scenario(PlatformProfile::Windows);

    assert_eq!(mac, win);
    assert_eq!(mac.local_turn_count, 2);
    assert_eq!(mac.local_memory_count, 1);
    assert_eq!(mac.hosted_turn_count, 1);
    assert_eq!(mac.hosted_memory_count, 0);
    assert_eq!(mac.retry_backoff_ms, 250);
    assert!(mac.recovered_after_retry);
    assert_eq!(mac.primary_calls_after_open_circuit, 0);
    assert_eq!(mac.fallback_calls_during_outage, 3);
    assert!(mac.recovered_to_primary);
    assert_eq!(mac.restored_local_turn_count, 2);
    assert_eq!(mac.restored_local_memory_count, 1);
}

#[test]
fn platform_capability_mismatch_and_orchestrator_composition_work_cleanly() {
    let conv = ConversationId::new(101).unwrap();
    let guard = BaselinePrivacyGuard;
    let estimator = WhitespaceTokenEstimator;
    let clock = VirtualClock::from_millis(900_000);
    let ctx = ParityContext::new(conv);

    // Mac-only mock rejects Windows switch with CapabilityMismatch.
    let (mac_only, _) = ScriptedMockProvider::with_handle(ProviderId::SyntheticMock {
        name: "mac-only-engine".into(),
        hosted: false,
    });
    let mac_only = mac_only.with_platforms(&[PlatformProfile::MacOs]);

    let (win_local, win_handle) = ScriptedMockProvider::with_handle(ProviderId::LocalBundled);
    win_handle.set_default(MockBehavior::reply("Windows local reply."));

    let (hosted_primary, hosted_handle) =
        ScriptedMockProvider::with_handle(ProviderId::HostedOpenAi);
    hosted_handle.set_default(MockBehavior::fail(ProviderErrorKind::HardOutage, "outage"));

    let mut router = ContinuityProviderRouter::new(
        RetryPolicy::default(),
        FallbackPolicy::ApprovedChain(vec![
            ProviderRoute {
                provider: ProviderId::SyntheticMock {
                    name: "mac-only-engine".into(),
                    hosted: false,
                },
                model_id: "mac-model".into(),
                role: ModelRole::Chat,
                grant: None,
                platform: PlatformProfile::Windows,
            },
            ProviderRoute {
                provider: ProviderId::LocalBundled,
                model_id: "qwen3-0.6b".into(),
                role: ModelRole::Chat,
                grant: None,
                platform: PlatformProfile::Windows,
            },
        ]),
    );
    router.register_provider(Box::new(mac_only));
    router.register_provider(Box::new(win_local));
    router.register_provider(Box::new(hosted_primary));

    // Direct switch onto mac-only engine under Windows profile is rejected.
    let err = router
        .switch_route(
            ModelRole::Chat,
            ProviderRoute {
                provider: ProviderId::SyntheticMock {
                    name: "mac-only-engine".into(),
                    hosted: false,
                },
                model_id: "mac-model".into(),
                role: ModelRole::Chat,
                grant: None,
                platform: PlatformProfile::Windows,
            },
            &ctx,
            &[],
            &guard,
            &estimator,
        )
        .unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::CapabilityMismatch);

    // Under Windows, fallback skips the mac-only candidate and succeeds on LocalBundled.
    let (_dec, handoff) = router
        .switch_route(
            ModelRole::Chat,
            ProviderRoute {
                provider: ProviderId::HostedOpenAi,
                model_id: "gpt-4o-mini".into(),
                role: ModelRole::Chat,
                grant: Some(SessionGrantId(91)),
                platform: PlatformProfile::Windows,
            },
            &ctx,
            &[],
            &guard,
            &estimator,
        )
        .unwrap();
    let resp = router
        .dispatch(
            &handoff,
            "Cross-platform fallback check.",
            128,
            &clock,
            &guard,
        )
        .unwrap();
    assert_eq!(resp.provider, ProviderId::LocalBundled);
    assert_eq!(win_handle.call_count(), 1);

    // ContinuityProviderRouter composes directly into ContinuityOrchestrator without changing shared traits.
    let mut orch = ContinuityOrchestrator::new(
        PlatformProfile::Windows,
        StubContextWindow::new(conv, ContextMode::Standard),
        StubMnemosyneAdapter::new(StubSyntheticTransport::default()),
        router,
        BaselinePrivacyGuard,
        WhitespaceTokenEstimator,
    );
    assert_eq!(orch.platform, PlatformProfile::Windows);
    assert!(orch.router.active_route(ModelRole::Chat).is_some());
    assert!(format!("{:?}", orch.router).contains("ContinuityProviderRouter"));

    // Empty prompt and zero output token budget fail fast without invoking any provider.
    let before_calls = win_handle.call_count();
    let empty_err = orch
        .router
        .dispatch(&handoff, "   ", 128, &clock, &guard)
        .unwrap_err();
    assert_eq!(empty_err.kind, ProviderErrorKind::CapabilityMismatch);
    let zero_tok_err = orch
        .router
        .dispatch(&handoff, "Hello", 0, &clock, &guard)
        .unwrap_err();
    assert_eq!(zero_tok_err.kind, ProviderErrorKind::CapabilityMismatch);
    assert_eq!(win_handle.call_count(), before_calls);

    // Revoking session grants strips hosted routes from ApprovedChain while keeping local routes.
    orch.router
        .set_fallback_policy(FallbackPolicy::ApprovedChain(vec![
            ProviderRoute {
                provider: ProviderId::HostedOpenRouter,
                model_id: "openai/gpt-4.1-mini".into(),
                role: ModelRole::Chat,
                grant: Some(SessionGrantId(92)),
                platform: PlatformProfile::Windows,
            },
            ProviderRoute {
                provider: ProviderId::LocalBundled,
                model_id: "qwen3-0.6b".into(),
                role: ModelRole::Chat,
                grant: None,
                platform: PlatformProfile::Windows,
            },
        ]));
    orch.router.revoke_session_grants();
    assert!(orch.router.is_grant_revoked(SessionGrantId(92)));
    match orch.router.fallback_policy() {
        FallbackPolicy::ApprovedChain(chain) => {
            assert_eq!(chain.len(), 1);
            assert_eq!(chain[0].provider, ProviderId::LocalBundled);
        }
        other => panic!("expected ApprovedChain with local route only, got {other:?}"),
    }
}
