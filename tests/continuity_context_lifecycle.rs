//! Synthetic lifecycle, bounded retention, compaction, turn amendment, tombstoning,
//! and Mnemosyne correction propagation tests for BurnOS's local context window (`t_1869ca55`).
//!
//! Uses exclusively synthetic fictional fixtures with zero private memory, zero live
//! credentials, and zero third-party dependencies.

use burnos::continuity::context::{
    BoundedLocalContextWindow, MAX_CARRIED_STATEMENTS, MAX_RECAP_EXCERPTS,
    MEMORY_ERASED_PLACEHOLDER, StrictContextPrivacyGuard, contains_topic, hosted_turn,
    local_only_turn, local_turn,
};
use burnos::continuity::{
    BaselinePrivacyGuard, Clock, ContextBudget, ContextError, ContextMode, ContextTurn,
    ConversationId, CorrectionReceipt, ExportTarget, LocalContextWindow, MemoryCid, ObservationId,
    PendingObservation, PrivacyLevel, PrivacyTag, RetractionReason, SessionGrantId, TokenEstimator,
    TurnId, TurnStatus, VirtualClock, WhitespaceTokenEstimator,
};

fn cid(hex_digit: char) -> MemoryCid {
    MemoryCid::parse(std::iter::repeat_n(hex_digit, 64).collect::<String>()).unwrap()
}

/// Deterministic custom estimator charging a fixed count per word for exact budget math.
struct FixedPerWordEstimator(usize);

impl TokenEstimator for FixedPerWordEstimator {
    fn estimate_tokens(&self, text: &str) -> usize {
        text.split_whitespace().count() * self.0
    }
}

#[test]
fn retention_bounds_enforce_short_standard_and_extended_modes_deterministically() {
    let conv = ConversationId::new(10).unwrap();
    let guard = StrictContextPrivacyGuard;
    let est = WhitespaceTokenEstimator;
    let clock = VirtualClock::from_secs(1_700_000_000);

    // 1. Standard mode: max_active_turns = 16, max_archive_turns = 16.
    let mut win = BoundedLocalContextWindow::new(conv, ContextMode::Standard);
    for i in 1..=25u64 {
        clock.advance_secs(5);
        let id = win
            .append_turn(
                local_turn(
                    conv,
                    format!("Synthetic workshop note number {i} mentions cedar bench."),
                    format!("Recorded note {i}."),
                    clock.now_secs(),
                ),
                &guard,
            )
            .unwrap();
        assert_eq!(id, TurnId(i));
        assert!(win.all_turns().len() <= 16);
        assert!(win.carried_statements().len() <= MAX_CARRIED_STATEMENTS);
    }

    assert_eq!(win.all_turns().len(), 16);
    assert_eq!(win.evicted_archive_count(), 9);
    assert_eq!(win.all_turns().first().unwrap().id, TurnId(10));
    assert_eq!(win.all_turns().last().unwrap().id, TurnId(25));
    // Carried statements keep the first rolled-over statement plus up to 4 recent ones.
    assert_eq!(win.carried_statements().len(), MAX_CARRIED_STATEMENTS);
    assert!(win.carried_statements()[0].contains("number 1 "));

    // Live prompt view respects active bounds and chronological order.
    let view = win
        .export_view(ExportTarget::LocalModelPrompt, &guard, &est)
        .unwrap();
    assert!(view.turns.len() <= 16);
    assert!(view.recap_excerpts.len() <= MAX_RECAP_EXCERPTS);
    assert!(
        view.turns
            .windows(2)
            .all(|pair| pair[0].sequence < pair[1].sequence)
    );

    // 2. Extended mode grows archive cap to 40 turns.
    win.set_mode(ContextMode::Extended);
    assert_eq!(win.budget().max_active_turns, 40);
    assert_eq!(win.budget().max_archive_turns, 40);
    for i in 26..=75u64 {
        clock.advance_secs(5);
        win.append_turn(
            local_turn(
                conv,
                format!("Extended synthetic note {i} tracks maple timber."),
                format!("Noted {i}."),
                clock.now_secs(),
            ),
            &guard,
        )
        .unwrap();
        assert!(win.all_turns().len() <= 40);
    }
    assert_eq!(win.all_turns().len(), 40);
    assert_eq!(win.all_turns().first().unwrap().id, TurnId(36));
    assert_eq!(win.all_turns().last().unwrap().id, TurnId(75));

    // 3. Switching Extended -> Short preserves existing archive immediately while bounding
    //    active prompt views to 3 turns without corrupting ordering.
    win.set_mode(ContextMode::Short);
    assert_eq!(win.budget().max_active_turns, 3);
    assert_eq!(win.all_turns().len(), 40);
    let short_view = win
        .export_view(ExportTarget::LocalModelPrompt, &guard, &est)
        .unwrap();
    assert_eq!(short_view.turns.len(), 3);
    assert_eq!(
        short_view.turns.iter().map(|t| t.id).collect::<Vec<_>>(),
        vec![TurnId(73), TurnId(74), TurnId(75)]
    );
    assert_eq!(short_view.compacted_count, 37);

    // Subsequent append in Short mode enforces Short's 16-turn archive bound cleanly.
    win.append_turn(
        local_turn(
            conv,
            "Fresh short-mode observation about pine shelves.",
            "Saved.",
            clock.advance_secs(5),
        ),
        &guard,
    )
    .unwrap();
    assert_eq!(win.all_turns().len(), 16);
    assert!(
        win.all_turns()
            .windows(2)
            .all(|pair| pair[0].sequence < pair[1].sequence)
    );
}

