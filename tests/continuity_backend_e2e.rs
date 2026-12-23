//! End-to-end Rust integration tests connecting the real `DurableContinuityBackend`
//! (`BurnosWorkspaceExecutor` + atomic SHA-256-sealed checkpoints) to the
//! assistant-facing `ContinuityAssistant` / `VoiceJobs` voice router and
//! `ContinuityPresenter` / `Orb` / `Painter` presentation pipeline.
//!
//! All fixtures are strictly synthetic and isolated under `std::env::temp_dir()`.

use burnos::{
    continuity::{
        AttemptId, CHECKPOINT_SCHEMA_VERSION, CheckpointEnvelope, ContinuityBackend, EffectKind,
        InterruptionReason, JobCheckpoint, JobId, JobState, ProgressEventKind, StartJobRequest,
        StepSpec,
        assistant::{ContinuityAssistant, VoiceContext, VoiceJobs, parse_command},
        backend::{
            BackendConfig, DurableContinuityBackend, workspace_audit_plan, workspace_fingerprint,
        },
        checkpoint_file_path, checkpoints_dir,
        present::recommended_frame_interval_ms,
        quarantine_dir,
    },
    harness::{Card, Reply, View},
    orb::{Orb, State as OrbState},
    store::Profile,
    ui::Painter,
};
use std::{
    fs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

const WAIT_TIMEOUT: Duration = Duration::from_secs(10);

struct E2eSandbox {
    root: PathBuf,
    profile: PathBuf,
    workspace: PathBuf,
}

impl E2eSandbox {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "burnos-continuity-e2e-{tag}-{}-{n}",
            std::process::id()
        ));
        let profile = root.join("profile");
        let workspace = root.join("workspace");
        fs::create_dir_all(&profile).expect("create e2e temp profile");
        fs::create_dir_all(&workspace).expect("create e2e temp workspace");
        Self {
            root,
            profile,
            workspace,
        }
    }

    fn extra_workspace(&self, name: &str) -> PathBuf {
        let dir = self.root.join(name);
        fs::create_dir_all(&dir).expect("create extra e2e workspace");
        dir
    }
}

impl Drop for E2eSandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn drain_poll_until_idle(
    assistant: &mut ContinuityAssistant<DurableContinuityBackend>,
    ctx: &VoiceContext,
    job_id: JobId,
) -> (burnos::continuity::JobSummary, Vec<Reply>) {
    let summary = assistant
        .backend()
        .wait_for_idle(job_id, WAIT_TIMEOUT)
        .expect("job settles to idle state");
    let mut replies = Vec::new();
    for _ in 0..8 {
        let poll = assistant.poll_updates(ctx);
        if let Some(reply) = poll.reply {
            replies.push(reply);
        }
        if poll.accepted_events == 0 && assistant.presenter().deferred_notice_count() == 0 {
            break;
        }
    }
    (summary, replies)
}

fn finish_voice_turn<B: ContinuityBackend + 'static>(
    voice: &mut VoiceJobs<B>,
) -> burnos::continuity::assistant::AssistantTurn {
    let started = Instant::now();
    loop {
        if let Some(turn) = voice.try_finish().expect("voice worker healthy") {
            return turn;
        }
        assert!(
            started.elapsed() < WAIT_TIMEOUT,
            "timed out waiting for VoiceJobs control turn"
        );
        std::thread::yield_now();
    }
}

