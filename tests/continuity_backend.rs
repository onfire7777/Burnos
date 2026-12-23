//! Deterministic integration tests for BurnOS durable job checkpoints and lifecycle controls.
//!
//! Source ownership: exclusively owned by backend worker `t_3746cfcc`.
//! All fixtures are strictly synthetic/fictional and isolated under `std::env::temp_dir()`.

use burnos::continuity::{
    AttemptId, CHECKPOINT_SCHEMA_VERSION, CheckpointEnvelope, ContinuityBackend, ContinuityError,
    ControlDisposition, EffectKind, InterruptionReason, JobCheckpoint, JobId, JobProgressEvent,
    JobState, ProgressEventKind, ResumeJobRequest, StartJobRequest, StepSpec,
    backend::{
        BackendConfig, DurableContinuityBackend, workspace_audit_plan, workspace_fingerprint,
    },
    checkpoint_file_path, checkpoints_dir, quarantine_dir,
};
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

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
                payload: serde_json::json!({"op":"write_file", "path":"report.txt", "content":"Report"}),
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

// Exercise the actual file lock, sealed receipts and loss of the review owner.
// The child is this Rust test binary, not a shell, BurnOS app or model process.
#[test]
fn new_process_preserves_a_reviewed_edit_and_discards_pending_consent() {
    const CHILD: &str = "BURNOS_CONTINUITY_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let root = std::env::current_dir().unwrap();
        assert_eq!(
            root.parent().unwrap(),
            std::env::temp_dir().canonicalize().unwrap()
        );
        assert!(
            root.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("burnos-continuity-backend-restart-")
        );
        let backend =
            DurableContinuityBackend::open(root.join("profile"), root.join("workspace")).unwrap();
        let fp = backend.default_workspace_binding().unwrap().fingerprint;
        let mut req = three_step_request(&fp);
        req.steps.remove(0);
        req.steps[1].requires_approval = true;
        let id = backend.start_job(req).unwrap().job_id;
        assert_eq!(
            backend.wait_for_idle(id, WAIT_TIMEOUT).unwrap().state,
            JobState::AwaitingApproval
        );
        backend
            .resume_job(
                id,
                ResumeJobRequest::for_workspace(fp).with_approved_step("step-write"),
            )
            .unwrap();
        let next = backend.wait_for_idle(id, WAIT_TIMEOUT).unwrap();
        assert_eq!(next.state, JobState::AwaitingApproval);
        assert_eq!(next.completed_steps, 1);
        std::process::exit(23); // intentionally skip backend Drop
    }
    let sandbox = TempSandbox::new("restart");
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .current_dir(&sandbox.root)
        .env(CHILD, "1")
        .args([
            "--exact",
            "new_process_preserves_a_reviewed_edit_and_discards_pending_consent",
        ])
        .status()
        .unwrap();
    assert_eq!(child.code(), Some(23));
    let path = sandbox.workspace.join("report.txt");
    assert_eq!(fs::read_to_string(&path).unwrap(), "Report");
    fs::write(&path, "later edits").unwrap();
    let backend = DurableContinuityBackend::open(&sandbox.profile, &sandbox.workspace).unwrap();
    let id = JobId::new(1).unwrap();
    assert_eq!(backend.recovery_report().recovered_interrupted, [id]);
    let cp = backend.load_checkpoint(id).unwrap();
    assert_eq!(cp.state, JobState::Interrupted);
    assert!(cp.completed_steps[0].effect_committed);
    let resume = ResumeJobRequest::for_workspace(cp.workspace_fingerprint);
    let confirm = resume.clone().with_approved_step("step-synth");
    assert!(matches!(
        backend.resume_job(id, confirm.clone()),
        Err(ContinuityError::NotResumable { .. })
    ));
    assert_eq!(
        backend
            .resume_job(id, resume)
            .unwrap()
            .skipped_completed_steps,
        1
    );
    assert_eq!(
        backend.wait_for_idle(id, WAIT_TIMEOUT).unwrap().state,
        JobState::AwaitingApproval
    );
    backend.resume_job(id, confirm).unwrap();
    assert_eq!(
        backend.wait_for_idle(id, WAIT_TIMEOUT).unwrap().state,
        JobState::Completed
    );
    assert_eq!(fs::read_to_string(path).unwrap(), "later edits");
}

