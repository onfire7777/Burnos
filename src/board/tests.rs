use super::*;
use crate::kokoro::VOICES;
use std::{
    collections::BTreeSet,
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT_TMP: AtomicU64 = AtomicU64::new(1);

struct TempProfile {
    dir: PathBuf,
}

impl TempProfile {
    fn new(label: &str) -> Self {
        let id = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "burnos-board-test-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp profile dir");
        Self { dir }
    }
}

impl Drop for TempProfile {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn default_roster_is_grok_bot_style_with_jake_chair_and_distinct_kokoro_voices() {
    let tmp = TempProfile::new("defaults");
    let room = BoardRoom::open(&tmp.dir).expect("open board room");

    assert_eq!(room.config().chair_name, "Jake");
    assert_eq!(room.config().style, "Grok Bot");
    assert!(!room.config().style.contains("Quark"));
    assert_eq!(room.config().chair_voice_index, Some(0));

    let roster = room.roster();
    let names: Vec<&str> = roster.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(
        names,
        vec!["Strategist", "Engineer", "Skeptic", "Operator", "Product"]
    );

    let mut voices = BTreeSet::new();
    for seat in roster {
        let idx = seat
            .voice_index
            .expect("each default director has a Kokoro voice hint");
        assert!(idx < VOICES.len());
        assert!(seat.kokoro_voice_key().is_some());
        assert!(seat.kokoro_voice_label().is_some());
        assert!(voices.insert(idx), "duplicate Kokoro voice index {idx}");
    }
    assert!(!voices.contains(&0), "chair voice stays distinct from directors");
}

#[test]
fn voice_turn_queue_enforces_strict_one_speaker_at_a_time_and_generation_guards() {
    let roster = DirectorSeat::default_roster();
    let mut queue = VoiceTurnQueue::new();

    // First speaker claims floor cleanly.
    let first = queue.claim_floor(&roster[0], 100).expect("claim strategist");
    assert_eq!(first.seat_id, "strategist");
    assert_eq!(first.generation, 0);
    assert!(queue.is_floor_busy());

    // Second simultaneous speaker is strictly rejected.
    let err = queue
        .claim_floor(&roster[1], 101)
        .expect_err("cannot seat second speaker while floor is busy");
    assert!(err.to_string().contains("Strategist"));

    // Stale generation cannot release the active speaker's floor.
    assert!(!queue.release_floor(999));
    assert!(queue.is_floor_busy());

    // Exact generation releases floor cleanly.
    assert!(queue.release_floor(first.generation));
    assert!(!queue.is_floor_busy());

    // Next speaker can now take the floor.
    let second = queue.claim_floor(&roster[1], 102).expect("claim engineer");
    assert_eq!(second.seat_id, "engineer");

    // Yield vacates current speaker and bumps generation so old playback callbacks are rejected.
    let (yielded, new_gen) = queue.yield_current();
    assert_eq!(yielded.expect("yielded").seat_id, "engineer");
    assert_eq!(new_gen, 1);
    assert!(!queue.is_floor_busy());
    assert!(!queue.release_floor(second.generation));

    // Paused queue refuses floor claims until resumed.
    let (_, pause_gen) = queue.pause();
    assert_eq!(pause_gen, 2);
    assert!(queue.claim_floor(&roster[2], 103).is_err());
    queue.resume();
    let third = queue.claim_floor(&roster[2], 104).expect("claim skeptic after resume");
    assert_eq!(third.generation, pause_gen);
}

#[test]
fn board_room_strict_non_preempting_claim_rejects_overlap_until_turn_completes() {
    let tmp = TempProfile::new("strict-floor");
    let mut room = BoardRoom::open(&tmp.dir).expect("open");

    let convene = room
        .handle_voice_offline("Convene the board on local voice latency")
        .expect("convene")
        .expect("matched");
    let active = convene.active_speaker.expect("first speaker active");
    assert_eq!(active.seat_id, "strategist");
    assert_eq!(
        room.active_session().expect("session").queue.pending_len(),
        4
    );

    // Non-preempting advance MUST fail while Strategist holds the floor.
    assert!(room.try_claim_next_speaker(&OfflineBoardResponder).is_err());

    // Stale generation release is ignored.
    assert!(!room.complete_current_turn(active.generation + 5).expect("stale"));
    assert!(room.active_speaker().is_some());

    // Valid completion releases floor and allows next speaker to take the floor.
    assert!(room.complete_current_turn(active.generation).expect("complete"));
    assert!(room.active_speaker().is_none());

    let second = room
        .try_claim_next_speaker(&OfflineBoardResponder)
        .expect("engineer takes floor");
    assert_eq!(second.active_speaker.expect("active").seat_id, "engineer");
    assert_eq!(second.utterances.len(), 1);
    assert!(second.utterances[0].spoken.starts_with("Engineer: "));
    assert_eq!(second.utterances[0].voice_index, Some(5));
}

#[test]
fn full_screen_free_deliberation_round_auto_synthesis_vote_adjourn_and_recall() {
    let tmp = TempProfile::new("e2e-flow");
    let mut room = BoardRoom::open(&tmp.dir).expect("open");

    // 1. Convene the board.
    let r1 = room
        .handle_voice_offline("Hey BurnOS, convene the board on shipping Windows parity first")
        .expect("convene")
        .expect("parsed");
    assert_eq!(r1.session_status, Some(SessionStatus::Active));
    assert_eq!(r1.utterances.len(), 2);
    assert_eq!(r1.utterances[0].kind, UtteranceKind::ChairAnnouncement);
    assert!(r1.utterances[0].text.contains("Grok Bot"));
    assert!(r1.utterances[0].text.contains("Jake"));
    assert_eq!(r1.utterances[1].speaker_id, "strategist");
    assert!(r1.utterances[1].spoken.starts_with("Strategist: "));
    assert_eq!(r1.utterances[1].voice_index, Some(9));

    // 2. Step through Engineer, Skeptic, Operator, and Product strictly one at a time.
    let expected = [
        ("engineer", 5usize),
        ("skeptic", 7usize),
        ("operator", 6usize),
        ("product", 3usize),
    ];
    let mut saw_auto_synthesis = false;
    for (idx, (seat_id, voice_idx)) in expected.iter().enumerate() {
        let reply = room
            .handle_voice_offline("next speaker")
            .expect("next")
            .expect("parsed");
        assert!(reply.interrupt_audio, "advancing from active speaker cancels old TTS");
        assert_eq!(reply.utterances[0].speaker_id, *seat_id);
        assert_eq!(reply.utterances[0].voice_index, Some(*voice_idx));
        if idx == expected.len() - 1 {
            // Final director in round triggers automatic Chair synthesis.
            assert!(reply.synthesis.is_some());
            assert_eq!(reply.utterances.len(), 2);
            assert_eq!(reply.utterances[1].kind, UtteranceKind::ChairSynthesis);
            saw_auto_synthesis = true;
        } else {
            assert!(reply.synthesis.is_none());
        }
    }
    assert!(saw_auto_synthesis);

    // 3. Call a formal vote.
    let vote_reply = room
        .handle_voice_offline("Call a vote on shipping Windows parity in Q2")
        .expect("vote")
        .expect("parsed");
    assert!(vote_reply.active_speaker.is_none(), "floor released after roll call");
    let vote = vote_reply.vote.expect("vote record");
    assert_eq!(vote.ballots.len(), 5);
    assert_eq!(vote.tally.resolved_outcome(), VoteOutcome::Passed);
    assert_eq!(vote_reply.utterances.len(), 7); // intro + 5 director ballots + chair tally

    // 4. Tally readout.
    let tally = room
        .handle_voice_offline("what's the tally")
        .expect("tally")
        .expect("parsed");
    assert!(tally.primary_spoken().contains("Motion passes"));

    // 5. Adjourn with explicit Chair decision.
    let adj = room
        .handle_voice_offline("Adjourn with decision ship Windows parity in Q2 with offline gate")
        .expect("adjourn")
        .expect("parsed");
    assert!(adj.interrupt_audio);
    assert_eq!(adj.session_status, Some(SessionStatus::Adjourned));
    assert!(!room.has_live_session());
    let rec = adj.decision.expect("archived decision");
    assert_eq!(rec.id, 1);
    assert!(rec.decision.contains("ship Windows parity in Q2"));

    // 6. Recall past board decisions (both general and filtered).
    let past = room
        .handle_voice_offline("show past board decisions")
        .expect("past")
        .expect("parsed");
    assert!(past.spoken_script().contains("Decision 1"));
    assert!(past.spoken_script().contains("Windows parity"));

    let filtered = room
        .handle_voice_offline("what did the board decide about Windows")
        .expect("filtered")
        .expect("parsed");
    assert!(filtered.spoken_script().contains("Decision 1"));

    let miss = room
        .handle_voice_offline("what did the board decide about Mars rockets")
        .expect("miss")
        .expect("parsed");
    assert!(miss.spoken_script().contains("No past board decisions matched"));
}

#[test]
fn chair_interrupt_yield_and_ask_specific_director_with_steering_context() {
    let tmp = TempProfile::new("interrupt-yield");
    let mut room = BoardRoom::open(&tmp.dir).expect("open");
    let mock = MockDirectorResponder::new();

    room.handle_voice("convene the board on pricing", &mock)
        .expect("convene");
    let gen_before = room.floor_generation();

    // Chair interrupts with steering note.
    let intr = room
        .handle_voice("interrupt focus on zero-account offline users first", &mock)
        .expect("interrupt")
        .expect("parsed");
    assert!(intr.interrupt_audio);
    assert!(intr.generation > gen_before);
    assert!(room.active_speaker().is_none());
    assert_eq!(
        room.active_session().expect("s").queue.pending_len(),
        4,
        "pending queue preserved after chair interrupt"
    );

    // Ask specific director (Skeptic) with direct prompt.
    let ask = room
        .handle_voice("ask the skeptic what could go wrong with annual billing", &mock)
        .expect("ask skeptic")
        .expect("parsed");
    assert_eq!(ask.utterances[0].speaker_id, "skeptic");
    assert_eq!(ask.utterances[0].voice_index, Some(7));

    // Verify Skeptic received Chair's steering note in history and the exact prompt.
    let calls = mock.recorded_calls();
    let skeptic_call = calls.last().expect("skeptic recorded");
    assert_eq!(skeptic_call.seat_id, "skeptic");
    assert_eq!(
        skeptic_call.prompt.as_deref(),
        Some("what could go wrong with annual billing")
    );
    assert!(
        skeptic_call.history_len >= 2,
        "includes Strategist turn plus Chair steering note"
    );

    // Yield Skeptic -> moves to next queued speaker (Engineer).
    let yielded = room
        .handle_voice("yield the floor", &mock)
        .expect("yield")
        .expect("parsed");
    assert!(yielded.interrupt_audio);
    assert!(yielded.utterances[0].text.contains("Skeptic yields"));
    assert_eq!(yielded.utterances[1].speaker_id, "engineer");
}

#[test]
fn tied_vote_and_chair_tie_breaker_plus_risky_motion_rejection() {
    let tmp = TempProfile::new("votes");
    let mut room = BoardRoom::open(&tmp.dir).expect("open");

    // Seat 4 directors so a 2-2 tie is natural.
    room.handle_voice_offline("remove the operator")
        .expect("remove operator");
    room.handle_voice_offline("convene the board on open sourcing telemetry")
        .expect("convene");

    let mock = MockDirectorResponder::new();
    mock.script_vote("strategist", VoteStance::Approve);
    mock.script_vote("product", VoteStance::Approve);
    mock.script_vote("engineer", VoteStance::Reject);
    mock.script_vote("skeptic", VoteStance::Reject);

    let vote_reply = room
        .handle_voice("call a vote on open sourcing telemetry", &mock)
        .expect("call vote")
        .expect("parsed");
    let vote = vote_reply.vote.as_ref().expect("vote");
    assert_eq!(vote.tally.approve, 2);
    assert_eq!(vote.tally.reject, 2);
    assert_eq!(vote.tally.resolved_outcome(), VoteOutcome::Tied);
    assert!(vote_reply.spoken_script().contains("break the tie"));

    // Chair Jake casts tie-breaking vote.
    let tie_break = room
        .handle_voice("chair votes yes because transparency builds trust", &mock)
        .expect("chair vote")
        .expect("parsed");
    let updated = tie_break.vote.expect("updated vote");
    assert_eq!(updated.tally.approve, 3);
    assert_eq!(updated.tally.reject, 2);
    assert_eq!(updated.tally.resolved_outcome(), VoteOutcome::Passed);
    assert!(updated.ballots.iter().any(|b| b.is_chair && b.voter_name == "Jake"));

    // Risky motion in offline responder is rejected by majority.
    room.handle_voice_offline("reset directors").expect("reset");
    room.handle_voice_offline("convene the board on release policy")
        .expect("convene 2");
    let risky = room
        .handle_voice_offline("call a vote on shipping untested code without tests")
        .expect("risky vote")
        .expect("parsed");
    assert_eq!(
        risky.vote.expect("risky record").tally.resolved_outcome(),
        VoteOutcome::Rejected
    );
}

#[test]
fn custom_director_seats_voice_hints_model_hints_and_removal_guards() {
    let tmp = TempProfile::new("custom-seats");
    let mut room = BoardRoom::open(&tmp.dir).expect("open");
    let mock = MockDirectorResponder::new();

    let add = room
        .handle_voice(
            "Add a director named Legal focused on licensing and IP with voice Isabella using model claude-sonnet",
            &mock,
        )
        .expect("add legal")
        .expect("parsed");
    assert!(add.primary_spoken().contains("Added Legal"));
    assert!(add.primary_spoken().contains("Isabella"));
    assert!(add.primary_spoken().contains("claude-sonnet"));

    let legal = resolve_director(room.roster(), "legal")
        .expect("legal exists")
        .clone();
    assert_eq!(legal.voice_index, Some(8)); // bf_isabella
    assert_eq!(legal.model_hint.as_deref(), Some("claude-sonnet"));
    assert!(legal.mandate.contains("licensing and IP"));

    // Add second custom seat without voice hint -> automatically picks unused non-chair Kokoro voice.
    room.handle_voice("Add Finance to the board", &mock)
        .expect("add finance");
    let finance = resolve_director(room.roster(), "finance").expect("finance exists");
    assert!(finance.voice_index.is_some());
    assert_ne!(finance.voice_index, Some(0));
    assert_ne!(finance.voice_index, legal.voice_index);

    // Duplicate director is rejected politely.
    let dup = room
        .handle_voice("Add Legal to the board", &mock)
        .expect("dup")
        .expect("parsed");
    assert!(dup.primary_spoken().contains("already on the board"));

    // Convene and ask custom director -> verify model_hint reaches DirectorResponder!
    mock.script_response(
        "legal",
        DirectorResponse {
            statement: "Keep every third-party notice pinned and avoid GPL runtime links.".into(),
            stance: Some(VoteStance::Conditional),
            key_point: Some("Pin all third-party notices cleanly".into()),
            model_used: Some("claude-sonnet".into()),
        },
    );
    room.handle_voice("convene the board on dependency policy", &mock)
        .expect("convene");
    let ask_legal = room
        .handle_voice("ask legal about MIT notices", &mock)
        .expect("ask legal")
        .expect("parsed");
    assert_eq!(ask_legal.utterances[0].speaker_id, "legal");
    assert_eq!(ask_legal.utterances[0].voice_index, Some(8));
    assert!(ask_legal.utterances[0].spoken.contains("Legal:"));
    let last_call = mock.recorded_calls().pop().expect("call");
    assert_eq!(last_call.seat_id, "legal");
    assert_eq!(last_call.model_hint.as_deref(), Some("claude-sonnet"));

    // Removing the currently active speaker interrupts audio and clears floor.
    let remove_active = room
        .handle_voice("remove legal from the board", &mock)
        .expect("remove legal")
        .expect("parsed");
    assert!(remove_active.interrupt_audio);
    assert!(room.active_speaker().is_none());
    assert!(resolve_director(room.roster(), "legal").is_none());

    // Cannot remove the last remaining director.
    for seat in ["strategist", "engineer", "skeptic", "operator", "product"] {
        room.handle_voice_offline(&format!("remove the {seat}"))
            .expect("remove");
    }
    assert_eq!(room.roster().len(), 1);
    let last_attempt = room
        .handle_voice_offline("remove finance from the board")
        .expect("cannot remove last")
        .expect("parsed");
    assert!(last_attempt.primary_spoken().contains("at least one"));
    assert_eq!(room.roster().len(), 1);

    // Reset restores the five defaults.
    room.handle_voice_offline("reset the board seats")
        .expect("reset");
    assert_eq!(room.roster().len(), 5);
}

#[test]
fn persistent_json_store_survives_pause_restart_decisions_and_redacts_secrets() {
    let tmp = TempProfile::new("persistence");
    {
        let mut room = BoardRoom::open(&tmp.dir).expect("open 1");
        room.set_seat_model_hint("engineer", Some("local:qwen3".into()))
            .expect("set model hint");
        room.handle_voice_offline("Add Security to the board focused on threat models")
            .expect("add security");
        room.handle_voice_offline("Convene the board on voice authentication")
            .expect("convene");
        room.handle_voice_offline("next speaker").expect("engineer");

        // Inject a secret-looking note via interrupt -> must be redacted before disk write.
        room.handle_voice_offline("interrupt never hardcode sk-live1234567890abcdef in config")
            .expect("interrupt with secret");

        let paused = room
            .handle_voice_offline("pause the board")
            .expect("pause")
            .expect("parsed");
        assert!(paused.interrupt_audio);
        assert_eq!(paused.session_status, Some(SessionStatus::Paused));
    }

    // Verify raw JSON on disk does NOT contain the secret token.
    let raw_json = fs::read_to_string(tmp.dir.join(BOARD_STORE_FILENAME)).expect("read json");
    assert!(!raw_json.contains("sk-live1234567890abcdef"));
    assert!(raw_json.contains("[redacted sensitive detail]"));

    // Reopen from disk: roster, model hint, paused session, turns, and queue survive intact.
    {
        let mut reopened = BoardRoom::open(&tmp.dir).expect("reopen");
        assert_eq!(reopened.roster().len(), 6);
        assert_eq!(
            resolve_director(reopened.roster(), "engineer")
                .expect("eng")
                .model_hint
                .as_deref(),
            Some("local:qwen3")
        );
        let session = reopened.active_session().expect("paused session survived");
        assert_eq!(session.status, SessionStatus::Paused);
        assert_eq!(session.topic, "voice authentication");
        assert_eq!(session.turns.len(), 3); // strategist + engineer + redacted chair note
        assert!(session.queue.pending_len() >= 3);

        // Commands that require active speech politely remind Chair while paused.
        let blocked = reopened
            .handle_voice_offline("next speaker")
            .expect("blocked while paused")
            .expect("parsed");
        assert!(blocked.primary_spoken().contains("paused"));

        // Resume, summarize, adjourn.
        let resumed = reopened
            .handle_voice_offline("resume the board")
            .expect("resume")
            .expect("parsed");
        assert_eq!(resumed.session_status, Some(SessionStatus::Active));

        let summary = reopened
            .handle_voice_offline("summarize the board")
            .expect("summarize")
            .expect("parsed");
        assert!(summary.synthesis.is_some());

        reopened
            .handle_voice_offline("adjourn with decision keep voice auth local-only")
            .expect("adjourn");
    }

    // Reopen a third time and verify archived decision persists.
    let final_room = BoardRoom::open(&tmp.dir).expect("reopen 3");
    assert!(!final_room.has_live_session());
    assert_eq!(final_room.decisions().len(), 1);
    assert_eq!(
        final_room.decisions()[0].decision,
        "keep voice auth local-only"
    );
}

#[test]
fn reload_clears_stale_active_speaker_and_rejects_corrupt_json() {
    let tmp = TempProfile::new("crash-recovery");
    {
        let mut room = BoardRoom::open(&tmp.dir).expect("open");
        room.handle_voice_offline("convene the board on crash recovery")
            .expect("convene");
        assert!(room.active_speaker().is_some());
    }

    // Reopen simulates restart while a speaker was mid-utterance: active speaker MUST be cleared.
    let reopened = BoardRoom::open(&tmp.dir).expect("reopen after crash");
    assert!(reopened.active_speaker().is_none());
    assert!(reopened.floor_generation() >= 1);

    // Corrupt JSON must fail clearly instead of silently wiping history.
    fs::write(tmp.dir.join(BOARD_STORE_FILENAME), b"{ not valid json").expect("write corrupt");
    assert!(BoardRoom::open(&tmp.dir).is_err());
}

#[test]
fn responder_errors_never_wedge_voice_floor_or_roll_call_vote() {
    let tmp = TempProfile::new("fault-tolerance");
    let mut room = BoardRoom::open(&tmp.dir).expect("open");
    let mock = MockDirectorResponder::new();
    mock.fail_seat("engineer", "model timeout");

    room.handle_voice("convene the board on cloud fallback", &mock)
        .expect("convene");

    // Next speaker is Engineer (failing): floor must release cleanly.
    let fail_reply = room
        .handle_voice("next speaker", &mock)
        .expect("handled error")
        .expect("parsed");
    assert!(fail_reply.active_speaker.is_none());
    assert!(fail_reply.primary_spoken().contains("Engineer could not respond"));

    // Subsequent speaker (Skeptic) still takes the floor cleanly!
    let next_ok = room
        .handle_voice("next speaker", &mock)
        .expect("skeptic ok")
        .expect("parsed");
    assert_eq!(next_ok.utterances[0].speaker_id, "skeptic");

    // Roll-call vote records Abstain for failing Engineer and still tallies cleanly.
    let vote_reply = room
        .handle_voice("call a vote", &mock)
        .expect("vote survives failure")
        .expect("parsed");
    let vote = vote_reply.vote.as_ref().expect("vote");
    assert_eq!(vote.tally.abstain, 1);
    assert_eq!(vote.ballots.len(), 5);
    assert!(room.active_speaker().is_none());
}

#[test]
fn parse_voice_command_covers_natural_phrasings_negations_and_context_gating() {
    // Convene variations
    assert_eq!(
        parse_voice_command("Hey BurnOS, please convene the board on our Q3 roadmap right now."),
        Some(BoardCommand::Convene {
            topic: "our Q3 roadmap".into(),
            seats: vec![],
        })
    );
    assert_eq!(
        parse_voice_command("Open a Grok Bot board session on local models"),
        Some(BoardCommand::Convene {
            topic: "local models".into(),
            seats: vec![],
        })
    );
    assert_eq!(
        parse_voice_command("Convene strategist and skeptic on voice latency"),
        Some(BoardCommand::Convene {
            topic: "voice latency".into(),
            seats: vec!["strategist".into(), "skeptic".into()],
        })
    );

    // Ask specific director variations
    assert_eq!(
        parse_voice_command("Ask the skeptic"),
        Some(BoardCommand::AskDirector {
            target: "the skeptic".into(),
            prompt: None,
        })
    );
    assert_eq!(
        parse_voice_command("Ask the skeptic what could go wrong"),
        Some(BoardCommand::AskDirector {
            target: "the skeptic".into(),
            prompt: Some("what could go wrong".into()),
        })
    );
    assert_eq!(
        parse_voice_command("What does the operator think about rollout speed?"),
        Some(BoardCommand::AskDirector {
            target: "the operator".into(),
            prompt: Some("rollout speed".into()),
        })
    );
    assert_eq!(
        parse_voice_command("Let the engineer speak about latency"),
        Some(BoardCommand::AskDirector {
            target: "the engineer".into(),
            prompt: Some("latency".into()),
        })
    );

    // Floor controls
    assert_eq!(parse_voice_command("next speaker"), Some(BoardCommand::NextSpeaker));
    assert_eq!(parse_voice_command("yield the floor"), Some(BoardCommand::Yield));
    assert_eq!(
        parse_voice_command("hold on, keep answers under ten seconds"),
        Some(BoardCommand::Interrupt {
            note: Some("keep answers under ten seconds".into()),
        })
    );
    assert_eq!(
        parse_voice_command("interrupt: focus on offline reliability"),
        Some(BoardCommand::Interrupt {
            note: Some("focus on offline reliability".into()),
        })
    );
    assert_eq!(parse_voice_command("point of order"), Some(BoardCommand::Interrupt { note: None }));

    // Vote, tally, summarize, pause, resume, adjourn, past decisions
    assert_eq!(
        parse_voice_command("put shipping Friday to a vote"),
        Some(BoardCommand::CallVote {
            motion: Some("shipping Friday".into()),
        })
    );
    assert_eq!(parse_voice_command("tally the votes"), Some(BoardCommand::TallyVote));
    assert_eq!(parse_voice_command("summarize the board"), Some(BoardCommand::Summarize));
    assert_eq!(parse_voice_command("call a recess"), Some(BoardCommand::Pause));
    assert_eq!(parse_voice_command("resume the board"), Some(BoardCommand::Resume));
    assert_eq!(
        parse_voice_command("adjourn the board with decision ship Friday"),
        Some(BoardCommand::Adjourn {
            decision: Some("ship Friday".into()),
        })
    );
    assert_eq!(
        parse_voice_command("read the last two board decisions on pricing"),
        Some(BoardCommand::PastDecisions {
            query: Some("pricing".into()),
            limit: Some(2),
        })
    );

    // Negation and meta-question safety guards MUST return None.
    for ignored in [
        "don't adjourn the board",
        "do not remove the skeptic",
        "never pause the board",
        "how do I convene the board?",
        "what is a board of directors?",
    ] {
        assert_eq!(
            parse_voice_command(ignored),
            None,
            "should not match negated or meta utterance: {ignored}"
        );
    }

    // Context gating: when no board session is active, short ambiguous commands stay free for other BurnOS features.
    let roster = DirectorSeat::default_roster();
    for ambiguous in ["pause", "resume", "summarize", "yield", "next", "hold on", "remove the file"]
    {
        assert_eq!(
            parse_voice_command_with_context(ambiguous, &roster, false),
            None,
            "should not hijack '{ambiguous}' outside an active board session"
        );
    }
    assert!(parse_voice_command_with_context("pause", &roster, true).is_some());
    assert!(
        parse_voice_command_with_context("show past board decisions", &roster, false).is_some()
    );
    assert!(
        parse_voice_command_with_context("who is on the board", &roster, false).is_some()
    );
}

#[test]
fn speech_sanitization_attribution_and_kokoro_voice_helpers() {
    assert_eq!(resolve_kokoro_voice("bm_george"), Some(9));
    assert_eq!(resolve_kokoro_voice("George"), Some(9));
    assert_eq!(resolve_kokoro_voice("index 7"), Some(7));
    assert_eq!(resolve_kokoro_voice("index 99"), None);

    let cleaned = sanitize_for_speech("**Key risk**:\n- Avoid `unsafe`\n* Check latency");
    assert_eq!(cleaned, "Key risk: Avoid unsafe Check latency");

    // Attribution avoids doubling the speaker name prefix.
    let attr1 = format_spoken_attribution("Skeptic", "Skeptic: Check rollback first.", 120);
    assert_eq!(attr1, "Skeptic: Check rollback first.");
    let attr2 = format_spoken_attribution("Skeptic", "Check rollback first.", 120);
    assert_eq!(attr2, "Skeptic: Check rollback first.");

    // Clipping stays valid UTF-8 and within budget.
    let clipped = clip_spoken("Sentence one is short. Sentence two explains more detail here.", 30);
    assert!(clipped.len() <= 34);
    assert!(clipped.starts_with("Sentence one is short."));
}

#[test]
fn run_round_and_convene_subset_of_seats_work_cleanly() {
    let tmp = TempProfile::new("subset-round");
    let mut room = BoardRoom::open(&tmp.dir).expect("open");

    let r1 = room
        .handle_voice_offline("Convene strategist and skeptic on voice wake words")
        .expect("convene subset")
        .expect("parsed");
    let session = room.active_session().expect("active");
    assert_eq!(session.seated_ids, vec!["strategist", "skeptic"]);
    assert_eq!(r1.utterances[1].speaker_id, "strategist");

    let r2 = room
        .handle_voice_offline("next speaker")
        .expect("skeptic")
        .expect("parsed");
    assert_eq!(r2.utterances[0].speaker_id, "skeptic");
    assert!(r2.synthesis.is_some(), "2-seat round auto-synthesizes after 2nd director");

    // Start round 2 with a targeted follow-up prompt.
    let round2 = room
        .handle_voice_offline("ask everyone about false wake triggers")
        .expect("round 2")
        .expect("parsed");
    assert_eq!(room.active_session().expect("s").round, 2);
    assert!(round2.utterances[0].text.contains("round 2"));
    assert_eq!(round2.utterances[1].speaker_id, "strategist");

    // Status and roster listing are concise and screen-free.
    let status = room
        .handle_voice_offline("board status")
        .expect("status")
        .expect("parsed");
    assert!(status.primary_spoken().contains("voice wake words"));
    assert!(status.primary_spoken().contains("Strategist holds the floor"));

    let roster_reply = room
        .handle_voice_offline("who is on the board")
        .expect("list")
        .expect("parsed");
    assert!(roster_reply.primary_spoken().contains("Chair is Jake"));
    assert!(roster_reply.primary_spoken().contains("George"));

    // Convening without a topic verbally asks Chair Jake for a topic without disturbing session.
    let empty_topic = room
        .handle_voice_offline("convene the board")
        .expect("empty topic")
        .expect("parsed");
    assert!(empty_topic.primary_spoken().contains("what topic"));
    assert_eq!(room.active_session().expect("still open").topic, "voice wake words");

    // Convening a new topic cleanly archives the prior session first.
    let second_session = room
        .handle_voice_offline("convene the board on audio playback latency")
        .expect("second convene")
        .expect("parsed");
    assert!(second_session.interrupt_audio);
    assert_eq!(room.decisions().len(), 1);
    assert_eq!(room.decisions()[0].topic, "voice wake words");
    assert_eq!(
        room.active_session().expect("new session").topic,
        "audio playback latency"
    );
}
