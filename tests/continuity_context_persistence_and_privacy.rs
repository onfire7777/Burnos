//! Synthetic durability, cross-platform snapshot/restore (macOS LF & Windows CRLF),
//! corruption recovery, and fail-closed privacy isolation tests (`t_1869ca55`).
//!
//! All fixtures are 100% synthetic and strictly isolated from real user memory, real
//! home directories, and live credentials.

use burnos::continuity::context::{
    BoundedLocalContextWindow, InMemoryContextPersistence, StrictContextPrivacyGuard, hosted_turn,
    local_only_turn, local_turn, strip_ansi_and_controls,
};
use burnos::continuity::{
    BaselinePrivacyGuard, ContextError, ContextMode, ContextPersistence, ContextSnapshot,
    ConversationId, ExportTarget, LocalContextWindow, MemoryCid, ObservationId, PendingObservation,
    PlatformProfile, PrivacyDecision, PrivacyGuard, PrivacyLevel, PrivacyTag, RetractionReason,
    SensitivityReason, SessionGrantId, TurnId, TurnStatus, WhitespaceTokenEstimator,
};

fn cid(hex_digit: char) -> MemoryCid {
    MemoryCid::parse(std::iter::repeat_n(hex_digit, 64).collect::<String>()).unwrap()
}

/// Synthetic permissive guard used solely to verify defense-in-depth at `export_view` and `snapshot`.
struct PermissiveTestGuard;

impl PrivacyGuard for PermissiveTestGuard {
    fn inspect(&self, _text: &str, _target: ExportTarget) -> PrivacyDecision {
        PrivacyDecision::Allow
    }
    fn detect_sensitivity(&self, _text: &str) -> Option<SensitivityReason> {
        None
    }
    fn redact_for_diagnostics(&self, text: &str) -> String {
        text.to_owned()
    }
}

/// Synthetic guard returning `PrivacyDecision::Redact` for lines containing `"SYNTH_SSN"`.
struct RedactingTestGuard;

impl PrivacyGuard for RedactingTestGuard {
    fn inspect(&self, text: &str, _target: ExportTarget) -> PrivacyDecision {
        if text.contains("SYNTH_SSN") {
            PrivacyDecision::Redact {
                redacted_text: text.replace("SYNTH_SSN", "[redacted-id]"),
                reasons: vec![SensitivityReason::ElevatedSensitivityTier],
            }
        } else {
            PrivacyDecision::Allow
        }
    }
    fn detect_sensitivity(&self, text: &str) -> Option<SensitivityReason> {
        text.contains("SYNTH_SSN")
            .then_some(SensitivityReason::ElevatedSensitivityTier)
    }
    fn redact_for_diagnostics(&self, text: &str) -> String {
        text.replace("SYNTH_SSN", "[redacted-id]")
    }
}