#[test]
fn e2e_voice_initiation_visible_progress_pause_restart_recovery_resume_and_completion() {
    let sandbox = E2eSandbox::new("full-lifecycle");
    fs::create_dir_all(sandbox.workspace.join("docs")).unwrap();
    fs::write(
        sandbox.workspace.join("docs/alpha.md"),
        "# Fictional Guide\nOrbit calibration notes.\n",
    )
    .unwrap();
    fs::write(
        sandbox.workspace.join("docs/beta.md"),
        "# Fictional Log\nTelemetry nominal.\n",
    )
    .unwrap();

    // 1. Open real durable backend wired to ContinuityAssistant (1 step per attempt
    //    gives deterministic, observable step boundaries without sleep races).
    let step_budget = BackendConfig {
        max_steps_per_attempt: Some(1),
        ..BackendConfig::default()
    };
    let (mut assistant, ctx, startup) = ContinuityAssistant::open_durable_with_config(
        &sandbox.profile,
        &sandbox.workspace,
        step_budget.clone(),
    )
    .unwrap();
    assert!(startup.is_none(), "clean profile starts quietly");

    // 2. Initiate durable job by voice (no approval prompt for read-only workspace inspection).
    let started = assistant
        .handle_utterance("Hey BurnOS, start a durable job to inspect docs!", &ctx)
        .expect("voice command routed");
    assert_eq!(started.reply.card, Card::Task);
    assert!(started.review.is_none());
    assert!(started.orb_hint.working_ring);
    let job_id = started.target_job.expect("job created");
    let mut visible_detail = started.reply.clone();

    // Step 1 (`list`) finishes and pauses cleanly at 33% (`BudgetBoundary`).
    let (after_step1, notices1) = drain_poll_until_idle(&mut assistant, &ctx, job_id);
    assert_eq!(after_step1.state, JobState::Interrupted);
    assert_eq!(
        after_step1.interruption_reason,
        Some(InterruptionReason::BudgetBoundary)
    );
    assert_eq!(after_step1.completed_steps, 1);
    assert_eq!(after_step1.total_steps, 3);
    assert_eq!(after_step1.progress_percent(), 33);
    assert!(
        notices1
            .iter()
            .any(|r| r.spoken.contains("paused at 33 percent")),
        "expected spoken pause notice at 33%, got: {notices1:?}"
    );
    assert!(assistant.refresh_visible_reply(&mut visible_detail));
    assert!(visible_detail.text.contains("33%"));
    assert!(visible_detail.spoken.is_empty());

    let cp_step1 = assistant.backend().load_checkpoint(job_id).unwrap();
    assert_eq!(cp_step1.completed_steps.len(), 1);
    let step0_receipt = cp_step1.completed_steps[0].clone();
    assert_eq!(step0_receipt.step_id, "list");

    // Voice status inquiry confirms visible progress and Facts `%` row.
    let status = assistant
        .handle_utterance("How far along is job one?", &ctx)
        .unwrap();
    assert_eq!(status.reply.card, Card::Task);
    assert!(status.reply.spoken.contains("33 percent"));
    if let View::Facts { rows, .. } = &status.reply.view {
        assert!(rows.iter().any(|(k, v)| *k == "Progress" && v == "33%"));
    } else {
        panic!("expected View::Facts progress card");
    }

    // 3. Voice-triggered resume preserves step 0 without repeating it and completes step 1 (`count`).
    let resumed1 = assistant
        .handle_utterance("Resume the paused job.", &ctx)
        .unwrap();
    assert_eq!(resumed1.reply.card, Card::Task);
    assert!(resumed1.review.is_none());
    assert!(resumed1.reply.spoken.contains("1 completed step preserved"));
    assert!(resumed1.orb_hint.working_ring);

    let (after_step2, _) = drain_poll_until_idle(&mut assistant, &ctx, job_id);
    assert_eq!(after_step2.state, JobState::Interrupted);
    assert_eq!(after_step2.completed_steps, 2);
    assert_eq!(after_step2.progress_percent(), 66);
    assert_eq!(after_step2.attempt, AttemptId::new(2).unwrap());

    let cp_step2 = assistant.backend().load_checkpoint(job_id).unwrap();
    assert_eq!(
        cp_step2.completed_steps[0], step0_receipt,
        "completed step 0 receipt must stay intact and never be repeated"
    );
    let step1_receipt = cp_step2.completed_steps[1].clone();
    assert_eq!(step1_receipt.step_id, "count");
    assert!(step1_receipt.output_summary.contains("2 file(s)"));

    // 4. Simulate an active-job executor restart: mark checkpoint Running on disk at 2/3 steps
    //    (as if the process exited cleanly right after step 2 committed) and drop the backend.
    drop(assistant);
    let mut crashed_cp = cp_step2.clone();
    crashed_cp.state = JobState::Running;
    crashed_cp.interruption_reason = None;
    crashed_cp.checkpoint_seq += 1;
    fs::write(
        checkpoint_file_path(&sandbox.profile, job_id),
        CheckpointEnvelope::seal(&crashed_cp)
            .unwrap()
            .to_json_bytes()
            .unwrap(),
    )
    .unwrap();

    // 5. Reopen a brand-new durable backend + assistant on the same profile & workspace.
    let (mut assistant2, ctx2, startup2) =
        ContinuityAssistant::open_durable(&sandbox.profile, &sandbox.workspace).unwrap();
    let recovery_reply = startup2.expect("startup recovery summary must surface");
    assert_eq!(recovery_reply.card, Card::Task);
    assert!(
        recovery_reply
            .spoken
            .contains("Recovered job 1 paused at 66 percent")
    );
    assert_eq!(assistant2.orb_hint().interrupted_jobs, 1);
    assert!(!assistant2.orb_hint().working_ring);

    // 6. Voice-triggered resume after restart completes the final step (`summary`) without
    //    repeating steps 0 or 1, and surfaces 100% completion.
    let resumed2 = assistant2.handle_utterance("Resume job 1", &ctx2).unwrap();
    assert_eq!(resumed2.reply.card, Card::Task);
    assert!(resumed2.review.is_none());
    assert!(
        resumed2
            .reply
            .spoken
            .contains("2 completed steps preserved")
    );

    let (done, done_notices) = drain_poll_until_idle(&mut assistant2, &ctx2, job_id);
    assert_eq!(done.state, JobState::Completed);
    assert_eq!(done.completed_steps, 3);
    assert_eq!(done.progress_percent(), 100);
    assert!(!done.resumable);
    assert!(
        done.result_summary
            .as_deref()
            .unwrap_or_default()
            .contains("2 file(s)")
    );
    assert!(
        done_notices
            .iter()
            .any(|r| r.spoken.contains("Job 1 completed")),
        "expected completion announcement, got: {done_notices:?}"
    );
    assert!(!assistant2.orb_hint().working_ring);

    let final_cp = assistant2.backend().load_checkpoint(job_id).unwrap();
    assert_eq!(final_cp.completed_steps.len(), 3);
    assert_eq!(final_cp.completed_steps[0], step0_receipt);
    assert_eq!(final_cp.completed_steps[1], step1_receipt);
    assert_eq!(final_cp.completed_steps[2].step_id, "summary");

    // 7. Verify orb & Painter render real continuity cards cleanly across 1x/1.5x/2x and
    //    preserve stop-red precedence and idle cadence.
    let final_card = assistant2
        .handle_utterance("Show job 1", &ctx2)
        .unwrap()
        .reply;
    let mut painter = Painter::new().expect("system font available for rasterization");
    let profile = Profile::default();
    let idle_orb = assistant2.project_orb_state(OrbState::default());
    assert!(!idle_orb.working);
    assert_eq!(recommended_frame_interval_ms(idle_orb), 50);

    for scale in [1.0f32, 1.5, 2.0] {
        let base_h = painter.compose(idle_orb, 0.05, scale, &profile, None).h;
        let composed = painter.compose(idle_orb, 0.05, scale, &profile, Some(&final_card));
        assert_eq!(composed.pixels.len(), composed.w * composed.h);
        assert!(composed.h > base_h);
        assert!(
            composed
                .pixels
                .iter()
                .all(|p| p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]),
            "premultiplied BGRA invariant violated at scale {scale}"
        );
    }

    let stopped = assistant2.project_orb_state(OrbState {
        stopped: true,
        working: true,
        ..OrbState::default()
    });
    assert!(stopped.stopped && !stopped.working && !stopped.error);
    let mut orb = Orb::default();
    orb.update(stopped, 1.0);
    let px = orb.frame(210, false)[105 * 210 + 153];
    assert!(px[2] > px[0] + 50, "stop red precedence must remain intact");
}