#[test]
fn token_compaction_preserves_protected_recent_turns_and_focus_topic_recap() {
    let conv = ConversationId::new(11).unwrap();
    let guard = StrictContextPrivacyGuard;
    // Prompt ceiling = 170 - 40 = 130 tokens. Each word counts as 10 tokens.
    let budget = ContextBudget {
        mode: ContextMode::Standard,
        max_active_turns: 16,
        max_archive_turns: 16,
        token_ceiling: 170,
        reserved_reply_tokens: 40,
        protected_recent_turns: 2,
    };
    let est = FixedPerWordEstimator(10);
    let mut win = BoundedLocalContextWindow::with_budget(conv, budget).unwrap();

    // Turn 1 (5 words = 50 tokens) — early topic statement
    win.append_turn(
        local_turn(conv, "Workshop Cedar starts Friday", "Confirmed", 100),
        &guard,
    )
    .unwrap();
    // Turn 2 (5 words = 50 tokens) — unrelated chatter
    win.append_turn(
        local_turn(conv, "Weather looks sunny outside", "Great", 110),
        &guard,
    )
    .unwrap();
    // Turn 3 (5 words = 50 tokens) — question (should NOT become a recap statement)
    win.append_turn(local_turn(conv, "What time is lunch?", "Noon", 120), &guard)
        .unwrap();
    // Turn 4 (4 words = 40 tokens) — protected recent exchange 1
    win.append_turn(local_turn(conv, "Pack blue tape", "OK", 130), &guard)
        .unwrap();
    // Turn 5 (4 words = 40 tokens) — protected recent exchange 2
    win.append_turn(local_turn(conv, "Check battery pack", "Ready", 140), &guard)
        .unwrap();

    // Compact with explicit focus on "workshop": collapses earlier turns while keeping
    // the 2 protected recent exchanges intact (80 tokens) and surfacing the workshop
    // statement (40 tokens) within the 130-token prompt ceiling.
    let compacted = win.compact(Some("workshop"), &est).unwrap();
    assert_eq!(compacted, 3);
    assert_eq!(win.focus_topic(), Some("workshop"));
    assert_eq!(win.context_offset(), 3);

    let view = win
        .export_view(ExportTarget::LocalModelPrompt, &guard, &est)
        .unwrap();
    assert_eq!(view.turns.len(), 2);
    assert_eq!(view.turns[0].id, TurnId(4));
    assert_eq!(view.turns[1].id, TurnId(5));
    assert_eq!(view.compacted_count, 3);
    assert_eq!(view.estimated_tokens, 120);
    assert!(view.estimated_tokens <= 130);
    assert_eq!(view.recap_excerpts, vec!["Workshop Cedar starts Friday"]);

    // Clearing recap restores the archived turns into the window without losing history.
    win.clear_recap();
    assert_eq!(win.context_offset(), 0);
    assert_eq!(win.focus_topic(), None);
    assert!(win.carried_statements().is_empty());

    // Without calling compact explicitly, export_view still strictly enforces the 130-token ceiling.
    let bounded = win
        .export_view(ExportTarget::LocalModelPrompt, &guard, &est)
        .unwrap();
    assert!(bounded.estimated_tokens <= 130);
    assert!(bounded.compacted_count >= 2);
    assert_eq!(bounded.turns.last().unwrap().id, TurnId(5));
}