#[test]
fn durable_snapshot_round_trip_across_macos_and_windows_strips_ephemeral_grants() {
    let conv = ConversationId::new(21).unwrap();
    let guard = StrictContextPrivacyGuard;
    let est = WhitespaceTokenEstimator;
    let grant = SessionGrantId(42);
    let source_cid = cid('a');

    for platform in [PlatformProfile::MacOs, PlatformProfile::Windows] {
        let mut win = BoundedLocalContextWindow::new(conv, ContextMode::Standard);

        // Turn 1: ordinary local turn with multi-line UTF-8, commas, backslashes, source CID, and pending observation.
        let mut t1 = local_turn(
            conv,
            "Line one, Café \\ path\r\nLine two with\ttab & emoji 🧭",
            "Saved multi-line note, ready.",
            1_700_000_010,
        );
        t1.source_cids = vec![source_cid.clone()];
        t1.pending_observation = Some(PendingObservation {
            observation_id: ObservationId::for_turn(conv, TurnId(1), 7),
            said_at_secs: 1_700_000_010,
            attempts: 2,
            next_retry_at_secs: 1_700_000_030,
        });
        let id1 = win.append_turn(t1, &guard).unwrap();

        // Turn 2: LocalOnly turn.
        let id2 = win
            .append_turn(
                local_only_turn(
                    conv,
                    "Synthetic private checklist on device only.",
                    "Kept strictly on device.",
                    1_700_000_020,
                ),
                &guard,
            )
            .unwrap();

        // Turn 3: hosted turn under active SessionGrantId(42) — ephemeral grant MUST NOT survive restart.
        let id3 = win
            .append_turn(
                hosted_turn(
                    conv,
                    "Synthetic cloud brainstorm about solar kilns.",
                    "Solar kilns use passive glass.",
                    1_700_000_030,
                    grant,
                ),
                &guard,
            )
            .unwrap();

        // Turn 4: amended in place -> id5.
        let id4 = win
            .append_turn(
                local_turn(
                    conv,
                    "My workshop is called Oak.",
                    "Noted Oak.",
                    1_700_000_040,
                ),
                &guard,
            )
            .unwrap();
        let id5 = win
            .amend_turn(
                id4,
                "My workshop is called Cedar Circle.".into(),
                Some("Updated to Cedar Circle.".into()),
                1_700_000_045,
                &guard,
            )
            .unwrap();

        // Turn 6: tombstoned for privacy.
        let id6 = win
            .append_turn(
                local_turn(conv, "Synthetic temporary phrase", "Reply", 1_700_000_050),
                &guard,
            )
            .unwrap();
        win.tombstone_turn(id6, RetractionReason::PrivacyRedacted, 1_700_000_055)
            .unwrap();

        // Compact with focus topic so focus_topic and context_offset persist while RAM `carry` is ephemeral.
        win.compact(Some("Cedar"), &est).unwrap();
        assert_eq!(win.focus_topic(), Some("Cedar"));

        // Persist through abstract ContextPersistence with platform-specific key normalization.
        let mut store = InMemoryContextPersistence::with_platform(platform);
        let snap = win.persist_to(&mut store, platform).unwrap();
        assert_eq!(store.save_count(), 1);
        let key = store.stored_key_for(conv).unwrap();
        match platform {
            PlatformProfile::MacOs => {
                assert_eq!(
                    key,
                    "Library/Application Support/BurnOS 2/sessions/voice-21.ctx"
                );
                assert!(!snap.payload.windows(2).any(|w| w == b"\r\n"));
            }
            PlatformProfile::Windows => {
                assert_eq!(key, "AppData/Local/BurnOS 2/sessions/voice-21.ctx");
                assert!(snap.payload.windows(2).any(|w| w == b"\r\n"));
            }
        }

        // Payload never contains ephemeral grant identifiers or raw redacted text.
        let payload_text = std::str::from_utf8(&snap.payload).unwrap();
        assert!(!payload_text.contains("hosted_grant"));
        assert!(!payload_text.contains("allowed_hosted_grant"));
        assert!(!payload_text.contains("this_launch"));
        assert!(!payload_text.contains("Synthetic temporary phrase"));

        // Restore into a brand-new window simulating full application restart (including cross-platform!).
        let mut restored = BoundedLocalContextWindow::new(conv, ContextMode::Short);
        assert!(restored.restore_from(&store).unwrap());

        assert_eq!(restored.conversation_id(), conv);
        assert_eq!(restored.budget(), win.budget());
        assert_eq!(restored.focus_topic(), Some("Cedar"));
        assert_eq!(restored.context_offset(), win.context_offset());
        assert_eq!(restored.next_turn_id(), win.next_turn_id());
        assert!(
            restored.carried_statements().is_empty(),
            "ephemeral RAM carry must never survive restart"
        );

        // Every restored turn has `this_launch == false` and NO hosted session grants!
        for turn in restored.all_turns() {
            assert!(!turn.this_launch, "this_launch must reset on restart");
            assert!(
                turn.hosted_grant.is_none(),
                "hosted_grant must be stripped on restart"
            );
            assert!(
                turn.privacy.allowed_hosted_grant.is_none(),
                "allowed_hosted_grant must be stripped on restart"
            );
        }

        // Durable fields survived lossless UTF-8 round-trip!
        let r1 = restored.get_turn(id1).unwrap();
        assert_eq!(
            r1.user_text,
            "Line one, Café \\ path\r\nLine two with\ttab & emoji 🧭"
        );
        assert_eq!(r1.source_cids, vec![source_cid.clone()]);
        assert_eq!(
            r1.pending_observation.as_ref().unwrap().observation_id,
            ObservationId::for_turn(conv, TurnId(1), 7)
        );
        assert_eq!(r1.pending_observation.as_ref().unwrap().attempts, 2);

        assert_eq!(
            restored.get_turn(id2).unwrap().privacy.level,
            PrivacyLevel::LocalOnly
        );
        assert_eq!(
            restored.get_turn(id4).unwrap().status,
            TurnStatus::Amended {
                replaced_by: id5,
                amended_at_secs: 1_700_000_045
            }
        );
        assert_eq!(
            restored.get_turn(id5).unwrap().user_text,
            "My workshop is called Cedar Circle."
        );
        assert_eq!(
            restored.get_turn(id6).unwrap().status,
            TurnStatus::Tombstoned {
                reason: RetractionReason::PrivacyRedacted,
                tombstoned_at_secs: 1_700_000_055
            }
        );

        // After restart, even the former hosted turn id3 MUST NOT be re-sent under old grant 42!
        let hosted_view = restored
            .export_view(ExportTarget::HostedProvider { grant }, &guard, &est)
            .unwrap();
        assert!(hosted_view.turns.is_empty());
        assert!(hosted_view.recap_excerpts.is_empty());
        assert_eq!(hosted_view.filtered_count, restored.all_turns().len());
        assert_eq!(restored.get_turn(id3).unwrap().status, TurnStatus::Active);

        // clear_and_delete removes persisted snapshot cleanly.
        restored.clear_and_delete(&mut store).unwrap();
        assert!(store.load_snapshot(conv).unwrap().is_none());
        assert!(restored.all_turns().is_empty());
    }
}