#[test]
fn e2e_real_child_process_crash_recovery_and_voice_resume_through_assistant() {
    const CHILD: &str = "BURNOS_CONTINUITY_E2E_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let root = std::env::current_dir().unwrap();
        let (mut assistant, ctx, _) = ContinuityAssistant::open_durable_with_config(
            root.join("profile"),
            root.join("workspace"),
            BackendConfig {
                max_steps_per_attempt: Some(1),
                ..BackendConfig::default()
            },
        )
        .unwrap();
        let started = assistant
            .handle_utterance("Start a durable job to count files", &ctx)
            .unwrap();
        let id = started.target_job.unwrap();
        let paused = assistant.backend().wait_for_idle(id, WAIT_TIMEOUT).unwrap();
        assert_eq!(paused.completed_steps, 1);
        // Simulate an unexpected process termination while the job is active on disk.
        let mut cp = assistant.backend().load_checkpoint(id).unwrap();
        cp.state = JobState::Running;
        cp.interruption_reason = None;
        cp.checkpoint_seq += 1;
        fs::write(
            checkpoint_file_path(&root.join("profile"), id),
            CheckpointEnvelope::seal(&cp)
                .unwrap()
                .to_json_bytes()
                .unwrap(),
        )
        .unwrap();
        std::process::exit(29);
    }

    let sandbox = E2eSandbox::new("child-crash");
    fs::write(sandbox.workspace.join("spec.txt"), "synthetic content\n").unwrap();

    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .current_dir(&sandbox.root)
        .env(CHILD, "1")
        .args([
            "--exact",
            "e2e_real_child_process_crash_recovery_and_voice_resume_through_assistant",
        ])
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(29));

    let (mut assistant, ctx, startup) =
        ContinuityAssistant::open_durable(&sandbox.profile, &sandbox.workspace).unwrap();
    let recovery = startup.expect("recovery report surfaced after child process crash");
    assert!(
        recovery
            .spoken
            .contains("Recovered job 1 paused at 33 percent")
    );

    let resumed = assistant
        .handle_utterance("Resume the paused job", &ctx)
        .unwrap();
    assert_eq!(resumed.reply.card, Card::Task);
    assert!(resumed.reply.spoken.contains("1 completed step preserved"));

    let id = JobId::new(1).unwrap();
    let (done, _) = drain_poll_until_idle(&mut assistant, &ctx, id);
    assert_eq!(done.state, JobState::Completed);
    assert_eq!(done.completed_steps, 3);
    assert_eq!(
        assistant
            .backend()
            .load_checkpoint(id)
            .unwrap()
            .completed_steps[0]
            .step_id,
        "list"
    );
}

