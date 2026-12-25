//! Comprehensive unit and end-to-end tests for multiple voice agent teams,
//! global one-speaker-at-a-time speech arbitration, cross-team handoffs,
//! per-team lifecycle isolation, JSON persistence, and natural voice parsing.

use super::*;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

fn temp_profile(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "burnos-voice-teams-{label}-{}-{seq}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp profile dir");
    dir
}

struct TempDirGuard(PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// =========================================================================
// 1. SpeechFloor Arbitrator: One Speaker at a Time, Priority, Preemption, Dedupe
// =========================================================================

#[test]
fn speech_floor_enforces_strictly_one_speaker_and_priority_order() {
    let mut floor = SpeechFloor::new();
    assert!(floor.is_idle());
    assert_eq!(floor.state(), FloorState::Idle);

    // Priority ordering invariant.
    assert!(SpeechPriority::Urgent > SpeechPriority::UserRequested);
    assert!(SpeechPriority::UserRequested > SpeechPriority::Completion);
    assert!(SpeechPriority::Completion > SpeechPriority::Progress);

    let research = SpeakerRef::team(1, "research", Some(0));
    let coding = SpeakerRef::team(2, "coding", Some(1));
    let qa = SpeakerRef::team(3, "qa", Some(2));
    let ops = SpeakerRef::team(4, "ops", Some(3));

    // First speaker acquires floor immediately.
    let first = match floor.submit(
        research.clone(),
        SpeechPriority::Progress,
        "Scanning workspace crates.",
        None,
        100,
    ) {
        EnqueueOutcome::Granted(g) => g,
        other => panic!("expected immediate grant, got {other:?}"),
    };
    assert_eq!(first.speaker.team_id, Some(1));
    assert_eq!(first.attributed_text, "Research team: Scanning workspace crates.");
    assert!(floor.is_grant_valid(first.request_id, first.generation));

    // Concurrent teams submit at all four priorities while Research holds the floor.
    // NONE of them may speak concurrently!
    assert!(matches!(
        floor.submit(coding.clone(), SpeechPriority::Progress, "Compiling parser.", None, 101),
        EnqueueOutcome::Queued { .. }
    ));
    assert!(matches!(
        floor.submit(qa.clone(), SpeechPriority::Completion, "All 24 unit tests passed.", None, 102),
        EnqueueOutcome::Queued { .. }
    ));
    assert!(matches!(
        floor.submit(
            SpeakerRef::coordinator(),
            SpeechPriority::UserRequested,
            "You have 4 active teams.",
            None,
            103
        ),
        EnqueueOutcome::Queued { .. }
    ));
    assert!(matches!(
        floor.submit(ops.clone(), SpeechPriority::Urgent, "Build lockfile mismatch detected.", None, 104),
        EnqueueOutcome::Queued { .. }
    ));

    // Still strictly Research holding the floor; 4 queued in exact priority order.
    assert_eq!(floor.current_speaker().map(|g| g.request_id), Some(first.request_id));
    assert_eq!(floor.pending_count(), 4);
    let queued_priorities: Vec<SpeechPriority> =
        floor.pending_queue().iter().map(|r| r.priority).collect();
    assert_eq!(
        queued_priorities,
        vec![
            SpeechPriority::Urgent,
            SpeechPriority::UserRequested,
            SpeechPriority::Completion,
            SpeechPriority::Progress,
        ]
    );

    // Stale finish_current with wrong request_id must NOT release the floor.
    assert!(floor.finish_current(999, 105).is_none());
    assert_eq!(floor.current_speaker().map(|g| g.request_id), Some(first.request_id));

    // Drain one by one and assert exact priority order: Urgent -> UserRequested -> Completion -> Progress.
    let g2 = floor.finish_current(first.request_id, 106).expect("urgent next");
    assert_eq!(g2.priority, SpeechPriority::Urgent);
    assert_eq!(g2.speaker.team_id, Some(4));

    let g3 = floor.finish_current(g2.request_id, 107).expect("user requested next");
    assert_eq!(g3.priority, SpeechPriority::UserRequested);
    assert_eq!(g3.attributed_text, "You have 4 active teams.");

    let g4 = floor.finish_current(g3.request_id, 108).expect("completion next");
    assert_eq!(g4.priority, SpeechPriority::Completion);
    assert_eq!(g4.speaker.team_id, Some(3));

    let g5 = floor.finish_current(g4.request_id, 109).expect("progress next");
    assert_eq!(g5.priority, SpeechPriority::Progress);
    assert_eq!(g5.speaker.team_id, Some(2));

    assert!(floor.finish_current(g5.request_id, 110).is_none());
    assert!(floor.is_idle());
    assert_eq!(floor.spoken_history().len(), 5);
}

#[test]
fn speech_floor_fifo_within_same_priority() {
    let mut floor = SpeechFloor::new();
    let t1 = SpeakerRef::team(1, "alpha", None);
    let t2 = SpeakerRef::team(2, "beta", None);
    let t3 = SpeakerRef::team(3, "gamma", None);

    let active = match floor.submit(t1.clone(), SpeechPriority::Completion, "First", None, 10) {
        EnqueueOutcome::Granted(g) => g,
        _ => panic!("expected grant"),
    };
    floor.submit(t2.clone(), SpeechPriority::Completion, "Second", None, 11);
    floor.submit(t3.clone(), SpeechPriority::Completion, "Third", None, 12);

    let second = floor.finish_current(active.request_id, 13).expect("second");
    assert_eq!(second.text, "Second");
    let third = floor.finish_current(second.request_id, 14).expect("third");
    assert_eq!(third.text, "Third");
    assert!(floor.finish_current(third.request_id, 15).is_none());
}

#[test]
fn speech_floor_preempts_immediately_on_user_speech_and_cancel() {
    let mut floor = SpeechFloor::new();
    let coding = SpeakerRef::team(1, "coding", None);
    let qa = SpeakerRef::team(2, "qa", None);
    let research = SpeakerRef::team(3, "research", None);

    let active = match floor.submit(
        coding.clone(),
        SpeechPriority::Progress,
        "Refactoring the parser module.",
        None,
        200,
    ) {
        EnqueueOutcome::Granted(g) => g,
        _ => panic!("expected grant"),
    };
    let old_gen = active.generation;

    // Queue one Progress (should drop on user barge-in) and one Completion (should survive).
    floor.submit(research.clone(), SpeechPriority::Progress, "Reading docs.", None, 201);
    floor.submit(qa.clone(), SpeechPriority::Completion, "QA suite passed.", None, 202);

    // User begins speaking -> immediate preemption!
    let rec = floor
        .preempt_for_user_speech(205)
        .expect("active speaker should be preempted");
    assert_eq!(rec.reason, PreemptReason::UserSpeech);
    assert_eq!(rec.grant.request_id, active.request_id);
    assert!(!rec.requeued);
    assert!(floor.is_user_speaking());
    assert_eq!(floor.state(), FloorState::UserHoldingFloor { since: 205 });
    assert!(floor.generation() > old_gen);
    // Old audio callback MUST now fail generation validation!
    assert!(!floor.is_grant_valid(active.request_id, old_gen));

    // Progress was pruned; Completion remains queued.
    assert_eq!(floor.pending_count(), 1);
    assert_eq!(floor.pending_queue()[0].priority, SpeechPriority::Completion);

    // While user holds floor, even an Urgent team alert queues rather than talking over user!
    assert!(matches!(
        floor.submit(coding.clone(), SpeechPriority::Urgent, "Disk space low.", None, 206),
        EnqueueOutcome::Queued { position: 0, .. }
    ));
    assert!(floor.current_speaker().is_none());

    // User finishes speaking -> Urgent speaks first with updated generation.
    let resumed = floor.end_user_speech(208).expect("urgent should take floor");
    assert_eq!(resumed.priority, SpeechPriority::Urgent);
    assert_eq!(resumed.generation, floor.generation());
    assert!(floor.is_grant_valid(resumed.request_id, resumed.generation));

    // User says cancel with clear_queue=true -> silences immediately and wipes queue.
    let cancel_rec = floor
        .preempt_for_cancel(true, 210)
        .expect("urgent should be preempted on cancel");
    assert_eq!(cancel_rec.reason, PreemptReason::UserCancel);
    assert!(!floor.is_grant_valid(resumed.request_id, resumed.generation));
    assert!(floor.is_idle());
    assert_eq!(floor.pending_count(), 0);
}

#[test]
fn speech_floor_deduplicates_stale_progress_and_expires_old_ticks() {
    let mut floor = SpeechFloor::new().with_limits(32, 30);
    let coding = SpeakerRef::team(1, "coding", None);
    let qa = SpeakerRef::team(2, "qa", None);
    let research = SpeakerRef::team(3, "research", None);

    // Research holds floor.
    let active = match floor.submit(
        research.clone(),
        SpeechPriority::Completion,
        "Research brief ready.",
        None,
        1000,
    ) {
        EnqueueOutcome::Granted(g) => g,
        _ => panic!("expected grant"),
    };

    // Coding emits rapid progress updates on the same team/default dedupe key.
    assert!(matches!(
        floor.submit(coding.clone(), SpeechPriority::Progress, "10 percent done.", None, 1001),
        EnqueueOutcome::Queued { replaced_stale: 0, .. }
    ));
    assert!(matches!(
        floor.submit(coding.clone(), SpeechPriority::Progress, "50 percent done.", None, 1002),
        EnqueueOutcome::Queued { replaced_stale: 1, .. }
    ));
    assert!(matches!(
        floor.submit(coding.clone(), SpeechPriority::Progress, "90 percent done.", None, 1003),
        EnqueueOutcome::Queued { replaced_stale: 1, .. }
    ));

    // QA emits progress on a distinct team -> NOT collapsed with Coding!
    assert!(matches!(
        floor.submit(qa.clone(), SpeechPriority::Progress, "Running smoke tests.", None, 1004),
        EnqueueOutcome::Queued { replaced_stale: 0, .. }
    ));

    // Coding emits progress on an explicit distinct dedupe_key -> kept separately!
    assert!(matches!(
        floor.submit(
            coding.clone(),
            SpeechPriority::Progress,
            "Benchmarks compiling.",
            Some("bench".to_owned()),
            1005
        ),
        EnqueueOutcome::Queued { replaced_stale: 0, .. }
    ));

    // Only 3 queued progress entries remain (Coding default="90%", QA default, Coding "bench").
    assert_eq!(floor.pending_count(), 3);
    assert_eq!(floor.dropped_stale_count(), 2);
    let texts: Vec<&str> = floor.pending_queue().iter().map(|r| r.text.as_str()).collect();
    assert_eq!(
        texts,
        vec![
            "90 percent done.",
            "Running smoke tests.",
            "Benchmarks compiling."
        ]
    );

    // Advance time past the 30-second TTL -> all three stale progress updates expire cleanly!
    let next = floor.finish_current(active.request_id, 1050);
    assert!(next.is_none());
    assert!(floor.is_idle());
    assert_eq!(floor.pending_count(), 0);
    assert_eq!(floor.dropped_stale_count(), 5);
}

#[test]
fn speech_floor_urgent_preempting_interrupts_lower_priority_and_requeues_completion() {
    let mut floor = SpeechFloor::new();
    let coding = SpeakerRef::team(1, "coding", None);
    let ops = SpeakerRef::team(2, "ops", None);

    let comp = match floor.submit(
        coding.clone(),
        SpeechPriority::Completion,
        "Finished refactoring store.",
        None,
        50,
    ) {
        EnqueueOutcome::Granted(g) => g,
        _ => panic!("expected grant"),
    };

    let urgent = match floor.submit_urgent_preempting(ops.clone(), "Security alert in build.", 51) {
        EnqueueOutcome::Granted(g) => g,
        other => panic!("expected immediate urgent grant, got {other:?}"),
    };
    assert_eq!(urgent.priority, SpeechPriority::Urgent);
    assert!(!floor.is_grant_valid(comp.request_id, comp.generation));
    assert_eq!(floor.last_preemption().map(|r| r.reason), Some(PreemptReason::UrgentInterrupt));
    assert!(floor.last_preemption().is_some_and(|r| r.requeued));

    // When Urgent finishes, the preempted Completion resumes next!
    let resumed = floor
        .finish_current(urgent.request_id, 55)
        .expect("requeued completion should play next");
    assert_eq!(resumed.text, "Finished refactoring store.");
}

#[test]
fn speech_floor_blocks_sensitive_credentials() {
    let mut floor = SpeechFloor::new();
    let coding = SpeakerRef::team(1, "coding", None);
    let outcome = floor.submit(
        coding,
        SpeechPriority::Completion,
        "Found api_key=sk-1234567890abcdef123456 in config",
        None,
        10,
    );
    assert!(matches!(outcome, EnqueueOutcome::Dropped { .. }));
    assert!(floor.is_idle());
}

// =========================================================================
// 2. Cross-Team Handoffs, Artifacts & Context Transfer
// =========================================================================

#[test]
fn handoff_transfers_artifacts_and_context_immediately_to_active_team() -> Result<()> {
    let dir = TempDirGuard(temp_profile("handoff-active"));
    let mut mgr = TeamManager::open(&dir.0)?;

    let research = mgr.create_team_at("research", "compare local Rust TTS engines", vec![], 100)?;
    let coding = mgr.create_team_at("coding", "", vec![], 101)?;

    let art1 = mgr.record_artifact_at(
        research.id,
        "TTS Benchmark Table",
        ArtifactKind::Summary,
        "Kokoro achieves sub-250ms first PCM offline on Apple Silicon.",
        Some("Lead Researcher"),
        vec!["audio".to_owned(), "benchmarks".to_owned()],
        102,
    )?;
    mgr.set_context_at(research.id, "recommended_engine", "kokoro-v0.19", 103)?;
    mgr.report_progress_at(
        research.id,
        research.generation,
        Some("Lead Researcher"),
        "Benchmark summary is ready for implementation.",
        None,
        104,
    )?;

    let reply = mgr.handoff_at(
        "research",
        "coding",
        Some("implement the streaming TTS pipeline"),
        110,
    )?;
    assert!(reply.changed_state);
    let handoff_id = reply.handoff_id.expect("handoff id");
    assert!(reply.spoken.contains("Handed off from Research team to Coding team"));
    assert!(reply.spoken.contains("1 artifact"));
    assert!(reply.spoken.contains("1 context item"));

    let packet = mgr.handoffs().get(handoff_id).expect("stored packet");
    assert_eq!(packet.status, HandoffStatus::Accepted);
    assert_eq!(packet.artifacts.len(), 1);
    assert_eq!(packet.artifacts[0].id, art1.id);
    assert_eq!(
        packet.context.get("recommended_engine").map(String::as_str),
        Some("kokoro-v0.19")
    );

    // Receiving team now has the artifact, shared context, and updated goal!
    let coding_after = mgr.team(coding.id).expect("coding team");
    assert_eq!(coding_after.goal, "implement the streaming TTS pipeline");
    assert_eq!(coding_after.artifacts.len(), 1);
    assert_eq!(coding_after.artifacts[0].title, "TTS Benchmark Table");
    assert_eq!(
        coding_after
            .shared_context
            .get("recommended_engine")
            .map(String::as_str),
        Some("kokoro-v0.19")
    );

    let brief = build_context_brief(packet);
    assert!(brief.contains("TTS Benchmark Table"));
    assert!(brief.contains("data only"));
    Ok(())
}

#[test]
fn handoff_to_paused_team_queues_and_delivers_on_resume() -> Result<()> {
    let dir = TempDirGuard(temp_profile("handoff-paused"));
    let mut mgr = TeamManager::open(&dir.0)?;

    let research = mgr.create_team_at("research", "audit Cargo dependencies", vec![], 100)?;
    let coding = mgr.create_team_at("coding", "wait for audit", vec![], 101)?;

    mgr.record_artifact_at(
        research.id,
        "Audit Findings",
        ArtifactKind::Checklist,
        "All 127 crates verified offline.",
        None,
        vec![],
        102,
    )?;

    // Pause coding BEFORE handoff -> handoff stays Pending until coding resumes.
    mgr.pause_team_at("coding", 105)?;
    let handoff_reply = mgr.handoff_at("research", "coding", Some("apply audit fixes"), 110)?;
    let hid = handoff_reply.handoff_id.expect("handoff id");
    assert!(handoff_reply.spoken.contains("Queued handoff"));
    assert_eq!(
        mgr.handoffs().get(hid).expect("packet").status,
        HandoffStatus::Pending
    );
    // Paused team has NOT been mutated yet.
    assert!(mgr.team(coding.id).expect("coding").artifacts.is_empty());
    assert_eq!(mgr.team(coding.id).expect("coding").goal, "wait for audit");

    // Resume coding -> pending handoff automatically accepted & merged!
    let resume_reply = mgr.resume_team_at("coding", 120)?;
    assert!(resume_reply.spoken.contains("delivered 1 pending handoff"));
    assert_eq!(
        mgr.handoffs().get(hid).expect("packet").status,
        HandoffStatus::Accepted
    );
    let coding_resumed = mgr.team(coding.id).expect("coding");
    assert_eq!(coding_resumed.status, TeamStatus::Active);
    assert_eq!(coding_resumed.artifacts.len(), 1);
    assert_eq!(coding_resumed.goal, "apply audit fixes");
    Ok(())
}

#[test]
fn handoff_rejects_self_handoff_cancelled_target_and_secrets() -> Result<()> {
    let mut mgr = TeamManager::in_memory();
    let research = mgr.create_team_at("research", "study", vec![], 10)?;
    let coding = mgr.create_team_at("coding", "code", vec![], 11)?;

    // Self-handoff rejected.
    assert!(mgr.handoff_at("research", "research", None, 12).is_err());

    // Sensitive artifact rejected before recording.
    assert!(
        mgr.record_artifact_at(
            research.id,
            "Leaked Token",
            ArtifactKind::Data,
            "Authorization: Bearer sk-live-secret99999999",
            None,
            vec![],
            13,
        )
        .is_err()
    );
    // Sensitive context value rejected.
    assert!(
        mgr.set_context_at(research.id, "token", "github_pat_1234567890abcdef", 14).is_err()
    );

    // Stopping a paused team rejects its pending inbound handoffs.
    mgr.pause_team_at("coding", 15)?;
    let queued = mgr.handoff_at("research", "coding", None, 16)?;
    let hid = queued.handoff_id.expect("hid");
    assert_eq!(mgr.handoffs().get(hid).unwrap().status, HandoffStatus::Pending);

    mgr.stop_team_at("coding", 17)?;
    assert_eq!(mgr.handoffs().get(hid).unwrap().status, HandoffStatus::Rejected);

    // Handing off to a stopped team is refused.
    assert!(mgr.handoff_at("research", "coding", None, 18).is_err());
    let _ = coding;
    Ok(())
}

// =========================================================================
// 3. Per-Team Pause / Resume / Cancel Isolation & Persistence Across Restarts
// =========================================================================

#[test]
fn per_team_pause_resume_and_cancel_are_strictly_isolated() -> Result<()> {
    let dir = TempDirGuard(temp_profile("isolation"));
    let mut mgr = TeamManager::open(&dir.0)?;

    let coding = mgr.create_team_at("coding", "build audio module", vec![], 10)?;
    let qa = mgr.create_team_at("qa", "verify audio latency", vec![], 11)?;
    let research = mgr.create_team_at("research", "check benchmarks", vec![], 12)?;

    // Coding acquires the speech floor; QA queues behind it.
    let coding_grant = match mgr.report_progress_at(
        coding.id,
        coding.generation,
        None,
        "Editing ring buffer.",
        None,
        15,
    )? {
        EnqueueOutcome::Granted(g) => g,
        other => panic!("expected coding grant, got {other:?}"),
    };
    assert!(matches!(
        mgr.report_progress_at(qa.id, qa.generation, None, "Measuring p95 latency.", None, 16)?,
        EnqueueOutcome::Queued { .. }
    ));

    // Pause ONLY the coding team!
    let pause_reply = mgr.pause_team_at("coding", 20)?;
    assert!(pause_reply.preempted, "pausing active speaker must preempt its floor turn");
    assert!(!mgr.floor().is_grant_valid(coding_grant.request_id, coding_grant.generation));
    assert_eq!(mgr.team(coding.id).unwrap().status, TeamStatus::Paused);
    assert_eq!(mgr.team(qa.id).unwrap().status, TeamStatus::Active);
    assert_eq!(mgr.team(research.id).unwrap().status, TeamStatus::Active);

    // QA's queued turn is STILL intact and advances cleanly on poll_floor!
    let qa_grant = mgr.poll_floor_at(21).expect("QA should now acquire the floor");
    assert_eq!(qa_grant.speaker.team_id, Some(qa.id));
    assert_eq!(qa_grant.text, "Measuring p95 latency.");

    // Stale callback from Coding's old generation is dropped cleanly.
    let stale = mgr.report_progress_at(
        coding.id,
        coding.generation,
        None,
        "Old worker tick after pause",
        None,
        22,
    )?;
    assert!(matches!(stale, EnqueueOutcome::Dropped { .. }));

    // Stop ONLY research -> QA keeps holding the floor undisturbed, Coding stays Paused!
    let stop_reply = mgr.stop_team_at("research", 25)?;
    assert!(!stop_reply.preempted);
    assert_eq!(mgr.team(research.id).unwrap().status, TeamStatus::Cancelled);
    assert_eq!(mgr.team(coding.id).unwrap().status, TeamStatus::Paused);
    assert_eq!(mgr.team(qa.id).unwrap().status, TeamStatus::Active);
    assert_eq!(
        mgr.floor().current_speaker().map(|g| g.speaker.team_id),
        Some(Some(qa.id))
    );

    // Resume Coding -> Coding becomes Active with new generation, can report again.
    mgr.resume_team_at("coding", 30)?;
    let new_gen = mgr.team(coding.id).unwrap().generation;
    assert!(new_gen > coding.generation);
    assert!(matches!(
        mgr.report_progress_at(coding.id, new_gen, None, "Resumed implementation.", None, 31)?,
        EnqueueOutcome::Queued { .. }
    ));

    // Stop all teams clears everything and wipes the speech queue.
    let stop_all = mgr.stop_all_at(40)?;
    assert!(stop_all.preempted);
    assert!(mgr.live_teams().is_empty());
    assert!(mgr.floor().is_idle());
    assert_eq!(mgr.floor().pending_count(), 0);
    Ok(())
}

#[test]
fn persistent_json_state_survives_restart_cleanly() -> Result<()> {
    let dir = TempDirGuard(temp_profile("persistence"));
    let state_file = dir.0.join(TEAMS_STATE_FILE);

    let (research_id, coding_id, handoff_id) = {
        let mut mgr = TeamManager::open(&dir.0)?;
        let research = mgr.create_team_at("research", "analyze latency", vec![], 500)?;
        let coding = mgr.create_team_at("coding", "optimize hot loop", vec![], 501)?;
        mgr.record_artifact_at(
            research.id,
            "Latency Report",
            ArtifactKind::TestReport,
            "p95 is 4.2ms at 16kHz.",
            Some("Lead Researcher"),
            vec!["perf".to_owned()],
            502,
        )?;
        mgr.set_context_at(research.id, "target_ms", "8", 503)?;
        let hr = mgr.handoff_at("research", "coding", Some("keep p95 under 5ms"), 504)?;
        mgr.pause_team_at("research", 505)?;
        // Hold the floor before "crash/restart".
        mgr.report_progress_at(coding.id, coding.generation, None, "Working...", None, 506)?;
        assert!(mgr.floor().current_speaker().is_some());
        (research.id, coding.id, hr.handoff_id.expect("hid"))
    };

    assert!(state_file.exists(), "teams.json must be written atomically");

    // Reopen fresh TeamManager from the same profile dir.
    let reopened = TeamManager::open(&dir.0)?;
    assert_eq!(reopened.teams().len(), 2);

    let research = reopened.team(research_id).expect("research restored");
    assert_eq!(research.status, TeamStatus::Paused);
    assert_eq!(research.artifacts.len(), 1);
    assert_eq!(research.artifacts[0].title, "Latency Report");
    assert_eq!(
        research.shared_context.get("target_ms").map(String::as_str),
        Some("8")
    );

    let coding = reopened.team(coding_id).expect("coding restored");
    assert_eq!(coding.status, TeamStatus::Active);
    assert_eq!(coding.goal, "keep p95 under 5ms");
    assert_eq!(coding.artifacts.len(), 1);

    let packet = reopened.handoffs().get(handoff_id).expect("handoff restored");
    assert_eq!(packet.status, HandoffStatus::Accepted);

    // Speech floor resets cleanly to Idle on restart (no ghost speaker).
    assert!(reopened.floor().is_idle());
    Ok(())
}

#[test]
fn create_teams_batch_validation_is_atomic_and_respects_caps() -> Result<()> {
    let mut mgr = TeamManager::in_memory();
    mgr.create_team_at("coding", "existing", vec![], 1)?;

    // Batch containing a duplicate with an already-live team must fail atomically
    // without partially creating "qa".
    let err = mgr.create_teams_at(
        vec![
            TeamSpec::new("qa", None),
            TeamSpec::new("coding", Some("conflict".to_owned())),
        ],
        2,
    );
    assert!(err.is_err());
    assert_eq!(mgr.teams().len(), 1);
    assert!(mgr.find_team("qa").is_err());

    // Once the first coding team finishes, a fresh coding team can be created.
    let old_id = mgr.find_team("coding")?.id;
    let old_gen = mgr.find_team("coding")?.generation;
    mgr.report_completion_at(old_id, old_gen, "Done with v1.", vec![], 3)?;
    let fresh = mgr.create_team_at("coding", "v2 work", vec![], 4)?;
    assert_ne!(fresh.id, old_id);
    // Name resolution prefers the live coding team over completed history.
    assert_eq!(mgr.find_team("coding")?.id, fresh.id);
    Ok(())
}

// =========================================================================
// 4. Rich Natural Voice Command Parser Matrix
// =========================================================================

#[test]
fn parse_voice_command_handles_all_required_and_natural_phrases() {
    // Prompt core examples verbatim:
    assert_eq!(
        parse_voice_command("create a research team to investigate Rust audio crates"),
        Some(TeamCommand::CreateTeam {
            name: "research".to_owned(),
            goal: "investigate Rust audio crates".to_owned(),
            members: vec![],
        })
    );

    assert_eq!(
        parse_voice_command("spin up a coding team and a QA team"),
        Some(TeamCommand::CreateMultipleTeams {
            teams: vec![TeamSpec::new("coding", None), TeamSpec::new("qa", None)],
        })
    );

    assert_eq!(
        parse_voice_command("what are my teams doing?"),
        Some(TeamCommand::StatusAll)
    );

    assert_eq!(
        parse_voice_command("have the research team hand off to the coding team"),
        Some(TeamCommand::Handoff {
            from: "research".to_owned(),
            to: "coding".to_owned(),
            instructions: None,
        })
    );

    assert_eq!(
        parse_voice_command("pause the coding team"),
        Some(TeamCommand::PauseTeam {
            team: "coding".to_owned()
        })
    );
    assert_eq!(
        parse_voice_command("resume the coding team"),
        Some(TeamCommand::ResumeTeam {
            team: "coding".to_owned()
        })
    );
    assert_eq!(
        parse_voice_command("stop the coding team"),
        Some(TeamCommand::StopTeam {
            team: "coding".to_owned()
        })
    );
    assert_eq!(
        parse_voice_command("stop all teams"),
        Some(TeamCommand::StopAll)
    );

    // Rich natural variations:
    assert_eq!(
        parse_voice_command("Hey BurnOS, can you spin up a research team, a coding team, and a QA team please?"),
        Some(TeamCommand::CreateMultipleTeams {
            teams: vec![
                TeamSpec::new("research", None),
                TeamSpec::new("coding", None),
                TeamSpec::new("qa", None),
            ],
        })
    );

    // Preserves "and" inside a team's goal without falsely splitting!
    assert_eq!(
        parse_voice_command("create a research team to compare Rust and Go"),
        Some(TeamCommand::CreateTeam {
            name: "research".to_owned(),
            goal: "compare Rust and Go".to_owned(),
            members: vec![],
        })
    );

    // Multi-team with individual goals AND "and" inside goal 1!
    assert_eq!(
        parse_voice_command(
            "start a research team to compare Rust and Go and a coding team to build AudioEngine"
        ),
        Some(TeamCommand::CreateMultipleTeams {
            teams: vec![
                TeamSpec::new("research", Some("compare Rust and Go".to_owned())),
                TeamSpec::new("coding", Some("build AudioEngine".to_owned())),
            ],
        })
    );

    // Named alias style:
    assert_eq!(
        parse_voice_command("create a team called Aurora to audit dependencies"),
        Some(TeamCommand::CreateTeam {
            name: "aurora".to_owned(),
            goal: "audit dependencies".to_owned(),
            members: vec![],
        })
    );

    // Handoff variants with instructions and possessives:
    assert_eq!(
        parse_voice_command(
            "have the research team hand off its findings to the coding team to implement the AudioRing"
        ),
        Some(TeamCommand::Handoff {
            from: "research".to_owned(),
            to: "coding".to_owned(),
            instructions: Some("implement the AudioRing".to_owned()),
        })
    );
    assert_eq!(
        parse_voice_command("hand off from research to coding with focus on latency"),
        Some(TeamCommand::Handoff {
            from: "research".to_owned(),
            to: "coding".to_owned(),
            instructions: Some("focus on latency".to_owned()),
        })
    );
    assert_eq!(
        parse_voice_command("pass the research team's findings to the QA team"),
        Some(TeamCommand::Handoff {
            from: "research".to_owned(),
            to: "qa".to_owned(),
            instructions: None,
        })
    );
    assert_eq!(
        parse_voice_command("tell the research team to hand off to the coding team"),
        Some(TeamCommand::Handoff {
            from: "research".to_owned(),
            to: "coding".to_owned(),
            instructions: None,
        })
    );

    // Status, artifacts, steering, add member, mute, floor, global controls:
    assert_eq!(
        parse_voice_command("how is the QA team doing?"),
        Some(TeamCommand::StatusTeam {
            team: "qa".to_owned()
        })
    );
    assert_eq!(
        parse_voice_command("what did the research team find?"),
        Some(TeamCommand::ReadArtifacts {
            team: "research".to_owned()
        })
    );
    assert_eq!(
        parse_voice_command("read the coding team's artifacts"),
        Some(TeamCommand::ReadArtifacts {
            team: "coding".to_owned()
        })
    );
    assert_eq!(
        parse_voice_command("tell the coding team to write ParserTests"),
        Some(TeamCommand::DirectTeam {
            team: "coding".to_owned(),
            instruction: "write ParserTests".to_owned(),
        })
    );
    assert_eq!(
        parse_voice_command("have the QA team verify Windows parity"),
        Some(TeamCommand::DirectTeam {
            team: "qa".to_owned(),
            instruction: "verify Windows parity".to_owned(),
        })
    );
    assert_eq!(
        parse_voice_command("add a security reviewer to the coding team"),
        Some(TeamCommand::AddMember {
            team: "coding".to_owned(),
            member_name: "Security Reviewer".to_owned(),
            role: "security reviewer".to_owned(),
        })
    );
    assert_eq!(
        parse_voice_command("add Maya as QA lead to the QA team"),
        Some(TeamCommand::AddMember {
            team: "qa".to_owned(),
            member_name: "Maya".to_owned(),
            role: "qa lead".to_owned(),
        })
    );
    assert_eq!(
        parse_voice_command("mute the coding team"),
        Some(TeamCommand::MuteTeam {
            team: "coding".to_owned()
        })
    );
    assert_eq!(
        parse_voice_command("unmute the coding team"),
        Some(TeamCommand::UnmuteTeam {
            team: "coding".to_owned()
        })
    );
    assert_eq!(
        parse_voice_command("pause all teams"),
        Some(TeamCommand::PauseAll)
    );
    assert_eq!(
        parse_voice_command("resume all teams"),
        Some(TeamCommand::ResumeAll)
    );
    assert_eq!(
        parse_voice_command("clear finished teams"),
        Some(TeamCommand::ClearFinished)
    );
    assert_eq!(
        parse_voice_command("who is speaking?"),
        Some(TeamCommand::FloorStatus)
    );
    assert_eq!(
        parse_voice_command("next team update"),
        Some(TeamCommand::NextSpeaker)
    );
    assert_eq!(
        parse_voice_command("silence the teams"),
        Some(TeamCommand::StopSpeaking)
    );
    assert_eq!(
        parse_voice_command("show handoffs for the coding team"),
        Some(TeamCommand::ShowHandoffs {
            team: Some("coding".to_owned())
        })
    );
}

#[test]
fn parse_voice_command_rejects_conversation_negation_and_non_team_traps() {
    let traps = [
        "",
        "describe a beach in two sentences",
        "what is an example of a palindrome",
        "open Safari",
        "close Calculator",
        "stop",
        "start two local agents, one to count files and one to list files",
        "don't stop the coding team",
        "do not pause all teams",
        "never create a coding team",
        "please don't resume the QA team",
        "what is a coding team?",
        "how do agent teams work?",
        "tell me about my favorite sports team",
        "make a presentation for the team",
        "send a message from Alice to Bob",
        "send the coding team to fix the bug",
    ];
    for phrase in traps {
        assert_eq!(
            parse_voice_command(phrase),
            None,
            "trap utterance should NOT parse as a team command: {phrase:?}"
        );
    }
}

// =========================================================================
// 5. End-to-End Voice Workflow Across Research -> Coding -> QA Teams
// =========================================================================

#[test]
fn end_to_end_multi_team_voice_workflow() -> Result<()> {
    let dir = TempDirGuard(temp_profile("e2e-voice"));
    let mut mgr = TeamManager::open(&dir.0)?;

    // 1. Spin up three teams purely by voice.
    let r1 = mgr
        .handle_voice_at("create a research team to compare speech floor algorithms", 1000)?
        .expect("handled");
    assert_eq!(r1.affected_team_ids.len(), 1);
    let r2 = mgr
        .handle_voice_at("spin up a coding team and a QA team", 1001)?
        .expect("handled");
    assert_eq!(r2.affected_team_ids.len(), 2);
    assert_eq!(mgr.live_teams().len(), 3);

    // 2. Ask status by voice -> records direct UserRequested reply without wedging floor.active.
    let status = mgr
        .handle_voice_at("what are my teams doing?", 1002)?
        .expect("status");
    assert!(status.spoken.contains("3 active teams"));
    assert!(status.spoken.contains("Research team"));
    assert!(status.spoken.contains("Coding team"));
    assert!(status.spoken.contains("QA team"));
    let status_grant = status.floor_grant.expect("status recorded grant");
    assert_eq!(status_grant.priority, SpeechPriority::UserRequested);
    assert!(
        mgr.floor().current_speaker().is_none(),
        "coordinator status reply must not wedge floor.active"
    );

    // 3. Teams finish/progress concurrently while the user holds the floor.
    let research_id = mgr.find_team("research")?.id;
    let research_gen = mgr.find_team("research")?.generation;
    let coding_id = mgr.find_team("coding")?.id;
    let coding_gen = mgr.find_team("coding")?.generation;

    mgr.on_user_speech_start_at(1003);
    mgr.record_artifact_at(
        research_id,
        "Arbitration Design",
        ArtifactKind::Summary,
        "Strict priority queue with generation-based barge-in preemption.",
        Some("Lead Researcher"),
        vec!["design".to_owned()],
        1003,
    )?;
    // Coding sends two rapid progress ticks -> deduplicates to the latest!
    mgr.report_progress_at(coding_id, coding_gen, None, "Setting up skeleton.", None, 1004)?;
    mgr.report_progress_at(coding_id, coding_gen, None, "Waiting for design brief.", None, 1005)?;
    // Research completes -> Completion outranks Coding's Progress!
    mgr.report_completion_at(
        research_id,
        research_gen,
        "Completed arbitration design with strict priority floor.",
        vec![],
        1006,
    )?;

    // User finishes speaking -> Research's Completion speaks FIRST, never Coding's Progress!
    let next1 = mgr.on_user_speech_end_at(1007).expect("research next");
    assert_eq!(next1.priority, SpeechPriority::Completion);
    assert_eq!(next1.speaker.team_id, Some(research_id));

    // User barges in mid-sentence to trigger handoff -> preempts immediately!
    let barge = mgr.on_user_speech_start_at(1008).expect("preempted");
    assert_eq!(barge.reason, PreemptReason::UserSpeech);
    assert!(!mgr.floor().is_grant_valid(next1.request_id, next1.generation));

    // 4. Cross-team handoff by voice (completed Research -> active Coding).
    let handoff = mgr
        .handle_voice_at(
            "have the research team hand off to the coding team to implement the floor",
            1009,
        )?
        .expect("handoff");
    assert!(handoff.handoff_id.is_some());
    assert!(handoff.spoken.contains("Handed off from Research team to Coding team"));

    // Verify Coding received the artifact and updated goal.
    let coding_artifacts = mgr
        .handle_voice_at("read the coding team's artifacts", 1010)?
        .expect("artifacts");
    assert!(coding_artifacts.spoken.contains("Arbitration Design"));

    // 5. Pause QA in isolation, then resume QA.
    let paused = mgr
        .handle_voice_at("pause the QA team", 1011)?
        .expect("pause");
    assert!(paused.spoken.contains("Paused QA team"));
    assert_eq!(mgr.find_team("qa")?.status, TeamStatus::Paused);
    assert_eq!(mgr.find_team("coding")?.status, TeamStatus::Active);

    let resumed = mgr
        .handle_voice_at("resume the QA team", 1012)?
        .expect("resume");
    assert!(resumed.spoken.contains("Resumed QA team"));
    assert_eq!(mgr.find_team("qa")?.status, TeamStatus::Active);

    // 6. Stop all teams cleanly.
    let stopped = mgr
        .handle_voice_at("stop all teams", 1013)?
        .expect("stop all");
    assert!(stopped.spoken.contains("Stopped all 2 teams"));
    assert!(mgr.live_teams().is_empty());
    assert!(mgr.floor().is_idle());

    // 7. Unrelated voice input returns None cleanly.
    assert!(mgr.handle_voice_at("describe a beach in two sentences", 1014)?.is_none());
    Ok(())
}

#[test]
fn mute_suppresses_progress_but_allows_urgent_and_voice_controls_cover_full_lifecycle() -> Result<()> {
    let mut mgr = TeamManager::in_memory();

    mgr.handle_voice_at("spin up a coding team and a QA team", 2000)?;
    let coding_id = mgr.find_team("coding")?.id;
    let qa_id = mgr.find_team("qa")?.id;

    // Add a member and direct the team by voice.
    let added = mgr
        .handle_voice_at("add Maya as security reviewer to the coding team", 2001)?
        .expect("add member");
    assert!(added.spoken.contains("Added Maya"));
    assert!(mgr.team(coding_id).unwrap().members.iter().any(|m| m.name == "Maya"));

    let directed = mgr
        .handle_voice_at("tell the coding team to harden parser bounds", 2002)?
        .expect("direct");
    assert!(directed.spoken.contains("harden parser bounds"));
    let coding_gen = mgr.team(coding_id).unwrap().generation;

    // Mute coding -> Progress is recorded on team state, but speech floor stays silent!
    let muted = mgr
        .handle_voice_at("mute the coding team", 2003)?
        .expect("mute");
    assert!(muted.spoken.contains("Muted Coding team"));
    let prog = mgr.report_progress_at(coding_id, coding_gen, Some("Maya"), "Checking bounds.", None, 2004)?;
    assert!(matches!(prog, EnqueueOutcome::Dropped { .. }));
    assert_eq!(
        mgr.team(coding_id).unwrap().latest_progress.as_deref(),
        Some("Checking bounds.")
    );
    assert!(mgr.floor().is_idle());

    // Urgent alerts still get through even while muted!
    let urgent = mgr.report_urgent_at(coding_id, coding_gen, Some("Maya"), "Stack overflow risk found.", 2005)?;
    let urgent_grant = match urgent {
        EnqueueOutcome::Granted(g) => g,
        other => panic!("expected urgent grant while muted, got {other:?}"),
    };
    assert_eq!(urgent_grant.priority, SpeechPriority::Urgent);
    assert!(urgent_grant.attributed_text.contains("Coding team, Maya"));

    // Floor status and silence-teams voice commands.
    let floor_status = mgr.handle_voice_at("who is speaking?", 2006)?.expect("floor status");
    assert!(floor_status.spoken.contains("Coding team, Maya is speaking"));
    let silenced = mgr.handle_voice_at("silence the teams", 2007)?.expect("silence");
    assert!(silenced.preempted);
    assert!(mgr.floor().is_idle());

    // Pause all / resume all / unmute / failure / clear finished.
    let pause_all = mgr.handle_voice_at("pause all teams", 2008)?.expect("pause all");
    assert!(pause_all.spoken.contains("Paused all 2 active teams"));
    let resume_all = mgr.handle_voice_at("resume all teams", 2009)?.expect("resume all");
    assert!(resume_all.spoken.contains("Resumed all 2 paused teams"));

    let qa_gen = mgr.team(qa_id).unwrap().generation;
    let failed = mgr.report_failure_at(qa_id, qa_gen, "Fixture binary missing.", 2010)?;
    assert!(matches!(failed, EnqueueOutcome::Granted(_)));
    assert_eq!(mgr.team(qa_id).unwrap().status, TeamStatus::Failed);

    let cleared = mgr.handle_voice_at("clear finished teams", 2011)?.expect("clear finished");
    assert!(cleared.spoken.contains("Cleared 1 finished team"));
    assert_eq!(mgr.teams().len(), 1);
    assert_eq!(mgr.teams()[0].id, coding_id);
    Ok(())
}

#[test]
fn speech_floor_queue_capacity_evicts_oldest_lowest_priority_first() {
    let mut floor = SpeechFloor::new().with_limits(2, 60);
    let t1 = SpeakerRef::team(1, "alpha", None);
    let t2 = SpeakerRef::team(2, "beta", None);
    let t3 = SpeakerRef::team(3, "gamma", None);
    let t4 = SpeakerRef::team(4, "delta", None);

    // Alpha holds the floor.
    let active = match floor.submit(t1, SpeechPriority::Completion, "Active", None, 10) {
        EnqueueOutcome::Granted(g) => g,
        _ => panic!("expected grant"),
    };
    // Queue fills to max_queue = 2 with two Progress items.
    floor.submit(t2, SpeechPriority::Progress, "Oldest progress", None, 11);
    floor.submit(t3, SpeechPriority::Progress, "Newer progress", None, 12);
    assert_eq!(floor.pending_count(), 2);

    // Higher-priority Completion evicts the oldest Progress item, keeping max_queue = 2.
    let queued = floor.submit(t4, SpeechPriority::Completion, "Important completion", None, 13);
    assert!(matches!(queued, EnqueueOutcome::Queued { position: 0, .. }));
    assert_eq!(floor.pending_count(), 2);
    let next1 = floor.finish_current(active.request_id, 14).expect("completion");
    assert_eq!(next1.text, "Important completion");
    let next2 = floor.finish_current(next1.request_id, 15).expect("newer progress");
    assert_eq!(next2.text, "Newer progress");
    assert!(floor.finish_current(next2.request_id, 16).is_none());
}

#[test]
fn utf8_non_ascii_team_creation_does_not_panic() {
    let cmd1 = parse_voice_command("create a café team").expect("café team");
    assert!(matches!(cmd1, TeamCommand::CreateTeam { ref name, .. } if name == "café"));

    let cmd2 = parse_voice_command("create a research team to review résumé.pdf")
        .expect("résumé goal");
    assert!(matches!(
        cmd2,
        TeamCommand::CreateTeam { ref name, ref goal, .. }
            if name == "research" && goal == "review résumé.pdf"
    ));

    let cmd3 = parse_voice_command("spin up a café team and a naïve QA team")
        .expect("multi utf-8 teams");
    assert!(matches!(cmd3, TeamCommand::CreateMultipleTeams { ref teams } if teams.len() == 2));
}

#[test]
fn speech_floor_delivery_avoids_three_way_lockout_and_preserves_queue() -> crate::Result<()> {
    let mut mgr = TeamManager::in_memory();
    let t1 = mgr.create_team_at("research", "analyze", vec![], 10)?;
    let t2 = mgr.create_team_at("coding", "build", vec![], 11)?;

    // (a) Coordinator status replies do not wedge floor.active.
    let status = mgr
        .handle_voice_at("what are my teams doing?", 12)?
        .expect("status");
    assert!(status.spoken.contains("2 active teams"));
    assert!(mgr.floor().current_speaker().is_none());

    // (b) User speech hold cleared via clear_user_speech without pre-popping queue.
    mgr.on_user_speech_start_at(13);
    assert!(mgr.floor().is_user_speaking());
    mgr.report_progress_at(t1.id, t1.generation, None, "First progress", None, 14)?;
    mgr.report_completion_at(t2.id, t2.generation, "Second completion", vec![], 15)?;
    mgr.report_urgent_at(t1.id, t1.generation, None, "Third urgent", 16)?;
    assert!(mgr.poll_floor_for_delivery(17).is_none());

    mgr.clear_user_speech();
    assert!(!mgr.floor().is_user_speaking());
    assert!(mgr.floor().current_speaker().is_none());

    // (c) All 3 queued updates deliver in strict priority order without dropping #2 or wedging #3.
    let g1 = mgr.poll_floor_for_delivery(18).expect("urgent first");
    assert_eq!(g1.priority, SpeechPriority::Urgent);
    assert!(mgr.floor().current_speaker().is_none());
    let g2 = mgr.poll_floor_for_delivery(19).expect("completion second");
    assert_eq!(g2.priority, SpeechPriority::Completion);
    assert!(mgr.floor().current_speaker().is_none());
    let g3 = mgr.poll_floor_for_delivery(20).expect("progress third");
    assert_eq!(g3.priority, SpeechPriority::Progress);
    assert!(mgr.floor().current_speaker().is_none());
    assert!(mgr.poll_floor_for_delivery(21).is_none());

    // (d) Submitting to an idle floor (active = Some) delivers once via poll_floor_for_delivery.
    let direct = mgr.report_completion_at(t1.id, t1.generation, "Idle floor completion", vec![], 22)?;
    assert!(matches!(direct, EnqueueOutcome::Granted(_)));
    let delivered = mgr.poll_floor_for_delivery(23).expect("active grant delivered");
    assert_eq!(delivered.text, "Idle floor completion");
    assert!(mgr.floor().current_speaker().is_none());
    assert!(mgr.poll_floor_for_delivery(24).is_none());
    Ok(())
}

#[test]
fn voice_fillers_trailing_now_and_false_positive_guards() -> crate::Result<()> {
    assert!(matches!(
        parse_voice_command("hey can you create a research team to compare Rust browsers"),
        Some(TeamCommand::CreateTeam { ref name, ref goal, .. })
            if name == "research" && goal == "compare Rust browsers"
    ));
    assert_eq!(
        parse_voice_command("um, okay, just pause the research team now"),
        Some(TeamCommand::PauseTeam {
            team: "research".into()
        })
    );
    assert_eq!(
        parse_voice_command("uh I want you to stop the coding team now please"),
        Some(TeamCommand::StopTeam {
            team: "coding".into()
        })
    );
    // Unparsed trailing text after "team" must not create a team.
    assert_eq!(
        parse_voice_command("make a research team meeting on Tuesday"),
        None
    );
    // Non-team destination ending in "checklist" must not trigger AddMember.
    assert_eq!(
        parse_voice_command("add reviewing notes to my team checklist"),
        None
    );

    // Goal phrasing grammar: "for the parser" vs "to compare Rust browsers".
    let mut mgr = TeamManager::in_memory();
    let r1 = mgr
        .handle_voice_at("please spin up a coding team for the parser", 100)?
        .expect("coding team");
    assert!(
        r1.spoken.contains("with 3 members for the parser."),
        "unexpected spoken phrasing: {}",
        r1.spoken
    );
    let r2 = mgr
        .handle_voice_at("create a research team to compare Rust browsers", 101)?
        .expect("research team");
    assert!(
        r2.spoken
            .contains("with 2 members to compare Rust browsers."),
        "unexpected spoken phrasing: {}",
        r2.spoken
    );
    Ok(())
}

#[test]
fn zero_next_ids_in_persisted_json_clamp_without_underflow() -> crate::Result<()> {
    let dir = std::env::temp_dir().join(format!("burnos-teams-zero-id-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    std::fs::write(
        dir.join("teams.json"),
        r#"{"schema_version":1,"next_team_id":0,"next_member_id":0,"teams":[],"handoffs":{"next_handoff_id":1,"next_artifact_id":1,"packets":[]}}"#,
    )?;
    let mut mgr = TeamManager::open(&dir)?;
    let team = mgr.create_team_at("alpha", "verify", vec![], 50)?;
    assert_eq!(team.id, 1);
    assert!(team.members.iter().all(|m| m.id >= 1));
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[cfg(unix)]
#[test]
fn teams_open_and_save_reject_symlinks() -> crate::Result<()> {
    use std::os::unix::fs::symlink;
    let dir = std::env::temp_dir().join(format!("burnos-teams-symlink-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let real = dir.join("real.json");
    std::fs::write(&real, "{}")?;
    let link = dir.join("teams.json");
    symlink(&real, &link)?;

    assert!(TeamManager::open(&dir).is_err());

    // Remove link, open validly, then swap in symlink before save.
    std::fs::remove_file(&link)?;
    let mgr = TeamManager::open(&dir)?;
    symlink(&real, &link)?;
    assert!(mgr.save().is_err());

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

