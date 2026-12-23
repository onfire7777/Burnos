//! Synthetic test suite for BurnOS 2.0 model-provider continuity, switching handoff,
//! failure classification, bounded retry/backoff, circuit breaking, and deterministic
//! fallback policies (`t_d34bffe9`).

use burnos::continuity::provider::circuit::CircuitBreaker;
use burnos::continuity::provider::classify::{
    MacOsTransportError, PlatformTransportError, WindowsTransportError, classify_http_status,
    classify_platform_transport_error, parse_retry_after_ms, sanitize_provider_error,
    validate_model_id,
};
use burnos::continuity::provider::mock::{MockBehavior, ScriptedMockProvider};
use burnos::continuity::provider::retry::{RetrySleeper, VirtualClockSleeper, compute_backoff_ms};
use burnos::continuity::provider::router::ContinuityProviderRouter;
use burnos::continuity::types::{BURNOS_OWNER_ID, BURNOS_TENANT_ID};
use burnos::continuity::{
    BaselinePrivacyGuard, CircuitState, Clock, ContextBudget, ContextError, ContextMode,
    ContextSnapshot, ContextTurn, ContextView, ConversationId, CorrectionReceipt, DegradedState,
    ExportTarget, FallbackPolicy, LocalContextWindow, MemoryCid, MemoryOrigin, MemoryRecord,
    ModelRole, PlatformProfile, PrivacyDecision, PrivacyGuard, PrivacyLevel, PrivacyTag,
    ProviderContinuityRouter, ProviderError, ProviderErrorKind, ProviderId, ProviderRoute,
    RetractionReason, RetryPolicy, SessionGrantId, TokenEstimator, TurnId, TurnStatus,
    VirtualClock, WhitespaceTokenEstimator,
};
use std::sync::Arc;

#[test]
fn http_status_classification_maps_all_burnos_failure_classes_safely() {
    let guard = BaselinePrivacyGuard;
    let provider = ProviderId::HostedOpenAi;

    // 3xx redirects are strictly refused by BurnOS policy and never retried.
    let err = classify_http_status(
        provider.clone(),
        PlatformProfile::MacOs,
        302,
        None,
        Some("Location: https://evil.example/steal?token=sk-secret123456"),
        &guard,
    );
    assert_eq!(err.kind, ProviderErrorKind::RedirectRefused);
    assert!(!err.is_retryable());
    assert!(!err.safe_summary.contains("sk-secret123456"));

    // 401/403 -> AuthDenied, non-retryable.
    for code in [401, 403] {
        let err = classify_http_status(
            provider.clone(),
            PlatformProfile::Windows,
            code,
            None,
            Some("Authorization: Bearer sk-proj-supersecret999"),
            &guard,
        );
        assert_eq!(err.kind, ProviderErrorKind::AuthDenied);
        assert!(!err.is_retryable());
        assert!(!err.safe_summary.contains("supersecret999"));
    }

    // 402 -> BillingExhausted, non-retryable.
    let err = classify_http_status(
        provider.clone(),
        PlatformProfile::MacOs,
        402,
        None,
        None,
        &guard,
    );
    assert_eq!(err.kind, ProviderErrorKind::BillingExhausted);
    assert!(!err.is_retryable());

    // 429 -> TransientRateLimit with parsed Retry-After header.
    let err = classify_http_status(
        provider.clone(),
        PlatformProfile::MacOs,
        429,
        Some("3"),
        None,
        &guard,
    );
    assert_eq!(
        err.kind,
        ProviderErrorKind::TransientRateLimit {
            retry_after_ms: Some(3_000)
        }
    );
    assert!(err.is_retryable());

    // 408 / 504 -> TransientTimeout, retryable.
    for code in [408, 504] {
        let err = classify_http_status(
            provider.clone(),
            PlatformProfile::Windows,
            code,
            None,
            None,
            &guard,
        );
        assert_eq!(err.kind, ProviderErrorKind::TransientTimeout);
        assert!(err.is_retryable());
    }

    // 400 / 404 / 422 -> CapabilityMismatch, non-retryable.
    for code in [400, 404, 422] {
        let err = classify_http_status(
            provider.clone(),
            PlatformProfile::MacOs,
            code,
            None,
            None,
            &guard,
        );
        assert_eq!(err.kind, ProviderErrorKind::CapabilityMismatch);
        assert!(!err.is_retryable());
    }

    // 500 / 502 / 503 -> HardOutage, non-retryable.
    for code in [500, 502, 503] {
        let err = classify_http_status(
            provider.clone(),
            PlatformProfile::Windows,
            code,
            None,
            None,
            &guard,
        );
        assert_eq!(err.kind, ProviderErrorKind::HardOutage);
        assert!(!err.is_retryable());
    }
}

#[test]
fn retry_after_parser_handles_seconds_whitespace_bounds_and_invalid_values() {
    assert_eq!(parse_retry_after_ms("0"), Some(0));
    assert_eq!(parse_retry_after_ms(" 2 "), Some(2_000));
    assert_eq!(parse_retry_after_ms("1.5"), Some(1_500));
    // Huge values saturate safely without overflow panic.
    assert!(parse_retry_after_ms("99999999999999999").is_some());
    assert_eq!(parse_retry_after_ms(""), None);
    assert_eq!(parse_retry_after_ms("-5"), None);
    assert_eq!(parse_retry_after_ms("Wed, 21 Oct 2026 07:28:00 GMT"), None);
}

#[test]
fn macos_nsurlsession_and_windows_winhttp_faults_classify_identically() {
    let guard = BaselinePrivacyGuard;
    let provider = ProviderId::HostedOpenRouter;

    let pairs = [
        (
            PlatformTransportError::MacOs(MacOsTransportError::TimedOut),
            PlatformTransportError::Windows(WindowsTransportError::Timeout),
            ProviderErrorKind::TransientTimeout,
        ),
        (
            PlatformTransportError::MacOs(MacOsTransportError::Cancelled),
            PlatformTransportError::Windows(WindowsTransportError::OperationCancelled),
            ProviderErrorKind::Cancelled,
        ),
        (
            PlatformTransportError::MacOs(MacOsTransportError::CannotConnectToHost),
            PlatformTransportError::Windows(WindowsTransportError::CannotConnect),
            ProviderErrorKind::HardOutage,
        ),
        (
            PlatformTransportError::MacOs(MacOsTransportError::SecureConnectionFailed),
            PlatformTransportError::Windows(WindowsTransportError::SecureFailure),
            ProviderErrorKind::HardOutage,
        ),
        (
            PlatformTransportError::MacOs(MacOsTransportError::RedirectAttempted),
            PlatformTransportError::Windows(WindowsTransportError::RedirectFailed),
            ProviderErrorKind::RedirectRefused,
        ),
    ];

    for (mac_err, win_err, expected_kind) in pairs {
        let m = classify_platform_transport_error(provider.clone(), mac_err, &guard);
        let w = classify_platform_transport_error(provider.clone(), win_err, &guard);
        assert_eq!(m.kind, expected_kind);
        assert_eq!(w.kind, expected_kind);
        assert_eq!(m.kind.is_retryable(), w.kind.is_retryable());
        assert!(!m.safe_summary.is_empty());
        assert!(!w.safe_summary.is_empty());
    }
}

