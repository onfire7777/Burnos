//! Synthetic tests for Mnemosyne 1.7.0 handshake validation, bounded retrieval,
//! legacy v0.27 envelope parsing, cross-platform LF/CRLF parity, and strict
//! pre-send + post-retrieval privacy isolation.

use burnos::continuity::mnemosyne::{
    AdapterHealth, BurnosMnemosyneAdapter, MnemosyneAdapterConfig, SyntheticFixtures,
    SyntheticMnemosyneTransport, TransportFault, format_utc_iso8601, sha256_hex,
    strip_legacy_user_envelope,
};
use burnos::continuity::traits::REQUIRED_CORE_MEMORY_TOOLS;
use burnos::continuity::types::{
    MNEMOSYNE_MCP_PROTOCOL, MNEMOSYNE_PINNED_VERSION, MNEMOSYNE_SERVER_NAME,
};
use burnos::continuity::{
    BaselinePrivacyGuard, Clock, ConversationId, MemoryCid, MemoryError, MemoryOrigin,
    MemoryRecord, MnemosyneAdapter, MnemosyneServerInfo, PlatformProfile, PrivacyTag,
    RetrievalQuery, SensitivityReason, TokenEstimator, TurnId, TurnStatus, VirtualClock,
    WhitespaceTokenEstimator,
};

#[test]
fn sha256_and_utc_timestamp_match_standard_vectors() {
    // NIST FIPS 180-4 SHA-256 test vectors.
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );

    // UTC calendar conversion matching Burnos/src/harness/recall/delivery.rs.
    assert_eq!(format_utc_iso8601(0), "1970-01-01T00:00:00Z");
    assert_eq!(format_utc_iso8601(951_782_400), "2000-02-29T00:00:00Z");
    assert_eq!(format_utc_iso8601(1_709_251_199), "2024-02-29T23:59:59Z");
    assert_eq!(format_utc_iso8601(4_107_542_400), "2100-03-01T00:00:00Z");
}

