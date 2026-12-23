//! Deterministic outage, timeout, malformed-response, pause/resume, and
//! clock-driven observation retry tests (zero sleeps, zero real stores).

use burnos::continuity::mnemosyne::{
    AdapterHealth, BurnosMnemosyneAdapter, MnemosyneAdapterConfig, SyntheticFixtures,
    SyntheticMnemosyneTransport, TransportFault, format_utc_iso8601,
};
use burnos::continuity::types::{OBSERVATION_BACKOFF_SCHEDULE_SECS, OBSERVATION_RETRY_WINDOW_SECS};
use burnos::continuity::{
    BaselinePrivacyGuard, Clock, ConversationId, CorrectionAction, MemoryError, MnemosyneAdapter,
    MnemosyneRequest, ObservationId, PendingObservation, PlatformProfile, PrivacyTag,
    RetractionReason, RetrievalQuery, SessionGrantId, TurnId, TurnStatus, VirtualClock,
};

#[test]
fn deterministic_timeout_outage_and_malformed_degradation_recover_cleanly() {
    let guard = BaselinePrivacyGuard;
    let conv = ConversationId::new(8).unwrap();
    let (transport, catalog) = SyntheticFixtures::standard_voice_transport(PlatformProfile::MacOs);
    let mut adapter = BurnosMnemosyneAdapter::new(transport);
    adapter.verify_handshake().unwrap();

    // 1. Latency exceeding background budget (125 ms) degrades deterministically to Timeout.
    adapter.transport_mut().set_simulated_latency_ms(250);
    let timed_out = adapter.retrieve(
        RetrievalQuery {
            query: "synthetic notebook".into(),
            conversation: conv,
            max_hits: 4,
            token_budget: 650,
            timeout_ms: 125,
        },
        &guard,
    );
    assert!(timed_out.hits.is_empty());
    assert_eq!(
        timed_out.degraded,
        Some(MemoryError::Timeout {
            operation: "search",
            budget_ms: 125,
        })
    );
    assert_eq!(adapter.consecutive_failures(), 1);
    assert!(matches!(adapter.health(), AdapterHealth::Degraded { .. }));
    let notice = adapter.degraded_voice_notice(&guard).unwrap();
    assert!(notice.contains("timed out"));

    // 2. Explicit recall with larger timeout budget (12_000 ms) succeeds and clears degradation!
    let recovered = adapter.retrieve(
        RetrievalQuery {
            query: "synthetic notebook".into(),
            conversation: conv,
            max_hits: 4,
            token_budget: 650,
            timeout_ms: 12_000,
        },
        &guard,
    );
    assert!(recovered.degraded.is_none());
    assert_eq!(recovered.hits.len(), 1);
    assert_eq!(recovered.hits[0].cid, catalog.notebook_cid);
    assert_eq!(adapter.consecutive_failures(), 0);
    assert!(matches!(adapter.health(), AdapterHealth::Healthy { .. }));
    assert!(adapter.degraded_voice_notice(&guard).is_none());

    // 3. Wrong response variant & malformed payloads degrade cleanly without crashing.
    adapter.transport_mut().set_simulated_latency_ms(0);
    adapter
        .transport_mut()
        .push_fault(TransportFault::WrongResponseVariant);
    let wrong_variant = adapter.retrieve(
        RetrievalQuery {
            query: "synthetic notebook".into(),
            conversation: conv,
            max_hits: 4,
            token_budget: 650,
            timeout_ms: 125,
        },
        &guard,
    );
    assert!(wrong_variant.hits.is_empty());
    assert!(matches!(
        wrong_variant.degraded,
        Some(MemoryError::MalformedResponse(_))
    ));
    assert!(
        adapter
            .degraded_voice_notice(&guard)
            .unwrap()
            .contains("unexpected response")
    );

    // Wrong variant on save_explicit and health_check also return MalformedResponse.
    adapter
        .transport_mut()
        .push_fault(TransportFault::WrongResponseVariant);
    assert!(matches!(
        adapter.save_explicit("My desk lamp is matte black.", conv, &guard),
        Err(MemoryError::MalformedResponse(_))
    ));

    adapter
        .transport_mut()
        .push_fault(TransportFault::WrongResponseVariant);
    assert!(matches!(
        adapter.health_check(&guard),
        Err(MemoryError::MalformedResponse(_))
    ));

    // Empty episode_id receipt on observe_turn is caught as MalformedResponse.
    let clock = VirtualClock::from_secs(1_760_000_000);
    let turn = SyntheticFixtures::sample_turn(
        conv,
        TurnId(1),
        1,
        "My mug is terracotta.",
        "That sounds sturdy.",
        clock.now_secs(),
    );
    adapter
        .transport_mut()
        .push_fault(TransportFault::EmptyEpisodeReceipt);
    assert!(matches!(
        adapter.deliver_or_enqueue_turn(&turn, &clock, &guard),
        Err(MemoryError::MalformedResponse(_))
    ));

    // 4. Persistent outage degrades every operation clearly until service returns.
    adapter
        .transport_mut()
        .set_persistent_outage(Some(MemoryError::Unavailable("stdio pipe closed".into())));
    let offline = adapter.retrieve(
        RetrievalQuery {
            query: "synthetic notebook".into(),
            conversation: conv,
            max_hits: 4,
            token_budget: 650,
            timeout_ms: 125,
        },
        &guard,
    );
    assert!(matches!(
        offline.degraded,
        Some(MemoryError::Unavailable(_))
    ));
    assert!(
        adapter
            .degraded_voice_notice(&guard)
            .unwrap()
            .contains("unavailable")
    );

    adapter.transport_mut().set_persistent_outage(None);
    assert!(adapter.health_check(&guard).is_ok());
    assert!(matches!(adapter.health(), AdapterHealth::Healthy { .. }));
}