#[test]
fn single_oversized_turn_reports_budget_exceeded_without_corrupting_state() {
    let conv = ConversationId::new(12).unwrap();
    let guard = BaselinePrivacyGuard;
    let budget = ContextBudget {
        mode: ContextMode::Short,
        max_active_turns: 3,
        max_archive_turns: 6,
        token_ceiling: 80,
        reserved_reply_tokens: 30, // prompt ceiling = 50
        protected_recent_turns: 2,
    };
    let est = FixedPerWordEstimator(10);
    let mut win = BoundedLocalContextWindow::with_budget(conv, budget).unwrap();

    win.append_turn(local_turn(conv, "Short note", "OK", 10), &guard)
        .unwrap();
    // 7 words = 70 tokens > 50 prompt ceiling.
    win.append_turn(
        local_turn(conv, "One two three four five six", "Seven", 20),
        &guard,
    )
    .unwrap();

    let offset_before = win.context_offset();
    let err = win.compact(None, &est).unwrap_err();
    assert_eq!(
        err,
        ContextError::BudgetExceeded {
            required: 70,
            ceiling: 50
        }
    );
    // Failed compact did not mutate context_offset.
    assert_eq!(win.context_offset(), offset_before);

    let export_err = win
        .export_view(ExportTarget::LocalModelPrompt, &guard, &est)
        .unwrap_err();
    assert_eq!(
        export_err,
        ContextError::BudgetExceeded {
            required: 70,
            ceiling: 50
        }
    );
}

#[test]
fn in_place_amendment_preserves_ordering_retires_pending_and_scrubs_carry() {
    let conv = ConversationId::new(13).unwrap();
    let guard = StrictContextPrivacyGuard;
    let est = WhitespaceTokenEstimator;
    let mut win = BoundedLocalContextWindow::new(conv, ContextMode::Standard);

    let mut t1 = local_turn(
        conv,
        "My synthetic notebook is cobalt blue.",
        "Got it.",
        100,
    );
    t1.pending_observation = Some(PendingObservation {
        observation_id: ObservationId::for_turn(conv, TurnId(1), 1),
        said_at_secs: 100,
        attempts: 1,
        next_retry_at_secs: 105,
    });
    let id1 = win.append_turn(t1, &guard).unwrap();
    let id2 = win
        .append_turn(
            local_turn(conv, "My synthetic bicycle is vermilion.", "Noted.", 110),
            &guard,
        )
        .unwrap();
    let id3 = win
        .append_turn(
            local_turn(conv, "My synthetic jacket is forest green.", "Saved.", 120),
            &guard,
        )
        .unwrap();

    // Compact around "notebook" so Turn 1 enters live `carry`.
    win.compact(Some("notebook"), &est).unwrap();
    assert!(
        win.carried_statements()
            .iter()
            .any(|s| s.contains("cobalt blue"))
    );

    // Amend Turn 1 in place.
    let id4 = win
        .amend_turn(
            id1,
            "My synthetic notebook is emerald green.".into(),
            Some("Updated to emerald green.".into()),
            150,
            &guard,
        )
        .unwrap();
    assert_eq!(id4, TurnId(4));

    // Original Turn 1 is marked Amended, pending observation retired, and old carry scrubbed!
    let orig = win.get_turn(id1).unwrap();
    assert_eq!(
        orig.status,
        TurnStatus::Amended {
            replaced_by: id4,
            amended_at_secs: 150
        }
    );
    assert!(orig.pending_observation.is_none());
    assert!(!orig.privacy.allow_mnemosyne);
    assert!(
        !win.carried_statements()
            .iter()
            .any(|s| s.contains("cobalt blue")),
        "amended turn must be scrubbed from live carry immediately"
    );

    // Logical chronological ordering is preserved: replacement sits at sequence 1 before id2 (seq 2) and id3 (seq 3).
    assert_eq!(win.active_turn_count(), 3);
    win.clear_recap();
    let view = win
        .export_view(ExportTarget::LocalModelPrompt, &guard, &est)
        .unwrap();
    assert_eq!(
        view.turns
            .iter()
            .map(|t| (t.id, t.sequence))
            .collect::<Vec<_>>(),
        vec![(id4, 1), (id2, 2), (id3, 3)]
    );
    assert_eq!(
        view.turns[0].user_text,
        "My synthetic notebook is emerald green."
    );
    assert_eq!(view.filtered_count, 1); // original amended Turn 1 excluded

    // Chained amendment: amending id4 -> id5 keeps order [id5(seq 1), id2(seq 2), id3(seq 3)].
    let id5 = win
        .amend_turn(
            id4,
            "My synthetic notebook is slate gray.".into(),
            None,
            160,
            &guard,
        )
        .unwrap();
    assert_eq!(id5, TurnId(5));
    assert_eq!(
        win.get_turn(id5).unwrap().assistant_text,
        "Updated to emerald green."
    );
    let view2 = win
        .export_view(ExportTarget::LocalModelPrompt, &guard, &est)
        .unwrap();
    assert_eq!(
        view2
            .turns
            .iter()
            .map(|t| (t.id, t.sequence))
            .collect::<Vec<_>>(),
        vec![(id5, 1), (id2, 2), (id3, 3)]
    );
    assert_eq!(view2.filtered_count, 2);

    // Invalid transitions: cannot amend already-amended turn or non-existent turn.
    assert!(matches!(
        win.amend_turn(id1, "Duplicate edit".into(), None, 170, &guard),
        Err(ContextError::InvalidTransition(_))
    ));
    assert!(matches!(
        win.amend_turn(TurnId(999), "Missing".into(), None, 170, &guard),
        Err(ContextError::TurnNotFound(TurnId(999)))
    ));

    // Stress test: 30 repeated amendments never overflow max_archive_turns!
    let mut current = id5;
    for step in 0..30u64 {
        current = win
            .amend_turn(
                current,
                format!("Synthetic revision number {step} for notebook."),
                None,
                200 + step,
                &guard,
            )
            .unwrap();
        assert!(win.all_turns().len() <= win.budget().max_archive_turns);
        assert!(
            win.all_turns()
                .windows(2)
                .all(|pair| pair[0].sequence <= pair[1].sequence)
        );
    }
    assert_eq!(win.active_turn_count(), 3);
}