#[test]
fn e2e_approval_gated_mutation_survives_restart_without_persisting_consent_and_runs_once() {
    let sandbox = E2eSandbox::new("approval-mutation");
    fs::write(
        sandbox.workspace.join("notes.md"),
        "Comet trajectory check.\n",
    )
    .unwrap();

    let (mut assistant, ctx, _) =
        ContinuityAssistant::open_durable(&sandbox.profile, &sandbox.workspace).unwrap();

    let plan = workspace_audit_plan(
        "Audit workspace and write summary",
        &ctx.workspace_label,
        &ctx.workspace_fingerprint,
        Some("Comet"),
        Some(("audit-report.md", true)),
    );
    let started = assistant.start_with_request(plan);
    assert_eq!(started.reply.card, Card::Task);
    let job_id = started.target_job.unwrap();

    // First 3 read-only steps run automatically; write-report pauses for explicit owner approval.
    let (awaiting, notices) = drain_poll_until_idle(&mut assistant, &ctx, job_id);
    assert_eq!(awaiting.state, JobState::AwaitingApproval);
    assert_eq!(awaiting.completed_steps, 3);
    assert!(!sandbox.workspace.join("audit-report.md").exists());
    assert!(assistant.orb_hint().awaiting_approval);
    assert!(
        notices.iter().any(|r| r.spoken.contains("needs approval")),
        "expected approval notice, got: {notices:?}"
    );

    // Simulate process restart while AwaitingApproval -> approval must NOT persist across restart.
    drop(assistant);
    let (mut assistant2, ctx2, startup) =
        ContinuityAssistant::open_durable(&sandbox.profile, &sandbox.workspace).unwrap();
    assert!(startup.is_some());
    assert_eq!(
        assistant2.backend().job_status(job_id).unwrap().state,
        JobState::Interrupted
    );

    // Voice resume re-enters AwaitingApproval without writing the file.
    let reenter = assistant2.handle_utterance("Resume job 1", &ctx2).unwrap();
    assert_eq!(reenter.reply.card, Card::Task);
    assert!(reenter.reply.spoken.contains("3 completed steps preserved"));
    let (awaiting2, _) = drain_poll_until_idle(&mut assistant2, &ctx2, job_id);
    assert_eq!(awaiting2.state, JobState::AwaitingApproval);
    assert!(!sandbox.workspace.join("audit-report.md").exists());

    // Asking to resume while AwaitingApproval hands back a structured desktop StepReview.
    let review_turn = assistant2.handle_utterance("Resume job 1", &ctx2).unwrap();
    assert_eq!(review_turn.reply.card, Card::Approval);
    let review = review_turn.review.expect("structured StepReview returned");
    assert_eq!(review.step().step_id, "write-report");
    assert!(!sandbox.workspace.join("audit-report.md").exists());

    // Fresh desktop confirmation writes the file once and finishes synthesis.
    let approved = assistant2.approve_reviewed_step(review, &ctx2);
    assert_eq!(approved.reply.card, Card::Task);
    let (done, _) = drain_poll_until_idle(&mut assistant2, &ctx2, job_id);
    assert_eq!(done.state, JobState::Completed);
    assert_eq!(done.completed_steps, 5);
    assert_eq!(done.progress_percent(), 100);

    let report_body = fs::read_to_string(sandbox.workspace.join("audit-report.md")).unwrap();
    assert!(report_body.contains("Audit workspace and write summary"));
    assert!(report_body.contains("notes.md"));

    let final_cp = assistant2.backend().load_checkpoint(job_id).unwrap();
    assert!(final_cp.is_effect_committed("write:audit-report.md:v1"));
    assert_eq!(final_cp.completed_steps.len(), 5);
}

