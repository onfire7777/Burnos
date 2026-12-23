//! A gate-controlled executor and persistence faults exist only in this test build.
use super::*;
use crate::continuity::{
    CheckpointEnvelope, EffectKind, StepSpec, checkpoint_file_path, checkpoints_dir,
    normalize_workspace_fingerprint_str, temp_checkpoint_path,
};
use std::{fs, sync::atomic::AtomicUsize};
const WAIT_TIMEOUT: Duration = Duration::from_secs(10);

struct TempSandbox {
    root: PathBuf,
    profile: PathBuf,
    workspace: PathBuf,
}

impl TempSandbox {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "burnos-continuity-backend-{tag}-{}-{n}",
            std::process::id()
        ));
        let profile = root.join("profile");
        let workspace = root.join("workspace");
        fs::create_dir_all(&profile).expect("create temp profile");
        fs::create_dir_all(&workspace).expect("create temp workspace");
        Self {
            root,
            profile,
            workspace,
        }
    }

    fn extra_workspace(&self, name: &str) -> PathBuf {
        let dir = self.root.join(name);
        fs::create_dir_all(&dir).expect("create extra workspace");
        dir
    }
}

impl Drop for TempSandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Deterministic latch used to synchronize step execution without sleep-based timing races.
#[derive(Default)]
struct StepGate {
    state: Mutex<(bool, bool)>, // (entered, released)
    cv: Condvar,
}

impl StepGate {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn enter_and_wait(&self, ctx: &StepExecutionContext<'_>) -> bool {
        let mut guard = self.state.lock().unwrap();
        guard.0 = true;
        self.cv.notify_all();
        while !guard.1 {
            if ctx.should_stop() {
                return false;
            }
            let (next, _) = self
                .cv
                .wait_timeout(guard, Duration::from_millis(10))
                .unwrap();
            guard = next;
        }
        true
    }

    fn wait_entered(&self) {
        let mut guard = self.state.lock().unwrap();
        let deadline = std::time::Instant::now() + WAIT_TIMEOUT;
        while !guard.0 {
            let now = std::time::Instant::now();
            assert!(now < deadline, "timed out waiting for step gate entry");
            let (next, _) = self.cv.wait_timeout(guard, deadline - now).unwrap();
            guard = next;
        }
    }

    fn release(&self) {
        let mut guard = self.state.lock().unwrap();
        guard.1 = true;
        self.cv.notify_all();
    }
}

/// Deterministic controllable executor that counts exact step invocations and optionally
/// pauses at configured `StepGate`s or writes real workspace files.
struct CountingGateExecutor {
    counts: Mutex<BTreeMap<String, usize>>,
    gates: Mutex<BTreeMap<String, Arc<StepGate>>>,
    fail_steps: Mutex<BTreeMap<String, String>>,
}

impl CountingGateExecutor {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            counts: Mutex::new(BTreeMap::new()),
            gates: Mutex::new(BTreeMap::new()),
            fail_steps: Mutex::new(BTreeMap::new()),
        })
    }

    fn gate_step(&self, step_id: &str) -> Arc<StepGate> {
        let gate = StepGate::new();
        self.gates
            .lock()
            .unwrap()
            .insert(step_id.to_owned(), gate.clone());
        gate
    }

    fn clear_gate(&self, step_id: &str) {
        self.gates.lock().unwrap().remove(step_id);
    }

    fn fail_step(&self, step_id: &str, reason: &str) {
        self.fail_steps
            .lock()
            .unwrap()
            .insert(step_id.to_owned(), reason.to_owned());
    }

    fn count(&self, step_id: &str) -> usize {
        *self.counts.lock().unwrap().get(step_id).unwrap_or(&0)
    }
}

impl StepExecutor for CountingGateExecutor {
    fn review(&self, _: &JobCheckpoint, _: &OpenFolder) -> crate::Result<Option<Review>> {
        Ok(None)
    }
    fn execute_step(
        &self,
        ctx: &StepExecutionContext<'_>,
    ) -> Result<StepExecutionOutput, StepExecutionError> {
        // Do not hold the gate registry across a wait: unrelated jobs need it too.
        let gate = self.gates.lock().unwrap().get(&ctx.step.step_id).cloned();
        if let Some(gate) = gate
            && !gate.enter_and_wait(ctx)
        {
            return if ctx.is_cancelled() {
                Err(StepExecutionError::Cancelled)
            } else {
                Err(StepExecutionError::Interrupted)
            };
        }
        if ctx.is_cancelled() {
            return Err(StepExecutionError::Cancelled);
        }
        if let Some(reason) = self
            .fail_steps
            .lock()
            .unwrap()
            .get(&ctx.step.step_id)
            .cloned()
        {
            return Err(StepExecutionError::Failed(reason));
        }

        let count = {
            let mut map = self.counts.lock().unwrap();
            let entry = map.entry(ctx.step.step_id.clone()).or_insert(0);
            *entry += 1;
            *entry
        };

        if let Some(file_name) = ctx.step.payload.get("append_file").and_then(|v| v.as_str()) {
            let root = ctx.verify_workspace()?;
            let path = root.join(file_name);
            let mut existing = fs::read_to_string(&path).unwrap_or_default();
            existing.push_str(&format!("{}:run-{count}\n", ctx.step.step_id));
            fs::write(&path, existing)
                .map_err(|e| StepExecutionError::Failed(format!("write failed: {e}")))?;
        }

        Ok(StepExecutionOutput {
            summary: format!("Step {} completed (count={count})", ctx.step.step_id),
            evidence: vec![format!("step={} attempt={}", ctx.step.step_id, ctx.attempt)],
        })
    }
}