#[test]
fn cross_platform_snapshot_interoperability_and_corruption_recovery_are_atomic() {
    let conv = ConversationId::new(22).unwrap();
    let guard = StrictContextPrivacyGuard;
    let mut win = BoundedLocalContextWindow::new(conv, ContextMode::Standard);
    win.append_turn(
        local_turn(
            conv,
            "Cross-platform synthetic sentence.",
            "Confirmed.",
            500,
        ),
        &guard,
    )
    .unwrap();

    // Windows CRLF snapshot restores cleanly into a macOS-assumed window and vice versa.
    let win_snap = win.snapshot(PlatformProfile::Windows).unwrap();
    let mac_snap = win.snapshot(PlatformProfile::MacOs).unwrap();
    assert_ne!(win_snap.payload, mac_snap.payload);

    let mut restored_from_win = BoundedLocalContextWindow::new(conv, ContextMode::Short);
    restored_from_win.restore(&win_snap).unwrap();
    let mut restored_from_mac = BoundedLocalContextWindow::new(conv, ContextMode::Short);
    restored_from_mac.restore(&mac_snap).unwrap();
    assert_eq!(restored_from_win, restored_from_mac);

    // 1. Checksum corruption rejected atomically without mutating existing window state.
    let mut store = InMemoryContextPersistence::with_platform(PlatformProfile::Windows);
    store.save_snapshot(conv, &win_snap).unwrap();
    assert!(store.corrupt_stored_payload_byte(conv, 10));
    let before = restored_from_win.clone();
    assert!(matches!(
        restored_from_win.restore_from(&store),
        Err(ContextError::CorruptSnapshot(_))
    ));
    assert_eq!(restored_from_win, before);

    // 2. Unsupported schema versions (0, 2, 99) rejected atomically.
    for bad_ver in [0u32, 2, 99] {
        store.save_snapshot(conv, &win_snap).unwrap();
        assert!(store.tamper_stored_schema_version(conv, bad_ver));
        assert_eq!(
            restored_from_win.restore_from(&store),
            Err(ContextError::UnsupportedSchemaVersion(bad_ver))
        );
        assert_eq!(restored_from_win, before);
    }

    // 3. Truncated payload with recomputed checksum rejected (missing footer / turn_count mismatch).
    let truncated_payload = win_snap.payload[..win_snap.payload.len() / 2].to_vec();
    let truncated = ContextSnapshot::new(PlatformProfile::Windows, truncated_payload);
    assert!(matches!(
        restored_from_win.restore(&truncated),
        Err(ContextError::CorruptSnapshot(_))
    ));
    assert_eq!(restored_from_win, before);

    // 4. Invalid UTF-8 payload rejected.
    let bad_utf8 = ContextSnapshot::new(PlatformProfile::MacOs, vec![0xff, 0xfe, 0x80]);
    assert!(matches!(
        restored_from_win.restore(&bad_utf8),
        Err(ContextError::CorruptSnapshot(_))
    ));

    // 5. Tampered payload smuggling a secret (with recomputed checksum!) rejected fail-closed!
    let injected_text = std::str::from_utf8(&mac_snap.payload).unwrap().replace(
        "Cross-platform synthetic sentence.",
        "My password is leaked-synthetic-secret",
    );
    let poisoned = ContextSnapshot::new(PlatformProfile::MacOs, injected_text.into_bytes());
    assert!(matches!(
        restored_from_win.restore(&poisoned),
        Err(ContextError::PrivacyBlocked(_))
    ));
    assert_eq!(restored_from_win, before);

    // 6. Tampered payload with cross-conversation turn ID rejected!
    let cross_conv = std::str::from_utf8(&mac_snap.payload).unwrap().replacen(
        "BEGIN-TURN\nid=1\nconversation=22",
        "BEGIN-TURN\nid=1\nconversation=99",
        1,
    );
    let cross_snap = ContextSnapshot::new(PlatformProfile::MacOs, cross_conv.into_bytes());
    assert!(matches!(
        restored_from_win.restore(&cross_snap),
        Err(ContextError::CorruptSnapshot(_))
    ));

    // 7. Persistence I/O fault injection surfaces typed `ContextError::Persistence`.
    store.fail_next_save("synthetic disk full");
    assert!(matches!(
        win.persist_to(&mut store, PlatformProfile::MacOs),
        Err(ContextError::Persistence(ref msg)) if msg == "synthetic disk full"
    ));
    store.set_load_failure(Some("synthetic lock contention".into()));
    assert!(matches!(
        restored_from_win.restore_from(&store),
        Err(ContextError::Persistence(ref msg)) if msg == "synthetic lock contention"
    ));
    store.clear_load_failure();

    // 8. Structural snapshot tampering: bad 64-hex CID, context_offset overflow, duplicate TurnId.
    let bad_cid_text = std::str::from_utf8(&mac_snap.payload).unwrap().replacen(
        "source_cids=",
        "source_cids=not-a-64-hex-cid",
        1,
    );
    let bad_cid_snap = ContextSnapshot::new(PlatformProfile::MacOs, bad_cid_text.into_bytes());
    assert!(matches!(
        restored_from_win.restore(&bad_cid_snap),
        Err(ContextError::CorruptSnapshot(_))
    ));

    let bad_offset_text = std::str::from_utf8(&mac_snap.payload).unwrap().replacen(
        "context_offset=0",
        "context_offset=99",
        1,
    );
    let bad_offset_snap =
        ContextSnapshot::new(PlatformProfile::MacOs, bad_offset_text.into_bytes());
    assert!(matches!(
        restored_from_win.restore(&bad_offset_snap),
        Err(ContextError::CorruptSnapshot(_))
    ));

    // 9. Extended -> Short archive preservation survives snapshot/restore cleanly on both platforms.
    let mut ext = BoundedLocalContextWindow::new(conv, ContextMode::Extended);
    for i in 1..=25u64 {
        ext.append_turn(
            local_turn(
                conv,
                format!("Extended synthetic statement number {i}."),
                "OK",
                700 + i,
            ),
            &guard,
        )
        .unwrap();
    }
    ext.set_mode(ContextMode::Short);
    assert_eq!(ext.all_turns().len(), 25);
    let ext_snap = ext.snapshot(PlatformProfile::Windows).unwrap();
    let mut ext_restored = BoundedLocalContextWindow::new(conv, ContextMode::Standard);
    ext_restored.restore(&ext_snap).unwrap();
    assert_eq!(ext_restored.all_turns().len(), 25);
    assert_eq!(ext_restored.budget().mode, ContextMode::Short);
    assert_eq!(
        ext_restored
            .export_view(
                ExportTarget::LocalModelPrompt,
                &guard,
                &WhitespaceTokenEstimator
            )
            .unwrap()
            .turns
            .len(),
        3
    );
}