#[test]
fn model_id_validation_and_error_sanitization_block_secrets_and_malformed_ids() {
    let guard = BaselinePrivacyGuard;
    let provider = ProviderId::HostedOpenAi;

    assert!(validate_model_id("gpt-4o-mini", &provider, &guard).is_ok());
    assert!(validate_model_id("qwen3-0.6b:free", &ProviderId::LocalBundled, &guard).is_ok());
    assert!(
        validate_model_id("openai/gpt-4.1-mini", &ProviderId::HostedOpenRouter, &guard).is_ok()
    );

    // Malformed IDs -> CapabilityMismatch.
    for bad in ["", "-bad", "../escape", "has space", "bad\nid"] {
        let err = validate_model_id(bad, &provider, &guard).unwrap_err();
        assert_eq!(err.kind, ProviderErrorKind::CapabilityMismatch, "{bad}");
    }

    // Secret stuffed into model ID -> PrivacyBlocked.
    let secret_id = "sk-proj-synthetic1234567890";
    let err = validate_model_id(secret_id, &provider, &guard).unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::PrivacyBlocked);
    assert!(!err.safe_summary.contains(secret_id));

    // Error sanitizer scrubs secrets, ANSI escapes, and newlines from provider errors.
    let raw = ProviderError::new(
        ProviderErrorKind::HardOutage,
        provider,
        "upstream failed with \x1b[31mAuthorization: Bearer sk-live-99999999\x1b[0m\nstack trace",
    );
    let clean = sanitize_provider_error(raw, &guard);
    assert_eq!(clean.kind, ProviderErrorKind::HardOutage);
    assert!(!clean.safe_summary.contains("sk-live-99999999"));
    assert!(!clean.safe_summary.contains('\x1b'));
    assert!(!clean.safe_summary.contains('\n'));
}

#[test]
fn bounded_exponential_backoff_honors_retry_after_and_caps_without_overflow() {
    let policy = RetryPolicy {
        max_attempts: 4,
        initial_backoff_ms: 250,
        max_backoff_ms: 4_000,
        backoff_multiplier: 2,
        circuit_failure_threshold: 3,
        circuit_cooldown_ms: 30_000,
    };

    assert_eq!(compute_backoff_ms(&policy, 1, None), 250);
    assert_eq!(compute_backoff_ms(&policy, 2, None), 500);
    assert_eq!(compute_backoff_ms(&policy, 3, None), 1_000);
    assert_eq!(compute_backoff_ms(&policy, 4, None), 2_000);
    assert_eq!(compute_backoff_ms(&policy, 5, None), 4_000);
    assert_eq!(compute_backoff_ms(&policy, 6, None), 4_000);
    assert_eq!(compute_backoff_ms(&policy, u8::MAX, None), 4_000);

    // Retry-After overrides base backoff when larger, but never exceeds max_backoff_ms.
    assert_eq!(compute_backoff_ms(&policy, 1, Some(1_200)), 1_200);
    assert_eq!(compute_backoff_ms(&policy, 1, Some(60_000)), 4_000);
    assert_eq!(compute_backoff_ms(&policy, 2, Some(100)), 500);

    // VirtualClockSleeper advances virtual time deterministically with zero wall-clock sleep.
    let clock = Arc::new(VirtualClock::from_millis(10_000));
    let mut sleeper = VirtualClockSleeper::new(clock.clone());
    sleeper.sleep_ms(250);
    sleeper.sleep_ms(500);
    assert_eq!(clock.now_millis(), 10_750);
    assert_eq!(sleeper.waits_ms(), &[250, 500]);
}

#[test]
fn circuit_breaker_transitions_closed_open_half_open_and_ignores_non_health_errors() {
    let policy = RetryPolicy {
        circuit_failure_threshold: 3,
        circuit_cooldown_ms: 15_000,
        ..RetryPolicy::default()
    };
    let clock = VirtualClock::from_millis(1_000);
    let mut breaker = CircuitBreaker::new(policy);

    assert_eq!(breaker.state(clock.now_millis()), CircuitState::Closed);
    assert!(breaker.try_acquire(clock.now_millis()));

    // Non-health errors (privacy, cancelled, auth, capability) never trip the outage breaker.
    for kind in [
        ProviderErrorKind::PrivacyBlocked,
        ProviderErrorKind::Cancelled,
        ProviderErrorKind::CapabilityMismatch,
        ProviderErrorKind::AuthDenied,
        ProviderErrorKind::BillingExhausted,
        ProviderErrorKind::RedirectRefused,
    ] {
        breaker.record_failure(kind, clock.now_millis());
    }
    assert_eq!(breaker.consecutive_failures(), 0);
    assert_eq!(breaker.state(clock.now_millis()), CircuitState::Closed);

    // Partial health failures reset cleanly on success.
    breaker.record_failure(ProviderErrorKind::TransientTimeout, clock.now_millis());
    breaker.record_failure(ProviderErrorKind::HardOutage, clock.now_millis());
    assert_eq!(breaker.consecutive_failures(), 2);
    assert_eq!(breaker.state(clock.now_millis()), CircuitState::Closed);
    breaker.record_success();
    assert_eq!(breaker.consecutive_failures(), 0);

    // Three consecutive health failures trip the circuit Open.
    breaker.record_failure(ProviderErrorKind::HardOutage, clock.now_millis());
    breaker.record_failure(ProviderErrorKind::HardOutage, clock.now_millis());
    breaker.record_failure(ProviderErrorKind::HardOutage, clock.now_millis());
    assert_eq!(
        breaker.state(clock.now_millis()),
        CircuitState::Open {
            opened_at_ms: 1_000,
            cooldown_ms: 15_000,
        }
    );
    assert!(!breaker.try_acquire(clock.now_millis()));

    // Still open just before cooldown completes.
    clock.advance_millis(14_999);
    assert!(matches!(
        breaker.state(clock.now_millis()),
        CircuitState::Open { .. }
    ));
    assert!(!breaker.try_acquire(clock.now_millis()));

    // Exactly at cooldown boundary -> HalfOpen, allowing ONE probe request.
    clock.advance_millis(1);
    assert_eq!(breaker.state(clock.now_millis()), CircuitState::HalfOpen);
    assert!(breaker.try_acquire(clock.now_millis()));
    assert!(!breaker.try_acquire(clock.now_millis()));

    // Failed probe immediately re-opens circuit with fresh cooldown.
    breaker.record_failure(ProviderErrorKind::HardOutage, clock.now_millis());
    assert_eq!(
        breaker.state(clock.now_millis()),
        CircuitState::Open {
            opened_at_ms: 16_000,
            cooldown_ms: 15_000,
        }
    );
    assert!(!breaker.try_acquire(clock.now_millis()));

    // After second cooldown elapses, probe succeeds -> returns to Closed.
    clock.advance_millis(15_000);
    assert_eq!(breaker.state(clock.now_millis()), CircuitState::HalfOpen);
    assert!(breaker.try_acquire(clock.now_millis()));
    breaker.record_success();
    assert_eq!(breaker.state(clock.now_millis()), CircuitState::Closed);
    assert_eq!(breaker.consecutive_failures(), 0);
    assert!(breaker.try_acquire(clock.now_millis()));
}