#[test]
fn e2e_cancelled_jobs_stay_terminal_across_voice_controls_and_restart() {
    let sandbox = E2eSandbox::new("cancel-terminal");
    fs::write(sandbox.workspace.join("item.txt"), "fictional\n").unwrap();

    let (mut assistant, ctx, _) = ContinuityAssistant::open_durable_with_config(
        &sandbox.profile,
        &sandbox.workspace,
        BackendConfig {
            max_steps_per_attempt: Some(1),
            ..BackendConfig::default()
        },
    )
    .unwrap();

    let started = assistant
        .handle_utterance("Start a durable job to count files", &ctx)
        .unwrap();
    let job_id = started.target_job.unwrap();
    let (paused, _) = drain_poll_until_idle(&mut assistant, &ctx, job_id);
    assert_eq!(paused.state, JobState::Interrupted);

    // Explicit cancellation by voice requires no approval prompt.
    let cancelled = assistant
        .handle_utterance("Cancel the paused job", &ctx)
        .unwrap();
    assert_eq!(cancelled.reply.card, Card::Task);
    assert!(cancelled.review.is_none());
    assert!(cancelled.reply.spoken.contains("Job 1 cancelled"));
    assert!(!cancelled.orb_hint.working_ring);

    // Attempting to resume immediately is rejected cleanly.
    let resume_err = assistant.handle_utterance("Resume job 1", &ctx).unwrap();
    assert_eq!(resume_err.reply.card, Card::Error);
    assert!(resume_err.reply.text.contains("cancelled"));
    assert!(resume_err.reply.text.contains("cannot be resumed"));

    // Restart backend + assistant: cancelled job stays Cancelled and never revives!
    drop(assistant);
    let (mut assistant2, ctx2, startup2) =
        ContinuityAssistant::open_durable(&sandbox.profile, &sandbox.workspace).unwrap();
    assert!(
        startup2.is_none(),
        "cancelled job must not appear as recovered"
    );
    assert_eq!(
        assistant2.backend().job_status(job_id).unwrap().state,
        JobState::Cancelled
    );

    let list_paused = assistant2
        .handle_utterance("Show paused jobs", &ctx2)
        .unwrap();
    assert!(list_paused.reply.text.contains("No matching jobs"));

    let resume_after_restart = assistant2.handle_utterance("Resume job 1", &ctx2).unwrap();
    assert_eq!(resume_after_restart.reply.card, Card::Error);
    assert!(resume_after_restart.reply.text.contains("cancelled"));
    assert_eq!(
        assistant2.backend().job_status(job_id).unwrap().state,
        JobState::Cancelled
    );
}