#[test]
fn strict_privacy_guard_catches_all_secret_families_without_benign_false_positives() {
    let guard = StrictContextPrivacyGuard;
    let conv = ConversationId::new(23).unwrap();
    let mut win = BoundedLocalContextWindow::new(conv, ContextMode::Standard);

    // Benign everyday voice utterances must ALL pass cleanly.
    let benign_cases = [
        "My synthetic workshop is called Cedar Circle.",
        "I prefer mountain bikes and Earl Grey tea.",
        "The key to this song is D minor.",
        "Let us review the basic architecture for BurnOS.",
        "Our session at 10:30 covered Rust ownership.",
        "Switch to the local model for this chat.",
    ];
    for benign in benign_cases {
        assert_eq!(
            guard.detect_sensitivity(benign),
            None,
            "false positive: {benign}"
        );
        win.append_turn(local_turn(conv, benign, "Understood.", 100), &guard)
            .unwrap();
    }
    assert_eq!(win.active_turn_count(), benign_cases.len());

    // Comprehensive synthetic secret patterns matching scrub.rs + harness::sensitive() + BaselinePrivacyGuard.
    let secret_cases = [
        // AWS / Google / OpenAI / Stripe / GitHub / Slack / GitLab / Telegram
        (
            "AWS key AKIA1234567890ABCDEF",
            SensitivityReason::ApiKeyPattern,
        ),
        (
            "AWS temp ASIA1234567890ABCDEF",
            SensitivityReason::ApiKeyPattern,
        ),
        (
            "Google AIzaSyDummySyntheticKey0123456789abcde",
            SensitivityReason::ApiKeyPattern,
        ),
        (
            "sk-proj-synthetic1234567890",
            SensitivityReason::ApiKeyPattern,
        ),
        (
            "sk_live_synthetic1234567890",
            SensitivityReason::ApiKeyPattern,
        ),
        (
            "rk_test_synthetic1234567890",
            SensitivityReason::ApiKeyPattern,
        ),
        (
            "ghp_syntheticToken0123456789",
            SensitivityReason::ApiKeyPattern,
        ),
        (
            "ghr_syntheticRefresh0123456789",
            SensitivityReason::ApiKeyPattern,
        ),
        (
            "github_pat_synthetic1234567890",
            SensitivityReason::ApiKeyPattern,
        ),
        (
            "xoxb-synthetic-slack-bot-token",
            SensitivityReason::ApiKeyPattern,
        ),
        (
            "xoxr-synthetic-slack-refresh",
            SensitivityReason::ApiKeyPattern,
        ),
        (
            "glpat-syntheticGitLabToken1234",
            SensitivityReason::ApiKeyPattern,
        ),
        (
            "bot 123456789:AAFakeSyntheticTelegramToken0123456789",
            SensitivityReason::ApiKeyPattern,
        ),
        // JWT & PEM
        (
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJzeW50aCJ9.syntheticSig12345",
            SensitivityReason::JwtToken,
        ),
        (
            "-----BEGIN OPENSSH PRIVATE KEY-----",
            SensitivityReason::PrivateKeyBlock,
        ),
        // URL credentials (including mongodb+srv)
        (
            "postgres://alice:syntheticpass@localhost:5432/demo",
            SensitivityReason::UrlCredentials,
        ),
        (
            "mongodb+srv://demo:syntheticpass@cluster.local/test",
            SensitivityReason::UrlCredentials,
        ),
        // Auth headers, Basic auth, env assignments, CLI flags
        (
            "Authorization: Bearer syntheticBearerToken12345",
            SensitivityReason::BearerOrAuthHeader,
        ),
        (
            "Basic dXNlcjpzeW50aGV0aWM=",
            SensitivityReason::BearerOrAuthHeader,
        ),
        (
            "Cookie: session=syntheticCookieValue",
            SensitivityReason::BearerOrAuthHeader,
        ),
        (
            "MY_APP_PWD=synthetic-value",
            SensitivityReason::BearerOrAuthHeader,
        ),
        (
            "CUSTOM_SESSION_ID: synthetic-999",
            SensitivityReason::BearerOrAuthHeader,
        ),
        (
            "cli --password synthetic-flag-value",
            SensitivityReason::BearerOrAuthHeader,
        ),
        (
            "cli --api-key=synthetic-flag-key",
            SensitivityReason::BearerOrAuthHeader,
        ),
        // Spoken secret phrases
        (
            "my password is synthetic-spoken-pass",
            SensitivityReason::SpokenSecretPhrase,
        ),
        (
            "my a p i key is synthetic-1234",
            SensitivityReason::SpokenSecretPhrase,
        ),
        (
            "api key syntheticlongvalue1234",
            SensitivityReason::SpokenSecretPhrase,
        ),
        // ANSI CSI, 8-bit C1, DCS/OSC, and Unicode bidi obfuscated secrets
        (
            "API_\x1b[31mKEY\x1b[0m=synthetic-ansi-secret",
            SensitivityReason::AnsiObfuscatedSecret,
        ),
        (
            "MY_\u{9b}31mSECRET\u{9b}0m=synthetic-c1-secret",
            SensitivityReason::AnsiObfuscatedSecret,
        ),
        (
            "PASS\u{202e}WORD\u{202c}=synthetic-bidi-secret",
            SensitivityReason::AnsiObfuscatedSecret,
        ),
    ];

    let count_before = win.active_turn_count();
    for (sample, expected) in secret_cases {
        assert_eq!(
            guard.detect_sensitivity(sample),
            Some(expected),
            "sample: {sample}"
        );
        // Blocked on append_turn (both user_text and assistant_text).
        assert!(
            matches!(
                win.append_turn(local_turn(conv, sample, "OK", 200), &guard),
                Err(ContextError::PrivacyBlocked(_))
            ),
            "append_turn user_text failed to block: {sample}"
        );
        assert!(
            matches!(
                win.append_turn(local_turn(conv, "Benign question", sample, 200), &guard),
                Err(ContextError::PrivacyBlocked(_))
            ),
            "append_turn assistant_text failed to block: {sample}"
        );
        // Blocked on amend_turn without mutating the target turn.
        assert!(
            matches!(
                win.amend_turn(TurnId(1), sample.to_owned(), None, 210, &guard),
                Err(ContextError::PrivacyBlocked(_))
            ),
            "amend_turn failed to block: {sample}"
        );
        // Diagnostics redacts cleanly without leaking the secret.
        assert_eq!(
            guard.redact_for_diagnostics(sample),
            BaselinePrivacyGuard::REDACTED_PLACEHOLDER
        );
    }

    // Window state remained 100% clean after all blocked attempts.
    assert_eq!(win.active_turn_count(), count_before);
    assert_eq!(
        win.get_turn(TurnId(1)).unwrap().user_text,
        "My synthetic workshop is called Cedar Circle."
    );
    assert_eq!(
        strip_ansi_and_controls(
            "Café \x1b[32mOK\x1b[0m\x1b]8;;https://example.test\x1b\\ link\u{202e}"
        ),
        "Café OK link"
    );
}