// ============================================================================
// Synthetic test fixtures for mid-conversation switching & routing tests
// ============================================================================

struct SyntheticTestContext {
    conversation: ConversationId,
    budget: ContextBudget,
    turns: Vec<ContextTurn>,
    recaps: Vec<String>,
    /// When true, intentionally skips filtering inside `export_view` to verify
    /// defense-in-depth inside `ContinuityProviderRouter`.
    simulate_leaky_window: bool,
}

impl SyntheticTestContext {
    fn new(conversation: ConversationId) -> Self {
        Self {
            conversation,
            budget: ContextBudget::for_mode(ContextMode::Standard),
            turns: Vec::new(),
            recaps: Vec::new(),
            simulate_leaky_window: false,
        }
    }

    fn push_turn(&mut self, turn: ContextTurn) {
        self.turns.push(turn);
    }

    fn push_recap(&mut self, excerpt: impl Into<String>) {
        self.recaps.push(excerpt.into());
    }
}

impl LocalContextWindow for SyntheticTestContext {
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
        Err(ContextError::Unimplemented("test fixture"))
    }

    fn tombstone_turn(
        &mut self,
        _target: TurnId,
        _reason: RetractionReason,
        _now_secs: u64,
    ) -> Result<(), ContextError> {
        Err(ContextError::Unimplemented("test fixture"))
    }

    fn apply_memory_correction(
        &mut self,
        _receipt: &CorrectionReceipt,
        _now_secs: u64,
    ) -> Result<usize, ContextError> {
        Err(ContextError::Unimplemented("test fixture"))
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
        if self.simulate_leaky_window {
            let estimated_tokens = self
                .turns
                .iter()
                .map(|t| {
                    estimator.estimate_tokens(&t.user_text)
                        + estimator.estimate_tokens(&t.assistant_text)
                })
                .sum::<usize>()
                + self
                    .recaps
                    .iter()
                    .map(|r| estimator.estimate_tokens(r))
                    .sum::<usize>();
            return Ok(ContextView {
                conversation: self.conversation,
                turns: self.turns.clone(),
                recap_excerpts: self.recaps.clone(),
                estimated_tokens,
                compacted_count: 0,
                filtered_count: 0,
            });
        }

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
        Err(ContextError::Unimplemented("test fixture"))
    }

    fn restore(&mut self, _snapshot: &ContextSnapshot) -> Result<(), ContextError> {
        Err(ContextError::Unimplemented("test fixture"))
    }

    fn active_turn_count(&self) -> usize {
        self.turns.iter().filter(|t| t.status.is_active()).count()
    }

    fn all_turns(&self) -> &[ContextTurn] {
        &self.turns
    }
}

fn make_turn(
    conversation: ConversationId,
    seq: u64,
    user: &str,
    assistant: &str,
    privacy: PrivacyTag,
    hosted_grant: Option<SessionGrantId>,
    status: TurnStatus,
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
        status,
        privacy,
        hosted_grant,
        pending_observation: None,
    }
}

fn make_memory(hex_char: char, text: &str, sensitivity: u8, tenant: &str) -> MemoryRecord {
    MemoryRecord {
        cid: MemoryCid::parse(hex_char.to_string().repeat(64)).unwrap(),
        text: text.into(),
        created_at: "2026-12-21T19:00:00Z".into(),
        origin: MemoryOrigin::UserStatement,
        trust_tier: 0,
        sensitivity,
        tenant_id: tenant.into(),
        user_id: BURNOS_OWNER_ID.into(),
        branch: "main".into(),
        provenance: Vec::new(),
    }
}

