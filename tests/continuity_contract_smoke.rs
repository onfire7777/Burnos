//! Contract smoke tests verifying that all reconciliation boundaries, shared types,
//! privacy guards, cross-platform helpers, and downstream trait stubs compile and
//! enforce core BurnOS invariants offline with zero external dependencies.

use burnos::continuity::context::{InMemoryContextPersistence, StubContextWindow};
use burnos::continuity::mnemosyne::{StubMnemosyneAdapter, StubSyntheticTransport};
use burnos::continuity::orchestrator::ContinuityOrchestrator;
use burnos::continuity::provider::StubProviderRouter;
use burnos::continuity::traits::REQUIRED_CORE_MEMORY_TOOLS;
use burnos::continuity::{
    BaselinePrivacyGuard, Clock, ContextError, ContextMode, ContextPersistence, ContextSnapshot,
    ConversationId, ExportTarget, FallbackPolicy, LocalContextWindow, MemoryCid, MemoryError,
    MnemosyneAdapter, ModelRole, ObservationId, PlatformProfile, PrivacyDecision, PrivacyGuard,
    ProviderContinuityRouter, ProviderId, ProviderRoute, RetryPolicy, SensitivityReason,
    SessionGrantId, TurnId, VirtualClock, WhitespaceTokenEstimator,
};

#[test]
fn shared_ids_and_platform_profiles_enforce_burnos_invariants() {
    assert!(ConversationId::new(0).is_none());
    let conv = ConversationId::new(7).unwrap();
    assert_eq!(conv.mnemosyne_session_id(), "voice-7");

    let obs = ObservationId::for_turn(conv, TurnId(3), 2);
    assert_eq!(obs.0, "burnos-voice-7-3-2");

    let valid_cid = "a".repeat(64);
    let cid = MemoryCid::parse(valid_cid).unwrap();
    assert_eq!(cid.short(), "aaaaaaaaaaaa");
    assert!(MemoryCid::parse("too-short").is_err());
    assert!(MemoryCid::parse("g".repeat(64)).is_err());

    assert_eq!(PlatformProfile::MacOs.line_ending(), "\n");
    assert_eq!(PlatformProfile::Windows.line_ending(), "\r\n");
    assert_eq!(
        PlatformProfile::normalize_relative_key(r"sessions\voice-7\snapshot.json").as_deref(),
        Some("sessions/voice-7/snapshot.json")
    );
    assert!(PlatformProfile::normalize_relative_key("../escape").is_none());
    assert!(PlatformProfile::normalize_relative_key(r"C:\abs\path").is_none());
    assert!(PlatformProfile::normalize_relative_key("/etc/passwd").is_none());
}

#[test]
fn virtual_clock_and_snapshot_checksum_are_deterministic() {
    let clock = VirtualClock::from_secs(1_700_000_000);
    assert_eq!(clock.now_secs(), 1_700_000_000);
    assert_eq!(clock.advance_millis(2_500), 1_700_000_002_500);
    assert_eq!(clock.now_secs(), 1_700_000_002);

    let conv = ConversationId::new(1).unwrap();
    let mut store = InMemoryContextPersistence::new();
    let snap = ContextSnapshot::new(PlatformProfile::Windows, b"v1-synthetic-state".to_vec());
    assert!(snap.verify().is_ok());
    store.save_snapshot(conv, &snap).unwrap();
    assert_eq!(store.load_snapshot(conv).unwrap(), Some(snap.clone()));

    let mut tampered = snap;
    tampered.payload[0] ^= 0xff;
    assert!(matches!(
        tampered.verify(),
        Err(ContextError::CorruptSnapshot(_))
    ));
    assert!(store.save_snapshot(conv, &tampered).is_err());
}

#[test]
fn baseline_privacy_guard_closes_codex_sensitive_split() {
    let guard = BaselinePrivacyGuard;
    let grant = SessionGrantId(9);

    // Ordinary text passes all targets.
    assert_eq!(
        guard.inspect(
            "My synthetic notebook is cobalt blue.",
            ExportTarget::MnemosyneStore
        ),
        PrivacyDecision::Allow
    );

    // Patterns caught by scrub.rs that harness::sensitive() previously missed:
    let cases = [
        ("AKIAIOSFODNN7EXAMPLE", SensitivityReason::ApiKeyPattern),
        (
            "postgres://alice:syntheticpass@localhost:5432/db",
            SensitivityReason::UrlCredentials,
        ),
        (
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJzeW50aCJ9.signature12345",
            SensitivityReason::JwtToken,
        ),
        (
            "API_\x1b[31mKEY\x1b[0m=synthetic-secret",
            SensitivityReason::AnsiObfuscatedSecret,
        ),
        (
            "my password is fictional-value",
            SensitivityReason::SpokenSecretPhrase,
        ),
        (
            "-----BEGIN RSA PRIVATE KEY-----",
            SensitivityReason::PrivateKeyBlock,
        ),
    ];

    for (sample, expected) in cases {
        assert_eq!(guard.detect_sensitivity(sample), Some(expected), "{sample}");
        assert!(matches!(
            guard.inspect(sample, ExportTarget::HostedProvider { grant }),
            PrivacyDecision::Block { .. }
        ));
        assert!(matches!(
            guard.inspect(sample, ExportTarget::MnemosyneStore),
            PrivacyDecision::Block { .. }
        ));
        assert_eq!(
            guard.redact_for_diagnostics(sample),
            BaselinePrivacyGuard::REDACTED_PLACEHOLDER
        );
    }
}