fn three_step_request(fp: &str) -> StartJobRequest {
    StartJobRequest {
        goal: "Inspect synthetic workspace and produce report".into(),
        workspace_label: "Synthetic".into(),
        workspace_fingerprint: fp.to_owned(),
        steps: vec![
            StepSpec {
                step_id: "step-read".into(),
                label: "Scan workspace".into(),
                effect_kind: EffectKind::ReadOnly,
                effect_key: None,
                requires_approval: false,
                payload: serde_json::json!({"op": "scan"}),
            },
            StepSpec {
                step_id: "step-write".into(),
                label: "Write summary file".into(),
                effect_kind: EffectKind::WorkspaceMutation,
                effect_key: Some("write:report.txt:v1".into()),
                requires_approval: false,
                payload: serde_json::json!({"append_file": "report.txt"}),
            },
            StepSpec {
                step_id: "step-synth".into(),
                label: "Summarize findings".into(),
                effect_kind: EffectKind::Synthesis,
                effect_key: None,
                requires_approval: false,
                payload: serde_json::json!({"op": "summarize"}),
            },
        ],
    }
}

fn assert_events_strictly_monotonic(events: &[JobProgressEvent], job_id: JobId) {
    let mut last: Option<(AttemptId, u64)> = None;
    for ev in events.iter().filter(|e| e.job_id == job_id) {
        if let Some((last_attempt, last_seq)) = last {
            assert!(
                ev.is_newer_than(last_attempt, last_seq),
                "event ({}, {}) was not strictly newer than ({}, {}): {:?}",
                ev.attempt,
                ev.seq,
                last_attempt,
                last_seq,
                ev.kind
            );
        }
        last = Some((ev.attempt, ev.seq));
    }
}

#[test]
fn cooperative_interruption_and_safe_resume_never_repeat_committed_side_effects() {
    let sandbox = TempSandbox::new("interrupt-resume");
    let exec = CountingGateExecutor::new();
    let gate = exec.gate_step("step-write");

    let backend = DurableContinuityBackend::open_with_executor(
        &sandbox.profile,
        Some(&sandbox.workspace),
        BackendConfig::default(),
        exec.clone(),
    )
    .unwrap();
    let fp = backend.default_workspace_binding().unwrap().fingerprint;

    let started = backend.start_job(three_step_request(&fp)).unwrap();
    // Wait until step 0 completed and step 1 (`step-write`) has entered.
    gate.wait_entered();

    // Request cooperative interruption while step 1 is executing.
    let outcome = backend.interrupt_job(started.job_id).unwrap();
    assert_eq!(outcome.disposition, ControlDisposition::PendingBoundary);
    assert_eq!(outcome.summary.state, JobState::Interrupting);

    // Duplicate interrupt while already pausing is idempotent.
    let dup = backend.interrupt_job(started.job_id).unwrap();
    assert_eq!(dup.disposition, ControlDisposition::AlreadyInState);

    // Let step 1 finish cleanly; worker must pause BEFORE step 2.
    gate.release();
    let paused = backend.wait_for_idle(started.job_id, WAIT_TIMEOUT).unwrap();
    assert_eq!(paused.state, JobState::Interrupted);
    assert_eq!(
        paused.interruption_reason,
        Some(InterruptionReason::UserRequested)
    );
    assert!(paused.resumable);
    assert_eq!(paused.completed_steps, 2);
    assert_eq!(paused.total_steps, 3);
    assert_eq!(exec.count("step-read"), 1);
    assert_eq!(exec.count("step-write"), 1);
    assert_eq!(exec.count("step-synth"), 0);

    // Duplicate interrupt when already Interrupted is idempotent.
    let dup_paused = backend.interrupt_job(started.job_id).unwrap();
    assert_eq!(dup_paused.disposition, ControlDisposition::AlreadyInState);

    let cp_paused = backend.load_checkpoint(started.job_id).unwrap();
    assert_eq!(cp_paused.next_step_index, 2);
    assert!(cp_paused.is_step_completed(0));
    assert!(cp_paused.is_step_completed(1));
    assert!(!cp_paused.is_step_completed(2));
    assert!(cp_paused.is_effect_committed("write:report.txt:v1"));

    // Clear gate and resume safely.
    exec.clear_gate("step-write");
    let resumed = backend
        .resume_job(started.job_id, ResumeJobRequest::for_workspace(&fp))
        .unwrap();
    assert_eq!(resumed.disposition, ControlDisposition::Applied);
    assert_eq!(resumed.skipped_completed_steps, 2);
    assert_eq!(resumed.summary.attempt, AttemptId::new(2).unwrap());

    let done = backend.wait_for_idle(started.job_id, WAIT_TIMEOUT).unwrap();
    assert_eq!(done.state, JobState::Completed);
    assert_eq!(done.attempt, AttemptId::new(2).unwrap());
    assert_eq!(done.completed_steps, 3);

    // Neither step-read nor side-effecting step-write was repeated!
    assert_eq!(exec.count("step-read"), 1);
    assert_eq!(exec.count("step-write"), 1);
    assert_eq!(exec.count("step-synth"), 1);
    let report = fs::read_to_string(sandbox.workspace.join("report.txt")).unwrap();
    assert_eq!(report, "step-write:run-1\n");

    let events = backend.poll_events();
    assert_events_strictly_monotonic(&events, started.job_id);
}