#[test]
fn e2e_malformed_checkpoints_quarantine_and_unresolved_effect_blocks_replay_safely() {
    let sandbox = E2eSandbox::new("malformed-and-replay");
    fs::write(sandbox.workspace.join("note.txt"), "synthetic\n").unwrap();
    let cp_dir = checkpoints_dir(&sandbox.profile);
    fs::create_dir_all(&cp_dir).unwrap();
    let fp = workspace_fingerprint(&sandbox.workspace).unwrap();

    // 1. Valid paused read-only job (job 1).
    let valid_id = JobId::new(1).unwrap();
    let valid_req = StartJobRequest {
        goal: "Count synthetic files".into(),
        workspace_label: "workspace".into(),
        workspace_fingerprint: fp.clone(),
        steps: vec![StepSpec {
            step_id: "count".into(),
            label: "Count files".into(),
            effect_kind: EffectKind::ReadOnly,
            effect_key: None,
            requires_approval: false,
            payload: serde_json::json!({"op": "count", "path": ""}),
        }],
    };
    let mut valid_cp = JobCheckpoint::initial(valid_id, &valid_req, 1_700_000_000).unwrap();
    valid_cp.state = JobState::Interrupted;
    valid_cp.interruption_reason = Some(InterruptionReason::UserRequested);
    let valid_bytes = CheckpointEnvelope::seal(&valid_cp)
        .unwrap()
        .to_json_bytes()
        .unwrap();
    fs::write(
        checkpoint_file_path(&sandbox.profile, valid_id),
        &valid_bytes,
    )
    .unwrap();

    // 2. Unresolved mid-effect crash job (job 2): effect_key committed before receipt!
    let replay_id = JobId::new(2).unwrap();
    let replay_req = StartJobRequest {
        goal: "Write synthetic report".into(),
        workspace_label: "workspace".into(),
        workspace_fingerprint: fp.clone(),
        steps: vec![StepSpec {
            step_id: "write-once".into(),
            label: "Write report".into(),
            effect_kind: EffectKind::WorkspaceMutation,
            effect_key: Some("write:once.md:v1".into()),
            requires_approval: true,
            payload: serde_json::json!({"op": "write_file", "path": "once.md", "content": "New"}),
        }],
    };
    let mut replay_cp = JobCheckpoint::initial(replay_id, &replay_req, 1_700_000_010).unwrap();
    replay_cp.state = JobState::Running;
    replay_cp
        .committed_effect_keys
        .push("write:once.md:v1".into());
    fs::write(
        checkpoint_file_path(&sandbox.profile, replay_id),
        CheckpointEnvelope::seal(&replay_cp)
            .unwrap()
            .to_json_bytes()
            .unwrap(),
    )
    .unwrap();

    // 3. Truncated JSON (job 3), tampered SHA-256 (job 4), incompatible v99 (job 5), and `.partial`.
    fs::write(
        checkpoint_file_path(&sandbox.profile, JobId::new(3).unwrap()),
        &valid_bytes[..valid_bytes.len() / 2],
    )
    .unwrap();
    let tampered = String::from_utf8(valid_bytes.clone())
        .unwrap()
        .replace("Count synthetic files", "TAMPERED synthetic files");
    fs::write(
        checkpoint_file_path(&sandbox.profile, JobId::new(4).unwrap()),
        tampered.as_bytes(),
    )
    .unwrap();
    let mut env_future = CheckpointEnvelope::seal(&valid_cp).unwrap();
    env_future.schema_version = CHECKPOINT_SCHEMA_VERSION + 98;
    fs::write(
        checkpoint_file_path(&sandbox.profile, JobId::new(5).unwrap()),
        serde_json::to_vec(&env_future).unwrap(),
    )
    .unwrap();
    fs::write(
        cp_dir.join("job-00000000000000000001.json.42.1.partial"),
        b"{truncated",
    )
    .unwrap();

    // Open assistant + durable backend: never crashes, cleans `.partial`, quarantines 3 bad files.
    let (mut assistant, ctx, startup) =
        ContinuityAssistant::open_durable(&sandbox.profile, &sandbox.workspace).unwrap();
    assert_eq!(assistant.backend().cleaned_partial_files(), 1);
    let report = assistant.backend().recovery_report();
    assert_eq!(report.quarantined.len(), 3);
    assert_eq!(report.recovered_interrupted, vec![replay_id]);
    assert_eq!(report.loaded_intact, vec![valid_id]);
    assert_eq!(
        fs::read_dir(quarantine_dir(&sandbox.profile))
            .unwrap()
            .count(),
        3
    );

    let startup_reply = startup.expect("recovery & quarantine summary surfaced");
    assert!(
        startup_reply
            .spoken
            .contains("Quarantined 3 unreadable checkpoints")
    );
    assert!(
        startup_reply.spoken.contains("unverified change"),
        "expected safe warning for unverified effect, got: {}",
        startup_reply.spoken
    );

    // Job 2 (unresolved effect) is NOT advertised in paused/resumable list and blocks resume safely!
    let resumable_list = assistant
        .handle_utterance("Show paused jobs", &ctx)
        .unwrap();
    assert!(resumable_list.reply.text.contains("Job 1"));
    assert!(!resumable_list.reply.text.contains("Job 2"));

    let blocked = assistant.handle_utterance("Resume job 2", &ctx).unwrap();
    assert_eq!(blocked.reply.card, Card::Error);
    assert!(
        blocked
            .reply
            .text
            .contains("stopped to avoid repeating an action"),
        "expected DuplicateEffectPrevented message, got: {}",
        blocked.reply.text
    );
    assert!(!sandbox.workspace.join("once.md").exists());

    // Job 2 can still be explicitly cancelled cleanly; valid Job 1 still resumes & completes!
    let cancel2 = assistant.handle_utterance("Cancel job 2", &ctx).unwrap();
    assert_eq!(cancel2.reply.card, Card::Task);
    assert!(cancel2.reply.spoken.contains("Job 2 cancelled"));

    let resume1 = assistant.handle_utterance("Resume job 1", &ctx).unwrap();
    assert_eq!(resume1.reply.card, Card::Task);
    let (done1, _) = drain_poll_until_idle(&mut assistant, &ctx, valid_id);
    assert_eq!(done1.state, JobState::Completed);
}