#[test]
fn downstream_stubs_wire_into_orchestrator_and_enforce_scope_boundaries() {
    let conv = ConversationId::new(42).unwrap();
    let context = StubContextWindow::new(conv, ContextMode::Standard);
    let mut memory = StubMnemosyneAdapter::new(StubSyntheticTransport::default());
    let mut router = StubProviderRouter::new(RetryPolicy::default(), FallbackPolicy::FailClosed);

    // Handshake verifies pinned Mnemosyne 1.7.0+89d3488b and excludes out-of-scope skills tools.
    let info = memory.verify_handshake().unwrap();
    assert_eq!(
        info.advertised_tools.len(),
        REQUIRED_CORE_MEMORY_TOOLS.len()
    );
    assert!(
        !info
            .advertised_tools
            .iter()
            .any(|t| t.starts_with("skill_") || t == "framework_import")
    );

    // Default fallback policy is strictly FailClosed (no silent unrequested fallback).
    assert_eq!(*router.fallback_policy(), FallbackPolicy::FailClosed);
    router.revoke_session_grants();
    assert_eq!(router.generation(), 1);
    assert!(router.active_route(ModelRole::Chat).is_none());

    // All three downstream traits compose cleanly in the integration seam.
    let mut orch = ContinuityOrchestrator::new(
        PlatformProfile::MacOs,
        context,
        memory,
        router,
        BaselinePrivacyGuard,
        WhitespaceTokenEstimator,
    );
    assert_eq!(orch.context.conversation_id(), conv);
    assert_eq!(orch.context.budget().max_active_turns, 16);
    assert!(matches!(
        orch.memory
            .save_explicit("synthetic fact", conv, &orch.guard),
        Err(MemoryError::Unimplemented(_))
    ));
    let route = ProviderRoute {
        provider: ProviderId::LocalBundled,
        model_id: "qwen3-0.6b".into(),
        role: ModelRole::Chat,
        grant: None,
        platform: PlatformProfile::MacOs,
    };
    assert!(!route.provider.is_hosted());
}

#[test]
fn mnemosyne_handshake_rejects_version_drift_and_missing_core_tools() {
    use burnos::continuity::{
        MnemosyneRequest, MnemosyneResponse, MnemosyneServerInfo, MnemosyneTransport,
    };

    struct DriftTransport(MnemosyneServerInfo);
    impl MnemosyneTransport for DriftTransport {
        fn server_info(&self) -> Result<MnemosyneServerInfo, MemoryError> {
            Ok(self.0.clone())
        }
        fn send(
            &mut self,
            _request: MnemosyneRequest,
            _timeout_ms: u64,
        ) -> Result<MnemosyneResponse, MemoryError> {
            Err(MemoryError::Unavailable("synthetic".into()))
        }
    }

    let bad_version = DriftTransport(MnemosyneServerInfo {
        name: "mnemosyne-memory".into(),
        version: "1.6.1".into(),
        protocol_version: "2025-11-25".into(),
        advertised_tools: REQUIRED_CORE_MEMORY_TOOLS
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
    });
    let mut adapter = StubMnemosyneAdapter::new(bad_version);
    assert!(matches!(
        adapter.verify_handshake(),
        Err(MemoryError::VersionMismatch { .. })
    ));

    let missing_tool = DriftTransport(MnemosyneServerInfo {
        name: "mnemosyne-memory".into(),
        version: "1.7.0+89d3488b".into(),
        protocol_version: "2025-11-25".into(),
        advertised_tools: REQUIRED_CORE_MEMORY_TOOLS
            .iter()
            .copied()
            .filter(|t| *t != "supersede")
            .map(str::to_owned)
            .collect(),
    });
    let mut adapter = StubMnemosyneAdapter::new(missing_tool);
    assert!(matches!(
        adapter.verify_handshake(),
        Err(MemoryError::MissingRequiredTools(ref tools)) if tools == &["supersede"]
    ));
}

#[test]
fn provider_error_retryability_and_benign_voice_privacy_checks() {
    use burnos::continuity::ProviderErrorKind;

    assert!(
        ProviderErrorKind::TransientRateLimit {
            retry_after_ms: Some(500)
        }
        .is_retryable()
    );
    assert!(ProviderErrorKind::TransientTimeout.is_retryable());
    for non_retryable in [
        ProviderErrorKind::HardOutage,
        ProviderErrorKind::AuthDenied,
        ProviderErrorKind::BillingExhausted,
        ProviderErrorKind::CapabilityMismatch,
        ProviderErrorKind::PrivacyBlocked,
        ProviderErrorKind::MalformedStream,
        ProviderErrorKind::RedirectRefused,
        ProviderErrorKind::Cancelled,
    ] {
        assert!(!non_retryable.is_retryable(), "{non_retryable:?}");
    }

    let guard = BaselinePrivacyGuard;
    for benign in [
        "I prefer mountain bikes and Earl Grey tea.",
        "Remember that my workshop is called Cedar Circle.",
        "Switch to the local model for this chat.",
        "The key to this song is D minor.",
    ] {
        assert_eq!(guard.detect_sensitivity(benign), None, "{benign}");
    }
    for secret in [
        "sk-1234567890abcdef",
        "ghp_1234567890abcdef",
        "xoxb-1234567890abcdef",
        "Authorization: Bearer synthetic-token-value",
        "Cookie: session=synthetic",
    ] {
        assert!(guard.detect_sensitivity(secret).is_some(), "{secret}");
    }
}