#[test]
fn pause_blocks_reads_and_writes_with_zero_rpc_while_health_status_remains_available() {
    let guard = BaselinePrivacyGuard;
    let conv = ConversationId::new(9).unwrap();
    let clock = VirtualClock::from_secs(1_760_000_000);
    let (transport, catalog) = SyntheticFixtures::standard_voice_transport(PlatformProfile::MacOs);
    let mut adapter = BurnosMnemosyneAdapter::new(transport);
    adapter.verify_handshake().unwrap();

    adapter.pause();
    assert!(adapter.is_paused());
    assert_eq!(adapter.health(), AdapterHealth::Paused);
    assert!(
        adapter
            .degraded_voice_notice(&guard)
            .unwrap()
            .contains("paused")
    );

    // Every read/write/correction/observation must fail closed with Paused and 0 RPCs.
    let ret = adapter.retrieve(
        RetrievalQuery {
            query: "synthetic notebook".into(),
            conversation: conv,
            max_hits: 4,
            token_budget: 650,
            timeout_ms: 125,
        },
        &guard,
    );
    assert_eq!(ret.degraded, Some(MemoryError::Paused));
    assert!(ret.hits.is_empty());

    assert_eq!(
        adapter.save_explicit("My sketchbook is cream.", conv, &guard),
        Err(MemoryError::Paused)
    );
    let turn = SyntheticFixtures::sample_turn(
        conv,
        TurnId(1),
        1,
        "My sketchbook is cream.",
        "Nice choice.",
        clock.now_secs(),
    );
    assert_eq!(
        adapter.deliver_or_enqueue_turn(&turn, &clock, &guard),
        Err(MemoryError::Paused)
    );
    assert_eq!(
        adapter.apply_correction(
            CorrectionAction::Redact {
                cid: catalog.notebook_cid.clone(),
                reason: "privacy".into(),
            },
            &guard,
        ),
        Err(MemoryError::Paused)
    );
    assert_eq!(
        adapter.get_verified_record(&catalog.notebook_cid, &guard),
        Err(MemoryError::Paused)
    );
    assert_eq!(adapter.list_preferences(&guard), Err(MemoryError::Paused));
    assert_eq!(
        adapter.preview_forget_matching("notebook", &guard),
        Err(MemoryError::Paused)
    );
    assert!(adapter.transport().request_log().is_empty());

    // "Memory status" (health_check) still works while paused.
    assert!(adapter.health_check(&guard).is_ok());
    assert_eq!(adapter.transport().request_log().len(), 1);

    // Resuming restores normal operations.
    adapter.resume();
    assert!(!adapter.is_paused());
    let resumed = adapter.retrieve(
        RetrievalQuery {
            query: "synthetic notebook".into(),
            conversation: conv,
            max_hits: 4,
            token_budget: 650,
            timeout_ms: 125,
        },
        &guard,
    );
    assert!(resumed.degraded.is_none());
    assert_eq!(resumed.hits.len(), 1);

    // "Only remember what I ask" (`record_turns = false`) skips automatic turns but allows explicit saves.
    adapter.set_record_turns(false);
    assert_eq!(
        adapter.deliver_or_enqueue_turn(&turn, &clock, &guard),
        Ok(None)
    );
    assert!(
        adapter
            .save_explicit("My sketchbook is linen bound.", conv, &guard)
            .is_ok()
    );
}