#[test]
fn mid_conversation_switching_preserves_continuity_and_enforces_privacy_boundaries() {
    let conv = ConversationId::new(7).unwrap();
    let guard = BaselinePrivacyGuard;
    let estimator = WhitespaceTokenEstimator;
    let clock = VirtualClock::from_millis(50_000);
    let grant_openai = SessionGrantId(10);
    let grant_openrouter = SessionGrantId(11);

    let mut ctx = SyntheticTestContext::new(conv);
    // 1: ordinary local turn
    ctx.push_turn(make_turn(
        conv,
        1,
        "I prefer Earl Grey tea in the morning.",
        "Noted — Earl Grey tea.",
        PrivacyTag::default(),
        None,
        TurnStatus::Active,
    ));
    // 2: explicit LocalOnly turn
    ctx.push_turn(make_turn(
        conv,
        2,
        "My home workshop is Cedar Circle.",
        "I will keep that local.",
        PrivacyTag::local_only(),
        None,
        TurnStatus::Active,
    ));
    // 3: tombstoned turn (must never re-enter any prompt)
    ctx.push_turn(make_turn(
        conv,
        3,
        "Retracted planning note.",
        "Removed.",
        PrivacyTag::default(),
        None,
        TurnStatus::Tombstoned {
            reason: RetractionReason::UserRetracted,
            tombstoned_at_secs: 1_700_000_005,
        },
    ));
    // 4: hosted turn produced under grant_openai
    let hosted_tag = PrivacyTag {
        allowed_hosted_grant: Some(grant_openai),
        ..Default::default()
    };
    ctx.push_turn(make_turn(
        conv,
        4,
        "What makes a rainbow?",
        "Refraction and dispersion of sunlight.",
        hosted_tag,
        Some(grant_openai),
        TurnStatus::Active,
    ));
    ctx.push_recap("Earlier local recap: user likes mountain bikes.");

    let memories = vec![
        make_memory(
            'a',
            "User prefers concise spoken summaries.",
            0,
            BURNOS_TENANT_ID,
        ),
        // Elevated sensitivity and wrong tenant must be stripped even on local routes.
        make_memory('b', "Elevated sensitivity note.", 1, BURNOS_TENANT_ID),
        make_memory('c', "Other tenant note.", 0, "other-tenant"),
    ];

    let (local_bundled, bundled_handle) =
        ScriptedMockProvider::with_handle(ProviderId::LocalBundled);
    let (local_custom, custom_handle) =
        ScriptedMockProvider::with_handle(ProviderId::LocalCustom("qwen3-1.7b".into()));
    let (openai, openai_handle) = ScriptedMockProvider::with_handle(ProviderId::HostedOpenAi);
    let (openrouter, openrouter_handle) =
        ScriptedMockProvider::with_handle(ProviderId::HostedOpenRouter);

    let mut router =
        ContinuityProviderRouter::new(RetryPolicy::default(), FallbackPolicy::FailClosed);
    router.register_provider(Box::new(local_bundled));
    router.register_provider(Box::new(local_custom));
    router.register_provider(Box::new(openai));
    router.register_provider(Box::new(openrouter));

    // 1) LocalBundled -> LocalCustom preserves all 3 active turns (local + LocalOnly + prior hosted),
    // recap excerpts, and only the valid Mnemosyne memory binding.
    let local_route_a = ProviderRoute {
        provider: ProviderId::LocalBundled,
        model_id: "qwen3-0.6b".into(),
        role: ModelRole::Chat,
        grant: None,
        platform: PlatformProfile::MacOs,
    };
    let (dec1, handoff1) = router
        .switch_route(
            ModelRole::Chat,
            local_route_a.clone(),
            &ctx,
            &memories,
            &guard,
            &estimator,
        )
        .unwrap();
    assert_eq!(dec1.previous, None);
    assert_eq!(dec1.preserved_turn_count, 3);
    assert_eq!(dec1.filtered_turn_count, 1); // tombstoned turn excluded
    assert_eq!(dec1.preserved_memory_bindings, 1);
    assert_eq!(dec1.stripped_memory_bindings, 2);
    assert_eq!(handoff1.context_view.recap_excerpts.len(), 1);
    assert_eq!(handoff1.generation, 1);

    let local_route_b = ProviderRoute {
        provider: ProviderId::LocalCustom("qwen3-1.7b".into()),
        model_id: "qwen3-1.7b".into(),
        role: ModelRole::Chat,
        grant: None,
        platform: PlatformProfile::MacOs,
    };
    let (dec2, handoff2) = router
        .switch_route(
            ModelRole::Chat,
            local_route_b.clone(),
            &ctx,
            &memories,
            &guard,
            &estimator,
        )
        .unwrap();
    assert_eq!(dec2.previous, Some(local_route_a));
    assert_eq!(dec2.preserved_turn_count, 3);
    assert_eq!(dec2.preserved_memory_bindings, 1);
    assert_eq!(handoff2.generation, 2);

    // Stale handoff1 from generation 1 MUST be rejected!
    let stale_err = router
        .dispatch(&handoff1, "Hello?", 256, &clock, &guard)
        .unwrap_err();
    assert_eq!(stale_err.kind, ProviderErrorKind::Cancelled);
    assert_eq!(bundled_handle.call_count(), 0);

    // Current handoff2 dispatches cleanly with all 3 turns + 1 memory + 1 recap.
    custom_handle.set_default(MockBehavior::reply("Local custom reply."));
    let resp = router
        .dispatch(&handoff2, "Continue our tea chat.", 256, &clock, &guard)
        .unwrap();
    assert_eq!(resp.provider, ProviderId::LocalCustom("qwen3-1.7b".into()));
    assert_eq!(resp.degraded, DegradedState::Healthy);
    assert_eq!(
        custom_handle.calls()[0].turn_ids,
        vec![TurnId(1), TurnId(2), TurnId(4)]
    );
    assert_eq!(custom_handle.calls()[0].memory_cids.len(), 1);
    assert_eq!(custom_handle.calls()[0].recap_count, 1);

    // 2) Switching to Hosted WITHOUT a SessionGrantId is denied.
    let unapproved_hosted = ProviderRoute {
        provider: ProviderId::HostedOpenAi,
        model_id: "gpt-4o-mini".into(),
        role: ModelRole::Chat,
        grant: None,
        platform: PlatformProfile::MacOs,
    };
    let auth_err = router
        .switch_route(
            ModelRole::Chat,
            unapproved_hosted,
            &ctx,
            &memories,
            &guard,
            &estimator,
        )
        .unwrap_err();
    assert_eq!(auth_err.kind, ProviderErrorKind::AuthDenied);
    // Active route remains LocalCustom after failed switch!
    assert_eq!(router.active_route(ModelRole::Chat), Some(&local_route_b));

    // 3) Switching to HostedOpenAi (grant_openai) strips local turns, LocalOnly turns,
    // tombstoned turns, recap excerpts, and ALL Mnemosyne memory bindings—preserving ONLY turn 4.
    // Even if the context window is simulated as leaky, defense-in-depth strips everything unsafe.
    ctx.simulate_leaky_window = true;
    let openai_route = ProviderRoute {
        provider: ProviderId::HostedOpenAi,
        model_id: "gpt-4o-mini".into(),
        role: ModelRole::Chat,
        grant: Some(grant_openai),
        platform: PlatformProfile::MacOs,
    };
    let (dec3, handoff3) = router
        .switch_route(
            ModelRole::Chat,
            openai_route,
            &ctx,
            &memories,
            &guard,
            &estimator,
        )
        .unwrap();
    assert_eq!(dec3.preserved_turn_count, 1);
    assert_eq!(dec3.filtered_turn_count, 3);
    assert_eq!(dec3.preserved_memory_bindings, 0);
    assert_eq!(dec3.stripped_memory_bindings, 3);
    assert!(handoff3.memory_bindings.is_empty());
    assert!(handoff3.context_view.recap_excerpts.is_empty());
    assert_eq!(handoff3.context_view.turns.len(), 1);
    assert_eq!(handoff3.context_view.turns[0].id, TurnId(4));

    openai_handle.set_default(MockBehavior::reply("Double rainbows reflect twice."));
    let resp3 = router
        .dispatch(
            &handoff3,
            "Why do I sometimes see two?",
            256,
            &clock,
            &guard,
        )
        .unwrap();
    assert_eq!(resp3.provider, ProviderId::HostedOpenAi);
    let sent = &openai_handle.calls()[0];
    assert_eq!(sent.turn_ids, vec![TurnId(4)]);
    assert!(sent.memory_cids.is_empty());
    assert_eq!(sent.recap_count, 0);

    // 4) Switching to HostedOpenRouter with a DIFFERENT grant (grant_openrouter)
    // preserves ZERO turns from grant_openai (zero cross-grant leaks).
    let openrouter_route = ProviderRoute {
        provider: ProviderId::HostedOpenRouter,
        model_id: "openai/gpt-4.1-mini".into(),
        role: ModelRole::Chat,
        grant: Some(grant_openrouter),
        platform: PlatformProfile::MacOs,
    };
    let (dec4, handoff4) = router
        .switch_route(
            ModelRole::Chat,
            openrouter_route,
            &ctx,
            &memories,
            &guard,
            &estimator,
        )
        .unwrap();
    assert_eq!(dec4.preserved_turn_count, 0);
    assert_eq!(dec4.filtered_turn_count, 4);
    assert_eq!(dec4.preserved_memory_bindings, 0);
    openrouter_handle.set_default(MockBehavior::reply("Fresh hosted route."));
    let _ = router
        .dispatch(&handoff4, "Start fresh here.", 256, &clock, &guard)
        .unwrap();
    assert!(openrouter_handle.calls()[0].turn_ids.is_empty());

    // 5) Independent Agent role stays unaffected when Chat switches; revoking session grants
    // removes hosted routes/grants while preserving local routes.
    let local_agent_route = ProviderRoute {
        provider: ProviderId::LocalBundled,
        model_id: "qwen3-0.6b".into(),
        role: ModelRole::Agent,
        grant: None,
        platform: PlatformProfile::MacOs,
    };
    let (_dec_agent, handoff_agent) = router
        .switch_route(
            ModelRole::Agent,
            local_agent_route.clone(),
            &ctx,
            &memories,
            &guard,
            &estimator,
        )
        .unwrap();

    router.revoke_session_grants();
    assert!(router.active_route(ModelRole::Chat).is_none());
    assert_eq!(
        router.active_route(ModelRole::Agent),
        Some(&local_agent_route)
    );
    assert!(router.is_grant_revoked(grant_openai));
    assert!(router.is_grant_revoked(grant_openrouter));

    // Old hosted handoff is rejected with AuthDenied after revocation.
    let revoked_err = router
        .dispatch(&handoff4, "Still active?", 256, &clock, &guard)
        .unwrap_err();
    assert_eq!(revoked_err.kind, ProviderErrorKind::AuthDenied);

    // Local Agent handoff remains operational after hosted grant revocation!
    bundled_handle.set_default(MockBehavior::reply("Local agent still active."));
    let agent_resp = router
        .dispatch(
            &handoff_agent,
            "Check workspace status.",
            256,
            &clock,
            &guard,
        )
        .unwrap();
    assert_eq!(agent_resp.provider, ProviderId::LocalBundled);
}