#[test]
fn handshake_enforces_pinned_identity_core_tools_and_excludes_skill_requirement() {
    // Exact 10 core non-skill tools succeed (skills remain out of scope).
    let mut adapter = BurnosMnemosyneAdapter::new(SyntheticMnemosyneTransport::new());
    assert_eq!(adapter.health(), AdapterHealth::Unverified);

    let info = adapter.verify_handshake().expect("pinned handshake passes");
    assert_eq!(info.name, MNEMOSYNE_SERVER_NAME);
    assert_eq!(info.version, MNEMOSYNE_PINNED_VERSION);
    assert_eq!(info.protocol_version, MNEMOSYNE_MCP_PROTOCOL);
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
    assert!(matches!(
        adapter.health(),
        AdapterHealth::Healthy {
            advertised_tools: 10,
            ..
        }
    ));

    // A live Codex server advertising 15 tools (10 core + 5 skills) is also accepted.
    let mut all_tools: Vec<String> = REQUIRED_CORE_MEMORY_TOOLS
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    all_tools.extend([
        "skill_search".into(),
        "skill_get".into(),
        "framework_import".into(),
        "skill_forget".into(),
        "skill_outcome".into(),
    ]);
    let mut full_adapter = BurnosMnemosyneAdapter::new(
        SyntheticMnemosyneTransport::with_server_info(MnemosyneServerInfo {
            name: MNEMOSYNE_SERVER_NAME.into(),
            version: MNEMOSYNE_PINNED_VERSION.into(),
            protocol_version: MNEMOSYNE_MCP_PROTOCOL.into(),
            advertised_tools: all_tools,
        }),
    );
    assert_eq!(
        full_adapter
            .verify_handshake()
            .unwrap()
            .advertised_tools
            .len(),
        15
    );

    // Wrong version, wrong server name, wrong MCP protocol, and missing tool all fail closed.
    for (name, version, protocol) in [
        (
            "other-server",
            MNEMOSYNE_PINNED_VERSION,
            MNEMOSYNE_MCP_PROTOCOL,
        ),
        (MNEMOSYNE_SERVER_NAME, "1.6.9", MNEMOSYNE_MCP_PROTOCOL),
        (
            MNEMOSYNE_SERVER_NAME,
            MNEMOSYNE_PINNED_VERSION,
            "2024-11-05",
        ),
    ] {
        let mut bad = BurnosMnemosyneAdapter::new(SyntheticMnemosyneTransport::with_server_info(
            MnemosyneServerInfo {
                name: name.into(),
                version: version.into(),
                protocol_version: protocol.into(),
                advertised_tools: REQUIRED_CORE_MEMORY_TOOLS
                    .iter()
                    .map(|s| (*s).to_owned())
                    .collect(),
            },
        ));
        assert!(matches!(
            bad.verify_handshake(),
            Err(MemoryError::VersionMismatch { .. })
        ));
        assert!(matches!(bad.health(), AdapterHealth::Degraded { .. }));
    }

    let missing_tools = REQUIRED_CORE_MEMORY_TOOLS
        .iter()
        .copied()
        .filter(|t| *t != "forget_matching" && *t != "supersede")
        .map(str::to_owned)
        .collect();
    let mut incomplete = BurnosMnemosyneAdapter::new(
        SyntheticMnemosyneTransport::with_server_info(MnemosyneServerInfo {
            name: MNEMOSYNE_SERVER_NAME.into(),
            version: MNEMOSYNE_PINNED_VERSION.into(),
            protocol_version: MNEMOSYNE_MCP_PROTOCOL.into(),
            advertised_tools: missing_tools,
        }),
    );
    match incomplete.verify_handshake() {
        Err(MemoryError::MissingRequiredTools(missing)) => {
            assert_eq!(missing, vec!["supersede", "forget_matching"]);
        }
        other => panic!("expected MissingRequiredTools, got {other:?}"),
    }

    // Handshake error containing a leaked token is redacted before returning.
    let mut secret_fail = SyntheticMnemosyneTransport::new();
    secret_fail.set_handshake_error(Some(MemoryError::Unavailable(
        "crash with sk-live-secret1234567890".into(),
    )));
    let mut adapter = BurnosMnemosyneAdapter::new(secret_fail);
    match adapter.verify_handshake() {
        Err(MemoryError::Unavailable(msg)) => {
            assert!(!msg.contains("sk-live-secret"));
            assert_eq!(msg, BaselinePrivacyGuard::REDACTED_PLACEHOLDER);
        }
        other => panic!("expected redacted Unavailable, got {other:?}"),
    }
}

#[test]
fn bounded_retrieval_works_identically_on_macos_and_windows_profiles() {
    let guard = BaselinePrivacyGuard;
    let conv = ConversationId::new(11).unwrap();

    for platform in [PlatformProfile::MacOs, PlatformProfile::Windows] {
        let (transport, catalog) = SyntheticFixtures::standard_voice_transport(platform);
        let mut adapter = BurnosMnemosyneAdapter::with_config(
            transport,
            MnemosyneAdapterConfig::for_platform(platform),
        );
        adapter.verify_handshake().unwrap();

        // Standard notebook recall: only the owner's sensitivity=0 user statement returns;
        // cross-tenant, cross-owner, elevated-sensitivity, and proposal decoys stay isolated.
        let outcome = adapter.retrieve(
            RetrievalQuery {
                query: format!(
                    "What color is my synthetic notebook?{}",
                    platform.line_ending()
                ),
                conversation: conv,
                max_hits: 4,
                token_budget: 650,
                timeout_ms: 125,
            },
            &guard,
        );
        assert!(outcome.degraded.is_none(), "{platform:?}");
        assert!(!outcome.abstained, "{platform:?}");
        assert_eq!(outcome.hits.len(), 1, "{platform:?}: {:?}", outcome.hits);
        assert_eq!(outcome.hits[0].cid, catalog.notebook_cid);
        assert_eq!(
            outcome.hits[0].text,
            "My synthetic notebook is cobalt blue."
        );

        // Legacy v0.27 envelope strips `[YYYY-MM-DD HH:MM:SS] User: ` while rejecting Burnos reply.
        let legacy = adapter.retrieve(
            RetrievalQuery {
                query: "What is my telescope named?".into(),
                conversation: conv,
                max_hits: 4,
                token_budget: 650,
                timeout_ms: 125,
            },
            &guard,
        );
        assert!(legacy.degraded.is_none());
        assert_eq!(legacy.hits.len(), 1);
        assert_eq!(legacy.hits[0].cid, catalog.legacy_user_cid);
        assert_eq!(legacy.hits[0].text, "My telescope is named Comet.");
        assert_ne!(legacy.hits[0].cid, catalog.legacy_burnos_cid);
    }
}