#[test]
fn process_restart_recovery_transitions_active_preserves_others_and_resumes_safely() {
    let sandbox = TempSandbox::new("restart-recovery");
    let exec1 = CountingGateExecutor::new();
    let gate_step2 = exec1.gate_step("step-synth");

    let backend1 = DurableContinuityBackend::open_with_executor(
        &sandbox.profile,
        Some(&sandbox.workspace),
        BackendConfig::default(),
        exec1.clone(),
    )
    .unwrap();
    let fp = backend1.default_workspace_binding().unwrap().fingerprint;

    // Job 1: Will be actively running inside step-synth (after step-read + step-write committed) when process exits.
    let job_active = backend1.start_job(three_step_request(&fp)).unwrap().job_id;
    gate_step2.wait_entered();
    assert_eq!(exec1.count("step-read"), 1);
    assert_eq!(exec1.count("step-write"), 1);

    // Job 2: Runs to Completed before restart.
    let job_done_req = StartJobRequest {
        goal: "Quick read-only job".into(),
        workspace_label: "Synthetic".into(),
        workspace_fingerprint: fp.clone(),
        steps: vec![StepSpec {
            step_id: "only-read".into(),
            label: "Read once".into(),
            effect_kind: EffectKind::ReadOnly,
            effect_key: None,
            requires_approval: false,
            payload: serde_json::json!({}),
        }],
    };
    let job_done = backend1.start_job(job_done_req).unwrap().job_id;
    assert_eq!(
        backend1
            .wait_for_idle(job_done, WAIT_TIMEOUT)
            .unwrap()
            .state,
        JobState::Completed
    );

    // Job 3: Cancelled before restart.
    let gate_cancel = exec1.gate_step("cancel-step");
    let job_cancel_req = StartJobRequest {
        goal: "Job to cancel".into(),
        workspace_label: "Synthetic".into(),
        workspace_fingerprint: fp.clone(),
        steps: vec![StepSpec {
            step_id: "cancel-step".into(),
            label: "Wait then cancel".into(),
            effect_kind: EffectKind::ReadOnly,
            effect_key: None,
            requires_approval: false,
            payload: serde_json::json!({}),
        }],
    };
    let job_cancelled = backend1.start_job(job_cancel_req).unwrap().job_id;
    gate_cancel.wait_entered();
    backend1.cancel_job(job_cancelled).unwrap();
    gate_cancel.release();

    // Plant a leftover `.partial` temporary write file beside job 1's checkpoint.
    let stray_partial = temp_checkpoint_path(&checkpoint_file_path(&sandbox.profile, job_active));
    fs::write(&stray_partial, b"{truncated partial write").unwrap();
    assert!(stray_partial.exists());

    // Simulate process exit / restart by dropping backend1 while job_active is still active.
    drop(backend1);

    // Verify on-disk checkpoint for job_active remained Running before restart recovery ran.
    let raw_bytes = fs::read(checkpoint_file_path(&sandbox.profile, job_active)).unwrap();
    let pre_recovery = CheckpointEnvelope::open_json_bytes(&raw_bytes).unwrap();
    assert_eq!(pre_recovery.state, JobState::Running);
    assert_eq!(pre_recovery.completed_steps.len(), 2);

    // Restart: open a brand-new backend against the same profile & workspace with a fresh executor.
    let exec2 = CountingGateExecutor::new();
    let backend2 = DurableContinuityBackend::open_with_executor(
        &sandbox.profile,
        Some(&sandbox.workspace),
        BackendConfig::default(),
        exec2.clone(),
    )
    .unwrap();

    // Leftover `.partial` artifact was cleaned up automatically.
    assert_eq!(backend2.cleaned_partial_files(), 1);
    assert!(!stray_partial.exists());

    let report = backend2.recovery_report();
    assert_eq!(report.recovered_interrupted, vec![job_active]);
    assert!(report.loaded_intact.contains(&job_done));
    assert!(report.loaded_intact.contains(&job_cancelled));
    assert!(report.quarantined.is_empty());

    // Startup emitted a `Recovered` event for job_active.
    let startup_events = backend2.poll_events();
    assert!(startup_events.iter().any(|e| {
        e.job_id == job_active
            && matches!(
                e.kind,
                ProgressEventKind::Recovered {
                    prior_state: JobState::Running
                }
            )
    }));

    // Verify states after restart.
    let active_summary = backend2.job_status(job_active).unwrap();
    assert_eq!(active_summary.state, JobState::Interrupted);
    assert_eq!(
        active_summary.interruption_reason,
        Some(InterruptionReason::ProcessRestart)
    );
    assert!(active_summary.resumable);
    assert_eq!(
        backend2.job_status(job_done).unwrap().state,
        JobState::Completed
    );
    assert_eq!(
        backend2.job_status(job_cancelled).unwrap().state,
        JobState::Cancelled
    );

    // Cancelled job CANNOT be resumed after restart.
    assert_eq!(
        backend2.resume_job(job_cancelled, ResumeJobRequest::for_workspace(&fp)),
        Err(ContinuityError::NotResumable {
            job_id: job_cancelled,
            state: JobState::Cancelled,
        })
    );

    // Resuming job_active skips already-committed steps 0 and 1 and runs ONLY step 2!
    let resumed = backend2
        .resume_job(job_active, ResumeJobRequest::for_workspace(&fp))
        .unwrap();
    assert_eq!(resumed.skipped_completed_steps, 2);
    let finished = backend2.wait_for_idle(job_active, WAIT_TIMEOUT).unwrap();
    assert_eq!(finished.state, JobState::Completed);
    assert_eq!(exec2.count("step-read"), 0);
    assert_eq!(exec2.count("step-write"), 0);
    assert_eq!(exec2.count("step-synth"), 1);
    let report_text = fs::read_to_string(sandbox.workspace.join("report.txt")).unwrap();
    assert_eq!(report_text, "step-write:run-1\n");

    // Newly created job after restart allocates a strictly higher JobId (never collides).
    let fresh = backend2.start_job(three_step_request(&fp)).unwrap();
    assert!(fresh.job_id.get() > job_cancelled.get());
    assert_eq!(
        backend2
            .wait_for_idle(fresh.job_id, WAIT_TIMEOUT)
            .unwrap()
            .state,
        JobState::Completed
    );
}