#[test]
fn stale_review_cannot_overwrite_new_work_or_accept_replaced_plan() {
    let sandbox = TempSandbox::new("changed-review");
    let path = sandbox.workspace.join("notes.md");
    fs::write(&path, "first").unwrap();
    let backend = DurableContinuityBackend::open(&sandbox.profile, &sandbox.workspace).unwrap();
    let fp = backend.default_workspace_binding().unwrap().fingerprint;
    let request = workspace_audit_plan(
        "Make report",
        "Synthetic",
        &fp,
        None,
        Some(("notes.md", true)),
    );
    let id = backend.start_job(request.clone()).unwrap().job_id;
    assert_eq!(
        backend.wait_for_idle(id, WAIT_TIMEOUT).unwrap().state,
        JobState::AwaitingApproval
    );
    fs::write(&path, "new work").unwrap();
    let approve = || ResumeJobRequest::for_workspace(&fp).with_approved_step("write-report");
    let _ = backend.resume_job(id, approve());
    assert_ne!(
        backend.wait_for_idle(id, WAIT_TIMEOUT).unwrap().state,
        JobState::Completed
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), "new work");

    let id = backend.start_job(request).unwrap().job_id;
    assert_eq!(
        backend.wait_for_idle(id, WAIT_TIMEOUT).unwrap().state,
        JobState::AwaitingApproval
    );
    let mut cp = backend.load_checkpoint(id).unwrap();
    cp.steps[2].payload["path"] = serde_json::json!("other.md");
    fs::write(
        checkpoint_file_path(&sandbox.profile, id),
        CheckpointEnvelope::seal(&cp)
            .unwrap()
            .to_json_bytes()
            .unwrap(),
    )
    .unwrap();
    assert!(matches!(
        backend.resume_job(id, approve()),
        Err(ContinuityError::ConcurrentConflict { .. })
    ));
    assert!(!sandbox.workspace.join("other.md").exists());
}

#[test]
fn never_checkpoint_sensitive_payloads_or_evidence() {
    let sandbox = TempSandbox::new("sensitive");
    let backend = DurableContinuityBackend::open(&sandbox.profile, &sandbox.workspace).unwrap();
    let fp = backend.default_workspace_binding().unwrap().fingerprint;
    let base = workspace_audit_plan("Inventory", "Synthetic", &fp, None, None);
    for field in [
        "password",
        "approval_token",
        "authorization",
        "approved_step_id",
    ] {
        let mut req = base.clone();
        req.steps[0].payload[field] = serde_json::json!("fictional-marker");
        assert!(matches!(
            backend.start_job(req),
            Err(ContinuityError::InvalidRequest(_))
        ));
    }
    let mut req = base.clone();
    req.steps[0].label = "Bearer fictional-marker".into();
    assert!(backend.start_job(req).is_err());
    let mut req = base;
    req.steps[0].payload =
        serde_json::json!({"op":"search", "query":"password = fictional-marker"});
    assert!(backend.start_job(req).is_err());
    assert!(
        fs::read_dir(checkpoints_dir(&sandbox.profile))
            .unwrap()
            .next()
            .is_none()
    );
}