#[test]
fn transient_rate_limit_and_timeout_spikes_retry_with_bounded_virtual_backoff_and_recover() {
    let conv = ConversationId::new(12).unwrap();
    let guard = BaselinePrivacyGuard;
    let estimator = WhitespaceTokenEstimator;
    let clock = Arc::new(VirtualClock::from_millis(10_000));
    let grant = SessionGrantId(20);
    let ctx = SyntheticTestContext::new(conv);

    let policy = RetryPolicy {
        max_attempts: 3,
        initial_backoff_ms: 250,
        max_backoff_ms: 2_000,
        backoff_multiplier: 2,
        circuit_failure_threshold: 3,
        circuit_cooldown_ms: 30_000,
    };

    let (openai, handle) = ScriptedMockProvider::with_handle(ProviderId::HostedOpenAi);
    let openai = openai.with_virtual_clock(clock.clone());
    // Attempt 1: 429 with Retry-After: 1s (1000ms > 250ms initial backoff) + 40ms latency.
    // Attempt 2: latency spike causing TransientTimeout (300ms latency) -> policy backoff 500ms.
    // Attempt 3: succeeds after 50ms latency.
    handle.enqueue_all([
        MockBehavior::HttpStatus {
            status_code: 429,
            retry_after: Some("1".into()),
            raw_detail: Some("rate limit exceeded".into()),
            latency_ms: 40,
        },
        MockBehavior::fail_with_latency(
            ProviderErrorKind::TransientTimeout,
            "simulated latency spike timeout",
            300,
        ),
        MockBehavior::reply_with_latency("Recovered cleanly on attempt three.", 50),
    ]);

    let mut router = ContinuityProviderRouter::new(policy, FallbackPolicy::FailClosed)
        .with_sleeper(Box::new(VirtualClockSleeper::new(clock.clone())));
    router.register_provider(Box::new(openai));

    let route = ProviderRoute {
        provider: ProviderId::HostedOpenAi,
        model_id: "gpt-4o-mini".into(),
        role: ModelRole::Chat,
        grant: Some(grant),
        platform: PlatformProfile::MacOs,
    };
    let (_dec, handoff) = router
        .switch_route(ModelRole::Chat, route, &ctx, &[], &guard, &estimator)
        .unwrap();
    router.clear_degraded_history();

    let resp = router
        .dispatch(
            &handoff,
            "Explain tidal locking briefly.",
            256,
            &*clock,
            &guard,
        )
        .unwrap();
    assert_eq!(resp.text, "Recovered cleanly on attempt three.");
    assert_eq!(resp.degraded, DegradedState::Healthy);
    assert_eq!(router.degraded_state(), &DegradedState::Healthy);
    assert_eq!(
        router.circuit_state(&ProviderId::HostedOpenAi, &*clock),
        CircuitState::Closed
    );

    // Exact virtual time progression:
    // t0=10000 -> call1 (+40ms=10040) -> backoff1 (+1000ms=11040)
    // -> call2 (+300ms=11340) -> backoff2 (+500ms=11840) -> call3 (+50ms=11890)
    assert_eq!(handle.call_count(), 3);
    let calls = handle.calls();
    assert_eq!(calls[0].timestamp_ms, 10_000);
    assert_eq!(calls[1].timestamp_ms, 11_040);
    assert_eq!(calls[2].timestamp_ms, 11_840);
    assert_eq!(clock.now_millis(), 11_890);

    // Dispatch trace & degraded history prove both Retrying transitions and clean recovery.
    let trace = router.last_dispatch_trace();
    assert_eq!(trace.attempts.len(), 3);
    assert_eq!(trace.total_backoff_ms, 1_500);
    assert!(trace.recovered_after_retry);
    assert!(!trace.used_fallback);

    let retrying_events: Vec<&DegradedState> = router
        .degraded_history()
        .iter()
        .filter(|d| matches!(d, DegradedState::Retrying { .. }))
        .collect();
    assert_eq!(retrying_events.len(), 2);
    assert!(matches!(
        retrying_events[0],
        DegradedState::Retrying {
            attempt: 1,
            max_attempts: 3,
            backoff_ms: 1_000,
            ..
        }
    ));
    assert!(matches!(
        retrying_events[1],
        DegradedState::Retrying {
            attempt: 2,
            max_attempts: 3,
            backoff_ms: 500,
            ..
        }
    ));
}