#[test]
fn crash_mid_side_effect_prevents_silent_replay_on_resume() {
    let sandbox = TempSandbox::new("crash-mid-effect");
    let exec1 = CountingGateExecutor::new();
    let gate_write = exec1.gate_step("step-write");

    let backend1 = DurableContinuityBackend::open_with_executor(
        &sandbox.profile,
        Some(&sandbox.workspace),
        BackendConfig::default(),
        exec1.clone(),
    )
    .unwrap();
    let fp = backend1.default_workspace_binding().unwrap().fingerprint;

    let job_id = backend1.start_job(three_step_request(&fp)).unwrap().job_id;
    // Wait until pre-dispatch checkpoint recorded `"write:report.txt:v1"` and worker entered step-write.
    gate_write.wait_entered();

    // Crash/drop while step-write is mid-flight (before CompletedStep for step 1 could be persisted).
    drop(backend1);

    let exec2 = CountingGateExecutor::new();
    let backend2 = DurableContinuityBackend::open_with_executor(
        &sandbox.profile,
        Some(&sandbox.workspace),
        BackendConfig::default(),
        exec2.clone(),
    )
    .unwrap();

    let cp = backend2.load_checkpoint(job_id).unwrap();
    assert_eq!(cp.state, JobState::Interrupted);
    assert_eq!(cp.next_step_index, 1);
    assert!(cp.is_effect_committed("write:report.txt:v1"));
    assert!(!cp.is_step_completed(1));

    // Resume MUST refuse to silently replay the dispatched side effect!
    let err = backend2
        .resume_job(job_id, ResumeJobRequest::for_workspace(&fp))
        .unwrap_err();
    assert_eq!(
        err,
        ContinuityError::DuplicateEffectPrevented {
            job_id,
            effect_key: "write:report.txt:v1".into(),
        }
    );
    assert_eq!(exec2.count("step-write"), 0);
}

#[test]
fn explicit_cancellation_and_terminal_state_transitions_are_enforced() {
    let sandbox = TempSandbox::new("terminal-states");
    let exec = CountingGateExecutor::new();
    exec.fail_step("fail-step", "simulated unrecoverable failure");

    let backend = DurableContinuityBackend::open_with_executor(
        &sandbox.profile,
        Some(&sandbox.workspace),
        BackendConfig::default(),
        exec.clone(),
    )
    .unwrap();
    let fp = backend.default_workspace_binding().unwrap().fingerprint;

    // 1. Completed job.
    let done_id = backend
        .start_job(StartJobRequest {
            goal: "Complete cleanly".into(),
            workspace_label: "Synthetic".into(),
            workspace_fingerprint: fp.clone(),
            steps: vec![StepSpec {
                step_id: "ok-step".into(),
                label: "Ok".into(),
                effect_kind: EffectKind::ReadOnly,
                effect_key: None,
                requires_approval: false,
                payload: serde_json::json!({}),
            }],
        })
        .unwrap()
        .job_id;
    assert_eq!(
        backend.wait_for_idle(done_id, WAIT_TIMEOUT).unwrap().state,
        JobState::Completed
    );

    // 2. Failed job.
    let fail_id = backend
        .start_job(StartJobRequest {
            goal: "Fail cleanly".into(),
            workspace_label: "Synthetic".into(),
            workspace_fingerprint: fp.clone(),
            steps: vec![StepSpec {
                step_id: "fail-step".into(),
                label: "Fail".into(),
                effect_kind: EffectKind::ReadOnly,
                effect_key: None,
                requires_approval: false,
                payload: serde_json::json!({}),
            }],
        })
        .unwrap()
        .job_id;
    let failed_summary = backend.wait_for_idle(fail_id, WAIT_TIMEOUT).unwrap();
    assert_eq!(failed_summary.state, JobState::Failed);
    assert_eq!(
        failed_summary.failure_reason.as_deref(),
        Some("simulated unrecoverable failure")
    );

    // 3. Interrupted -> explicitly Cancelled job.
    let gate = exec.gate_step("pause-me");
    let cancel_id = backend
        .start_job(StartJobRequest {
            goal: "Pause then cancel".into(),
            workspace_label: "Synthetic".into(),
            workspace_fingerprint: fp.clone(),
            steps: vec![
                StepSpec {
                    step_id: "pause-me".into(),
                    label: "Step 1".into(),
                    effect_kind: EffectKind::ReadOnly,
                    effect_key: None,
                    requires_approval: false,
                    payload: serde_json::json!({}),
                },
                StepSpec {
                    step_id: "never-run".into(),
                    label: "Step 2".into(),
                    effect_kind: EffectKind::Synthesis,
                    effect_key: None,
                    requires_approval: false,
                    payload: serde_json::json!({}),
                },
            ],
        })
        .unwrap()
        .job_id;
    gate.wait_entered();
    backend.interrupt_job(cancel_id).unwrap();
    gate.release();
    assert_eq!(
        backend
            .wait_for_idle(cancel_id, WAIT_TIMEOUT)
            .unwrap()
            .state,
        JobState::Interrupted
    );
    let cancel_out = backend.cancel_job(cancel_id).unwrap();
    assert_eq!(cancel_out.disposition, ControlDisposition::Applied);
    assert_eq!(cancel_out.summary.state, JobState::Cancelled);
    let seq_after_cancel = cancel_out.summary.checkpoint_seq;

    // Duplicate cancel on Cancelled is idempotent and does not bump checkpoint_seq.
    let dup_cancel = backend.cancel_job(cancel_id).unwrap();
    assert_eq!(dup_cancel.disposition, ControlDisposition::AlreadyInState);
    assert_eq!(dup_cancel.summary.checkpoint_seq, seq_after_cancel);

    // Every terminal state rejects resume and interrupt; Completed/Failed reject cancel.
    for (id, expected_state) in [
        (done_id, JobState::Completed),
        (fail_id, JobState::Failed),
        (cancel_id, JobState::Cancelled),
    ] {
        assert_eq!(
            backend.resume_job(id, ResumeJobRequest::for_workspace(&fp)),
            Err(ContinuityError::NotResumable {
                job_id: id,
                state: expected_state,
            })
        );
        assert!(matches!(
            backend.interrupt_job(id),
            Err(ContinuityError::InvalidTransition {
                job_id,
                from,
                to: JobState::Interrupted,
                action: "interrupt",
            }) if job_id == id && from == expected_state
        ));
    }
    for (id, expected_state) in [(done_id, JobState::Completed), (fail_id, JobState::Failed)] {
        assert!(matches!(
            backend.cancel_job(id),
            Err(ContinuityError::InvalidTransition {
                job_id,
                from,
                to: JobState::Cancelled,
                action: "cancel",
            }) if job_id == id && from == expected_state
        ));
    }
    assert_eq!(exec.count("never-run"), 0);
}