#[test]
fn budget_pause_is_not_an_invitation_to_replay_a_duplicate_request() {
    let sandbox = TempSandbox::new("replay");
    let backend = DurableContinuityBackend::open_with_config(
        &sandbox.profile,
        &sandbox.workspace,
        BackendConfig {
            max_steps_per_attempt: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    let fp = backend.default_workspace_binding().unwrap().fingerprint;
    let id = backend
        .start_job(workspace_audit_plan(
            "Inventory",
            "Synthetic",
            &fp,
            None,
            None,
        ))
        .unwrap()
        .job_id;
    assert_eq!(
        backend
            .wait_for_idle(id, WAIT_TIMEOUT)
            .unwrap()
            .completed_steps,
        1
    );
    let mut req = ResumeJobRequest::for_workspace(&fp);
    req.request_id = Some("retry-only-once".into());
    backend.resume_job(id, req.clone()).unwrap();
    let paused = backend.wait_for_idle(id, WAIT_TIMEOUT).unwrap();
    assert_eq!(paused.completed_steps, 2);
    let dup = backend.resume_job(id, req).unwrap();
    assert_eq!(dup.disposition, ControlDisposition::AlreadyInState);
    assert_eq!(dup.summary, paused);
}

#[test]
fn same_path_replacement_cannot_inherit_job_on_restart() {
    let sandbox = TempSandbox::new("identity");
    let backend = DurableContinuityBackend::open_with_config(
        &sandbox.profile,
        &sandbox.workspace,
        BackendConfig {
            max_steps_per_attempt: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    let fp = backend.default_workspace_binding().unwrap().fingerprint;
    let id = backend
        .start_job(workspace_audit_plan(
            "Inventory",
            "Synthetic",
            &fp,
            None,
            None,
        ))
        .unwrap()
        .job_id;
    assert_eq!(
        backend.wait_for_idle(id, WAIT_TIMEOUT).unwrap().state,
        JobState::Interrupted
    );
    drop(backend);
    fs::rename(&sandbox.workspace, sandbox.root.join("old-workspace")).unwrap();
    fs::create_dir(&sandbox.workspace).unwrap();
    let backend = DurableContinuityBackend::open(&sandbox.profile, &sandbox.workspace).unwrap();
    let current = backend.default_workspace_binding().unwrap();
    for supplied in [current.fingerprint, fp] {
        assert!(matches!(
            backend.resume_job(id, ResumeJobRequest::for_workspace(supplied)),
            Err(ContinuityError::WorkspaceMismatch { .. })
        ));
    }
    assert_eq!(backend.job_status(id).unwrap().state, JobState::Interrupted);
}

#[test]
fn corrupt_logical_gap_is_quarantined_and_recovery_event_advances() {
    let sandbox = TempSandbox::new("semantic-check");
    let fp = workspace_fingerprint(&sandbox.workspace).unwrap();
    let req = workspace_audit_plan("Inventory", "Synthetic", &fp, None, None);
    fs::create_dir_all(checkpoints_dir(&sandbox.profile)).unwrap();
    for raw in 1..=2 {
        let id = JobId::new(raw).unwrap();
        let mut cp = JobCheckpoint::initial(id, &req, 1).unwrap();
        cp.state = JobState::Running;
        cp.checkpoint_seq = 5;
        if raw == 1 {
            cp.next_step_index = 1;
        }
        fs::write(
            checkpoint_file_path(&sandbox.profile, id),
            CheckpointEnvelope::seal(&cp)
                .unwrap()
                .to_json_bytes()
                .unwrap(),
        )
        .unwrap();
    }
    let backend = DurableContinuityBackend::open(&sandbox.profile, &sandbox.workspace).unwrap();
    let report = backend.recovery_report();
    assert_eq!(report.quarantined.len(), 1);
    assert_eq!(report.recovered_interrupted, vec![JobId::new(2).unwrap()]);
    assert!(backend.poll_events()[0].seq > 5);
}

#[test]
fn recovery_does_not_advertise_unverified_changes_as_resumable() {
    let sandbox = TempSandbox::new("unknown-outcome");
    let fp = workspace_fingerprint(&sandbox.workspace).unwrap();
    let id = JobId::new(1).unwrap();
    let mut request = three_step_request(&fp);
    request.steps.remove(0);
    let mut cp = JobCheckpoint::initial(id, &request, 1).unwrap();
    cp.state = JobState::Running;
    cp.committed_effect_keys.push("write:report.txt:v1".into());
    fs::create_dir_all(checkpoints_dir(&sandbox.profile)).unwrap();
    fs::write(
        checkpoint_file_path(&sandbox.profile, id),
        CheckpointEnvelope::seal(&cp)
            .unwrap()
            .to_json_bytes()
            .unwrap(),
    )
    .unwrap();
    let report = sandbox.workspace.join("report.txt");
    fs::write(&report, "Later work").unwrap();
    let backend = DurableContinuityBackend::open(&sandbox.profile, &sandbox.workspace).unwrap();
    assert_eq!(backend.job_status(id).unwrap().state, JobState::Interrupted);
    assert!(!backend.job_status(id).unwrap().resumable);
    assert!(!backend.wait_for_idle(id, WAIT_TIMEOUT).unwrap().resumable);
    assert!(!backend.poll_events()[0].resumable);
    assert!(
        backend
            .list_jobs(burnos::continuity::JobListFilter {
                only_resumable: true,
                ..Default::default()
            })
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        backend.resume_job(id, ResumeJobRequest::for_workspace(fp)),
        Err(ContinuityError::DuplicateEffectPrevented { .. })
    ));
    assert_eq!(
        backend.cancel_job(id).unwrap().summary.state,
        JobState::Cancelled
    );
    assert_eq!(fs::read_to_string(report).unwrap(), "Later work");
}

#[test]
fn real_workspace_bounded_job_runs_checkpoints_and_roundtrips() {
    let sandbox = TempSandbox::new("real-workspace");
    fs::write(
        sandbox.workspace.join("notes.md"),
        "# Field Notes\nComet calibration complete.\n",
    )
    .unwrap();
    fs::create_dir_all(sandbox.workspace.join("sub")).unwrap();
    fs::write(
        sandbox.workspace.join("sub/log.txt"),
        "observation: Comet signal nominal\n",
    )
    .unwrap();

    let backend = DurableContinuityBackend::open(&sandbox.profile, &sandbox.workspace).unwrap();
    let binding = backend.default_workspace_binding().unwrap();
    assert_eq!(
        binding.fingerprint,
        workspace_fingerprint(&sandbox.workspace).unwrap()
    );

    let mut req = workspace_audit_plan(
        "Audit synthetic workspace for Comet notes",
        &binding.label,
        &binding.fingerprint,
        Some("Comet"),
        Some(("audit-summary.md", false)),
    );
    // Also exercise real workspace `read`, `mkdir`, and `patch_file` steps.
    req.steps.push(StepSpec {
        step_id: "read-report".into(),
        label: "Read generated audit summary".into(),
        effect_kind: EffectKind::ReadOnly,
        effect_key: None,
        requires_approval: false,
        payload: serde_json::json!({"op": "read", "path": "audit-summary.md"}),
    });
    req.steps.push(StepSpec {
        step_id: "patch-notes".into(),
        label: "Patch notes status".into(),
        effect_kind: EffectKind::WorkspaceMutation,
        effect_key: Some("patch:notes.md:v1".into()),
        requires_approval: false,
        payload: serde_json::json!({
            "op": "patch_file",
            "path": "notes.md",
            "old": "calibration complete.",
            "new": "calibration verified."
        }),
    });
    req.steps.push(StepSpec {
        step_id: "mkdir-archive".into(),
        label: "Create archive directory".into(),
        effect_kind: EffectKind::WorkspaceMutation,
        effect_key: Some("mkdir:Archive:v1".into()),
        requires_approval: false,
        payload: serde_json::json!({"op": "mkdir", "path": "Archive"}),
    });

    let started = backend.start_job(req).unwrap();
    assert_eq!(started.job_id, JobId::new(1).unwrap());
    assert_eq!(started.attempt, AttemptId::INITIAL);

    // Planning flags are not permission. Every real write needs its own fresh owner review.
    for step in ["write-report", "patch-notes", "mkdir-archive"] {
        let approval = backend.wait_for_idle(started.job_id, WAIT_TIMEOUT).unwrap();
        assert_eq!(approval.state, JobState::AwaitingApproval, "{step}");
        let cp = backend.load_checkpoint(started.job_id).unwrap();
        assert_eq!(cp.next_pending_step().unwrap().1.step_id, step);
        if step == "write-report" {
            assert!(!sandbox.workspace.join("audit-summary.md").exists());
        }
        backend
            .resume_job(
                started.job_id,
                ResumeJobRequest::for_workspace(&binding.fingerprint).with_approved_step(step),
            )
            .unwrap();
    }
    let final_summary = backend.wait_for_idle(started.job_id, WAIT_TIMEOUT).unwrap();
    assert_eq!(final_summary.state, JobState::Completed);
    assert_eq!(final_summary.completed_steps, final_summary.total_steps);
    assert_eq!(final_summary.progress_percent(), 100);
    assert!(!final_summary.resumable);
    assert!(final_summary.result_summary.is_some());

    // Real workspace side effects landed cleanly on disk.
    let audit_md = fs::read_to_string(sandbox.workspace.join("audit-summary.md")).unwrap();
    assert!(audit_md.contains("Audit synthetic workspace"));
    assert!(audit_md.contains("notes.md"));
    let patched = fs::read_to_string(sandbox.workspace.join("notes.md")).unwrap();
    assert!(patched.contains("calibration verified."));
    assert!(sandbox.workspace.join("Archive").is_dir());

    // Persisted checkpoint round-trips from disk with SHA-256 integrity verified.
    let cp = backend.load_checkpoint(started.job_id).unwrap();
    assert_eq!(cp.schema_version, CHECKPOINT_SCHEMA_VERSION);
    assert_eq!(cp.state, JobState::Completed);
    assert_eq!(cp.completed_steps.len(), cp.steps.len());
    assert!(cp.is_effect_committed("write:audit-summary.md:v1"));
    assert!(cp.is_effect_committed("patch:notes.md:v1"));
    assert!(cp.is_effect_committed("mkdir:Archive:v1"));
    assert!(cp.checkpoint_seq > cp.steps.len() as u64);

    // Events are strictly monotonic and include milestone completion.
    let events = backend.poll_events();
    assert_events_strictly_monotonic(&events, started.job_id);
    assert!(
        events
            .iter()
            .any(|e| matches!(e.kind, ProgressEventKind::Completed))
    );
}

#[test]
fn authorization_boundaries_and_zero_approval_friction_for_ordinary_controls() {
    let sandbox = TempSandbox::new("auth-boundaries");
    fs::write(sandbox.workspace.join("hello.txt"), "hello burnos\n").unwrap();
    fs::write(
        sandbox.workspace.join("secret_note.txt"),
        "api_key=sk-1234567890abcdef1234567890\n",
    )
    .unwrap();

    let backend = DurableContinuityBackend::open(&sandbox.profile, &sandbox.workspace).unwrap();
    let binding = backend.default_workspace_binding().unwrap();
    let other_ws = sandbox.extra_workspace("other-workspace");
    let other_binding = backend.register_workspace(&other_ws).unwrap();

    // 1. Sensitive goal is rejected before creating any job.
    let secret_req = StartJobRequest {
        goal: "Use my api key sk-1234567890abcdef to run audit".into(),
        workspace_label: binding.label.clone(),
        workspace_fingerprint: binding.fingerprint.clone(),
        steps: vec![StepSpec {
            step_id: "s1".into(),
            label: "List".into(),
            effect_kind: EffectKind::ReadOnly,
            effect_key: None,
            requires_approval: false,
            payload: serde_json::json!({"op": "list"}),
        }],
    };
    assert!(matches!(
        backend.start_job(secret_req),
        Err(ContinuityError::InvalidRequest(_))
    ));

    // 2. Path escape (`../`) and credential file reads fail cleanly without leaking secrets.
    let escape_id = backend
        .start_job(StartJobRequest {
            goal: "Attempt escape read".into(),
            workspace_label: binding.label.clone(),
            workspace_fingerprint: binding.fingerprint.clone(),
            steps: vec![StepSpec {
                step_id: "escape".into(),
                label: "Escape".into(),
                effect_kind: EffectKind::ReadOnly,
                effect_key: None,
                requires_approval: false,
                payload: serde_json::json!({"op": "read", "path": "../profile/continuity/backend.lock"}),
            }],
        })
        .unwrap()
        .job_id;
    assert_eq!(
        backend
            .wait_for_idle(escape_id, WAIT_TIMEOUT)
            .unwrap()
            .state,
        JobState::Failed
    );

    let secret_read_id = backend
        .start_job(StartJobRequest {
            goal: "Read secret file".into(),
            workspace_label: binding.label.clone(),
            workspace_fingerprint: binding.fingerprint.clone(),
            steps: vec![StepSpec {
                step_id: "read-secret".into(),
                label: "Read secret".into(),
                effect_kind: EffectKind::ReadOnly,
                effect_key: None,
                requires_approval: false,
                payload: serde_json::json!({"op": "read", "path": "secret_note.txt"}),
            }],
        })
        .unwrap()
        .job_id;
    let secret_summary = backend.wait_for_idle(secret_read_id, WAIT_TIMEOUT).unwrap();
    assert_eq!(secret_summary.state, JobState::Failed);
    let raw_secret_cp =
        fs::read_to_string(checkpoint_file_path(&sandbox.profile, secret_read_id)).unwrap();
    assert!(!raw_secret_cp.contains("sk-1234567890"));

    // 3. Approval-gated write step pauses at AwaitingApproval; restart clears approval;
    //    wrong workspace or missing/stale step_id is rejected; fresh approval completes it.
    let plan = workspace_audit_plan(
        "Inspect workspace and write approved summary",
        &binding.label,
        &binding.fingerprint,
        None,
        Some(("approved-report.md", true)),
    );
    let job_id = backend.start_job(plan).unwrap().job_id;
    let awaiting = backend.wait_for_idle(job_id, WAIT_TIMEOUT).unwrap();
    assert_eq!(awaiting.state, JobState::AwaitingApproval);
    assert_eq!(
        awaiting.interruption_reason,
        Some(InterruptionReason::ApprovalBoundary)
    );
    assert!(!sandbox.workspace.join("approved-report.md").exists());

    // Wrong workspace fingerprint rejected.
    assert!(matches!(
        backend.resume_job(
            job_id,
            ResumeJobRequest::for_workspace(&other_binding.fingerprint)
                .with_approved_step("write-report"),
        ),
        Err(ContinuityError::WorkspaceMismatch { .. })
    ));

    // Missing or wrong approved_step_id rejected with ApprovalRequired.
    assert!(matches!(
        backend.resume_job(job_id, ResumeJobRequest::for_workspace(&binding.fingerprint)),
        Err(ContinuityError::ApprovalRequired { ref step_id, .. }) if step_id == "write-report"
    ));
    assert!(matches!(
        backend.resume_job(
            job_id,
            ResumeJobRequest::for_workspace(&binding.fingerprint)
                .with_approved_step("wrong-step"),
        ),
        Err(ContinuityError::ApprovalRequired { ref step_id, .. }) if step_id == "write-report"
    ));

    // Simulate process restart while AwaitingApproval: approval does NOT survive restart!
    drop(backend);
    let backend2 = DurableContinuityBackend::open(&sandbox.profile, &sandbox.workspace).unwrap();
    assert!(
        backend2
            .recovery_report()
            .recovered_interrupted
            .contains(&job_id)
    );
    let recovered = backend2.job_status(job_id).unwrap();
    assert_eq!(recovered.state, JobState::Interrupted);
    assert_eq!(
        recovered.interruption_reason,
        Some(InterruptionReason::ProcessRestart)
    );

    // Resuming without approval after restart re-enters AwaitingApproval cleanly without writing!
    backend2
        .resume_job(
            job_id,
            ResumeJobRequest::for_workspace(&binding.fingerprint),
        )
        .unwrap();
    let awaiting_again = backend2.wait_for_idle(job_id, WAIT_TIMEOUT).unwrap();
    assert_eq!(awaiting_again.state, JobState::AwaitingApproval);
    assert!(!sandbox.workspace.join("approved-report.md").exists());

    // Now supply fresh transient approval for `"write-report"` -> writes file and finishes!
    let approved_resume = backend2
        .resume_job(
            job_id,
            ResumeJobRequest::for_workspace(&binding.fingerprint)
                .with_approved_step("write-report"),
        )
        .unwrap();
    assert_eq!(approved_resume.disposition, ControlDisposition::Applied);
    assert_eq!(approved_resume.skipped_completed_steps, 2);

    let completed = backend2.wait_for_idle(job_id, WAIT_TIMEOUT).unwrap();
    assert_eq!(completed.state, JobState::Completed);
    assert!(sandbox.workspace.join("approved-report.md").exists());
}

#[test]
fn corrupt_tampered_and_incompatible_checkpoints_quarantine_safely() {
    let sandbox = TempSandbox::new("corrupt-quarantine");
    let cp_dir = checkpoints_dir(&sandbox.profile);
    fs::create_dir_all(&cp_dir).unwrap();

    let fp = workspace_fingerprint(&sandbox.workspace).unwrap();

    // 1. One valid Interrupted checkpoint (job 5).
    let valid_id = JobId::new(5).unwrap();
    let mut valid_cp =
        JobCheckpoint::initial(valid_id, &three_step_request(&fp), 1_700_000_000).unwrap();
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

    // 2. Truncated corrupt file (job 6).
    let trunc_id = JobId::new(6).unwrap();
    fs::write(
        checkpoint_file_path(&sandbox.profile, trunc_id),
        &valid_bytes[..valid_bytes.len() / 3],
    )
    .unwrap();

    // 3. Tampered payload (bad checksum) (job 7).
    let tamper_id = JobId::new(7).unwrap();
    let mut cp7 =
        JobCheckpoint::initial(tamper_id, &three_step_request(&fp), 1_700_000_000).unwrap();
    cp7.state = JobState::Interrupted;
    let bytes7 = CheckpointEnvelope::seal(&cp7)
        .unwrap()
        .to_json_bytes()
        .unwrap();
    let tampered = String::from_utf8(bytes7).unwrap().replace(
        "Inspect synthetic workspace",
        "TAMPERED synthetic workspace",
    );
    fs::write(
        checkpoint_file_path(&sandbox.profile, tamper_id),
        tampered.as_bytes(),
    )
    .unwrap();

    // 4. Future incompatible schema version (job 8).
    let future_id = JobId::new(8).unwrap();
    let mut cp8 =
        JobCheckpoint::initial(future_id, &three_step_request(&fp), 1_700_000_000).unwrap();
    cp8.state = JobState::Interrupted;
    let mut env8 = CheckpointEnvelope::seal(&cp8).unwrap();
    env8.schema_version = CHECKPOINT_SCHEMA_VERSION + 98;
    fs::write(
        checkpoint_file_path(&sandbox.profile, future_id),
        serde_json::to_vec(&env8).unwrap(),
    )
    .unwrap();

    // 5. Filename/job_id mismatch (payload says job 77, filename says job 88).
    let mismatch_payload_id = JobId::new(77).unwrap();
    let cp77 = JobCheckpoint::initial(mismatch_payload_id, &three_step_request(&fp), 1_700_000_000)
        .unwrap();
    let bytes77 = CheckpointEnvelope::seal(&cp77)
        .unwrap()
        .to_json_bytes()
        .unwrap();
    fs::write(
        checkpoint_file_path(&sandbox.profile, JobId::new(88).unwrap()),
        bytes77,
    )
    .unwrap();

    // 6. Two leftover `.partial` files.
    fs::write(
        cp_dir.join("job-00000000000000000005.json.999.1.partial"),
        b"{half",
    )
    .unwrap();
    fs::write(
        cp_dir.join("job-00000000000000000006.json.999.2.partial"),
        b"",
    )
    .unwrap();

    // Startup must succeed without crashing, clean partials, quarantine all 4 bad files, and keep job 5 intact.
    let backend = DurableContinuityBackend::open(&sandbox.profile, &sandbox.workspace).unwrap();
    assert_eq!(backend.cleaned_partial_files(), 2);
    let report = backend.recovery_report();
    assert!(report.recovered_interrupted.is_empty());
    assert_eq!(report.loaded_intact, vec![valid_id]);
    assert_eq!(report.quarantined.len(), 4);

    // Every quarantined entry was moved into quarantine_dir and removed from checkpoints_dir.
    let q_dir = quarantine_dir(&sandbox.profile);
    for q in &report.quarantined {
        let qname = q
            .quarantine_filename
            .as_ref()
            .expect("quarantine filename set");
        assert!(q_dir.join(qname).is_file());
        assert!(!cp_dir.join(&q.original_filename).exists());
    }

    // Valid job 5 still loads cleanly.
    assert_eq!(backend.load_checkpoint(valid_id).unwrap().job_id, valid_id);

    // Newly allocated job ID skips past quarantined highest seen ID (88).
    let new_summary = backend
        .start_job(StartJobRequest {
            goal: "Post-quarantine job".into(),
            workspace_label: "Synthetic".into(),
            workspace_fingerprint: fp.clone(),
            steps: vec![StepSpec {
                step_id: "s1".into(),
                label: "List".into(),
                effect_kind: EffectKind::ReadOnly,
                effect_key: None,
                requires_approval: false,
                payload: serde_json::json!({"op": "list"}),
            }],
        })
        .unwrap();
    assert!(new_summary.job_id.get() > 88);
    assert_eq!(
        backend
            .wait_for_idle(new_summary.job_id, WAIT_TIMEOUT)
            .unwrap()
            .state,
        JobState::Completed
    );

    // Post-startup tampering on disk is caught on both `load_checkpoint` and `resume_job`.
    fs::write(
        checkpoint_file_path(&sandbox.profile, valid_id),
        b"{\"corrupt\":true}",
    )
    .unwrap();
    assert!(matches!(
        backend.load_checkpoint(valid_id),
        Err(ContinuityError::CheckpointCorrupt {
            job_id: Some(id),
            ..
        }) if id == valid_id
    ));
    assert!(matches!(
        backend.resume_job(valid_id, ResumeJobRequest::for_workspace(&fp)),
        Err(ContinuityError::CheckpointCorrupt {
            job_id: Some(id),
            ..
        }) if id == valid_id
    ));
}

#[test]
fn approval_boundary_interrupt_cancel_unknown_ids_and_profile_isolation() {
    let sandbox = TempSandbox::new("approval-controls");
    fs::write(sandbox.workspace.join("readme.txt"), "hello world\n").unwrap();

    // Workspace must never overlap BurnOS profile storage (neither parent of profile nor profile root).
    assert!(matches!(
        DurableContinuityBackend::open(&sandbox.profile, &sandbox.root),
        Err(ContinuityError::InvalidRequest(_))
    ));
    assert!(matches!(
        DurableContinuityBackend::open(&sandbox.profile, &sandbox.profile),
        Err(ContinuityError::InvalidRequest(_))
    ));

    let backend = DurableContinuityBackend::open(&sandbox.profile, &sandbox.workspace).unwrap();
    let fp = backend.default_workspace_binding().unwrap().fingerprint;

    // Unknown JobId returns JobNotFound across every lookup and lifecycle control.
    let missing = JobId::new(999).unwrap();
    assert_eq!(
        backend.job_status(missing),
        Err(ContinuityError::JobNotFound(missing))
    );
    assert_eq!(
        backend.load_checkpoint(missing),
        Err(ContinuityError::JobNotFound(missing))
    );
    assert_eq!(
        backend.interrupt_job(missing),
        Err(ContinuityError::JobNotFound(missing))
    );
    assert_eq!(
        backend.cancel_job(missing),
        Err(ContinuityError::JobNotFound(missing))
    );
    assert_eq!(
        backend.resume_job(missing, ResumeJobRequest::for_workspace(&fp)),
        Err(ContinuityError::JobNotFound(missing))
    );

    // 1. Interrupting a job at AwaitingApproval pauses immediately, clears the live review,
    //    leaves the file unwritten, and resuming later re-presents a fresh review before completion.
    let plan = workspace_audit_plan(
        "Pause and later approve report",
        "Synthetic",
        &fp,
        None,
        Some(("paused-report.md", true)),
    );
    let pause_id = backend.start_job(plan).unwrap().job_id;
    assert_eq!(
        backend.wait_for_idle(pause_id, WAIT_TIMEOUT).unwrap().state,
        JobState::AwaitingApproval
    );
    // AwaitingApproval counts as an active job in JobListFilter::only_active.
    let active = backend
        .list_jobs(burnos::continuity::JobListFilter {
            only_active: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].job_id, pause_id);

    let paused = backend.interrupt_job(pause_id).unwrap();
    assert_eq!(paused.disposition, ControlDisposition::Applied);
    assert_eq!(paused.summary.state, JobState::Interrupted);
    assert_eq!(
        paused.summary.interruption_reason,
        Some(InterruptionReason::UserRequested)
    );
    assert!(!sandbox.workspace.join("paused-report.md").exists());

    // Resuming with a stale approval while Interrupted is rejected; ordinary resume re-enters review.
    assert!(matches!(
        backend.resume_job(
            pause_id,
            ResumeJobRequest::for_workspace(&fp).with_approved_step("write-report"),
        ),
        Err(ContinuityError::NotResumable { .. })
    ));
    backend
        .resume_job(pause_id, ResumeJobRequest::for_workspace(&fp))
        .unwrap();
    assert_eq!(
        backend.wait_for_idle(pause_id, WAIT_TIMEOUT).unwrap().state,
        JobState::AwaitingApproval
    );
    backend
        .resume_job(
            pause_id,
            ResumeJobRequest::for_workspace(&fp).with_approved_step("write-report"),
        )
        .unwrap();
    assert_eq!(
        backend.wait_for_idle(pause_id, WAIT_TIMEOUT).unwrap().state,
        JobState::Completed
    );
    assert!(sandbox.workspace.join("paused-report.md").exists());

    // 2. Cancelling a job at AwaitingApproval terminates without writing and blocks future resume.
    let cancel_plan = workspace_audit_plan(
        "Cancel at approval boundary",
        "Synthetic",
        &fp,
        None,
        Some(("never-written.md", true)),
    );
    let cancel_id = backend.start_job(cancel_plan).unwrap().job_id;
    assert_eq!(
        backend
            .wait_for_idle(cancel_id, WAIT_TIMEOUT)
            .unwrap()
            .state,
        JobState::AwaitingApproval
    );
    let cancelled = backend.cancel_job(cancel_id).unwrap();
    assert_eq!(cancelled.disposition, ControlDisposition::Applied);
    assert_eq!(cancelled.summary.state, JobState::Cancelled);
    assert!(!sandbox.workspace.join("never-written.md").exists());
    assert_eq!(
        backend.resume_job(
            cancel_id,
            ResumeJobRequest::for_workspace(&fp).with_approved_step("write-report"),
        ),
        Err(ContinuityError::NotResumable {
            job_id: cancel_id,
            state: JobState::Cancelled,
        })
    );

    // 3. Approval-gated ReadOnly step pauses cleanly and runs once when approved.
    let gated_read_id = backend
        .start_job(StartJobRequest {
            goal: "Approved read-only inspection".into(),
            workspace_label: "Synthetic".into(),
            workspace_fingerprint: fp.clone(),
            steps: vec![StepSpec {
                step_id: "read-readme".into(),
                label: "Read readme".into(),
                effect_kind: EffectKind::ReadOnly,
                effect_key: None,
                requires_approval: true,
                payload: serde_json::json!({"op": "read", "path": "readme.txt"}),
            }],
        })
        .unwrap()
        .job_id;
    assert_eq!(
        backend
            .wait_for_idle(gated_read_id, WAIT_TIMEOUT)
            .unwrap()
            .state,
        JobState::AwaitingApproval
    );
    backend
        .resume_job(
            gated_read_id,
            ResumeJobRequest::for_workspace(&fp).with_approved_step("read-readme"),
        )
        .unwrap();
    let read_done = backend.wait_for_idle(gated_read_id, WAIT_TIMEOUT).unwrap();
    assert_eq!(read_done.state, JobState::Completed);
    assert_eq!(read_done.completed_steps, 1);
}