#[test]
fn non_retryable_failures_fail_fast_without_retrying() {
    let conv = ConversationId::new(13).unwrap();
    let guard = BaselinePrivacyGuard;
    let estimator = WhitespaceTokenEstimator;
    let clock = VirtualClock::from_millis(20_000);
    let grant = SessionGrantId(21);
    let ctx = SyntheticTestContext::new(conv);

    for kind in [
        ProviderErrorKind::AuthDenied,
        ProviderErrorKind::BillingExhausted,
        ProviderErrorKind::CapabilityMismatch,
        ProviderErrorKind::RedirectRefused,
        ProviderErrorKind::Cancelled,
        ProviderErrorKind::HardOutage,
    ] {
        let (openai, handle) = ScriptedMockProvider::with_handle(ProviderId::HostedOpenAi);
        handle.set_default(MockBehavior::fail(kind, "synthetic non-retryable fault"));

        let mut router =
            ContinuityProviderRouter::new(RetryPolicy::default(), FallbackPolicy::FailClosed);
        router.register_provider(Box::new(openai));

        let route = ProviderRoute {
            provider: ProviderId::HostedOpenAi,
            model_id: "gpt-4o-mini".into(),
            role: ModelRole::Chat,
            grant: Some(grant),
            platform: PlatformProfile::Windows,
        };
        let (_dec, handoff) = router
            .switch_route(ModelRole::Chat, route, &ctx, &[], &guard, &estimator)
            .unwrap();

        let err = router
            .dispatch(&handoff, "Test fail fast.", 128, &clock, &guard)
            .unwrap_err();
        assert_eq!(err.kind, kind);
        assert_eq!(handle.call_count(), 1, "must not retry {kind:?}");
        assert_eq!(router.last_dispatch_trace().total_backoff_ms, 0);
        assert!(matches!(
            router.degraded_state(),
            DegradedState::Unavailable { reason, .. } if *reason == kind
        ));
    }
}

#[test]
fn prolonged_outage_trips_circuit_falls_back_deterministically_and_recovers_after_cooldown() {
    let conv = ConversationId::new(14).unwrap();
    let guard = BaselinePrivacyGuard;
    let estimator = WhitespaceTokenEstimator;
    let clock = Arc::new(VirtualClock::from_millis(100_000));
    let grant = SessionGrantId(30);
    let ctx = SyntheticTestContext::new(conv);

    let policy = RetryPolicy {
        max_attempts: 2,
        initial_backoff_ms: 200,
        max_backoff_ms: 1_000,
        backoff_multiplier: 2,
        circuit_failure_threshold: 2,
        circuit_cooldown_ms: 20_000,
    };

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
    let openai = openai.with_virtual_clock(clock.clone());

    // Call 1: 2 consecutive timeouts -> exhausts retries AND trips OpenAI circuit breaker Open.
    openai_handle.enqueue_all([
        MockBehavior::fail(ProviderErrorKind::TransientTimeout, "timeout 1"),
        MockBehavior::fail(ProviderErrorKind::TransientTimeout, "timeout 2"),
    ]);
    // Probe during HalfOpen still sees 503 outage, then recovers afterwards.
    openai_handle.enqueue(MockBehavior::HttpStatus {
        status_code: 503,
        retry_after: None,
        raw_detail: Some("service unavailable".into()),
        latency_ms: 0,
    });
    openai_handle.set_default(MockBehavior::reply("OpenAI is back online."));
    local_handle.set_default(MockBehavior::reply("Local fallback answer."));

    let mut router = ContinuityProviderRouter::new(
        policy,
        FallbackPolicy::ExplicitLocalFallback {
            local_route: local_route.clone(),
        },
    )
    .with_sleeper(Box::new(VirtualClockSleeper::new(clock.clone())));
    router.register_provider(Box::new(openai));
    router.register_provider(Box::new(local));

    let (_dec, handoff) = router
        .switch_route(ModelRole::Chat, openai_route, &ctx, &[], &guard, &estimator)
        .unwrap();

    // Dispatch 1: primary times out twice -> circuit trips Open -> falls back to LocalBundled.
    let resp1 = router
        .dispatch(&handoff, "Turn one during outage.", 256, &*clock, &guard)
        .unwrap();
    assert_eq!(resp1.provider, ProviderId::LocalBundled);
    assert_eq!(resp1.text, "Local fallback answer.");
    assert!(matches!(
        resp1.degraded,
        DegradedState::FallenBack {
            from: ProviderId::HostedOpenAi,
            to: ProviderId::LocalBundled,
            reason: ProviderErrorKind::TransientTimeout,
            ..
        }
    ));
    assert_eq!(openai_handle.call_count(), 2);
    assert_eq!(local_handle.call_count(), 1);
    assert!(matches!(
        router.circuit_state(&ProviderId::HostedOpenAi, &*clock),
        CircuitState::Open { .. }
    ));
    assert!(router.last_dispatch_trace().used_fallback);

    // Dispatch 2: 5 seconds later, OpenAI circuit is STILL Open -> short-circuited (0 new OpenAI calls).
    clock.advance_millis(5_000);
    let resp2 = router
        .dispatch(
            &handoff,
            "Turn two while circuit open.",
            256,
            &*clock,
            &guard,
        )
        .unwrap();
    assert_eq!(resp2.provider, ProviderId::LocalBundled);
    assert_eq!(
        openai_handle.call_count(),
        2,
        "open circuit must short-circuit primary"
    );
    assert_eq!(local_handle.call_count(), 2);

    // Dispatch 3: advance past 20s cooldown -> HalfOpen probe fires (1 call), fails 503 ->
    // circuit immediately re-opens and falls back to LocalBundled.
    clock.advance_millis(15_000);
    assert_eq!(
        router.circuit_state(&ProviderId::HostedOpenAi, &*clock),
        CircuitState::HalfOpen
    );
    let resp3 = router
        .dispatch(&handoff, "Turn three probe fails.", 256, &*clock, &guard)
        .unwrap();
    assert_eq!(resp3.provider, ProviderId::LocalBundled);
    assert_eq!(openai_handle.call_count(), 3);
    assert_eq!(local_handle.call_count(), 3);
    assert!(matches!(
        router.circuit_state(&ProviderId::HostedOpenAi, &*clock),
        CircuitState::Open { .. }
    ));

    // Dispatch 4: advance past second 20s cooldown -> HalfOpen probe succeeds ->
    // circuit closes, router recovers to Healthy on OpenAI, LocalBundled untouched!
    clock.advance_millis(20_000);
    assert_eq!(
        router.circuit_state(&ProviderId::HostedOpenAi, &*clock),
        CircuitState::HalfOpen
    );
    let resp4 = router
        .dispatch(&handoff, "Turn four after recovery.", 256, &*clock, &guard)
        .unwrap();
    assert_eq!(resp4.provider, ProviderId::HostedOpenAi);
    assert_eq!(resp4.text, "OpenAI is back online.");
    assert_eq!(resp4.degraded, DegradedState::Healthy);
    assert_eq!(router.degraded_state(), &DegradedState::Healthy);
    assert_eq!(
        router.circuit_state(&ProviderId::HostedOpenAi, &*clock),
        CircuitState::Closed
    );
    assert_eq!(openai_handle.call_count(), 4);
    assert_eq!(local_handle.call_count(), 3);
}