#[test]
fn tombstoning_blocks_resurrection_enforces_transitions_and_supports_privacy_upgrade() {
    let conv = ConversationId::new(14).unwrap();
    let guard = StrictContextPrivacyGuard;
    let est = WhitespaceTokenEstimator;
    let grant = SessionGrantId(5);
    let mut win = BoundedLocalContextWindow::new(conv, ContextMode::Standard);

    let mut t1 = hosted_turn(
        conv,
        "Our synthetic project codename is Lantern.",
        "Logged Lantern.",
        100,
        grant,
    );
    t1.pending_observation = Some(PendingObservation {
        observation_id: ObservationId::for_turn(conv, TurnId(1), 1),
        said_at_secs: 100,
        attempts: 0,
        next_retry_at_secs: 102,
    });
    let id1 = win.append_turn(t1, &guard).unwrap();
    let id2 = win
        .append_turn(
            local_turn(
                conv,
                "Our synthetic workshop meets on Tuesdays.",
                "Noted Tuesday.",
                110,
            ),
            &guard,
        )
        .unwrap();
    let id3 = win
        .append_turn(
            local_turn(conv, "Our synthetic tent is bright orange.", "Saved.", 120),
            &guard,
        )
        .unwrap();
    let id4 = win
        .append_turn(
            local_turn(conv, "Our synthetic compass points north.", "Noted.", 125),
            &guard,
        )
        .unwrap();

    // Compact so Turn 2 (now outside the 2 protected recent turns id3/id4) enters live `carry`.
    win.compact(Some("workshop"), &est).unwrap();
    assert!(
        win.carried_statements()
            .iter()
            .any(|s| s.contains("Tuesdays"))
    );

    // Tombstone Turn 1 (`UserRetracted`) and Turn 2 (`MemoryErased`).
    win.tombstone_turn(id1, RetractionReason::UserRetracted, 200)
        .unwrap();
    let erased_cid = cid('b');
    win.tombstone_turn(
        id2,
        RetractionReason::MemoryErased {
            cid: erased_cid.clone(),
        },
        210,
    )
    .unwrap();

    // Turn 1's grants and pending observations are immediately cleared.
    let r1 = win.get_turn(id1).unwrap();
    assert!(r1.hosted_grant.is_none());
    assert!(r1.privacy.allowed_hosted_grant.is_none());
    assert!(r1.pending_observation.is_none());

    // Turn 2's text is erased and scrubbed from live carry.
    let r2 = win.get_turn(id2).unwrap();
    assert_eq!(r2.user_text, MEMORY_ERASED_PLACEHOLDER);
    assert!(r2.assistant_text.is_empty());
    assert!(
        !win.carried_statements()
            .iter()
            .any(|s| s.contains("Tuesdays"))
    );

    // Neither tombstoned turn appears in ANY export target or recap.
    for target in [
        ExportTarget::LocalModelPrompt,
        ExportTarget::MnemosyneStore,
        ExportTarget::HostedProvider { grant },
        ExportTarget::LocalPersistence,
        ExportTarget::VoiceDiagnostics,
    ] {
        let view = win.export_view(target, &guard, &est).unwrap();
        assert!(view.turns.iter().all(|t| t.id != id1 && t.id != id2));
        assert!(
            view.recap_excerpts
                .iter()
                .all(|s| !s.contains("Lantern") && !s.contains("Tuesdays"))
        );
    }

    // Cannot amend a tombstoned turn or redundantly tombstone with a non-privacy reason.
    assert!(matches!(
        win.amend_turn(id1, "Try revive".into(), None, 220, &guard),
        Err(ContextError::InvalidTransition(_))
    ));
    assert!(matches!(
        win.tombstone_turn(id1, RetractionReason::UserRetracted, 225),
        Err(ContextError::InvalidTransition(_))
    ));

    // Upgrading a non-privacy tombstone to `PrivacyRedacted` MUST succeed and scrub text!
    win.tombstone_turn(id1, RetractionReason::PrivacyRedacted, 230)
        .unwrap();
    let r1_after = win.get_turn(id1).unwrap();
    assert_eq!(r1_after.privacy.level, PrivacyLevel::SensitiveBlocked);
    assert_eq!(
        r1_after.user_text,
        BaselinePrivacyGuard::REDACTED_PLACEHOLDER
    );
    assert_eq!(
        r1_after.assistant_text,
        BaselinePrivacyGuard::REDACTED_PLACEHOLDER
    );
    assert!(
        r1_after
            .privacy
            .redacted_fields
            .contains(&"user_text".to_owned())
    );
    assert!(
        r1_after
            .privacy
            .redacted_fields
            .contains(&"assistant_text".to_owned())
    );

    // Active turns id3 and id4 remain intact and unaffected.
    assert_eq!(win.active_turn_count(), 2);
    assert_eq!(win.get_turn(id3).unwrap().status, TurnStatus::Active);
    assert_eq!(win.get_turn(id4).unwrap().status, TurnStatus::Active);
}