#[test]
fn clock_driven_retry_queue_honors_backoff_schedule_idempotency_and_hosted_turn_eligibility() {
    let guard = BaselinePrivacyGuard;
    let conv = ConversationId::new(19).unwrap();
    let start_secs = 1_760_000_000;
    let clock = VirtualClock::from_secs(start_secs);
    let mut adapter = BurnosMnemosyneAdapter::new(SyntheticMnemosyneTransport::new());

    // Eligible completed hosted conversation turn still follows local recording setting.
    let mut turn = SyntheticFixtures::sample_turn(
        conv,
        TurnId(4),
        1,
        "I keep my synthetic compass in the oak drawer.",
        "Stored safely in the oak drawer.",
        start_secs,
    );
    turn.hosted_grant = Some(SessionGrantId(7));

    // Put service into persistent outage so initial delivery enqueues a PendingObservation.
    adapter
        .transport_mut()
        .set_persistent_outage(Some(MemoryError::Unavailable("service restarting".into())));
    let queued = adapter
        .deliver_or_enqueue_turn(&turn, &clock, &guard)
        .expect("outage should enqueue instead of erroring")
        .expect("pending observation created");
    assert_eq!(
        queued.observation_id,
        ObservationId::for_turn(conv, TurnId(4), 1)
    );
    assert_eq!(queued.said_at_secs, start_secs);
    assert_eq!(queued.attempts, 1);
    assert_eq!(
        queued.next_retry_at_secs,
        start_secs + OBSERVATION_BACKOFF_SCHEDULE_SECS[0]
    );
    turn.pending_observation = Some(queued.clone());

    let mut pending = vec![queued];
    let turns = [turn];

    // Verify full progressive backoff schedule: [2, 5, 15, 45, 120, 120] seconds!
    let expected_delays = [5u64, 15, 45, 120, 120];
    for (idx, expected_next_delay) in expected_delays.into_iter().enumerate() {
        let due_at = pending[0].next_retry_at_secs;
        // 1 second before due_at: must NOT call transport.
        let before_count = adapter.transport().request_log().len();
        clock.advance_secs(due_at - clock.now_secs() - 1);
        let early = adapter.drain_pending_retries(&mut pending, &turns, &clock, &guard);
        assert!(early.is_empty());
        assert_eq!(adapter.transport().request_log().len(), before_count);

        // Advance exactly to due_at: executes retry and schedules next backoff step.
        clock.advance_secs(1);
        let outcomes = adapter.drain_pending_retries(&mut pending, &turns, &clock, &guard);
        assert_eq!(outcomes.len(), 1);
        assert!(matches!(outcomes[0].1, Err(MemoryError::Unavailable(_))));
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].attempts, (idx + 2) as u8);
        assert_eq!(
            pending[0].next_retry_at_secs,
            clock.now_secs() + expected_next_delay
        );
    }

    // Service recovers -> next due tick succeeds with the EXACT original observation_id and UTC time!
    adapter.transport_mut().set_persistent_outage(None);
    let final_due = pending[0].next_retry_at_secs;
    clock.advance_secs(final_due - clock.now_secs());
    let delivered = adapter.drain_pending_retries(&mut pending, &turns, &clock, &guard);
    assert_eq!(delivered.len(), 1);
    assert!(delivered[0].1.is_ok());
    assert!(pending.is_empty());
    assert_eq!(adapter.transport().observed_count(), 1);

    // Verify the exact idempotent observation_id and original utterance timestamp were preserved.
    let last_req = adapter.transport().request_log().last().unwrap();
    match last_req {
        MnemosyneRequest::ObserveTurn {
            observation_id,
            mentioned_at_utc,
            session_id,
            ..
        } => {
            assert_eq!(*observation_id, ObservationId::for_turn(conv, TurnId(4), 1));
            assert_eq!(*mentioned_at_utc, format_utc_iso8601(start_secs));
            assert_eq!(session_id, "voice-19");
        }
        other => panic!("expected ObserveTurn, got {other:?}"),
    }

    // Crash-recovery replay with the same observation_id is strictly idempotent (no duplicate).
    let replay_result = adapter.deliver_or_enqueue_turn(&turns[0], &clock, &guard);
    assert_eq!(replay_result, Ok(None));
    assert_eq!(adapter.transport().observed_count(), 1);

    // Recall confirms the observed user statement is searchable, while assistant reply is not.
    let recall = adapter.retrieve(
        RetrievalQuery {
            query: "synthetic compass".into(),
            conversation: conv,
            max_hits: 4,
            token_budget: 650,
            timeout_ms: 125,
        },
        &guard,
    );
    assert_eq!(recall.hits.len(), 1);
    assert_eq!(
        recall.hits[0].text,
        "I keep my synthetic compass in the oak drawer."
    );
}