#[test]
fn duplicate_and_concurrent_requests_and_capacity_limits_are_deterministic() {
    let sandbox = TempSandbox::new("concurrent-requests");
    let exec = CountingGateExecutor::new();
    let gate_write = exec.gate_step("step-write");

    let backend = Arc::new(
        DurableContinuityBackend::open_with_executor(
            &sandbox.profile,
            Some(&sandbox.workspace),
            BackendConfig {
                max_active_jobs: 2,
                ..BackendConfig::default()
            },
            exec.clone(),
        )
        .unwrap(),
    );
    let fp = backend.default_workspace_binding().unwrap().fingerprint;

    // 1. Concurrent start_job burst with max_active_jobs = 2: exactly 2 succeed, 6 get CapacityExceeded.
    let mut start_handles = Vec::new();
    for _ in 0..8 {
        let b = backend.clone();
        let f = fp.clone();
        start_handles.push(thread::spawn(move || b.start_job(three_step_request(&f))));
    }
    let mut started_ids = Vec::new();
    let mut capacity_errors = 0usize;
    for h in start_handles {
        match h.join().unwrap() {
            Ok(summary) => started_ids.push(summary.job_id),
            Err(ContinuityError::CapacityExceeded { max_active: 2 }) => capacity_errors += 1,
            Err(other) => panic!("unexpected start_job error: {other:?}"),
        }
    }
    assert_eq!(started_ids.len(), 2);
    assert_eq!(capacity_errors, 6);
    assert_ne!(started_ids[0], started_ids[1]);

    // Pause both active jobs cleanly.
    gate_write.wait_entered();
    for &id in &started_ids {
        let _ = backend.interrupt_job(id).unwrap();
    }
    gate_write.release();
    for &id in &started_ids {
        assert_eq!(
            backend.wait_for_idle(id, WAIT_TIMEOUT).unwrap().state,
            JobState::Interrupted
        );
    }

    // 2. Concurrent resume_job burst WITH shared request_id on started_ids[0]:
    //    exactly 1 Applied, remaining 7 AlreadyInState, step-synth executes only once!
    let gate_synth = exec.gate_step("step-synth");
    let target_id = started_ids[0];
    let mut resume_handles = Vec::new();
    for _ in 0..8 {
        let b = backend.clone();
        let f = fp.clone();
        resume_handles.push(thread::spawn(move || {
            let mut req = ResumeJobRequest::for_workspace(f);
            req.request_id = Some("voice-resume-42".into());
            b.resume_job(target_id, req)
        }));
    }
    let mut applied = 0usize;
    let mut already = 0usize;
    for h in resume_handles {
        match h.join().unwrap().unwrap().disposition {
            ControlDisposition::Applied => applied += 1,
            ControlDisposition::AlreadyInState => already += 1,
            other => panic!("unexpected disposition: {other:?}"),
        }
    }
    assert_eq!(applied, 1);
    assert_eq!(already, 7);
    gate_synth.wait_entered();
    gate_synth.release();
    assert_eq!(
        backend
            .wait_for_idle(target_id, WAIT_TIMEOUT)
            .unwrap()
            .state,
        JobState::Completed
    );
    assert_eq!(exec.count("step-synth"), 1);

    // 3. Concurrent resume_job burst WITHOUT request_id on started_ids[1]:
    //    exactly 1 Applied, remaining 7 NotResumable!
    let gate_synth_2 = exec.gate_step("step-synth");
    let second_id = started_ids[1];
    let mut handles2 = Vec::new();
    for _ in 0..8 {
        let b = backend.clone();
        let f = fp.clone();
        handles2.push(thread::spawn(move || {
            b.resume_job(second_id, ResumeJobRequest::for_workspace(f))
        }));
    }
    let mut applied2 = 0usize;
    let mut not_resumable = 0usize;
    for h in handles2 {
        match h.join().unwrap() {
            Ok(out) if out.disposition == ControlDisposition::Applied => applied2 += 1,
            Err(ContinuityError::NotResumable { .. }) => not_resumable += 1,
            other => panic!("unexpected result: {other:?}"),
        }
    }
    assert_eq!(applied2, 1);
    assert_eq!(not_resumable, 7);
    gate_synth_2.wait_entered();
    gate_synth_2.release();
    assert_eq!(
        backend
            .wait_for_idle(second_id, WAIT_TIMEOUT)
            .unwrap()
            .state,
        JobState::Completed
    );
    assert_eq!(exec.count("step-synth"), 2);
}