#[test]
fn memory_correction_receipts_propagate_across_cids_topics_pending_and_carry() {
    let conv = ConversationId::new(15).unwrap();
    let guard = StrictContextPrivacyGuard;
    let est = WhitespaceTokenEstimator;
    let mut win = BoundedLocalContextWindow::new(conv, ContextMode::Standard);

    let cid_notebook = cid('1');
    let cid_replacement = cid('2');
    let cid_tea = cid('3');
    let cid_secret = cid('4');

    // Turn 1: cites cid_notebook and has a pending observation.
    let mut t1 = local_turn(
        conv,
        "My synthetic notebook stays in the cedar desk.",
        "Your notebook is in the cedar desk.",
        100,
    );
    t1.source_cids = vec![cid_notebook.clone()];
    t1.pending_observation = Some(PendingObservation {
        observation_id: ObservationId::for_turn(conv, TurnId(1), 1),
        said_at_secs: 100,
        attempts: 2,
        next_retry_at_secs: 120,
    });
    let id1 = win.append_turn(t1, &guard).unwrap();

    // Turn 2: mentions "tea" (whole word) -> should match ForgetMatching("tea").
    let mut t2 = local_turn(
        conv,
        "I enjoy synthetic Earl Grey teas every morning.",
        "Noted your preference for tea.",
        110,
    );
    t2.source_cids = vec![cid_tea.clone()];
    let id2 = win.append_turn(t2, &guard).unwrap();

    // Turn 3: mentions "team" and "teaching" -> MUST NOT match ForgetMatching("tea")!
    let id3 = win
        .append_turn(
            local_turn(
                conv,
                "Our synthetic team is teaching Rust basics.",
                "Sounds great.",
                120,
            ),
            &guard,
        )
        .unwrap();

    // Turn 4: linked to cid_secret (to test fail-closed privacy redaction).
    let mut t4 = local_turn(
        conv,
        "Synthetic note referencing private badge ID.",
        "Acknowledged.",
        130,
    );
    t4.source_cids = vec![cid_secret.clone()];
    let id4 = win.append_turn(t4, &guard).unwrap();

    // Turn 5: unrelated local-only turn (will remain untouched).
    let id5 = win
        .append_turn(
            local_only_turn(
                conv,
                "Synthetic local checklist item seven.",
                "Kept local.",
                140,
            ),
            &guard,
        )
        .unwrap();

    // 1. Unverified non-privacy receipt MUST be rejected without mutating any turn.
    let unverified = CorrectionReceipt {
        retired_cids: vec![cid_notebook.clone()],
        replacement_cid: Some(cid_replacement.clone()),
        verified: false,
        scrubbed_query: None,
        privacy_redaction: false,
    };
    assert!(matches!(
        win.apply_memory_correction(&unverified, 200),
        Err(ContextError::InvalidTransition(_))
    ));
    assert_eq!(win.active_turn_count(), 5);

    // 2. Confirmed Supersede receipt tombstones Turn 1 (`MemorySuperseded`) and cancels pending.
    let supersede = CorrectionReceipt {
        retired_cids: vec![cid_notebook.clone()],
        replacement_cid: Some(cid_replacement),
        verified: true,
        scrubbed_query: None,
        privacy_redaction: false,
    };
    assert_eq!(win.apply_memory_correction(&supersede, 210).unwrap(), 1);
    assert_eq!(
        win.get_turn(id1).unwrap().status,
        TurnStatus::Tombstoned {
            reason: RetractionReason::MemorySuperseded {
                old_cid: cid_notebook
            },
            tombstoned_at_secs: 210
        }
    );
    assert!(win.get_turn(id1).unwrap().pending_observation.is_none());

    // 3. Confirmed ForgetMatching("tea") erases Turn 2 (plural "teas") WITHOUT touching Turn 3 ("team"/"teaching")!
    assert!(contains_topic("tea", "Earl Grey teas"));
    assert!(!contains_topic("tea", "Our team is teaching Rust"));
    let forget_tea = CorrectionReceipt {
        retired_cids: vec![cid_tea.clone()],
        replacement_cid: None,
        verified: true,
        scrubbed_query: Some("tea".into()),
        privacy_redaction: false,
    };
    assert_eq!(win.apply_memory_correction(&forget_tea, 220).unwrap(), 1);
    assert_eq!(
        win.get_turn(id2).unwrap().status,
        TurnStatus::Tombstoned {
            reason: RetractionReason::MemoryErased { cid: cid_tea },
            tombstoned_at_secs: 220
        }
    );
    assert_eq!(
        win.get_turn(id2).unwrap().user_text,
        MEMORY_ERASED_PLACEHOLDER
    );
    assert_eq!(win.get_turn(id3).unwrap().status, TurnStatus::Active);

    // 4. Privacy redaction applies fail-closed even if remote verification reported false!
    let redact_secret = CorrectionReceipt {
        retired_cids: vec![cid_secret],
        replacement_cid: None,
        verified: false,
        scrubbed_query: None,
        privacy_redaction: true,
    };
    assert_eq!(win.apply_memory_correction(&redact_secret, 230).unwrap(), 1);
    let r4 = win.get_turn(id4).unwrap();
    assert_eq!(r4.privacy.level, PrivacyLevel::SensitiveBlocked);
    assert_eq!(r4.user_text, BaselinePrivacyGuard::REDACTED_PLACEHOLDER);
    assert!(r4.source_cids.is_empty());

    // Only Turn 3 and Turn 5 remain active.
    let view = win
        .export_view(ExportTarget::LocalModelPrompt, &guard, &est)
        .unwrap();
    assert_eq!(
        view.turns.iter().map(|t| t.id).collect::<Vec<_>>(),
        vec![id3, id5]
    );
    assert_eq!(view.filtered_count, 3);
}