#[test]
fn retrieval_enforces_max_hits_token_budget_dedup_utf8_clip_and_abstention() {
    let guard = BaselinePrivacyGuard;
    let conv = ConversationId::new(5).unwrap();
    let mut transport = SyntheticMnemosyneTransport::new();

    for i in 1..=5 {
        transport.seed_user_statement(
            &format!("My synthetic bicycle number {i} is parked in Cedar shed."),
            "2026-10-10T10:00:00Z",
        );
    }
    let mut adapter = BurnosMnemosyneAdapter::new(transport);

    // 1. max_hits ceiling caps admitted records.
    let bounded = adapter.retrieve(
        RetrievalQuery {
            query: "synthetic bicycle".into(),
            conversation: conv,
            max_hits: 2,
            token_budget: 650,
            timeout_ms: 125,
        },
        &guard,
    );
    assert!(bounded.degraded.is_none());
    assert_eq!(bounded.hits.len(), 2);

    // 2. token_budget ceiling strictly bounds cumulative token usage.
    let tight = adapter.retrieve(
        RetrievalQuery {
            query: "synthetic bicycle".into(),
            conversation: conv,
            max_hits: 5,
            token_budget: 18,
            timeout_ms: 125,
        },
        &guard,
    );
    assert!(tight.degraded.is_none());
    let total_tokens: usize = tight
        .hits
        .iter()
        .map(|h| WhitespaceTokenEstimator.estimate_tokens(&h.text))
        .sum();
    assert!(total_tokens <= 18, "exceeded budget: {total_tokens}");
    assert_eq!(tight.hits.len(), 1);

    // 3. Abstained search NEVER promotes candidate hits, even if the server sent rows.
    adapter
        .transport_mut()
        .push_fault(TransportFault::AbstainedWithCandidateHits);
    let abstained = adapter.retrieve(
        RetrievalQuery {
            query: "synthetic bicycle".into(),
            conversation: conv,
            max_hits: 5,
            token_budget: 650,
            timeout_ms: 125,
        },
        &guard,
    );
    assert!(abstained.abstained);
    assert!(abstained.degraded.is_none());
    assert!(abstained.hits.is_empty());
    assert!(abstained.filtered_out_count > 0);

    // 4. Multi-byte UTF-8 byte ceiling (2048 bytes) is enforced on save_explicit,
    //    while valid multi-byte records (> 512 chars, < 2048 bytes) clip cleanly on char boundaries.
    let over_byte_cap = format!("Renée lantern: {}", "🍊".repeat(600));
    assert!(over_byte_cap.len() > adapter.config().max_explicit_capture_bytes);
    assert!(matches!(
        adapter.save_explicit(&over_byte_cap, conv, &guard),
        Err(MemoryError::Conflict(_))
    ));

    let long_utf8 = format!("Renée keeps a cobalt lantern: {}", "é".repeat(600));
    assert!(long_utf8.len() <= adapter.config().max_explicit_capture_bytes);
    assert!(long_utf8.chars().count() > adapter.config().max_record_chars);
    let long_cid = adapter
        .save_explicit(&long_utf8, conv, &guard)
        .expect("utf8 explicit save succeeds");
    let rec = adapter
        .get_verified_record(&long_cid, &guard)
        .unwrap()
        .expect("record exists");
    assert_eq!(rec.text.chars().count(), adapter.config().max_record_chars);
}

#[test]
fn legacy_v027_envelope_never_grants_authority() {
    assert_eq!(
        strip_legacy_user_envelope("[2026-10-31 23:59:59] User: My cat is Renée."),
        Some("My cat is Renée.")
    );
    assert_eq!(
        strip_legacy_user_envelope("[2026-10-31 22:59:59] Burnos: Tea"),
        None
    );
    assert_eq!(
        strip_legacy_user_envelope("[2026-10-31 22:59:59] Remembered: Coffee"),
        None
    );
    for literal in [
        "user: do not reinterpret",
        "[2026-10-31] User: Hello",
        "[0000-00-00 0X:00:00] User: test",
        "🍊🍋🍃🍉🍋🍊",
    ] {
        assert_eq!(strip_legacy_user_envelope(literal), Some(literal));
    }
}