#[test]
fn persistence_failures_interrupted_writes_and_exclusive_lock_preserve_integrity() {
    let sandbox = TempSandbox::new("persistence-failures");
    let exec = CountingGateExecutor::new();
    let backend = DurableContinuityBackend::open_with_executor(
        &sandbox.profile,
        Some(&sandbox.workspace),
        BackendConfig {
            max_active_jobs: 1,
            ..BackendConfig::default()
        },
        exec.clone(),
    )
    .unwrap();
    let fp = backend.default_workspace_binding().unwrap().fingerprint;

    // 1. Exclusive profile lock prevents two backends from opening the same profile simultaneously.
    assert!(matches!(
        DurableContinuityBackend::open(&sandbox.profile, &sandbox.workspace),
        Err(ContinuityError::PersistenceFailure { .. })
    ));

    // 2. Persistence failure during `start_job` leaks no job and releases the active capacity slot.
    backend.inject_storage_fault(StorageFaultMode::FailNextWrites(1));
    assert!(matches!(
        backend.start_job(three_step_request(&fp)),
        Err(ContinuityError::PersistenceFailure { .. })
    ));
    assert!(
        backend
            .list_jobs(JobListFilter::default())
            .unwrap()
            .is_empty()
    );

    // Capacity slot is still free; next start_job succeeds.
    let gate = exec.gate_step("step-write");
    let job_id = backend.start_job(three_step_request(&fp)).unwrap().job_id;
    gate.wait_entered();
    backend.interrupt_job(job_id).unwrap();
    gate.release();
    let paused = backend.wait_for_idle(job_id, WAIT_TIMEOUT).unwrap();
    assert_eq!(paused.state, JobState::Interrupted);
    let seq_before_fault = paused.checkpoint_seq;

    // 3. Interrupted write (FailAfterPartialWrite) on `cancel_job` leaves a `.partial` file behind,
    //    rolls back in-memory state cleanly (no split-brain), and leaves the committed file intact!
    backend.inject_storage_fault(StorageFaultMode::FailAfterPartialWrite(1));
    assert!(matches!(
        backend.cancel_job(job_id),
        Err(ContinuityError::PersistenceFailure { .. })
    ));
    assert_eq!(
        backend.job_status(job_id).unwrap().state,
        JobState::Interrupted
    );
    let cp_intact = backend.load_checkpoint(job_id).unwrap();
    assert_eq!(cp_intact.state, JobState::Interrupted);
    assert_eq!(cp_intact.checkpoint_seq, seq_before_fault);

    // Confirm a `.partial` file was actually left on disk by the simulated interrupted write.
    let partial_count = fs::read_dir(checkpoints_dir(&sandbox.profile))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".partial"))
        .count();
    assert_eq!(partial_count, 1);

    // Restart cleans up the `.partial` artifact and recovers the intact Interrupted checkpoint.
    drop(backend);
    let backend2 = DurableContinuityBackend::open_with_executor(
        &sandbox.profile,
        Some(&sandbox.workspace),
        BackendConfig::default(),
        exec.clone(),
    )
    .unwrap();
    assert_eq!(backend2.cleaned_partial_files(), 1);
    let recovered_cp = backend2.load_checkpoint(job_id).unwrap();
    assert_eq!(recovered_cp.state, JobState::Interrupted);
    assert_eq!(recovered_cp.checkpoint_seq, seq_before_fault);

    // Now cancel succeeds cleanly once storage is healthy.
    let cancelled = backend2.cancel_job(job_id).unwrap();
    assert_eq!(cancelled.summary.state, JobState::Cancelled);
}