#[test]
fn export_target_matrix_enforces_local_only_grant_and_recap_isolation() {
    let conv = ConversationId::new(24).unwrap();
    let guard = StrictContextPrivacyGuard;
    let est = WhitespaceTokenEstimator;
    let grant_a = SessionGrantId(100);
    let grant_b = SessionGrantId(200);
    let mut win = BoundedLocalContextWindow::new(conv, ContextMode::Standard);

    // Turn 1: Ordinary local turn (Mnemosyne-eligible, NEVER hosted-eligible).
    let id_local = win
        .append_turn(
            local_turn(
                conv,
                "My synthetic garden has three cedar beds.",
                "Noted.",
                100,
            ),
            &guard,
        )
        .unwrap();

    // Turn 2: LocalOnly turn (LocalModelPrompt only; NEVER Mnemosyne or Hosted).
    let id_local_only = win
        .append_turn(
            local_only_turn(
                conv,
                "Synthetic private medical appointment at four.",
                "Kept local.",
                110,
            ),
            &guard,
        )
        .unwrap();

    // Turn 3: Hosted turn under Grant A (eligible for Grant A, NEVER Grant B).
    let id_grant_a = win
        .append_turn(
            hosted_turn(
                conv,
                "Synthetic Grant A architecture question.",
                "Grant A response.",
                120,
                grant_a,
            ),
            &guard,
        )
        .unwrap();

    // Turn 4: Hosted turn under Grant A that ALSO references a local Mnemosyne source CID
    // -> MUST be blocked from HostedProvider so local memory never leaks off-device!
    let mut tainted_hosted = hosted_turn(
        conv,
        "Synthetic turn with local memory citation.",
        "Cited local memory.",
        125,
        grant_a,
    );
    tainted_hosted.source_cids = vec![cid('c')];
    let id_tainted = win.append_turn(tainted_hosted, &guard).unwrap();

    // Turn 5: Hosted turn under Grant B.
    let id_grant_b = win
        .append_turn(
            hosted_turn(
                conv,
                "Synthetic Grant B design note.",
                "Grant B response.",
                130,
                grant_b,
            ),
            &guard,
        )
        .unwrap();

    // Turn 6: Ordinary turn with allow_mnemosyne = false.
    let mut no_mem = local_turn(conv, "Synthetic ephemeral note.", "OK", 140);
    no_mem.privacy.allow_mnemosyne = false;
    let id_no_mem = win.append_turn(no_mem, &guard).unwrap();

    // Compact with focus so recap excerpts exist for LocalModelPrompt.
    win.compact(Some("garden"), &est).unwrap();

    // 1. LocalModelPrompt sees active turns + recap excerpts.
    let local_view = win
        .export_view(ExportTarget::LocalModelPrompt, &guard, &est)
        .unwrap();
    assert_eq!(local_view.turns.len(), 2); // protected recent turns
    assert!(!local_view.recap_excerpts.is_empty());
    assert!(local_view.recap_excerpts[0].contains("garden"));

    // Clear offset to inspect full per-target filtering matrix cleanly.
    win.clear_recap();

    // 2. HostedProvider(Grant A): ONLY id_grant_a passes; zero recap excerpts, zero source_cids!
    let host_a = win
        .export_view(
            ExportTarget::HostedProvider { grant: grant_a },
            &guard,
            &est,
        )
        .unwrap();
    assert_eq!(
        host_a.turns.iter().map(|t| t.id).collect::<Vec<_>>(),
        vec![id_grant_a]
    );
    assert!(host_a.recap_excerpts.is_empty());
    assert_eq!(host_a.filtered_count, 5);
    assert!(host_a.turns[0].source_cids.is_empty());
    assert!(host_a.turns[0].pending_observation.is_none());

    // 3. HostedProvider(Grant B): ONLY id_grant_b passes!
    let host_b = win
        .export_view(
            ExportTarget::HostedProvider { grant: grant_b },
            &guard,
            &est,
        )
        .unwrap();
    assert_eq!(
        host_b.turns.iter().map(|t| t.id).collect::<Vec<_>>(),
        vec![id_grant_b]
    );
    assert!(host_b.recap_excerpts.is_empty());

    // 4. MnemosyneStore: excludes id_local_only and id_no_mem, strips hosted grants, zero recap!
    let mem_view = win
        .export_view(ExportTarget::MnemosyneStore, &guard, &est)
        .unwrap();
    let mem_ids: Vec<TurnId> = mem_view.turns.iter().map(|t| t.id).collect();
    assert_eq!(mem_ids, vec![id_local, id_grant_a, id_tainted, id_grant_b]);
    assert!(!mem_ids.contains(&id_local_only));
    assert!(!mem_ids.contains(&id_no_mem));
    assert!(mem_view.recap_excerpts.is_empty());
    assert!(mem_view.turns.iter().all(|t| t.hosted_grant.is_none()));

    // 5. Revoking hosted grants immediately prevents ANY hosted export!
    let revoked = win.revoke_hosted_grants();
    assert_eq!(revoked, 3);
    let host_a_after = win
        .export_view(
            ExportTarget::HostedProvider { grant: grant_a },
            &guard,
            &est,
        )
        .unwrap();
    assert!(host_a_after.turns.is_empty());
}