#[test]
fn e2e_non_blocking_voice_jobs_and_workspace_isolation_preserve_harness_boundaries() {
    let sandbox = E2eSandbox::new("voice-jobs-nonblocking");
    let ws2 = sandbox.extra_workspace("workspace-two");
    fs::write(sandbox.workspace.join("readme.md"), "workspace one\n").unwrap();
    fs::write(ws2.join("notes.md"), "workspace two\n").unwrap();

    // Share Arc<DurableContinuityBackend> so the test can deterministically wait on backend
    // state while VoiceJobs runs all control commands on its dedicated non-blocking worker thread.
    let backend = Arc::new(
        DurableContinuityBackend::open_with_config(
            &sandbox.profile,
            &sandbox.workspace,
            BackendConfig {
                max_steps_per_attempt: Some(1),
                ..BackendConfig::default()
            },
        )
        .unwrap(),
    );
    let binding1 = backend.default_workspace_binding().unwrap();
    let binding2 = backend.register_workspace(&ws2).unwrap();
    let ctx1 = VoiceContext::from_binding(&binding1);
    let ctx2 = VoiceContext::from_binding(&binding2);

    let mut adapter = ContinuityAssistant::new(backend.clone());
    assert!(adapter.sync_startup(&ctx1).unwrap().is_none());
    let mut voice = VoiceJobs::new(adapter).unwrap();

    // Harness/task/agent/memory/bare-stop utterances never get stolen by continuity.
    for non_job in [
        "Pause task one",
        "Stop the agent",
        "Show tasks",
        "Stop everything",
        "Resume memory",
        "Cancel",
    ] {
        assert_eq!(
            parse_command(non_job, None),
            None,
            "must pass through: {non_job}"
        );
    }

    // Dispatch job start through VoiceJobs non-blocking worker.
    let start_cmd = parse_command("Start a durable job to count files", None).unwrap();
    voice.try_dispatch(start_cmd, &ctx1).unwrap();
    let started_turn = finish_voice_turn(&mut voice);
    assert_eq!(started_turn.reply.card, Card::Task);
    assert!(voice.project_orb_state(OrbState::default()).working);
    let id = started_turn.target_job.unwrap();

    // Wait for step 1 budget pause and drain progress via non-blocking try_poll_updates.
    let paused = backend.wait_for_idle(id, WAIT_TIMEOUT).unwrap();
    assert_eq!(paused.state, JobState::Interrupted);
    let poll = voice.try_poll_updates(&ctx1).expect("worker idle");
    assert!(poll.accepted_events > 0);
    assert!(!voice.project_orb_state(OrbState::default()).working);

    // Switching to workspace 2 immediately clears workspace 1 visuals and blocks cross-workspace resume.
    voice.on_workspace_switched(&ctx2.workspace_fingerprint);
    assert_eq!(voice.orb_hint().interrupted_jobs, 0);
    let wrong_ws_cmd = parse_command("Resume job 1", None).unwrap();
    voice.try_dispatch(wrong_ws_cmd, &ctx2).unwrap();
    let wrong_turn = finish_voice_turn(&mut voice);
    assert_eq!(wrong_turn.reply.card, Card::Error);
    assert!(wrong_turn.reply.text.contains(&ctx1.workspace_label));

    // Switch back to workspace 1, resume via VoiceJobs, and verify progress events stay monotonic.
    voice.on_workspace_switched(&ctx1.workspace_fingerprint);
    let resume_cmd = parse_command("Resume job 1", None).unwrap();
    voice.try_dispatch(resume_cmd, &ctx1).unwrap();
    let resumed_turn = finish_voice_turn(&mut voice);
    assert_eq!(resumed_turn.reply.card, Card::Task);
    assert!(
        resumed_turn
            .reply
            .spoken
            .contains("1 completed step preserved")
    );

    let p2 = backend.wait_for_idle(id, WAIT_TIMEOUT).unwrap();
    assert_eq!(p2.completed_steps, 2);
    let _ = voice.try_poll_updates(&ctx1);

    let final_resume = parse_command("Resume the paused job", None).unwrap();
    voice.try_dispatch(final_resume, &ctx1).unwrap();
    let _ = finish_voice_turn(&mut voice);
    let done = backend.wait_for_idle(id, WAIT_TIMEOUT).unwrap();
    assert_eq!(done.state, JobState::Completed);

    let final_poll = voice.try_poll_updates(&ctx1).expect("worker idle");
    assert!(
        final_poll
            .reply
            .as_ref()
            .is_some_and(|r| r.spoken.contains("Job 1 completed"))
    );
    assert!(!voice.project_orb_state(OrbState::default()).working);
    assert_eq!(
        recommended_frame_interval_ms(voice.project_orb_state(OrbState::default())),
        50
    );

    // Hard stop clears any transient failure/deferred state cleanly without crashing.
    voice.on_hard_stop();
    let post_stop = voice.try_poll_updates(&ctx1).expect("worker idle");
    assert!(post_stop.reply.is_none());
    let events = backend.poll_events();
    assert!(events.is_empty());
    // Ensure a direct ProgressEventKind::Completed reached the checkpoint store.
    assert_eq!(
        backend.load_checkpoint(id).unwrap().state,
        JobState::Completed
    );
    let _ = ProgressEventKind::Completed;
}