#[test]
fn retry_queue_expires_after_24h_drops_evicted_or_retracted_turns_and_caps_queue_size() {
    let guard = BaselinePrivacyGuard;
    let conv = ConversationId::new(25).unwrap();
    let start_secs = 1_760_000_000;
    let clock = VirtualClock::from_secs(start_secs);

    let mut cfg = MnemosyneAdapterConfig::for_platform(PlatformProfile::Windows);
    cfg.max_pending_observations = 4;
    let mut adapter = BurnosMnemosyneAdapter::with_config(SyntheticMnemosyneTransport::new(), cfg);

    // Turn 1: will expire past 24 hours.
    let t_expired = SyntheticFixtures::sample_turn(
        conv,
        TurnId(1),
        1,
        "Old turn past retry window.",
        "Okay.",
        start_secs,
    );
    // Turn 2: tombstoned before retry executes.
    let mut t_tombstoned = SyntheticFixtures::sample_turn(
        conv,
        TurnId(2),
        2,
        "Retracted fact about green boat.",
        "Noted.",
        start_secs + 100,
    );
    t_tombstoned.status = TurnStatus::Tombstoned {
        reason: RetractionReason::UserRetracted,
        tombstoned_at_secs: start_secs + 120,
    };
    // Turn 3: retroactively tagged LocalOnly before retry executes.
    let mut t_local_only = SyntheticFixtures::sample_turn(
        conv,
        TurnId(3),
        3,
        "Changed mind, keep this local.",
        "Kept local.",
        start_secs + 200,
    );
    t_local_only.privacy = PrivacyTag::local_only();
    // Turn 4: valid survivor (only this one should reach Mnemosyne!).
    let t_valid = SyntheticFixtures::sample_turn(
        conv,
        TurnId(4),
        4,
        "My synthetic fountain pen is slate gray.",
        "Slate gray noted.",
        start_secs + 300,
    );

    // Notice Turn 5 is NOT in `turns` slice (simulating eviction from local archive ring),
    // and we enqueue 5 items to also verify the `max_pending_observations = 4` ceiling!
    let mut pending = vec![
        PendingObservation {
            observation_id: ObservationId::for_turn(conv, TurnId(99), 1),
            said_at_secs: start_secs - 10, // oldest -> evicted by queue ceiling
            attempts: 1,
            next_retry_at_secs: start_secs,
        },
        PendingObservation {
            observation_id: ObservationId::for_turn(conv, TurnId(1), 1),
            said_at_secs: start_secs,
            attempts: 1,
            next_retry_at_secs: start_secs + 2,
        },
        PendingObservation {
            observation_id: ObservationId::for_turn(conv, TurnId(2), 1),
            said_at_secs: start_secs + 100,
            attempts: 1,
            next_retry_at_secs: start_secs + 102,
        },
        PendingObservation {
            observation_id: ObservationId::for_turn(conv, TurnId(3), 1),
            said_at_secs: start_secs + 200,
            attempts: 1,
            next_retry_at_secs: start_secs + 202,
        },
        PendingObservation {
            observation_id: ObservationId::for_turn(conv, TurnId(4), 1),
            said_at_secs: start_secs + 300,
            attempts: 1,
            next_retry_at_secs: start_secs + 302,
        },
    ];

    // Advance clock to start_secs + 24h + 1s: Turn 1 is expired (> 86_400s),
    // while Turns 2..=4 are still inside the 24h window.
    clock.advance_secs(OBSERVATION_RETRY_WINDOW_SECS + 1);
    let turns = [t_expired, t_tombstoned, t_local_only, t_valid];
    let results = adapter.drain_pending_retries(&mut pending, &turns, &clock, &guard);

    assert!(pending.is_empty());
    assert_eq!(results.len(), 5);
    assert!(matches!(results[0].1, Err(MemoryError::StaleSource(_)))); // queue cap eviction
    assert!(matches!(results[1].1, Err(MemoryError::StaleSource(_)))); // 24h expiry
    assert!(matches!(results[2].1, Err(MemoryError::StaleSource(_)))); // tombstoned
    assert!(matches!(results[3].1, Err(MemoryError::PrivacyBlocked(_)))); // LocalOnly
    assert!(results[4].1.is_ok()); // valid Turn 4 delivered!

    // Only Turn 4 reached the transport!
    assert_eq!(adapter.transport().request_log().len(), 1);
    assert_eq!(adapter.transport().observed_count(), 1);

    // Explicit cancellation helper clears queued observations cleanly.
    let mut to_cancel = vec![PendingObservation {
        observation_id: ObservationId::for_turn(conv, TurnId(7), 1),
        said_at_secs: clock.now_secs(),
        attempts: 1,
        next_retry_at_secs: clock.now_secs() + 2,
    }];
    assert_eq!(
        BurnosMnemosyneAdapter::<SyntheticMnemosyneTransport>::cancel_pending_observations(
            &mut to_cancel
        ),
        1
    );
    assert!(to_cancel.is_empty());
}