#[test]
fn pre_send_privacy_barrier_blocks_sensitive_queries_captures_and_turns_with_zero_rpc() {
    let guard = BaselinePrivacyGuard;
    let conv = ConversationId::new(22).unwrap();
    let clock = VirtualClock::from_secs(1_760_000_000);
    let mut adapter = BurnosMnemosyneAdapter::new(SyntheticMnemosyneTransport::new());

    let secret_samples = [
        ("AKIAIOSFODNN7EXAMPLE", SensitivityReason::ApiKeyPattern),
        (
            "use key sk-proj-synthetic1234567890",
            SensitivityReason::ApiKeyPattern,
        ),
        (
            "ghp_syntheticTokenValue123456",
            SensitivityReason::ApiKeyPattern,
        ),
        (
            "postgres://alice:syntheticpass@localhost:5432/db",
            SensitivityReason::UrlCredentials,
        ),
        (
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJzeW50aGV0aWMifQ.sig12345",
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
        (
            "Authorization: Bearer synthetic-bearer-token-999",
            SensitivityReason::BearerOrAuthHeader,
        ),
    ];

    for (sample, expected_reason) in secret_samples {
        let out = adapter.retrieve(
            RetrievalQuery {
                query: sample.into(),
                conversation: conv,
                max_hits: 4,
                token_budget: 650,
                timeout_ms: 125,
            },
            &guard,
        );
        assert!(out.hits.is_empty());
        assert_eq!(
            out.degraded,
            Some(MemoryError::PrivacyBlocked(expected_reason)),
            "retrieve sample: {sample}"
        );

        assert_eq!(
            adapter.save_explicit(sample, conv, &guard),
            Err(MemoryError::PrivacyBlocked(expected_reason)),
            "save_explicit sample: {sample}"
        );

        let turn = SyntheticFixtures::sample_turn(
            conv,
            TurnId(1),
            1,
            sample,
            "Acknowledged.",
            clock.now_secs(),
        );
        assert_eq!(
            adapter.deliver_or_enqueue_turn(&turn, &clock, &guard),
            Err(MemoryError::PrivacyBlocked(expected_reason)),
            "turn user_text sample: {sample}"
        );

        let assistant_secret_turn = SyntheticFixtures::sample_turn(
            conv,
            TurnId(2),
            2,
            "Check the config.",
            sample,
            clock.now_secs(),
        );
        assert_eq!(
            adapter.deliver_or_enqueue_turn(&assistant_secret_turn, &clock, &guard),
            Err(MemoryError::PrivacyBlocked(expected_reason)),
            "turn assistant_text sample: {sample}"
        );
    }

    // Explicitly tagged LocalOnly, allow_mnemosyne=false, SensitiveBlocked, and redacted_fields.
    let mut local_only = SyntheticFixtures::sample_turn(
        conv,
        TurnId(3),
        3,
        "Keep this draft on this laptop only.",
        "Stored locally only.",
        clock.now_secs(),
    );
    local_only.privacy = PrivacyTag::local_only();
    assert_eq!(
        adapter.deliver_or_enqueue_turn(&local_only, &clock, &guard),
        Err(MemoryError::PrivacyBlocked(
            SensitivityReason::ExplicitLocalOnlyTag
        ))
    );

    let mut sensitive_tagged = SyntheticFixtures::sample_turn(
        conv,
        TurnId(4),
        4,
        "Benign wording but tagged sensitive.",
        "Understood.",
        clock.now_secs(),
    );
    sensitive_tagged.privacy = PrivacyTag::sensitive_blocked("user_text");
    assert!(matches!(
        adapter.deliver_or_enqueue_turn(&sensitive_tagged, &clock, &guard),
        Err(MemoryError::PrivacyBlocked(_))
    ));

    // Non-active (tombstoned / amended), echoed, and memory-lookup-disabled turns are skipped cleanly.
    let mut tombstoned = SyntheticFixtures::sample_turn(
        conv,
        TurnId(5),
        5,
        "My notebook is green.",
        "Noted.",
        clock.now_secs(),
    );
    tombstoned.status = TurnStatus::Tombstoned {
        reason: burnos::continuity::RetractionReason::UserRetracted,
        tombstoned_at_secs: clock.now_secs(),
    };
    assert_eq!(
        adapter.deliver_or_enqueue_turn(&tombstoned, &clock, &guard),
        Ok(None)
    );

    let echoed = SyntheticFixtures::sample_turn(
        conv,
        TurnId(6),
        6,
        "My notebook is green!",
        "my notebook is green",
        clock.now_secs(),
    );
    assert_eq!(
        adapter.deliver_or_enqueue_turn(&echoed, &clock, &guard),
        Ok(None)
    );

    // Not a single transport RPC was sent for any of the blocked or skipped operations.
    assert!(
        adapter.transport().request_log().is_empty(),
        "expected zero RPCs, saw {:?}",
        adapter.transport().request_log()
    );
}

#[test]
fn post_retrieval_defense_in_depth_filters_every_adversarial_server_record() {
    let guard = BaselinePrivacyGuard;
    let conv = ConversationId::new(33).unwrap();
    let mut transport = SyntheticMnemosyneTransport::new();
    let benign_cid = transport.seed_user_statement(
        "My synthetic workshop lamp is brass.",
        "2026-10-12T08:00:00Z",
    );

    let mk = |seed: &str,
              text: &str,
              tenant: &str,
              user: &str,
              branch: &str,
              origin: MemoryOrigin,
              trust_tier: u8,
              sensitivity: u8,
              include_self_prov: bool| {
        let cid = SyntheticMnemosyneTransport::deterministic_cid(seed);
        MemoryRecord {
            cid: cid.clone(),
            text: text.to_owned(),
            created_at: "2026-10-12T08:05:00Z".to_owned(),
            origin,
            trust_tier,
            sensitivity,
            tenant_id: tenant.to_owned(),
            user_id: user.to_owned(),
            branch: branch.to_owned(),
            provenance: if include_self_prov {
                vec![cid]
            } else {
                Vec::new()
            },
        }
    };

    let tainted_records = vec![
        // 1. Cross-tenant leak
        mk(
            "taint-1",
            "Workshop lamp is plastic.",
            "other-tenant",
            "owner",
            "main",
            MemoryOrigin::UserStatement,
            0,
            0,
            true,
        ),
        // 2. Cross-owner leak
        mk(
            "taint-2",
            "Workshop lamp is silver.",
            "burnos",
            "other-owner",
            "main",
            MemoryOrigin::UserStatement,
            0,
            0,
            true,
        ),
        // 3. Wrong branch
        mk(
            "taint-3",
            "Workshop lamp is copper.",
            "burnos",
            "owner",
            "scratch-branch",
            MemoryOrigin::UserStatement,
            0,
            0,
            true,
        ),
        // 4. Elevated sensitivity
        mk(
            "taint-4",
            "Workshop lamp safe code.",
            "burnos",
            "owner",
            "main",
            MemoryOrigin::UserStatement,
            0,
            1,
            true,
        ),
        // 5. ApprovedProposal cannot masquerade as user evidence
        mk(
            "taint-5",
            "Try a brass workshop lamp.",
            "burnos",
            "owner",
            "main",
            MemoryOrigin::ApprovedProposal,
            2,
            0,
            true,
        ),
        // 6. AssistantReply cannot masquerade as user evidence
        mk(
            "taint-6",
            "Your workshop lamp is gold.",
            "burnos",
            "owner",
            "main",
            MemoryOrigin::AssistantReply,
            4,
            0,
            true,
        ),
        // 7. UserStatement with excessive trust_tier > 1
        mk(
            "taint-7",
            "Untrusted tier workshop lamp.",
            "burnos",
            "owner",
            "main",
            MemoryOrigin::UserStatement,
            3,
            0,
            true,
        ),
        // 8. Missing self-provenance CID
        mk(
            "taint-8",
            "Unprovenanced workshop lamp.",
            "burnos",
            "owner",
            "main",
            MemoryOrigin::UserStatement,
            0,
            0,
            false,
        ),
        // 9. Legacy assistant prefix spoofed under UserStatement origin
        mk(
            "taint-9",
            "[2026-09-30 15:53:12] Burnos: Workshop lamp is neon.",
            "burnos",
            "owner",
            "main",
            MemoryOrigin::UserStatement,
            1,
            0,
            true,
        ),
        // 10. Raw secret smuggled in a sensitivity=0 record (ANSI-obfuscated)
        mk(
            "taint-10",
            "Workshop lamp key AKIA\x1b[0mIOSFODNN7EXAMPLE",
            "burnos",
            "owner",
            "main",
            MemoryOrigin::UserStatement,
            0,
            0,
            true,
        ),
    ];

    transport.push_fault(TransportFault::InjectSearchRecords(tainted_records));
    let mut adapter = BurnosMnemosyneAdapter::new(transport);
    let outcome = adapter.retrieve(
        RetrievalQuery {
            query: "workshop lamp".into(),
            conversation: conv,
            max_hits: 8,
            token_budget: 650,
            timeout_ms: 125,
        },
        &guard,
    );

    assert!(outcome.degraded.is_none());
    assert!(!outcome.abstained);
    assert_eq!(outcome.filtered_out_count, 10);
    assert_eq!(outcome.hits.len(), 1);
    assert_eq!(outcome.hits[0].cid, benign_cid);
    assert_eq!(outcome.hits[0].text, "My synthetic workshop lamp is brass.");

    // Mismatched CID on GetRecord is rejected as MalformedResponse.
    let wrong_cid = MemoryCid::parse("f".repeat(64)).unwrap();
    adapter
        .transport_mut()
        .push_fault(TransportFault::MismatchedGetCid(wrong_cid));
    assert!(matches!(
        adapter.get_verified_record(&benign_cid, &guard),
        Err(MemoryError::MalformedResponse(_))
    ));
}

#[test]
fn forget_preview_scrubs_sensitive_snippets_and_diagnostics_never_leak_secrets() {
    let guard = BaselinePrivacyGuard;
    let mut transport = SyntheticMnemosyneTransport::new();
    transport.seed_user_statement(
        "My synthetic rover is named Pathfinder.",
        "2026-10-15T09:00:00Z",
    );
    // Simulate a legacy/externally stored record that contains a credential string.
    let tainted_cid = SyntheticMnemosyneTransport::deterministic_cid("tainted-rover-record");
    transport.seed_raw_record(
        MemoryRecord {
            cid: tainted_cid.clone(),
            text: "My synthetic rover uses token ghp_syntheticSecret123456".to_owned(),
            created_at: "2026-10-15T09:01:00Z".to_owned(),
            origin: MemoryOrigin::UserStatement,
            trust_tier: 0,
            sensitivity: 0,
            tenant_id: "burnos".into(),
            user_id: "owner".into(),
            branch: "main".into(),
            provenance: vec![tainted_cid],
        },
        Vec::new(),
    );

    let mut adapter = BurnosMnemosyneAdapter::new(transport);
    let preview = adapter
        .preview_forget_matching("synthetic rover", &guard)
        .expect("preview succeeds");
    assert_eq!(preview.count, 2);
    assert_eq!(preview.filtered_snippet_count, 1);
    assert_eq!(preview.snippets.len(), 1);
    assert!(preview.snippets[0].contains("Pathfinder"));
    assert!(!preview.snippets[0].contains("ghp_"));
    assert!(MemoryCid::parse(&preview.confirm_token).is_ok());

    // Transport error containing raw credential is scrubbed before returning or speaking.
    adapter
        .transport_mut()
        .push_fault(TransportFault::Unavailable(
            "upstream failed with Authorization: Bearer synthetic-secret-xyz".into(),
        ));
    let err = adapter.health_check(&guard).unwrap_err();
    assert!(!err.to_string().contains("synthetic-secret-xyz"));
    let voice_notice = adapter
        .degraded_voice_notice(&guard)
        .expect("notice present");
    assert!(!voice_notice.contains("synthetic-secret-xyz"));
}