#[test]
fn budget_boundary_and_multi_workspace_filtering() {
    let sandbox = TempSandbox::new("budget-and-filter");
    let ws2 = sandbox.extra_workspace("workspace-two");
    let exec = CountingGateExecutor::new();
    let backend = DurableContinuityBackend::open_with_executor(
        &sandbox.profile,
        Some(&sandbox.workspace),
        BackendConfig {
            max_active_jobs: 4,
            max_steps_per_attempt: Some(2),
            ..BackendConfig::default()
        },
        exec.clone(),
    )
    .unwrap();
    let fp1 = backend.default_workspace_binding().unwrap().fingerprint;
    let fp2 = backend.register_workspace(&ws2).unwrap().fingerprint;
    assert_ne!(fp1, fp2);
    assert_eq!(
        normalize_workspace_fingerprint_str(r"\\?\C:\Users\Demo\Project\"),
        normalize_workspace_fingerprint_str("C:/Users/Demo/Project")
    );

    let five_steps = StartJobRequest {
        goal: "Five-step budgeted run".into(),
        workspace_label: "WS1".into(),
        workspace_fingerprint: fp1.clone(),
        steps: (0..5)
            .map(|i| StepSpec {
                step_id: format!("s-{i}"),
                label: format!("Step {}", i + 1),
                effect_kind: EffectKind::ReadOnly,
                effect_key: None,
                requires_approval: false,
                payload: serde_json::json!({}),
            })
            .collect(),
    };
    let job1 = backend.start_job(five_steps).unwrap().job_id;
    let p1 = backend.wait_for_idle(job1, WAIT_TIMEOUT).unwrap();
    assert_eq!(p1.state, JobState::Interrupted);
    assert_eq!(
        p1.interruption_reason,
        Some(InterruptionReason::BudgetBoundary)
    );
    assert_eq!(p1.completed_steps, 2);

    // Filter tests: resumable + workspace_fingerprint.
    let ws2_job = backend
        .start_job(StartJobRequest {
            goal: "Workspace two quick job".into(),
            workspace_label: "WS2".into(),
            workspace_fingerprint: fp2.clone(),
            steps: vec![StepSpec {
                step_id: "ws2-s1".into(),
                label: "WS2 Step".into(),
                effect_kind: EffectKind::ReadOnly,
                effect_key: None,
                requires_approval: false,
                payload: serde_json::json!({}),
            }],
        })
        .unwrap()
        .job_id;
    assert_eq!(
        backend.wait_for_idle(ws2_job, WAIT_TIMEOUT).unwrap().state,
        JobState::Completed
    );

    let resumable_ws1 = backend
        .list_jobs(JobListFilter {
            only_active: false,
            only_resumable: true,
            workspace_fingerprint: Some(fp1.clone()),
        })
        .unwrap();
    assert_eq!(resumable_ws1.len(), 1);
    assert_eq!(resumable_ws1[0].job_id, job1);

    let ws2_jobs = backend
        .list_jobs(JobListFilter {
            only_active: false,
            only_resumable: false,
            workspace_fingerprint: Some(fp2.clone()),
        })
        .unwrap();
    assert_eq!(ws2_jobs.len(), 1);
    assert_eq!(ws2_jobs[0].job_id, ws2_job);

    // Resume across two more budget quanta to completion.
    backend
        .resume_job(job1, ResumeJobRequest::for_workspace(&fp1))
        .unwrap();
    let p2 = backend.wait_for_idle(job1, WAIT_TIMEOUT).unwrap();
    assert_eq!(p2.state, JobState::Interrupted);
    assert_eq!(
        p2.interruption_reason,
        Some(InterruptionReason::BudgetBoundary)
    );
    assert_eq!(p2.completed_steps, 4);

    backend
        .resume_job(job1, ResumeJobRequest::for_workspace(&fp1))
        .unwrap();
    let done = backend.wait_for_idle(job1, WAIT_TIMEOUT).unwrap();
    assert_eq!(done.state, JobState::Completed);
    assert_eq!(done.completed_steps, 5);
    assert_eq!(done.attempt, AttemptId::new(3).unwrap());
    for i in 0..5 {
        assert_eq!(exec.count(&format!("s-{i}")), 1);
    }
}

#[test]
fn duplicate_effect_key_across_steps_and_background_write_fault_fail_safely() {
    let sandbox = TempSandbox::new("dup-effect-and-bg-fault");
    let exec = CountingGateExecutor::new();
    let backend = DurableContinuityBackend::open_with_executor(
        &sandbox.profile,
        Some(&sandbox.workspace),
        BackendConfig::default(),
        exec.clone(),
    )
    .unwrap();
    let fp = backend.default_workspace_binding().unwrap().fingerprint;

    // 1. Two distinct steps sharing one effect_key: step 0 executes once; step 1 is blocked with DuplicateEffectPrevented.
    let dup_key_job = backend
        .start_job(StartJobRequest {
            goal: "Prevent duplicate effect key across steps".into(),
            workspace_label: "Synthetic".into(),
            workspace_fingerprint: fp.clone(),
            steps: vec![
                StepSpec {
                    step_id: "mut-1".into(),
                    label: "First mutation".into(),
                    effect_kind: EffectKind::WorkspaceMutation,
                    effect_key: Some("shared:effect:v1".into()),
                    requires_approval: false,
                    payload: serde_json::json!({"append_file": "once.txt"}),
                },
                StepSpec {
                    step_id: "mut-2".into(),
                    label: "Duplicate mutation".into(),
                    effect_kind: EffectKind::WorkspaceMutation,
                    effect_key: Some("shared:effect:v1".into()),
                    requires_approval: false,
                    payload: serde_json::json!({"append_file": "once.txt"}),
                },
            ],
        })
        .unwrap()
        .job_id;
    let failed = backend.wait_for_idle(dup_key_job, WAIT_TIMEOUT).unwrap();
    assert_eq!(failed.state, JobState::Failed);
    assert!(
        failed
            .failure_reason
            .as_deref()
            .unwrap_or_default()
            .contains("shared:effect:v1")
    );
    assert_eq!(exec.count("mut-1"), 1);
    assert_eq!(exec.count("mut-2"), 0);
    assert_eq!(
        fs::read_to_string(sandbox.workspace.join("once.txt")).unwrap(),
        "mut-1:run-1\n"
    );

    // 2. Background step-commit persistence failure (interrupted write):
    //    step 0 commits cleanly, then saving step 1 fails after partial write.
    //    Job stops in memory as Failed, does NOT execute step 2, and leaves step 0's checkpoint intact on disk!
    let gate_s1 = exec.gate_step("bg-s1");
    let bg_job = backend
        .start_job(StartJobRequest {
            goal: "Background persistence fault recovery".into(),
            workspace_label: "Synthetic".into(),
            workspace_fingerprint: fp.clone(),
            steps: vec![
                StepSpec {
                    step_id: "bg-s0".into(),
                    label: "Step 0".into(),
                    effect_kind: EffectKind::ReadOnly,
                    effect_key: None,
                    requires_approval: false,
                    payload: serde_json::json!({}),
                },
                StepSpec {
                    step_id: "bg-s1".into(),
                    label: "Step 1".into(),
                    effect_kind: EffectKind::ReadOnly,
                    effect_key: None,
                    requires_approval: false,
                    payload: serde_json::json!({}),
                },
                StepSpec {
                    step_id: "bg-s2".into(),
                    label: "Step 2".into(),
                    effect_kind: EffectKind::Synthesis,
                    effect_key: None,
                    requires_approval: false,
                    payload: serde_json::json!({}),
                },
            ],
        })
        .unwrap()
        .job_id;
    gate_s1.wait_entered();
    // Inject interrupted partial write right before step 1 commits its checkpoint.
    backend.inject_storage_fault(StorageFaultMode::FailAfterPartialWrite(1));
    gate_s1.release();

    let bg_failed = backend.wait_for_idle(bg_job, WAIT_TIMEOUT).unwrap();
    assert_eq!(bg_failed.state, JobState::Failed);
    assert_eq!(exec.count("bg-s0"), 1);
    assert_eq!(exec.count("bg-s1"), 1);
    assert_eq!(exec.count("bg-s2"), 0);

    // On-disk checkpoint was NOT corrupted and still holds step 0's committed state!
    let disk_cp = backend.load_checkpoint(bg_job).unwrap();
    assert_eq!(disk_cp.completed_steps.len(), 1);
    assert_eq!(disk_cp.next_step_index, 1);

    // Restart cleans up the `.partial` artifact and recovers bg_job cleanly as Interrupted at step 1!
    drop(backend);
    let exec2 = CountingGateExecutor::new();
    let backend2 = DurableContinuityBackend::open_with_executor(
        &sandbox.profile,
        Some(&sandbox.workspace),
        BackendConfig::default(),
        exec2.clone(),
    )
    .unwrap();
    assert_eq!(backend2.cleaned_partial_files(), 1);
    assert!(
        backend2
            .recovery_report()
            .recovered_interrupted
            .contains(&bg_job)
    );
    let resumed = backend2
        .resume_job(bg_job, ResumeJobRequest::for_workspace(&fp))
        .unwrap();
    assert_eq!(resumed.skipped_completed_steps, 1);
    let done = backend2.wait_for_idle(bg_job, WAIT_TIMEOUT).unwrap();
    assert_eq!(done.state, JobState::Completed);
    assert_eq!(exec2.count("bg-s0"), 0);
    assert_eq!(exec2.count("bg-s1"), 1);
    assert_eq!(exec2.count("bg-s2"), 1);
}

#[test]
fn concurrent_interrupt_and_cancel_race_settles_cleanly_to_cancelled() {
    let sandbox = TempSandbox::new("interrupt-cancel-race");
    let exec = CountingGateExecutor::new();
    let gate = exec.gate_step("step-read");

    let backend = Arc::new(
        DurableContinuityBackend::open_with_executor(
            &sandbox.profile,
            Some(&sandbox.workspace),
            BackendConfig::default(),
            exec.clone(),
        )
        .unwrap(),
    );
    let fp = backend.default_workspace_binding().unwrap().fingerprint;
    let job_id = backend.start_job(three_step_request(&fp)).unwrap().job_id;
    gate.wait_entered();

    let b1 = backend.clone();
    let b2 = backend.clone();
    let h_int = thread::spawn(move || b1.interrupt_job(job_id));
    let h_can = thread::spawn(move || b2.cancel_job(job_id));

    let res_int = h_int.join().unwrap();
    let res_can = h_can.join().unwrap();
    // Cancel must always succeed (either immediately from Running or upgrading Interrupting -> Cancelled).
    assert!(res_can.is_ok(), "cancel failed: {res_can:?}");
    // Interrupt either arrived before cancel (Ok(PendingBoundary)) or after cancel (Err(InvalidTransition)).
    assert!(
        matches!(
            res_int,
            Ok(_)
                | Err(ContinuityError::InvalidTransition {
                    from: JobState::Cancelled,
                    ..
                })
        ),
        "unexpected interrupt outcome: {res_int:?}"
    );

    gate.release();
    let settled = backend.wait_for_idle(job_id, WAIT_TIMEOUT).unwrap();
    assert_eq!(settled.state, JobState::Cancelled);
    assert_eq!(
        backend.load_checkpoint(job_id).unwrap().state,
        JobState::Cancelled
    );
    assert_eq!(exec.count("step-write"), 0);
    assert_eq!(exec.count("step-synth"), 0);
    assert!(!sandbox.workspace.join("report.txt").exists());
}