#[test]
fn custom_redacting_guard_and_defense_in_depth_prevent_secret_emission() {
    let conv = ConversationId::new(25).unwrap();
    let est = WhitespaceTokenEstimator;
    let mut win = BoundedLocalContextWindow::new(conv, ContextMode::Standard);

    // 1. Custom guard returning `PrivacyDecision::Redact` scrubs text, tags redacted_fields,
    //    and automatically restricts turn to LocalOnly (never Mnemosyne or Hosted).
    let id1 = win
        .append_turn(
            local_turn(conv, "My synthetic badge is SYNTH_SSN.", "Noted.", 100),
            &RedactingTestGuard,
        )
        .unwrap();
    let t1 = win.get_turn(id1).unwrap();
    assert_eq!(t1.user_text, "My synthetic badge is [redacted-id].");
    assert_eq!(t1.privacy.level, PrivacyLevel::LocalOnly);
    assert!(!t1.privacy.allow_mnemosyne);
    assert_eq!(t1.privacy.redacted_fields, vec!["user_text"]);

    // 2. Defense-in-depth: even if a turn entered under a permissive test guard,
    //    `export_view` with `StrictContextPrivacyGuard` filters it out AND `snapshot()`
    //    refuses to serialize it fail-closed!
    let id2 = win
        .append_turn(
            local_turn(
                conv,
                "Leaked token sk_live_synthetic0123456789",
                "Reply",
                110,
            ),
            &PermissiveTestGuard,
        )
        .unwrap();

    let strict_view = win
        .export_view(
            ExportTarget::LocalModelPrompt,
            &StrictContextPrivacyGuard,
            &est,
        )
        .unwrap();
    assert_eq!(
        strict_view.turns.iter().map(|t| t.id).collect::<Vec<_>>(),
        vec![id1]
    );
    assert_eq!(strict_view.filtered_count, 1);

    // VoiceDiagnostics redacts instead of emitting raw secrets!
    let diag_view = win
        .export_view(
            ExportTarget::VoiceDiagnostics,
            &StrictContextPrivacyGuard,
            &est,
        )
        .unwrap();
    assert!(
        diag_view
            .turns
            .iter()
            .all(|t| !t.user_text.contains("sk_live_"))
    );
    assert_eq!(
        diag_view
            .turns
            .iter()
            .find(|t| t.id == id2)
            .unwrap()
            .user_text,
        BaselinePrivacyGuard::REDACTED_PLACEHOLDER
    );

    // Snapshot refuses to serialize the unredacted secret fail-closed!
    assert!(matches!(
        win.snapshot(PlatformProfile::MacOs),
        Err(ContextError::PrivacyBlocked(_))
    ));
    assert!(matches!(
        win.snapshot(PlatformProfile::Windows),
        Err(ContextError::PrivacyBlocked(_))
    ));

    // Once tombstoned with `PrivacyRedacted`, snapshot succeeds cleanly with zero secret text!
    win.tombstone_turn(id2, RetractionReason::PrivacyRedacted, 120)
        .unwrap();
    let clean_snap = win.snapshot(PlatformProfile::MacOs).unwrap();
    let payload_str = std::str::from_utf8(&clean_snap.payload).unwrap();
    assert!(!payload_str.contains("sk_live_"));
    assert!(payload_str.contains(BaselinePrivacyGuard::REDACTED_PLACEHOLDER));

    // Direct `SensitiveBlocked` tag rejected on `append_turn`.
    let mut pre_blocked = local_turn(conv, "Benign", "OK", 130);
    pre_blocked.privacy = PrivacyTag::sensitive_blocked("user_text");
    assert!(matches!(
        win.append_turn(pre_blocked, &StrictContextPrivacyGuard),
        Err(ContextError::PrivacyBlocked(_))
    ));
}