#[test]
fn validation_rejects_cross_conversation_and_invalid_ingest_inputs() {
    let conv_a = ConversationId::new(1).unwrap();
    let conv_b = ConversationId::new(2).unwrap();
    let guard = StrictContextPrivacyGuard;
    let mut win = BoundedLocalContextWindow::new(conv_a, ContextMode::Standard);

    // Wrong conversation ID rejected.
    let wrong_conv = local_turn(conv_b, "Hello", "Hi", 10);
    assert!(matches!(
        win.append_turn(wrong_conv, &guard),
        Err(ContextError::InvalidTransition(_))
    ));

    // Pre-tombstoned turn rejected.
    let mut dead_turn = local_turn(conv_a, "Hello", "Hi", 10);
    dead_turn.status = TurnStatus::Tombstoned {
        reason: RetractionReason::UserRetracted,
        tombstoned_at_secs: 10,
    };
    assert!(matches!(
        win.append_turn(dead_turn, &guard),
        Err(ContextError::InvalidTransition(_))
    ));

    // Explicit monotonic turn ID accepted, duplicate rejected.
    let mut explicit = local_turn(conv_a, "First explicit turn", "OK", 10);
    explicit.id = TurnId(5);
    explicit.sequence = 5;
    assert_eq!(
        win.append_turn(explicit.clone(), &guard).unwrap(),
        TurnId(5)
    );
    assert!(matches!(
        win.append_turn(explicit, &guard),
        Err(ContextError::InvalidTransition(_))
    ));

    // Pending observation cannot be attached to a LocalOnly turn.
    let local_only_id = win
        .append_turn(
            local_only_turn(conv_a, "Device-only note", "OK", 20),
            &guard,
        )
        .unwrap();
    let pending = PendingObservation {
        observation_id: ObservationId::for_turn(conv_a, local_only_id, 1),
        said_at_secs: 20,
        attempts: 0,
        next_retry_at_secs: 22,
    };
    assert!(matches!(
        win.set_pending_observation(local_only_id, Some(pending)),
        Err(ContextError::PrivacyBlocked(_))
    ));

    // SensitiveBlocked tag cannot be downgraded back to Ordinary.
    win.tombstone_turn(local_only_id, RetractionReason::PrivacyRedacted, 30)
        .unwrap();
    assert!(matches!(
        win.set_turn_privacy_tag(local_only_id, PrivacyTag::default()),
        Err(ContextError::PrivacyBlocked(_))
    ));

    // Invalid ContextTurn struct with mismatched hosted_grant vs allowed_hosted_grant rejected.
    let mut mismatched = hosted_turn(conv_a, "Synthetic chat", "Reply", 40, SessionGrantId(1));
    mismatched.privacy.allowed_hosted_grant = Some(SessionGrantId(2));
    assert!(matches!(
        win.append_turn(mismatched, &guard),
        Err(ContextError::PrivacyBlocked(_))
    ));

    // Confirm no unrequested turns leaked in.
    assert_eq!(win.all_turns().len(), 2);
    assert!(matches!(
        win.all_turns()[0],
        ContextTurn { id: TurnId(5), .. }
    ));
}