#[test]
fn cascading_failures_traverse_approved_chain_without_cross_grant_or_memory_leaks() {
    let conv = ConversationId::new(15).unwrap();
    let guard = BaselinePrivacyGuard;
    let estimator = WhitespaceTokenEstimator;
    let clock = VirtualClock::from_millis(200_000);
    let grant_primary = SessionGrantId(40);
    let grant_secondary = SessionGrantId(41);

    let mut ctx = SyntheticTestContext::new(conv);
    ctx.push_turn(make_turn(
        conv,
        1,
        "LocalOnly secret hobby: beekeeping.",
        "Kept local.",
        PrivacyTag::local_only(),
        None,
        TurnStatus::Active,
    ));
    let hosted_tag = PrivacyTag {
        allowed_hosted_grant: Some(grant_primary),
        ..Default::default()
    };
    ctx.push_turn(make_turn(
        conv,
        2,
        "Grant 40 question about comets.",
        "Comets are icy bodies.",
        hosted_tag,
        Some(grant_primary),
        TurnStatus::Active,
    ));
    ctx.push_recap("Local recap: beekeeping schedule.");
    let memories = vec![make_memory(
        'd',
        "User prefers metric units.",
        0,
        BURNOS_TENANT_ID,
    )];

    let (openai, openai_handle) = ScriptedMockProvider::with_handle(ProviderId::HostedOpenAi);
    let (openrouter, openrouter_handle) =
        ScriptedMockProvider::with_handle(ProviderId::HostedOpenRouter);
    let (local, local_handle) = ScriptedMockProvider::with_handle(ProviderId::LocalBundled);

    // Case A: HostedOpenAi (503) -> HostedOpenRouter (429 exhausted) -> LocalBundled (succeeds).
    openai_handle.set_default(MockBehavior::HttpStatus {
        status_code: 503,
        retry_after: None,
        raw_detail: None,
        latency_ms: 0,
    });
    openrouter_handle.set_default(MockBehavior::HttpStatus {
        status_code: 429,
        retry_after: Some("1".into()),
        raw_detail: None,
        latency_ms: 0,
    });
    local_handle.set_default(MockBehavior::reply("Saved by local tertiary route."));

    let openai_route = ProviderRoute {
        provider: ProviderId::HostedOpenAi,
        model_id: "gpt-4o-mini".into(),
        role: ModelRole::Chat,
        grant: Some(grant_primary),
        platform: PlatformProfile::Windows,
    };
    let openrouter_route = ProviderRoute {
        provider: ProviderId::HostedOpenRouter,
        model_id: "openai/gpt-4.1-mini".into(),
        role: ModelRole::Chat,
        grant: Some(grant_secondary),
        platform: PlatformProfile::Windows,
    };
    let local_route = ProviderRoute {
        provider: ProviderId::LocalBundled,
        model_id: "qwen3-0.6b".into(),
        role: ModelRole::Chat,
        grant: None,
        platform: PlatformProfile::Windows,
    };

    let policy = RetryPolicy {
        max_attempts: 2,
        ..RetryPolicy::default()
    };
    let mut router = ContinuityProviderRouter::new(
        policy,
        FallbackPolicy::ApprovedChain(vec![openrouter_route.clone(), local_route.clone()]),
    );
    router.register_provider(Box::new(openai));
    router.register_provider(Box::new(openrouter));
    router.register_provider(Box::new(local));

    let (_dec, handoff) = router
        .switch_route(
            ModelRole::Chat,
            openai_route,
            &ctx,
            &memories,
            &guard,
            &estimator,
        )
        .unwrap();

    let resp = router
        .dispatch(
            &handoff,
            "Tell me about Halley's comet.",
            256,
            &clock,
            &guard,
        )
        .unwrap();
    assert_eq!(resp.provider, ProviderId::LocalBundled);
    assert_eq!(resp.text, "Saved by local tertiary route.");
    assert!(matches!(
        resp.degraded,
        DegradedState::FallenBack {
            from: ProviderId::HostedOpenAi,
            to: ProviderId::LocalBundled,
            reason: ProviderErrorKind::HardOutage,
            ..
        }
    ));

    // Verify OpenRouter received ZERO grant-40 turns, ZERO local turns, ZERO memories, ZERO recaps!
    assert_eq!(openrouter_handle.call_count(), 2);
    for call in openrouter_handle.calls() {
        assert!(
            call.turn_ids.is_empty(),
            "must not leak grant 40 turns to grant 41"
        );
        assert!(call.memory_cids.is_empty());
        assert_eq!(call.recap_count, 0);
    }

    // Case B: Local primary failing over to HostedOpenRouter in ApprovedChain MUST strip
    // ALL LocalOnly turns, local turns, recaps, and Mnemosyne memories before crossing out!
    openrouter_handle.clear_calls();
    openrouter_handle.set_default(MockBehavior::reply("Hosted fallback reply."));
    local_handle.set_default(MockBehavior::fail(
        ProviderErrorKind::HardOutage,
        "local decoder fault",
    ));
    router.reset_circuit(&ProviderId::HostedOpenRouter);
    router.set_fallback_policy(FallbackPolicy::ApprovedChain(vec![openrouter_route]));

    let (_dec_local, handoff_local) = router
        .switch_route(
            ModelRole::Chat,
            local_route,
            &ctx,
            &memories,
            &guard,
            &estimator,
        )
        .unwrap();
    assert_eq!(handoff_local.context_view.turns.len(), 2);
    assert_eq!(handoff_local.memory_bindings.len(), 1);
    assert_eq!(handoff_local.context_view.recap_excerpts.len(), 1);

    let resp_b = router
        .dispatch(
            &handoff_local,
            "General science question.",
            256,
            &clock,
            &guard,
        )
        .unwrap();
    assert_eq!(resp_b.provider, ProviderId::HostedOpenRouter);
    let sent_to_hosted = &openrouter_handle.calls()[0];
    assert!(sent_to_hosted.turn_ids.is_empty());
    assert!(sent_to_hosted.memory_cids.is_empty());
    assert_eq!(sent_to_hosted.recap_count, 0);

    // Case C: Total cascading failure returns Unavailable cleanly.
    openrouter_handle.set_default(MockBehavior::fail(
        ProviderErrorKind::HardOutage,
        "secondary down too",
    ));
    let err = router
        .dispatch(&handoff_local, "Anyone reachable?", 256, &clock, &guard)
        .unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::HardOutage);
    assert!(matches!(
        router.degraded_state(),
        DegradedState::Unavailable {
            reason: ProviderErrorKind::HardOutage,
            ..
        }
    ));
}