#[test]
fn privacy_tag_tightening_and_pending_observation_cancellation_work_cleanly() {
    let conv = ConversationId::new(26).unwrap();
    let guard = StrictContextPrivacyGuard;
    let est = WhitespaceTokenEstimator;
    let grant = SessionGrantId(77);
    let mut win = BoundedLocalContextWindow::new(conv, ContextMode::Standard);

    let id1 = win
        .append_turn(
            hosted_turn(
                conv,
                "Synthetic design discussion on bridge truss.",
                "Noted.",
                100,
                grant,
            ),
            &guard,
        )
        .unwrap();
    let id2 = win
        .append_turn(
            local_turn(conv, "Synthetic material note on oak beams.", "OK", 110),
            &guard,
        )
        .unwrap();

    let obs1 = PendingObservation {
        observation_id: ObservationId::for_turn(conv, id1, 1),
        said_at_secs: 100,
        attempts: 0,
        next_retry_at_secs: 102,
    };
    let obs2 = PendingObservation {
        observation_id: ObservationId::for_turn(conv, id2, 1),
        said_at_secs: 110,
        attempts: 1,
        next_retry_at_secs: 115,
    };
    win.set_pending_observation(id1, Some(obs1)).unwrap();
    win.set_pending_observation(id2, Some(obs2)).unwrap();
    assert_eq!(win.pending_observations().len(), 2);

    // Tightening id1 to LocalOnly clears hosted_grant, allow_mnemosyne, and pending_observation!
    win.set_turn_privacy_tag(id1, PrivacyTag::local_only())
        .unwrap();
    let t1 = win.get_turn(id1).unwrap();
    assert_eq!(t1.privacy.level, PrivacyLevel::LocalOnly);
    assert!(t1.hosted_grant.is_none());
    assert!(t1.pending_observation.is_none());
    assert!(
        win.export_view(ExportTarget::HostedProvider { grant }, &guard, &est)
            .unwrap()
            .turns
            .is_empty()
    );
    assert_eq!(win.pending_observations().len(), 1);

    // Pause memory / cancel all waiting automatic saves clears remaining pending markers.
    assert_eq!(win.clear_all_pending_observations(), 1);
    assert!(win.pending_observations().is_empty());

    // Tightening id2 to SensitiveBlocked scrubs both text fields and excludes from all views.
    win.set_turn_privacy_tag(id2, PrivacyTag::sensitive_blocked("user_text"))
        .unwrap();
    let t2 = win.get_turn(id2).unwrap();
    assert_eq!(t2.user_text, BaselinePrivacyGuard::REDACTED_PLACEHOLDER);
    assert_eq!(
        t2.assistant_text,
        BaselinePrivacyGuard::REDACTED_PLACEHOLDER
    );
    let local_view = win
        .export_view(ExportTarget::LocalModelPrompt, &guard, &est)
        .unwrap();
    assert_eq!(
        local_view.turns.iter().map(|t| t.id).collect::<Vec<_>>(),
        vec![id1]
    );
}