#[test]
fn elective_pressure_compaction_respects_threshold_band_goal_priority_and_focus_guards() {
    let conv = ConversationId::new(16).unwrap();
    let guard = StrictContextPrivacyGuard;
    // Prompt limit = 200 - 40 = 160 tokens.
    // 80% threshold = 128 tokens; 70% target band = 112 tokens.
    let budget = ContextBudget {
        mode: ContextMode::Standard,
        max_active_turns: 16,
        max_archive_turns: 16,
        token_ceiling: 200,
        reserved_reply_tokens: 40,
        protected_recent_turns: 2,
    };
    let est = FixedPerWordEstimator(10);
    let mut win = BoundedLocalContextWindow::with_budget(conv, budget).unwrap();

    // Append 3 turns totaling 110 tokens (<= 128 threshold): compact(None) must be a no-op.
    win.append_turn(
        local_turn(conv, "Our goal is copper roofing", "OK", 10), // 60 tokens
        &guard,
    )
    .unwrap();
    win.append_turn(local_turn(conv, "Check roof pitch", "Done", 20), &guard) // 40 tokens
        .unwrap();
    assert_eq!(win.compact(None, &est).unwrap(), 0);
    assert_eq!(win.context_offset(), 0);

    // Push past 80% threshold (total = 60 + 40 + 50 + 40 = 190 > 128).
    win.append_turn(
        local_turn(conv, "Measure porch rails twice", "Noted", 30), // 50 tokens
        &guard,
    )
    .unwrap();
    win.append_turn(local_turn(conv, "Order brass nails", "OK", 40), &guard) // 40 tokens
        .unwrap();

    let compacted = win.compact(None, &est).unwrap();
    assert!(compacted >= 1);
    let view = win
        .export_view(ExportTarget::LocalModelPrompt, &guard, &est)
        .unwrap();
    assert!(view.estimated_tokens <= 160);
    assert!(view.turns.len() >= 2);
    // Goal statement ("Our goal ...") is prioritized first in non-focused recap.
    assert_eq!(
        view.recap_excerpts.first().map(String::as_str),
        Some("Our goal is copper roofing")
    );

    // Sensitive or overlong focus topics are rejected fail-closed.
    assert!(matches!(
        win.compact(Some("my password is synthetic-focus-secret"), &est),
        Err(ContextError::PrivacyBlocked(_))
    ));
    let long_topic = "x".repeat(101);
    assert!(matches!(
        win.compact(Some(&long_topic), &est),
        Err(ContextError::BudgetExceeded { .. })
    ));
}