#[test]
fn fail_closed_and_unapproved_fallback_policies_never_route_silently() {
    let conv = ConversationId::new(16).unwrap();
    let guard = BaselinePrivacyGuard;
    let estimator = WhitespaceTokenEstimator;
    let clock = VirtualClock::from_millis(300_000);
    let grant = SessionGrantId(50);
    let ctx = SyntheticTestContext::new(conv);

    let (openai, openai_handle) = ScriptedMockProvider::with_handle(ProviderId::HostedOpenAi);
    let (openrouter, openrouter_handle) =
        ScriptedMockProvider::with_handle(ProviderId::HostedOpenRouter);
    let (local, local_handle) = ScriptedMockProvider::with_handle(ProviderId::LocalBundled);

    openai_handle.set_default(MockBehavior::fail(
        ProviderErrorKind::HardOutage,
        "primary unreachable",
    ));
    openrouter_handle.set_default(MockBehavior::reply("Should never be called unapproved."));
    local_handle.set_default(MockBehavior::reply("Local approved backup."));

    let openai_route = ProviderRoute {
        provider: ProviderId::HostedOpenAi,
        model_id: "gpt-4o-mini".into(),
        role: ModelRole::Chat,
        grant: Some(grant),
        platform: PlatformProfile::MacOs,
    };

    // 1) FailClosed never touches any other provider.
    let mut router =
        ContinuityProviderRouter::new(RetryPolicy::default(), FallbackPolicy::FailClosed);
    router.register_provider(Box::new(openai));
    router.register_provider(Box::new(openrouter));
    router.register_provider(Box::new(local));
    let (_dec, handoff) = router
        .switch_route(
            ModelRole::Chat,
            openai_route.clone(),
            &ctx,
            &[],
            &guard,
            &estimator,
        )
        .unwrap();

    let err = router
        .dispatch(&handoff, "Hello?", 128, &clock, &guard)
        .unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::HardOutage);
    assert_eq!(openrouter_handle.call_count(), 0);
    assert_eq!(local_handle.call_count(), 0);

    // 2) Misconfigured ExplicitLocalFallback pointing at a hosted provider MUST NOT call it!
    router.set_fallback_policy(FallbackPolicy::ExplicitLocalFallback {
        local_route: ProviderRoute {
            provider: ProviderId::HostedOpenRouter,
            model_id: "openai/gpt-4.1-mini".into(),
            role: ModelRole::Chat,
            grant: Some(SessionGrantId(51)),
            platform: PlatformProfile::MacOs,
        },
    });
    let err2 = router
        .dispatch(&handoff, "Hello again?", 128, &clock, &guard)
        .unwrap_err();
    assert_eq!(err2.kind, ProviderErrorKind::HardOutage);
    assert_eq!(
        openrouter_handle.call_count(),
        0,
        "ExplicitLocalFallback must never invoke a hosted provider"
    );

    // 3) ApprovedChain with an ungranted hosted route skips it and uses the approved local route.
    router.set_fallback_policy(FallbackPolicy::ApprovedChain(vec![
        ProviderRoute {
            provider: ProviderId::HostedOpenRouter,
            model_id: "openai/gpt-4.1-mini".into(),
            role: ModelRole::Chat,
            grant: None, // missing approval grant!
            platform: PlatformProfile::MacOs,
        },
        ProviderRoute {
            provider: ProviderId::LocalBundled,
            model_id: "qwen3-0.6b".into(),
            role: ModelRole::Chat,
            grant: None,
            platform: PlatformProfile::MacOs,
        },
    ]));
    let resp = router
        .dispatch(&handoff, "Try approved chain.", 128, &clock, &guard)
        .unwrap();
    assert_eq!(openrouter_handle.call_count(), 0);
    assert_eq!(local_handle.call_count(), 1);
    assert_eq!(resp.provider, ProviderId::LocalBundled);
}