#[test]
fn offset_and_carry_invariants_hold_under_compacted_amend_tombstone_and_evicted_topic_scrub() {
    let conv = ConversationId::new(17).unwrap();
    let guard = StrictContextPrivacyGuard;
    let est = WhitespaceTokenEstimator;
    let mut win = BoundedLocalContextWindow::new(conv, ContextMode::Standard);

    // Populate 5 active turns.
    for i in 1..=5u64 {
        win.append_turn(
            local_turn(
                conv,
                format!("Synthetic workshop fact number {i} mentions cedar."),
                format!("Reply {i}."),
                100 + i,
            ),
            &guard,
        )
        .unwrap();
    }

    // Compact down to protected recent turns [T4, T5] -> context_offset == 3.
    win.compact(Some("workshop"), &est).unwrap();
    assert_eq!(win.context_offset(), 3);

    // Case A: Amend compacted turn T2 -> T6 stays compacted before offset; live turns stay [T4, T5].
    let t6 = win
        .amend_turn(
            TurnId(2),
            "Synthetic workshop fact two revised to spruce.".into(),
            None,
            200,
            &guard,
        )
        .unwrap();
    assert_eq!(win.context_offset(), 3);
    let view_a = win
        .export_view(ExportTarget::LocalModelPrompt, &guard, &est)
        .unwrap();
    assert_eq!(
        view_a.turns.iter().map(|t| t.id).collect::<Vec<_>>(),
        vec![TurnId(4), TurnId(5)]
    );
    assert!(view_a.recap_excerpts.iter().any(|s| s.contains("spruce")));

    // Case B: Amend live turn T4 -> T7 replaces T4 in live slice [T7, T5].
    let t7 = win
        .amend_turn(
            TurnId(4),
            "Synthetic live turn four updated.".into(),
            None,
            210,
            &guard,
        )
        .unwrap();
    assert_eq!(win.context_offset(), 3);
    let view_b = win
        .export_view(ExportTarget::LocalModelPrompt, &guard, &est)
        .unwrap();
    assert_eq!(
        view_b.turns.iter().map(|t| t.id).collect::<Vec<_>>(),
        vec![t7, TurnId(5)]
    );

    // Case C: Tombstone compacted turn T1 -> context_offset decrements to 2; live slice stays [T7, T5].
    win.tombstone_turn(TurnId(1), RetractionReason::UserRetracted, 220)
        .unwrap();
    assert_eq!(win.context_offset(), 2);
    let view_c = win
        .export_view(ExportTarget::LocalModelPrompt, &guard, &est)
        .unwrap();
    assert_eq!(
        view_c.turns.iter().map(|t| t.id).collect::<Vec<_>>(),
        vec![t7, TurnId(5)]
    );

    // Case D: Tombstone both an Amended original (T2) AND its replacement (T6) ("forget both versions").
    win.tombstone_turn(TurnId(2), RetractionReason::UserRetracted, 225)
        .unwrap();
    assert_eq!(win.context_offset(), 2); // T2 was already non-active
    win.tombstone_turn(t6, RetractionReason::UserRetracted, 226)
        .unwrap();
    assert_eq!(win.context_offset(), 1); // T6 was active before offset

    // Evict older archive entries by appending 16 new turns so early "cedar" statement lives ONLY in `carry`.
    win.clear_recap();
    let mut win2 = BoundedLocalContextWindow::new(conv, ContextMode::Standard);
    win2.append_turn(
        local_turn(conv, "My synthetic lantern uses cedar oil.", "Noted.", 10),
        &guard,
    )
    .unwrap();
    for i in 2..=20u64 {
        win2.append_turn(
            local_turn(
                conv,
                format!("Unrelated synthetic hiking note number {i}."),
                "OK",
                10 + i,
            ),
            &guard,
        )
        .unwrap();
    }
    assert!(win2.get_turn(TurnId(1)).is_none()); // evicted from archive ring
    assert!(
        win2.carried_statements()
            .iter()
            .any(|s| s.contains("cedar"))
    );

    // Empty-CID topic ForgetMatching scrubs even carried rollover statements from evicted turns!
    let topic_only = CorrectionReceipt {
        retired_cids: Vec::new(),
        replacement_cid: None,
        verified: true,
        scrubbed_query: Some("cedar".into()),
        privacy_redaction: false,
    };
    win2.apply_memory_correction(&topic_only, 300).unwrap();
    assert!(
        !win2
            .carried_statements()
            .iter()
            .any(|s| s.contains("cedar"))
    );
}
