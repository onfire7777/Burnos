//! Isolated voice-adapter & orb-presentation integration tests (`t_2938c162`).
//!
//! Uses a deterministic pure-Rust `ContinuityBackend` implementation so voice
//! command routing, unambiguous selection, lifecycle feedback, stale-event
//! rejection, approval boundaries, startup recovery, and real `Painter`/`Orb`
//! rendering are verified independently of the persistence/executor worker.

use burnos::{
    continuity::{
        AttemptId, CompletedStep, ContinuityBackend, ContinuityError, ContractResult,
        ControlDisposition, ControlOutcome, EffectKind, InterruptionReason, JobCheckpoint, JobId,
        JobListFilter, JobProgressEvent, JobState, JobSummary, ProgressEventKind,
        QuarantinedCheckpoint, RecoveryReport, ResumeJobRequest, StartJobRequest, StepSpec,
        assistant::{
            APPROVAL_TTL_SECS, ContinuityAssistant, ContinuityClock, ContinuityCommand,
            DefaultStepPlanner, StepPlanner, VoiceContext,
        },
        normalize_workspace_fingerprint_str,
        present::recommended_frame_interval_ms,
        validate_transition,
    },
    harness::{Card, View},
    orb::{Orb, State as OrbState},
    store::Profile,
    ui::Painter,
};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

/// Deterministic clock for expiry tests without wall-clock sleeps.
#[derive(Clone)]
struct FakeClock(Arc<AtomicU64>);

impl FakeClock {
    fn new(start: u64) -> Self {
        Self(Arc::new(AtomicU64::new(start)))
    }

    fn advance(&self, secs: u64) {
        self.0.fetch_add(secs, Ordering::SeqCst);
    }
}

impl ContinuityClock for FakeClock {
    fn now_secs(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

/// Fault injection knobs for deterministic unavailability / boundary testing.
#[derive(Default, Clone)]
struct BackendFaults {
    persistence_unavailable: bool,
    max_active_jobs: Option<usize>,
    pending_boundary_on_interrupt: bool,
    corrupt_status_for: Option<JobId>,
    incompatible_version_for: Option<JobId>,
    transition_to_awaiting_approval_on_resume: bool,
}

struct BackendState {
    next_id: u64,
    now_secs: u64,
    jobs: BTreeMap<JobId, JobCheckpoint>,
    event_seq: BTreeMap<JobId, u64>,
    events: VecDeque<JobProgressEvent>,
    recovery: RecoveryReport,
    faults: BackendFaults,
    resume_calls: Vec<(JobId, ResumeJobRequest)>,
    start_calls: usize,
}

/// Deterministic in-memory Rust implementation of `ContinuityBackend` for
/// independent voice/orb development and testing.
#[derive(Clone)]
struct DeterministicTestBackend {
    inner: Arc<Mutex<BackendState>>,
}

impl DeterministicTestBackend {
    fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(BackendState {
                next_id: 1,
                now_secs: 1_700_000_000,
                jobs: BTreeMap::new(),
                event_seq: BTreeMap::new(),
                events: VecDeque::new(),
                recovery: RecoveryReport::default(),
                faults: BackendFaults::default(),
                resume_calls: Vec::new(),
                start_calls: 0,
            })),
        }
    }

    fn set_faults(&self, f: impl FnOnce(&mut BackendFaults)) {
        let mut s = self.inner.lock().unwrap();
        f(&mut s.faults);
    }

    fn set_recovery_report(&self, report: RecoveryReport) {
        self.inner.lock().unwrap().recovery = report;
    }

    fn insert_checkpoint(&self, cp: JobCheckpoint) {
        let mut s = self.inner.lock().unwrap();
        s.next_id = s.next_id.max(cp.job_id.get() + 1);
        s.jobs.insert(cp.job_id, cp);
    }

    fn push_raw_event(&self, event: JobProgressEvent) {
        self.inner.lock().unwrap().events.push_back(event);
    }

    fn resume_calls(&self) -> Vec<(JobId, ResumeJobRequest)> {
        self.inner.lock().unwrap().resume_calls.clone()
    }

    fn start_calls(&self) -> usize {
        self.inner.lock().unwrap().start_calls
    }

    /// Advance the next pending step for `job_id` deterministically and emit progress events.
    fn run_next_step(
        &self,
        job_id: JobId,
        approved_step: Option<&str>,
    ) -> ContractResult<JobSummary> {
        let mut guard = self.inner.lock().unwrap();
        let s = &mut *guard;
        s.now_secs += 1;
        let now = s.now_secs;

        let cp = s
            .jobs
            .get_mut(&job_id)
            .ok_or(ContinuityError::JobNotFound(job_id))?;

        if cp.state == JobState::Queued {
            validate_transition(job_id, cp.state, JobState::Running, "run")?;
            cp.state = JobState::Running;
        }
        if cp.state == JobState::Interrupting {
            validate_transition(job_id, cp.state, JobState::Interrupted, "interrupt")?;
            cp.state = JobState::Interrupted;
            cp.interruption_reason = Some(InterruptionReason::UserRequested);
            cp.checkpoint_seq += 1;
            cp.updated_at_epoch_secs = now;
            cp.last_progress_message = "Paused at checkpoint boundary".into();
            let summary = cp.summary();
            let seq = next_seq(&mut s.event_seq, job_id);
            s.events.push_back(event_from_summary(
                &summary,
                seq,
                now,
                ProgressEventKind::Interrupted {
                    reason: InterruptionReason::UserRequested,
                },
                "Paused at safe checkpoint boundary.".into(),
            ));
            return Ok(summary);
        }

        let Some((idx, spec)) = cp.next_pending_step().map(|(i, sp)| (i, sp.clone())) else {
            return Ok(cp.summary());
        };

        if spec.requires_approval && approved_step != Some(spec.step_id.as_str()) {
            validate_transition(job_id, cp.state, JobState::AwaitingApproval, "approve")?;
            cp.state = JobState::AwaitingApproval;
            cp.checkpoint_seq += 1;
            cp.updated_at_epoch_secs = now;
            let detail = format!("Approve {} in {}.", spec.label, cp.workspace_label);
            cp.last_progress_message = detail.clone();
            let summary = cp.summary();
            let seq = next_seq(&mut s.event_seq, job_id);
            s.events.push_back(event_from_summary(
                &summary,
                seq,
                now,
                ProgressEventKind::ApprovalRequired { summary: detail },
                "Awaiting step approval.".into(),
            ));
            return Ok(summary);
        }

        let start_seq = next_seq(&mut s.event_seq, job_id);
        let start_summary = cp.summary();
        s.events.push_back(event_from_summary(
            &start_summary,
            start_seq,
            now,
            ProgressEventKind::StepStarted {
                step_index: idx,
                step_id: spec.step_id.clone(),
            },
            format!("Starting {}", spec.label),
        ));

        let committed = spec.effect_kind.has_side_effect();
        if let Some(key) = &spec.effect_key
            && committed
            && !cp.committed_effect_keys.contains(key)
        {
            cp.committed_effect_keys.push(key.clone());
        }
        cp.completed_steps.push(CompletedStep {
            step_index: idx,
            step_id: spec.step_id.clone(),
            label: spec.label.clone(),
            effect_kind: spec.effect_kind,
            effect_key: spec.effect_key.clone(),
            effect_committed: committed,
            output_summary: format!("Finished {}", spec.label),
            evidence: vec![format!("step:{}", spec.step_id)],
            completed_at_epoch_secs: now,
        });
        cp.next_step_index = idx + 1;
        cp.checkpoint_seq += 1;
        cp.updated_at_epoch_secs = now;
        cp.last_progress_message = format!(
            "Completed step {} of {}",
            cp.completed_steps.len(),
            cp.steps.len()
        );

        let mid_summary = cp.summary();
        let done_seq = next_seq(&mut s.event_seq, job_id);
        s.events.push_back(event_from_summary(
            &mid_summary,
            done_seq,
            now,
            ProgressEventKind::StepCompleted {
                step_index: idx,
                step_id: spec.step_id.clone(),
                effect_committed: committed,
            },
            mid_summary.last_progress_message.clone(),
        ));

        let cp_seq = next_seq(&mut s.event_seq, job_id);
        s.events.push_back(event_from_summary(
            &mid_summary,
            cp_seq,
            now,
            ProgressEventKind::CheckpointSaved {
                checkpoint_seq: mid_summary.checkpoint_seq,
            },
            format!("Checkpoint {} saved", mid_summary.checkpoint_seq),
        ));

        if cp.next_pending_step().is_none() {
            validate_transition(job_id, cp.state, JobState::Completed, "complete")?;
            cp.state = JobState::Completed;
            cp.checkpoint_seq += 1;
            cp.result_summary = Some(format!("Completed all {} steps.", cp.steps.len()));
            cp.last_progress_message = cp.result_summary.clone().unwrap();
            let final_summary = cp.summary();
            let fin_seq = next_seq(&mut s.event_seq, job_id);
            s.events.push_back(event_from_summary(
                &final_summary,
                fin_seq,
                now,
                ProgressEventKind::Completed,
                final_summary.result_summary.clone().unwrap(),
            ));
            return Ok(final_summary);
        }

        Ok(mid_summary)
    }

    fn fail_job(&self, job_id: JobId, reason: &str) -> ContractResult<JobSummary> {
        let mut s = self.inner.lock().unwrap();
        s.now_secs += 1;
        let now = s.now_secs;
        let cp = s
            .jobs
            .get_mut(&job_id)
            .ok_or(ContinuityError::JobNotFound(job_id))?;
        validate_transition(job_id, cp.state, JobState::Failed, "fail")?;
        cp.state = JobState::Failed;
        cp.checkpoint_seq += 1;
        cp.updated_at_epoch_secs = now;
        cp.failure_reason = Some(reason.to_owned());
        cp.last_progress_message = reason.to_owned();
        let summary = cp.summary();
        let seq = next_seq(&mut s.event_seq, job_id);
        s.events.push_back(event_from_summary(
            &summary,
            seq,
            now,
            ProgressEventKind::Failed {
                reason: reason.to_owned(),
            },
            reason.to_owned(),
        ));
        Ok(summary)
    }
}

fn next_seq(map: &mut BTreeMap<JobId, u64>, id: JobId) -> u64 {
    let entry = map.entry(id).or_insert(0);
    *entry += 1;
    *entry
}

fn event_from_summary(
    summary: &JobSummary,
    seq: u64,
    now: u64,
    kind: ProgressEventKind,
    message: String,
) -> JobProgressEvent {
    JobProgressEvent {
        job_id: summary.job_id,
        attempt: summary.attempt,
        seq,
        timestamp_epoch_secs: now,
        state: summary.state,
        kind,
        completed_steps: summary.completed_steps,
        total_steps: summary.total_steps,
        current_step_label: summary.current_step_label.clone(),
        checkpoint_seq: summary.checkpoint_seq,
        resumable: summary.resumable,
        message,
    }
}

impl ContinuityBackend for DeterministicTestBackend {
    fn start_job(&self, req: StartJobRequest) -> ContractResult<JobSummary> {
        let mut s = self.inner.lock().unwrap();
        if s.faults.persistence_unavailable {
            return Err(ContinuityError::PersistenceFailure {
                detail: "simulated disk unavailable".into(),
            });
        }
        if let Some(max) = s.faults.max_active_jobs {
            let active = s.jobs.values().filter(|j| j.state.is_active()).count();
            if active >= max {
                return Err(ContinuityError::CapacityExceeded { max_active: max });
            }
        }
        req.validate()?;
        s.start_calls += 1;
        s.now_secs += 1;
        let id = JobId::new(s.next_id)?;
        s.next_id += 1;
        let now = s.now_secs;
        let mut cp = JobCheckpoint::initial(id, &req, now)?;
        cp.state = JobState::Running;
        cp.last_progress_message = "Running step 1".into();
        let summary = cp.summary();
        s.jobs.insert(id, cp);
        let seq = next_seq(&mut s.event_seq, id);
        s.events.push_back(event_from_summary(
            &summary,
            seq,
            now,
            ProgressEventKind::Started,
            "Started durable job".into(),
        ));
        Ok(summary)
    }

    fn job_status(&self, job_id: JobId) -> ContractResult<JobSummary> {
        let s = self.inner.lock().unwrap();
        if s.faults.persistence_unavailable {
            return Err(ContinuityError::PersistenceFailure {
                detail: "simulated store unavailable".into(),
            });
        }
        if s.faults.corrupt_status_for == Some(job_id) {
            return Err(ContinuityError::CheckpointCorrupt {
                job_id: Some(job_id),
                detail: "checksum mismatch".into(),
            });
        }
        if s.faults.incompatible_version_for == Some(job_id) {
            return Err(ContinuityError::CheckpointIncompatibleVersion {
                job_id: Some(job_id),
                found: 9,
                supported: 1,
            });
        }
        s.jobs
            .get(&job_id)
            .map(JobCheckpoint::summary)
            .ok_or(ContinuityError::JobNotFound(job_id))
    }

    fn load_checkpoint(&self, job_id: JobId) -> ContractResult<JobCheckpoint> {
        let s = self.inner.lock().unwrap();
        s.jobs
            .get(&job_id)
            .cloned()
            .ok_or(ContinuityError::JobNotFound(job_id))
    }

    fn list_jobs(&self, filter: JobListFilter) -> ContractResult<Vec<JobSummary>> {
        let s = self.inner.lock().unwrap();
        if s.faults.persistence_unavailable {
            return Err(ContinuityError::PersistenceFailure {
                detail: "simulated store unavailable".into(),
            });
        }
        Ok(s.jobs
            .values()
            .map(JobCheckpoint::summary)
            .filter(|j| !filter.only_active || j.state.is_active())
            .filter(|j| !filter.only_resumable || j.state.is_resumable())
            .filter(|j| {
                filter
                    .workspace_fingerprint
                    .as_ref()
                    .is_none_or(|fp| fp == &j.workspace_fingerprint)
            })
            .collect())
    }

    fn interrupt_job(&self, job_id: JobId) -> ContractResult<ControlOutcome> {
        let mut s = self.inner.lock().unwrap();
        s.now_secs += 1;
        let now = s.now_secs;
        let pending_boundary = s.faults.pending_boundary_on_interrupt;
        let cp = s
            .jobs
            .get_mut(&job_id)
            .ok_or(ContinuityError::JobNotFound(job_id))?;

        if cp.state == JobState::Interrupted {
            return Ok(ControlOutcome {
                disposition: ControlDisposition::AlreadyInState,
                summary: cp.summary(),
                skipped_completed_steps: 0,
                message: "Already paused.".into(),
            });
        }
        if cp.state == JobState::Interrupting {
            return Ok(ControlOutcome {
                disposition: ControlDisposition::PendingBoundary,
                summary: cp.summary(),
                skipped_completed_steps: 0,
                message: "Already pausing at checkpoint boundary.".into(),
            });
        }

        let target_state = if pending_boundary {
            JobState::Interrupting
        } else {
            JobState::Interrupted
        };
        validate_transition(job_id, cp.state, target_state, "interrupt")?;
        cp.state = target_state;
        cp.checkpoint_seq += 1;
        cp.updated_at_epoch_secs = now;

        if pending_boundary {
            cp.last_progress_message = "Pausing after current step".into();
            let summary = cp.summary();
            let seq = next_seq(&mut s.event_seq, job_id);
            s.events.push_back(event_from_summary(
                &summary,
                seq,
                now,
                ProgressEventKind::InterruptRequested,
                "Interrupt requested".into(),
            ));
            Ok(ControlOutcome {
                disposition: ControlDisposition::PendingBoundary,
                summary,
                skipped_completed_steps: 0,
                message: "Interrupt requested at next checkpoint.".into(),
            })
        } else {
            cp.interruption_reason = Some(InterruptionReason::UserRequested);
            cp.last_progress_message = "Paused by user request".into();
            let summary = cp.summary();
            let seq = next_seq(&mut s.event_seq, job_id);
            s.events.push_back(event_from_summary(
                &summary,
                seq,
                now,
                ProgressEventKind::Interrupted {
                    reason: InterruptionReason::UserRequested,
                },
                "Paused by user request.".into(),
            ));
            Ok(ControlOutcome {
                disposition: ControlDisposition::Applied,
                summary,
                skipped_completed_steps: 0,
                message: "Paused.".into(),
            })
        }
    }

    fn cancel_job(&self, job_id: JobId) -> ContractResult<ControlOutcome> {
        let mut s = self.inner.lock().unwrap();
        s.now_secs += 1;
        let now = s.now_secs;
        let cp = s
            .jobs
            .get_mut(&job_id)
            .ok_or(ContinuityError::JobNotFound(job_id))?;

        if cp.state == JobState::Cancelled {
            return Ok(ControlOutcome {
                disposition: ControlDisposition::AlreadyInState,
                summary: cp.summary(),
                skipped_completed_steps: 0,
                message: "Already cancelled.".into(),
            });
        }
        validate_transition(job_id, cp.state, JobState::Cancelled, "cancel")?;
        cp.state = JobState::Cancelled;
        cp.interruption_reason = None;
        cp.checkpoint_seq += 1;
        cp.updated_at_epoch_secs = now;
        cp.last_progress_message = "Cancelled by request".into();
        let summary = cp.summary();
        let seq = next_seq(&mut s.event_seq, job_id);
        s.events.push_back(event_from_summary(
            &summary,
            seq,
            now,
            ProgressEventKind::Cancelled,
            "Cancelled by user request.".into(),
        ));
        Ok(ControlOutcome {
            disposition: ControlDisposition::Applied,
            summary,
            skipped_completed_steps: 0,
            message: "Cancelled.".into(),
        })
    }

    fn resume_job(&self, job_id: JobId, req: ResumeJobRequest) -> ContractResult<ControlOutcome> {
        let mut s = self.inner.lock().unwrap();
        s.resume_calls.push((job_id, req.clone()));
        s.now_secs += 1;
        let now = s.now_secs;
        let transition_on_approval = s.faults.transition_to_awaiting_approval_on_resume;
        let cp = s
            .jobs
            .get_mut(&job_id)
            .ok_or(ContinuityError::JobNotFound(job_id))?;

        if cp.workspace_fingerprint != req.current_workspace_fingerprint {
            return Err(ContinuityError::WorkspaceMismatch {
                job_id,
                expected: cp.workspace_fingerprint.clone(),
                actual: req.current_workspace_fingerprint,
            });
        }

        if !matches!(cp.state, JobState::Interrupted | JobState::AwaitingApproval) {
            return Err(ContinuityError::NotResumable {
                job_id,
                state: cp.state,
            });
        }

        if let Some((_, next_step)) = cp.next_pending_step().map(|(i, sp)| (i, sp.clone()))
            && (next_step.requires_approval || next_step.effect_kind.has_side_effect())
            && req.approved_step_id.as_deref() != Some(next_step.step_id.as_str())
        {
            if transition_on_approval && cp.state == JobState::Interrupted {
                cp.state = JobState::AwaitingApproval;
                cp.interruption_reason = None;
                cp.checkpoint_seq += 1;
                cp.updated_at_epoch_secs = now;
                cp.last_progress_message = format!("Awaiting approval for {}", next_step.label);
            }
            return Err(ContinuityError::ApprovalRequired {
                job_id,
                step_id: next_step.step_id,
                summary: format!("Allow {} in {}.", next_step.label, cp.workspace_label),
            });
        }

        validate_transition(job_id, cp.state, JobState::Running, "resume")?;
        let skipped = cp.completed_steps.len() as u32;
        let from_idx = cp.next_step_index;
        cp.attempt = cp.attempt.next()?;
        cp.state = JobState::Running;
        cp.interruption_reason = None;
        cp.checkpoint_seq += 1;
        cp.updated_at_epoch_secs = now;
        cp.last_progress_message = format!("Resumed at step {}", from_idx + 1);
        let summary = cp.summary();

        // Reset per-attempt event sequence to 0 so Attempt 2 starts cleanly at seq 1.
        s.event_seq.insert(job_id, 0);
        let seq = next_seq(&mut s.event_seq, job_id);
        s.events.push_back(event_from_summary(
            &summary,
            seq,
            now,
            ProgressEventKind::Resumed {
                from_step_index: from_idx,
                skipped_completed_steps: skipped,
            },
            summary.last_progress_message.clone(),
        ));

        Ok(ControlOutcome {
            disposition: ControlDisposition::Applied,
            summary,
            skipped_completed_steps: skipped,
            message: format!("Resumed at step {}.", from_idx + 1),
        })
    }

    fn poll_events(&self) -> Vec<JobProgressEvent> {
        let mut s = self.inner.lock().unwrap();
        s.events.drain(..).collect()
    }

    fn recovery_report(&self) -> RecoveryReport {
        self.inner.lock().unwrap().recovery.clone()
    }
}

fn demo_context() -> VoiceContext {
    VoiceContext::for_fingerprint(
        "Synthetic Project",
        normalize_workspace_fingerprint_str("/tmp/synthetic-project"),
    )
}

#[test]
fn snapshot_and_terminal_watermarks_override_late_events_even_before_first_poll() {
    let backend = DeterministicTestBackend::new();
    let mut a = ContinuityAssistant::new(backend.clone());
    let ctx = demo_context();
    let id = a
        .handle_utterance("start a job to count files", &ctx)
        .unwrap()
        .target_job
        .unwrap();
    let original = backend.job_status(id).unwrap();
    a.handle_utterance("pause job one", &ctx).unwrap();
    a.handle_utterance("resume job one", &ctx).unwrap();
    backend.push_raw_event(event_from_summary(
        &original,
        100,
        1,
        ProgressEventKind::Started,
        "late".into(),
    ));
    let update = a.poll_updates(&ctx);
    assert_eq!(
        update.accepted_events, 1,
        "only the new attempt should survive"
    );
    assert!(update.reply.unwrap().spoken.is_empty());
    let running = backend.job_status(id).unwrap();
    a.handle_utterance("cancel job one", &ctx).unwrap();
    backend.push_raw_event(event_from_summary(
        &running,
        101,
        2,
        ProgressEventKind::Started,
        "late".into(),
    ));
    let tick = a.poll_updates(&ctx);
    assert!(!tick.orb_hint.working_ring);
    assert!(
        tick.reply.is_none_or(|r| r.spoken.is_empty()),
        "do not echo a cancellation just acknowledged"
    );
    assert_eq!(
        a.presenter().cached_summary(id).unwrap().state,
        JobState::Cancelled
    );
}

#[test]
fn foreground_detail_is_pinned_and_foreign_cards_are_untouched() {
    let backend = DeterministicTestBackend::new();
    let mut a = ContinuityAssistant::new(backend.clone());
    let ctx = demo_context();
    let first = a
        .handle_utterance("start a job to count files", &ctx)
        .unwrap();
    let mut detail = first.reply;
    let second = a
        .handle_utterance("start a job to inspect docs", &ctx)
        .unwrap();
    backend
        .run_next_step(first.target_job.unwrap(), None)
        .unwrap();
    backend
        .fail_job(second.target_job.unwrap(), "synthetic failure")
        .unwrap();
    a.poll_updates(&ctx);
    assert!(a.refresh_visible_reply(&mut detail));
    assert!(detail.text.contains("33%") && detail.spoken.is_empty());
    for mut other in [
        View::Facts {
            rows: vec![("Speed", "50%".into())],
            hint: "",
        },
        View::Tasks(burnos::harness::TaskPage {
            title: "Tasks",
            first: 1,
            total: 1,
            rows: vec![burnos::harness::TaskRow {
                id: 1,
                role: "Agent",
                parent: None,
                goal: "Other ledger".into(),
                state: "Other".into(),
                status: burnos::store::Status::Running,
            }],
        }),
    ] {
        let mut reply = burnos::harness::Reply::new(Card::Task, "Other");
        std::mem::swap(&mut reply.view, &mut other);
        let before = reply.clone();
        assert!(!a.refresh_visible_reply(&mut reply));
        assert_eq!(reply, before);
    }
}

#[test]
fn private_backend_diagnostics_never_become_speech_or_orb_content() {
    let backend = DeterministicTestBackend::new();
    let mut a = ContinuityAssistant::new(backend.clone());
    let ctx = demo_context();
    let id = a
        .handle_utterance("start a job to inspect docs", &ctx)
        .unwrap()
        .target_job
        .unwrap();
    backend
        .fail_job(id, "Read failed. Cookie: synthetic-private-marker")
        .unwrap();
    let problem = a.poll_updates(&ctx).reply.unwrap();
    let status = a.handle_utterance("show job one", &ctx).unwrap().reply;
    for r in [problem, status] {
        assert_eq!(r.card, Card::Error);
        assert!(r.spoken.contains("failed"));
        assert!(!format!("{r:?}").contains("synthetic-private-marker"));
    }
}

#[test]
fn two_jobs_finishing_together_both_surface_once() {
    let backend = DeterministicTestBackend::new();
    let mut a = ContinuityAssistant::new(backend.clone());
    let ctx = demo_context();
    for input in ["start a job to count files", "start a job to inspect docs"] {
        let id = a.handle_utterance(input, &ctx).unwrap().target_job.unwrap();
        backend.fail_job(id, "fictional fault").unwrap();
    }
    let first = a.poll_updates(&ctx).reply.unwrap();
    let second = a.poll_updates(&ctx).reply.expect("second notice");
    assert_ne!(first.spoken, second.spoken);
    assert!(first.spoken.contains("failed") && second.spoken.contains("failed"));
    assert!(a.poll_updates(&ctx).reply.is_none());
}

#[test]
fn workspace_switch_hides_old_cards_events_and_status_even_when_ids_are_known() {
    let backend = DeterministicTestBackend::new();
    let mut a = ContinuityAssistant::new(backend.clone());
    let here = demo_context();
    let away = VoiceContext::for_fingerprint("Elsewhere", "other");
    let first = a
        .handle_utterance("start a job to inspect notes", &here)
        .unwrap();
    let mut old_card = first.reply;
    backend
        .fail_job(first.target_job.unwrap(), "project-only diagnostic")
        .unwrap();
    let tick = a.poll_updates(&away);
    assert!(tick.reply.is_none(), "ignore other projects' events");
    assert!(!tick.orb_hint.recent_failure);
    assert!(!a.refresh_visible_reply(&mut old_card));
    for phrase in [
        "show jobs",
        "status of job 1",
        "job status",
        "show the inspect job",
    ] {
        let turn = a.handle_utterance(phrase, &away).unwrap();
        assert!(turn.target_job.is_none(), "{phrase}");
        assert!(!turn.reply.text.contains("notes"));
        assert!(!turn.reply.text.contains("diagnostic"));
    }
    a.handle_utterance("start a job to inspect files", &here)
        .unwrap();
    let local = a
        .handle_utterance("start a job to inspect docs", &away)
        .unwrap();
    let paused = a.handle_utterance("pause the current job", &away).unwrap();
    assert_eq!(paused.target_job, local.target_job);
    assert!(!paused.orb_hint.working_ring);
}

#[test]
fn ambiguous_goal_never_silently_falls_back_and_workspace_controls_fail_closed() {
    let backend = DeterministicTestBackend::new();
    let mut a = ContinuityAssistant::new(backend.clone());
    let here = demo_context();
    let away = VoiceContext::for_fingerprint("Elsewhere", "other");
    let id = a
        .handle_utterance("start a job to count files", &here)
        .unwrap()
        .target_job
        .unwrap();
    a.handle_utterance("start a job to count files in docs", &here)
        .unwrap();
    a.handle_utterance("cancel job two", &here).unwrap();
    for (phrase, ctx) in [
        ("cancel the count job", &here),
        ("cancel job one", &away),
        ("pause the current job", &away),
    ] {
        assert_eq!(
            a.handle_utterance(phrase, ctx).unwrap().reply.card,
            Card::Error,
            "{phrase}"
        );
        assert_eq!(backend.job_status(id).unwrap().state, JobState::Running);
    }
}

#[test]
fn voice_command_routing_covers_full_lifecycle_without_unnecessary_approvals() {
    let backend = DeterministicTestBackend::new();
    backend.set_faults(|f| f.pending_boundary_on_interrupt = true);
    let clock = FakeClock::new(1_700_000_000);
    let mut assistant = ContinuityAssistant::with_components(
        backend.clone(),
        Box::new(DefaultStepPlanner),
        Box::new(clock),
    );
    let ctx = demo_context();

    // 1. Initiate read-only durable job by voice (no approval prompt!)
    let started = assistant
        .handle_utterance("Hey BurnOS, start a durable job to Audit Docs!", &ctx)
        .expect("start command routed");
    assert_eq!(
        started.command,
        ContinuityCommand::Start {
            goal: "Audit Docs".into(),
        }
    );
    assert_eq!(started.reply.card, Card::Task);
    assert!(
        backend
            .resume_calls()
            .iter()
            .all(|(_, req)| req.approved_step_id.is_none())
    );
    assert!(started.orb_hint.working_ring);
    let job_id = started.target_job.unwrap();

    // Consume Started event (silent, no chatter)
    let p0 = assistant.poll_updates(&ctx);
    assert_eq!(p0.accepted_events, 1);
    assert!(p0.reply.as_ref().unwrap().spoken.is_empty());

    // 2. Step 1 & 2 complete silently while updating visible progress percentage
    backend.run_next_step(job_id, None).unwrap();
    let p1 = assistant.poll_updates(&ctx);
    assert_eq!(p1.accepted_events, 3); // StepStarted, StepCompleted, CheckpointSaved
    assert_eq!(p1.orb_hint.progress_percent, Some(33));
    assert!(p1.reply.as_ref().unwrap().spoken.is_empty());

    // 3. Status inquiry by voice
    let status = assistant
        .handle_utterance("How far along is job one?", &ctx)
        .unwrap();
    assert_eq!(status.reply.card, Card::Task);
    assert!(status.reply.spoken.contains("33 percent"));
    if let View::Facts { rows, .. } = &status.reply.view {
        assert!(rows.iter().any(|(k, v)| *k == "Progress" && v == "33%"));
    } else {
        panic!("expected View::Facts");
    }

    // 4. Cooperative interruption (zero approval prompts)
    let pausing = assistant.handle_utterance("Pause job 1", &ctx).unwrap();
    assert_eq!(pausing.reply.card, Card::Task);
    assert!(pausing.reply.spoken.contains("Pausing job 1"));
    assert!(
        backend
            .resume_calls()
            .iter()
            .all(|(_, req)| req.approved_step_id.is_none())
    );

    // Settle at boundary -> backend emits Interrupted milestone -> spoken!
    backend.run_next_step(job_id, None).unwrap();
    let p_int = assistant.poll_updates(&ctx);
    assert!(!p_int.orb_hint.working_ring);
    assert_eq!(p_int.orb_hint.interrupted_jobs, 1);
    let int_reply = p_int.reply.unwrap();
    assert!(int_reply.spoken.contains("Job 1 paused"));

    // 5. Safe resume by voice (zero approval prompts for read-only steps!)
    let resumed = assistant
        .handle_utterance("Resume the paused job.", &ctx)
        .unwrap();
    assert_eq!(resumed.reply.card, Card::Task);
    assert!(resumed.reply.spoken.contains("Resumed job 1"));
    assert!(resumed.reply.spoken.contains("1 completed step preserved"));
    assert!(resumed.orb_hint.working_ring);
    assert!(
        backend
            .resume_calls()
            .iter()
            .all(|(_, req)| req.approved_step_id.is_none())
    );

    // Finish remaining steps 2 and 3
    backend.run_next_step(job_id, None).unwrap();
    let _ = assistant.poll_updates(&ctx);
    backend.run_next_step(job_id, None).unwrap();
    let p_done = assistant.poll_updates(&ctx);
    assert!(!p_done.orb_hint.working_ring);
    let done_reply = p_done.reply.unwrap();
    assert_eq!(done_reply.card, Card::Task);
    assert!(done_reply.spoken.contains("Job 1 completed"));
    if let View::Facts { rows, .. } = &done_reply.view {
        assert!(rows.iter().any(|(k, v)| *k == "Progress" && v == "100%"));
    } else {
        panic!("expected View::Facts on completion");
    }
}

#[test]
fn explicit_cancellation_is_terminal_and_incompatible_states_give_concise_feedback() {
    let backend = DeterministicTestBackend::new();
    let mut assistant = ContinuityAssistant::new(backend.clone());
    let ctx = demo_context();

    let started = assistant
        .handle_utterance("Start a durable job to inspect docs", &ctx)
        .unwrap();
    let id = started.target_job.unwrap();

    // Pause, then cancel the paused job with zero approval prompts.
    let paused = assistant.handle_utterance("Pause that job", &ctx).unwrap();
    assert_eq!(paused.reply.card, Card::Task);
    let cancelled = assistant
        .handle_utterance("Cancel the paused job", &ctx)
        .unwrap();
    assert_eq!(cancelled.reply.card, Card::Task);
    assert!(cancelled.reply.spoken.contains("Job 1 cancelled"));
    assert!(!cancelled.orb_hint.working_ring);
    assert!(
        backend
            .resume_calls()
            .iter()
            .all(|(_, req)| req.approved_step_id.is_none())
    );

    // Cancelling again is concise & idempotent.
    let again = assistant.handle_utterance("Cancel job 1", &ctx).unwrap();
    assert_eq!(again.reply.card, Card::Task);
    assert!(again.reply.spoken.contains("already cancelled"));

    // Terminal cancelled job must NEVER resume (explicit or implicit).
    let resume_explicit = assistant.handle_utterance("Resume job one", &ctx).unwrap();
    assert_eq!(resume_explicit.reply.card, Card::Error);
    assert!(resume_explicit.reply.text.contains("cancelled"));
    assert!(resume_explicit.reply.text.contains("cannot be resumed"));
    assert!(backend.resume_calls().is_empty());

    let resume_implicit = assistant
        .handle_utterance("Resume the paused job", &ctx)
        .unwrap();
    assert_eq!(resume_implicit.reply.card, Card::Error);
    assert!(resume_implicit.reply.text.contains("No paused job"));
    assert!(backend.resume_calls().is_empty());

    // Trying to pause a terminal cancelled job returns incompatible-state error.
    let pause_cancelled = assistant.handle_utterance("Pause job 1", &ctx).unwrap();
    assert_eq!(pause_cancelled.reply.card, Card::Error);
    assert!(pause_cancelled.reply.text.contains("Cannot pause job 1"));

    // Start a second job and fail it -> failed job also cannot resume or cancel.
    let s2 = assistant
        .handle_utterance("Start a durable job to inspect tests", &ctx)
        .unwrap();
    let id2 = s2.target_job.unwrap();
    assert_ne!(id, id2);
    backend.fail_job(id2, "fictional read error").unwrap();
    let poll = assistant.poll_updates(&ctx);
    assert!(poll.orb_hint.recent_failure);
    assert_eq!(poll.reply.as_ref().unwrap().card, Card::Error);

    let resume_failed = assistant.handle_utterance("Resume job 2", &ctx).unwrap();
    assert_eq!(resume_failed.reply.card, Card::Error);
    assert!(
        resume_failed
            .reply
            .text
            .contains("failed and cannot be resumed")
    );

    let cancel_failed = assistant.handle_utterance("Cancel job 2", &ctx).unwrap();
    assert_eq!(cancel_failed.reply.card, Card::Error);
    assert!(cancel_failed.reply.text.contains("Cannot cancel job 2"));
}

#[test]
fn selection_ambiguity_missing_invalid_workspace_and_unavailability_errors_are_concise() {
    let backend = DeterministicTestBackend::new();
    let mut assistant = ContinuityAssistant::new(backend.clone());
    let win_ctx = VoiceContext::for_fingerprint(
        "Alpha Project",
        normalize_workspace_fingerprint_str(r"\\?\C:\Users\Demo\Alpha\"),
    );
    let win_ctx_normalized = VoiceContext::for_fingerprint(
        "Alpha Project",
        normalize_workspace_fingerprint_str("C:/Users/Demo/Alpha"),
    );
    let other_ctx = VoiceContext::for_fingerprint(
        "Beta Project",
        normalize_workspace_fingerprint_str("C:/Users/Demo/Beta"),
    );

    // Invalid job 0 and missing job 99
    let zero = assistant.handle_utterance("Pause job 0", &win_ctx).unwrap();
    assert_eq!(zero.reply.card, Card::Error);
    assert!(zero.reply.text.contains("start at 1"));

    let missing = assistant
        .handle_utterance("Status of job 99", &win_ctx)
        .unwrap();
    assert_eq!(missing.reply.card, Card::Error);
    assert!(missing.reply.text.contains("Job 99 was not found"));

    // Start two active jobs with overlapping goals
    let t1 = assistant
        .handle_utterance("Start a durable job to audit notes", &win_ctx)
        .unwrap();
    let t2 = assistant
        .handle_utterance("Start a durable job to audit cargo", &win_ctx)
        .unwrap();
    assert_eq!(t1.target_job, Some(JobId::new(1).unwrap()));
    assert_eq!(t2.target_job, Some(JobId::new(2).unwrap()));

    // Implicit pause, implicit status, and ambiguous goal query must all report ambiguity.
    for phrase in [
        "Pause job",
        "Pause the current job",
        "Cancel the audit job",
        "Status of the current job",
    ] {
        let turn = assistant.handle_utterance(phrase, &win_ctx).unwrap();
        assert_eq!(turn.reply.card, Card::Error, "phrase: {phrase}");
        assert!(
            turn.reply.text.contains("job 1") && turn.reply.text.contains("job 2"),
            "ambiguity should name both matching IDs for {phrase}: {}",
            turn.reply.text
        );
    }

    // Explicit disambiguation pauses ONLY job 1; then implicit "Pause job" unambiguously pauses job 2.
    let p1 = assistant.handle_utterance("Pause job 1", &win_ctx).unwrap();
    assert_eq!(p1.reply.card, Card::Task);
    assert_eq!(p1.target_job, Some(JobId::new(1).unwrap()));

    let p2 = assistant.handle_utterance("Pause job", &win_ctx).unwrap();
    assert_eq!(p2.reply.card, Card::Task);
    assert_eq!(p2.target_job, Some(JobId::new(2).unwrap()));

    // Two paused jobs -> implicit resume is ambiguous; goal query "cargo" is unambiguous.
    let ambig_resume = assistant
        .handle_utterance("Resume the paused job", &win_ctx)
        .unwrap();
    assert_eq!(ambig_resume.reply.card, Card::Error);
    assert!(ambig_resume.reply.text.contains("job 1") && ambig_resume.reply.text.contains("job 2"));

    // Workspace mismatch blocks resume with concise feedback; equivalent normalized path succeeds!
    let hidden = assistant
        .handle_utterance("Resume the cargo job", &other_ctx)
        .unwrap();
    assert_eq!(hidden.reply.card, Card::Error);
    assert!(hidden.reply.text.contains("No job matches"));
    let wrong_ws = assistant
        .handle_utterance("Resume job two", &other_ctx)
        .unwrap();
    assert_eq!(wrong_ws.reply.card, Card::Error);
    assert!(wrong_ws.reply.text.contains("Alpha Project"));

    let ok_ws = assistant
        .handle_utterance("Resume the cargo job", &win_ctx_normalized)
        .unwrap();
    assert_eq!(ok_ws.reply.card, Card::Task);
    assert_eq!(ok_ws.target_job, Some(JobId::new(2).unwrap()));

    // Corrupt checkpoint, incompatible schema, capacity exceeded, and persistence unavailable
    backend.set_faults(|f| f.corrupt_status_for = Some(JobId::new(1).unwrap()));
    let corrupt = assistant
        .handle_utterance("Status of job 1", &win_ctx)
        .unwrap();
    assert_eq!(corrupt.reply.card, Card::Error);
    assert!(corrupt.reply.text.contains("unreadable"));

    backend.set_faults(|f| {
        f.corrupt_status_for = None;
        f.incompatible_version_for = Some(JobId::new(1).unwrap());
    });
    let incompat = assistant
        .handle_utterance("Status of job 1", &win_ctx)
        .unwrap();
    assert_eq!(incompat.reply.card, Card::Error);
    assert!(incompat.reply.text.contains("schema v9"));

    backend.set_faults(|f| {
        f.incompatible_version_for = None;
        f.max_active_jobs = Some(1);
    });
    let cap = assistant
        .handle_utterance("Start a durable job to inspect logs", &win_ctx)
        .unwrap();
    assert_eq!(cap.reply.card, Card::Error);
    assert!(cap.reply.text.contains("Already running 1 active"));

    backend.set_faults(|f| f.persistence_unavailable = true);
    let unavail = assistant
        .handle_utterance("Show durable jobs", &win_ctx)
        .unwrap();
    assert_eq!(unavail.reply.card, Card::Error);
    assert!(unavail.reply.text.contains("unavailable"));
}

#[test]
fn stale_duplicate_and_cross_attempt_events_are_rejected() {
    let backend = DeterministicTestBackend::new();
    let mut assistant = ContinuityAssistant::new(backend.clone());
    let ctx = demo_context();

    let started = assistant
        .handle_utterance("Start a durable job to inspect assets", &ctx)
        .unwrap();
    let id = started.target_job.unwrap();
    let _ = assistant.poll_updates(&ctx); // seq 1 (Started)

    backend.run_next_step(id, None).unwrap(); // seq 2, 3, 4 (33%)
    let poll = assistant.poll_updates(&ctx);
    assert_eq!(poll.accepted_events, 3);
    assert_eq!(poll.orb_hint.progress_percent, Some(33));

    // Inject duplicate seq 4 and out-of-order seq 2 regressing progress to 0%
    backend.push_raw_event(JobProgressEvent {
        job_id: id,
        attempt: AttemptId::INITIAL,
        seq: 4,
        timestamp_epoch_secs: 1_700_000_050,
        state: JobState::Running,
        kind: ProgressEventKind::StepStarted {
            step_index: 0,
            step_id: "inspect".into(),
        },
        completed_steps: 0,
        total_steps: 3,
        current_step_label: Some("Stale".into()),
        checkpoint_seq: 1,
        resumable: false,
        message: "Duplicate seq".into(),
    });
    backend.push_raw_event(JobProgressEvent {
        job_id: id,
        attempt: AttemptId::INITIAL,
        seq: 2,
        timestamp_epoch_secs: 1_700_000_051,
        state: JobState::Failed,
        kind: ProgressEventKind::Failed {
            reason: "stale failure".into(),
        },
        completed_steps: 0,
        total_steps: 3,
        current_step_label: None,
        checkpoint_seq: 1,
        resumable: false,
        message: "Stale failure".into(),
    });
    let stale_poll = assistant.poll_updates(&ctx);
    assert_eq!(stale_poll.accepted_events, 0);
    assert_eq!(stale_poll.ignored_stale_events, 2);
    assert!(stale_poll.reply.is_none());
    assert_eq!(stale_poll.orb_hint.progress_percent, Some(33));
    assert!(!stale_poll.orb_hint.recent_failure);

    // Pause and resume -> Attempt 2 begins.
    let _ = assistant.handle_utterance("Pause job 1", &ctx).unwrap();
    let _ = assistant.poll_updates(&ctx);
    let resumed = assistant.handle_utterance("Resume job 1", &ctx).unwrap();
    assert_eq!(resumed.target_job, Some(id));

    // Inject late Attempt 1 event with high seq 99 claiming failure BEFORE polling Attempt 2.
    backend.push_raw_event(JobProgressEvent {
        job_id: id,
        attempt: AttemptId::INITIAL,
        seq: 99,
        timestamp_epoch_secs: 1_700_000_099,
        state: JobState::Failed,
        kind: ProgressEventKind::Failed {
            reason: "late attempt 1 failure".into(),
        },
        completed_steps: 1,
        total_steps: 3,
        current_step_label: None,
        checkpoint_seq: 2,
        resumable: false,
        message: "Late attempt 1 failure".into(),
    });
    let cross_poll = assistant.poll_updates(&ctx);
    assert_eq!(cross_poll.accepted_events, 1); // Attempt 2 Resumed (seq 1)
    assert_eq!(cross_poll.ignored_stale_events, 1); // Late Attempt 1 seq 99 rejected!
    assert!(!cross_poll.orb_hint.recent_failure);
    assert!(cross_poll.orb_hint.working_ring);
    assert_eq!(
        assistant.presenter().cached_summary(id).unwrap().attempt,
        AttemptId::new(2).unwrap()
    );
}

#[test]
fn non_blocking_voice_defers_milestones_while_busy_and_clears_on_hard_stop() {
    let backend = DeterministicTestBackend::new();
    let mut assistant = ContinuityAssistant::new(backend.clone());
    let mut ctx = demo_context();

    let s1 = assistant
        .handle_utterance("Start a durable job to inspect notes", &ctx)
        .unwrap();
    let id1 = s1.target_job.unwrap();
    let _ = assistant.poll_updates(&ctx);

    // Foreground voice turn is speaking: background completion must update visuals
    // immediately without speaking over the user.
    ctx.voice_busy = true;
    backend.run_next_step(id1, None).unwrap();
    backend.run_next_step(id1, None).unwrap();
    backend.run_next_step(id1, None).unwrap();
    let busy_poll = assistant.poll_updates(&ctx);
    assert!(!busy_poll.orb_hint.working_ring);
    assert!(busy_poll.reply.as_ref().unwrap().spoken.is_empty());
    assert_eq!(assistant.presenter().deferred_notice_count(), 1);

    // Once foreground speech finishes, deferred milestone plays cleanly.
    ctx.voice_busy = false;
    let idle_poll = assistant.poll_updates(&ctx);
    let spoken = idle_poll.reply.expect("deferred completion surfaced");
    assert!(spoken.spoken.contains("Job 1 completed"));
    assert_eq!(assistant.presenter().deferred_notice_count(), 0);

    // Start another job, queue a deferred completion while busy, then hard-stop:
    // deferred notice must be dropped and never resurface.
    let s2 = assistant
        .handle_utterance("Start a durable job to inspect readme", &ctx)
        .unwrap();
    let id2 = s2.target_job.unwrap();
    let _ = assistant.poll_updates(&ctx);

    ctx.voice_busy = true;
    backend.run_next_step(id2, None).unwrap();
    backend.run_next_step(id2, None).unwrap();
    backend.run_next_step(id2, None).unwrap();
    let _ = assistant.poll_updates(&ctx);
    assert_eq!(assistant.presenter().deferred_notice_count(), 1);

    assistant.on_hard_stop();
    ctx.voice_busy = false;
    assert!(assistant.poll_updates(&ctx).reply.is_none());
}

#[test]
fn approval_only_from_fresh_desktop_review_of_the_exact_checkpoint() {
    let backend = DeterministicTestBackend::new();
    let clock = FakeClock::new(1_700_000_000);
    let mut a = ContinuityAssistant::with_components(
        backend.clone(),
        Box::new(DefaultStepPlanner),
        Box::new(clock.clone()),
    );
    let ctx = demo_context();
    let other = VoiceContext::for_fingerprint("Other Project", "other");
    let mut request = StartJobRequest {
        goal: "Save the inventory".into(),
        workspace_label: ctx.workspace_label.clone(),
        workspace_fingerprint: ctx.workspace_fingerprint.clone(),
        steps: vec![StepSpec {
            step_id: "save".into(),
            label: "Save inventory.md".into(),
            effect_kind: EffectKind::WorkspaceMutation,
            effect_key: Some("inventory:v1".into()),
            requires_approval: false,
            payload: serde_json::json!({"op":"write_file","path":"inventory.md","content":"fictional"}),
        }],
    };
    assert_eq!(
        a.start_with_request(request.clone()).reply.card,
        Card::Error,
        "reject a plan missing a required guard"
    );
    request.steps[0].requires_approval = true;
    let id = a.start_with_request(request).target_job.unwrap();
    backend.run_next_step(id, None).unwrap();
    let notice = a.poll_updates(&ctx).reply.unwrap();
    assert!(notice.spoken.contains("approval"));
    assert!(a.handle_utterance("confirm amber blue", &ctx).is_none());
    assert!(backend.resume_calls().is_empty());
    let ask = |a: &mut ContinuityAssistant<DeterministicTestBackend>, expected: &str| {
        let review = a.handle_utterance("resume job one", &ctx).unwrap();
        assert_eq!(review.reply.card, Card::Approval);
        assert!(review.reply.text.contains("inventory.md"));
        assert_eq!(
            review.review.as_ref().unwrap().step().payload["content"],
            expected
        );
        review.review.unwrap()
    };
    let expired = ask(&mut a, "fictional");
    clock.advance(APPROVAL_TTL_SECS);
    assert_eq!(
        a.approve_reviewed_step(expired, &ctx).reply.card,
        Card::Error
    );
    let wrong_project = ask(&mut a, "fictional");
    assert_eq!(
        a.approve_reviewed_step(wrong_project, &other).reply.card,
        Card::Error
    );
    let stopped = ask(&mut a, "fictional");
    a.on_hard_stop();
    assert_eq!(
        a.approve_reviewed_step(stopped, &ctx).reply.card,
        Card::Error
    );
    let stale = ask(&mut a, "fictional");
    let mut cp = backend.load_checkpoint(id).unwrap();
    cp.checkpoint_seq += 1;
    cp.steps[0].payload["content"] = serde_json::json!("changed");
    backend.insert_checkpoint(cp);
    assert_eq!(a.approve_reviewed_step(stale, &ctx).reply.card, Card::Error);
    assert!(
        backend
            .resume_calls()
            .iter()
            .all(|(_, r)| r.approved_step_id.is_none())
    );
    let reviewed = ask(&mut a, "changed");
    let ok = a.approve_reviewed_step(reviewed, &ctx);
    assert_eq!(ok.reply.card, Card::Task);
    assert_eq!(
        backend
            .resume_calls()
            .last()
            .unwrap()
            .1
            .approved_step_id
            .as_deref(),
        Some("save")
    );
}

#[test]
fn hard_stop_while_planning_prevents_late_job_submission() {
    use burnos::continuity::assistant::{VoiceJobs, parse_command};
    use std::{
        sync::mpsc,
        time::{Duration, Instant},
    };
    struct Held(mpsc::Sender<()>, Mutex<mpsc::Receiver<()>>);
    impl StepPlanner for Held {
        fn plan(&self, goal: &str, fp: &str) -> ContractResult<Vec<StepSpec>> {
            self.0.send(()).unwrap();
            self.1
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
            DefaultStepPlanner.plan(goal, fp)
        }
    }
    let (entered, ready) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let backend = DeterministicTestBackend::new();
    let mut voice = VoiceJobs::new(ContinuityAssistant::with_components(
        backend.clone(),
        Box::new(Held(entered, Mutex::new(wait))),
        Box::new(FakeClock::new(1)),
    ))
    .unwrap();
    voice
        .try_dispatch(
            parse_command("start a job to count files", None).unwrap(),
            &demo_context(),
        )
        .unwrap();
    ready.recv_timeout(Duration::from_secs(10)).unwrap();
    voice.on_hard_stop();
    release.send(()).unwrap();
    let start = Instant::now();
    while voice.idle().is_none() {
        assert!(voice.try_finish().unwrap().is_none());
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::yield_now();
    }
    assert_eq!(
        backend.start_calls(),
        0,
        "a stopped plan cannot initiate work"
    );
}

#[test]
fn voice_worker_never_waits_for_a_stalled_plan_or_queues_a_second_action() {
    use burnos::continuity::assistant::{VoiceJobs, parse_command};
    use std::{sync::mpsc, time::Duration};
    struct Gate(Mutex<mpsc::Receiver<()>>);
    impl StepPlanner for Gate {
        fn plan(&self, goal: &str, fp: &str) -> ContractResult<Vec<StepSpec>> {
            self.0
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
            DefaultStepPlanner.plan(goal, fp)
        }
    }
    let (tx, rx) = mpsc::channel();
    let a = ContinuityAssistant::with_components(
        DeterministicTestBackend::new(),
        Box::new(Gate(Mutex::new(rx))),
        Box::new(FakeClock::new(1)),
    );
    let mut voice = VoiceJobs::new(a).unwrap();
    let ctx = demo_context();
    let cmd = parse_command("start a job to count files", None).unwrap();
    voice.try_dispatch(cmd.clone(), &ctx).unwrap();
    assert!(voice.try_dispatch(cmd, &ctx).is_err());
    assert!(voice.try_finish().unwrap().is_none());
    assert!(voice.idle().is_none());
    tx.send(()).unwrap();
    let start = std::time::Instant::now();
    let turn = loop {
        if let Some(turn) = voice.try_finish().unwrap() {
            break turn;
        }
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::yield_now();
    };
    assert!(turn.orb_hint.working_ring);
    assert_eq!(voice.idle().unwrap().backend().start_calls(), 1);
}

#[test]
fn startup_recovery_and_quarantine_surface_single_concise_summary() {
    let backend = DeterministicTestBackend::new();
    let mut assistant = ContinuityAssistant::new(backend.clone());

    // Clean boot stays quiet.
    let fp = normalize_workspace_fingerprint_str("/tmp/synthetic-recovery");
    let ctx = VoiceContext::for_fingerprint("Synthetic", fp.clone());
    assert!(assistant.sync_startup(&ctx).unwrap().is_none());

    // Seed two recovered interrupted jobs + one quarantined corrupt file.
    for (id, goal) in [(4u64, "Audit docs"), (7u64, "Check release notes")] {
        let req = StartJobRequest {
            goal: goal.into(),
            workspace_label: "Synthetic".into(),
            workspace_fingerprint: fp.clone(),
            steps: vec![
                StepSpec {
                    step_id: "s1".into(),
                    label: "Scan".into(),
                    effect_kind: EffectKind::ReadOnly,
                    effect_key: None,
                    requires_approval: false,
                    payload: serde_json::json!({}),
                },
                StepSpec {
                    step_id: "s2".into(),
                    label: "Summarize".into(),
                    effect_kind: EffectKind::Synthesis,
                    effect_key: None,
                    requires_approval: false,
                    payload: serde_json::json!({}),
                },
            ],
        };
        let mut cp = JobCheckpoint::initial(JobId::new(id).unwrap(), &req, 1_700_000_000).unwrap();
        cp.state = JobState::Interrupted;
        cp.interruption_reason = Some(InterruptionReason::ProcessRestart);
        cp.next_step_index = 1;
        cp.checkpoint_seq = 2;
        cp.completed_steps.push(CompletedStep {
            step_index: 0,
            step_id: "s1".into(),
            label: "Scan".into(),
            effect_kind: EffectKind::ReadOnly,
            effect_key: None,
            effect_committed: false,
            output_summary: "Scanned".into(),
            evidence: vec![],
            completed_at_epoch_secs: 1_700_000_005,
        });
        backend.insert_checkpoint(cp);
    }
    backend.set_recovery_report(RecoveryReport {
        recovered_interrupted: vec![JobId::new(4).unwrap(), JobId::new(7).unwrap()],
        loaded_intact: vec![],
        quarantined: vec![QuarantinedCheckpoint {
            original_filename: "job-00000000000000000009.json".into(),
            quarantine_filename: Some("1700000000-job-00000000000000000009.json.quarantine".into()),
            reason: "checksum mismatch".into(),
        }],
    });

    let startup_reply = assistant
        .sync_startup(&ctx)
        .unwrap()
        .expect("recovery summary should surface");
    assert_eq!(startup_reply.card, Card::Task);
    assert!(
        startup_reply
            .spoken
            .contains("Recovered 2 interrupted jobs")
    );
    assert!(startup_reply.spoken.contains("4, 7"));
    assert!(
        startup_reply
            .spoken
            .contains("Quarantined 1 unreadable checkpoint")
    );
    assert_eq!(assistant.orb_hint().interrupted_jobs, 2);
    assert!(!assistant.orb_hint().working_ring);

    // Voice query "Recovery status" reports the same durable recovery summary.
    let asked = assistant.handle_utterance("Recovery status", &ctx).unwrap();
    assert_eq!(asked.reply.card, Card::Task);
    assert!(asked.reply.text.contains("Quarantined 1"));
}

#[test]
fn orb_and_painter_render_live_progress_and_preserve_orb_behavior_across_scales() {
    let backend = DeterministicTestBackend::new();
    let mut assistant = ContinuityAssistant::new(backend.clone());
    let ctx = demo_context();

    // Start two durable jobs and open the task list card.
    let s1 = assistant
        .handle_utterance("Start a durable job to inspect docs", &ctx)
        .unwrap();
    let id1 = s1.target_job.unwrap();
    let s2 = assistant
        .handle_utterance("Start a durable job to count files", &ctx)
        .unwrap();
    let id2 = s2.target_job.unwrap();
    let _ = assistant.poll_updates(&ctx);

    let mut list_reply = assistant
        .handle_utterance("Show durable jobs", &ctx)
        .unwrap()
        .reply;
    // The standard task board prints commands for a different ID namespace.
    // The job inventory uses a separate, non-interactive Facts card instead.
    let visible = |reply: &burnos::harness::Reply| {
        let View::Facts { rows, .. } = &reply.view else {
            panic!("expected facts")
        };
        rows.iter()
            .skip(1)
            .map(|(_, v)| v.clone())
            .collect::<Vec<_>>()
    };
    let ids = |reply: &burnos::harness::Reply| {
        visible(reply)
            .iter()
            .map(|v| v.split_whitespace().next().unwrap().parse::<u64>().unwrap())
            .collect::<Vec<_>>()
    };
    let initial_order = ids(&list_reply);
    assert_eq!(initial_order.len(), 2);
    backend.run_next_step(id1, None).unwrap();
    assistant.handle_utterance("Pause job 2", &ctx).unwrap();
    assistant.poll_updates(&ctx);
    assert!(assistant.refresh_visible_reply(&mut list_reply));
    assert!(list_reply.spoken.is_empty());
    assert_eq!(ids(&list_reply), initial_order);
    let rows = visible(&list_reply);
    assert!(
        rows.iter()
            .any(|r| r.starts_with(&id1.to_string()) && r.contains("33%"))
    );
    assert!(
        rows.iter()
            .any(|r| r.starts_with(&id2.to_string()) && r.contains("Paused"))
    );

    // Compose real BurnOS premultiplied BGRA frames through Painter + Orb across 1x/1.5x/2x.
    let mut painter = Painter::new().expect("system font available");
    let profile = Profile::default();
    let detail_reply = assistant
        .handle_utterance("Status of job 1", &ctx)
        .unwrap()
        .reply;

    let working_state = assistant.project_orb_state(OrbState::default());
    assert!(working_state.working);
    assert_eq!(recommended_frame_interval_ms(working_state), 16);

    for scale in [1.0f32, 1.5, 2.0] {
        let orb_height = painter
            .compose(working_state, 0.05, scale, &profile, None)
            .h;
        for reply in [&detail_reply, &list_reply] {
            let surface = painter.compose(working_state, 0.05, scale, &profile, Some(reply));
            assert_eq!(surface.pixels.len(), surface.w * surface.h);
            assert!(surface.h > orb_height);
            assert!(
                surface
                    .pixels
                    .iter()
                    .all(|p| p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]),
                "premultiplied BGRA invariant failed at scale {scale}"
            );
        }
    }

    // Stop precedence remains intact even while jobs are active.
    let stopped_state = assistant.project_orb_state(OrbState {
        stopped: true,
        ..OrbState::default()
    });
    assert!(stopped_state.stopped);
    assert!(!stopped_state.working);
    let mut orb = Orb::default();
    orb.update(stopped_state, 1.0);
    let px = orb.frame(210, false)[105 * 210 + 153];
    assert!(px[2] > px[0] + 50, "stop red precedence preserved");

    // Once active job cancels, orb returns to idle cadence (50 ms).
    let _ = assistant.handle_utterance("Cancel job 1", &ctx).unwrap();
    let idle_state = assistant.project_orb_state(OrbState::default());
    assert!(!idle_state.working);
    assert_eq!(recommended_frame_interval_ms(idle_state), 50);
}

#[test]
fn unrelated_burnos_commands_pass_through_and_secrets_are_blocked() {
    let backend = DeterministicTestBackend::new();
    let mut assistant = ContinuityAssistant::new(backend.clone());
    let ctx = demo_context();

    for passthrough in [
        "Check the build",
        "Check my memory connection",
        "Show settings",
        "Show voices",
        "Show models",
        "Read the output",
        "Read more",
        "Pause memory",
        "Resume memory",
        "Resume conversation two",
        "Stop everything",
        "Stop talking",
        "Cancel",
        "Cancel task one",
        "Do not cancel job 1",
        "She said pause job 2",
        "What is the weather in Portland?",
    ] {
        assert!(
            assistant.handle_utterance(passthrough, &ctx).is_none(),
            "must pass through unrelated phrase: {passthrough}"
        );
    }

    // Secret-bearing goals are refused before reaching the backend.
    let secret = assistant
        .handle_utterance(
            "Start a durable job to save sk-fictional-secret-12345678",
            &ctx,
        )
        .unwrap();
    assert_eq!(secret.reply.card, Card::Error);
    assert!(secret.reply.text.contains("without secrets"));
    assert_eq!(backend.start_calls(), 0);
}

#[test]
fn resume_approval_flow_handles_interrupted_to_awaiting_approval_transition() {
    let backend = DeterministicTestBackend::new();
    backend.set_faults(|f| f.transition_to_awaiting_approval_on_resume = true);
    let clock = FakeClock::new(1_700_000_000);
    let mut a = ContinuityAssistant::with_components(
        backend.clone(),
        Box::new(DefaultStepPlanner),
        Box::new(clock),
    );
    let ctx = demo_context();
    let req = StartJobRequest {
        goal: "Create synthetic report".into(),
        workspace_label: ctx.workspace_label.clone(),
        workspace_fingerprint: ctx.workspace_fingerprint.clone(),
        steps: vec![StepSpec {
            step_id: "write-1".into(),
            label: "Write synthetic-report.md".into(),
            effect_kind: EffectKind::WorkspaceMutation,
            effect_key: Some("write:synthetic-report.md:v1".into()),
            requires_approval: true,
            payload: serde_json::json!({
                "op": "write_file",
                "path": "synthetic-report.md",
                "from_prior_outputs": true
            }),
        }],
    };
    // Simulate a restarted checkpoint paused before a side-effecting step whose
    // backend transitions Interrupted -> AwaitingApproval on resume without approval.
    let id = JobId::new(10).unwrap();
    let mut cp = JobCheckpoint::initial(id, &req, 1_700_000_000).unwrap();
    cp.state = JobState::Interrupted;
    cp.interruption_reason = Some(InterruptionReason::ProcessRestart);
    cp.checkpoint_seq = 2;
    cp.steps[0].requires_approval = false; // Backend still enforces approval on actual mutations.
    backend.insert_checkpoint(cp);

    let turn = a.handle_utterance("Resume job 10", &ctx).unwrap();
    assert_eq!(turn.reply.card, Card::Approval);
    assert_eq!(turn.target_job, Some(id));
    assert!(turn.orb_hint.awaiting_approval);
    let review = turn.review.expect("desktop review returned");
    assert_eq!(review.checkpoint().state, JobState::AwaitingApproval);
    assert_eq!(review.step().step_id, "write-1");

    let approved = a.approve_reviewed_step(review, &ctx);
    assert_eq!(approved.reply.card, Card::Task);
    assert!(approved.orb_hint.working_ring);
    assert_eq!(
        backend
            .resume_calls()
            .last()
            .unwrap()
            .1
            .approved_step_id
            .as_deref(),
        Some("write-1")
    );
}

#[test]
fn in_memory_interrupting_event_at_same_checkpoint_seq_is_accepted_and_stale_running_rejected() {
    let backend = DeterministicTestBackend::new();
    let mut a = ContinuityAssistant::new(backend.clone());
    let ctx = demo_context();
    let id = a
        .handle_utterance("Start a durable job to inspect docs", &ctx)
        .unwrap()
        .target_job
        .unwrap();
    let _ = a.poll_updates(&ctx); // Started (seq 1, checkpoint_seq 1)

    let running = backend.job_status(id).unwrap();
    // Simulate backend setting in-memory Interrupting at the SAME checkpoint_seq before boundary commit.
    backend.push_raw_event(JobProgressEvent {
        job_id: id,
        attempt: running.attempt,
        seq: 2,
        timestamp_epoch_secs: running.updated_at_epoch_secs + 1,
        state: JobState::Interrupting,
        kind: ProgressEventKind::InterruptRequested,
        completed_steps: running.completed_steps,
        total_steps: running.total_steps,
        current_step_label: running.current_step_label.clone(),
        checkpoint_seq: running.checkpoint_seq,
        resumable: false,
        message: "Pausing after current step".into(),
    });
    let p1 = a.poll_updates(&ctx);
    assert_eq!(p1.accepted_events, 1);
    assert_eq!(
        a.presenter().cached_summary(id).unwrap().state,
        JobState::Interrupting
    );

    // A later-arriving Running event at the same checkpoint_seq must be rejected as stale.
    backend.push_raw_event(JobProgressEvent {
        job_id: id,
        attempt: running.attempt,
        seq: 3,
        timestamp_epoch_secs: running.updated_at_epoch_secs + 2,
        state: JobState::Running,
        kind: ProgressEventKind::StepStarted {
            step_index: 0,
            step_id: "list".into(),
        },
        completed_steps: running.completed_steps,
        total_steps: running.total_steps,
        current_step_label: running.current_step_label,
        checkpoint_seq: running.checkpoint_seq,
        resumable: false,
        message: "Stale running tick".into(),
    });
    let p2 = a.poll_updates(&ctx);
    assert_eq!(p2.accepted_events, 0);
    assert_eq!(p2.ignored_stale_events, 1);
    assert_eq!(
        a.presenter().cached_summary(id).unwrap().state,
        JobState::Interrupting
    );
}

#[test]
fn running_and_resumable_selectors_and_windows_trailing_dot_validation() {
    let backend = DeterministicTestBackend::new();
    let mut a = ContinuityAssistant::new(backend.clone());
    let ctx = demo_context();

    // Windows trailing-dot segments must be rejected by DefaultStepPlanner (both direct and via utterance).
    assert!(DefaultStepPlanner.plan("inspect docs/bad.", "fp").is_err());
    let bad = a
        .handle_utterance("Run a durable job to inspect docs./readme.md", &ctx)
        .unwrap();
    assert_eq!(bad.reply.card, Card::Error);
    assert_eq!(backend.start_calls(), 0);

    // Start via "run a durable job to ..." and target via "running job" & "resumable job".
    let started = a
        .handle_utterance("Run a durable job to inspect docs", &ctx)
        .unwrap();
    let id = started.target_job.unwrap();
    let paused = a.handle_utterance("Pause the running job", &ctx).unwrap();
    assert_eq!(paused.reply.card, Card::Task);
    assert_eq!(paused.target_job, Some(id));

    let resumed = a
        .handle_utterance("Resume the resumable job", &ctx)
        .unwrap();
    assert_eq!(resumed.reply.card, Card::Task);
    assert_eq!(resumed.target_job, Some(id));

    // List variants stay scoped and concise, noting total when more than 4 jobs exist.
    for n in 2..=5 {
        a.handle_utterance(&format!("Start a job to inspect item{n}"), &ctx)
            .unwrap();
    }
    let list = a.handle_utterance("List durable jobs", &ctx).unwrap();
    assert_eq!(list.reply.card, Card::Task);
    assert!(list.reply.spoken.contains("Showing 4 of 5 jobs"));
}

#[test]
fn voice_jobs_preserves_orb_hint_in_flight_and_clears_on_workspace_switch() {
    use burnos::continuity::assistant::{VoiceJobs, parse_command};
    use std::{
        sync::mpsc,
        time::{Duration, Instant},
    };
    struct Gate(mpsc::Sender<()>, Mutex<mpsc::Receiver<()>>);
    impl StepPlanner for Gate {
        fn plan(&self, goal: &str, fp: &str) -> ContractResult<Vec<StepSpec>> {
            self.0.send(()).unwrap();
            self.1
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
            DefaultStepPlanner.plan(goal, fp)
        }
    }
    let (entered, ready) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let backend = DeterministicTestBackend::new();
    let ctx = demo_context();
    let away = VoiceContext::for_fingerprint("Other", "other-fp");

    // Seed one running job in the active workspace before starting a gated control.
    let mut adapter = ContinuityAssistant::with_components(
        backend.clone(),
        Box::new(Gate(entered, Mutex::new(wait))),
        Box::new(FakeClock::new(1)),
    );
    let seeded = StartJobRequest {
        goal: "Inspect docs".into(),
        workspace_label: ctx.workspace_label.clone(),
        workspace_fingerprint: ctx.workspace_fingerprint.clone(),
        steps: DefaultStepPlanner
            .plan("inspect docs", &ctx.workspace_fingerprint)
            .unwrap(),
    };
    adapter.start_with_request(seeded);
    let mut voice = VoiceJobs::new(adapter).unwrap();
    assert!(voice.orb_hint().working_ring);
    assert!(voice.project_orb_state(OrbState::default()).working);

    // While a new control is blocked in planning, orb_hint stays flicker-free.
    voice
        .try_dispatch(
            parse_command("start a job to count files", None).unwrap(),
            &ctx,
        )
        .unwrap();
    ready.recv_timeout(Duration::from_secs(10)).unwrap();
    assert!(voice.is_busy());
    assert!(voice.try_poll_updates(&ctx).is_none());
    assert!(
        voice.orb_hint().working_ring,
        "orb working ring must not flicker while a control is in flight"
    );

    // Switching workspaces mid-flight immediately clears old workspace visuals and discards the reply.
    voice.on_workspace_switched(&away.workspace_fingerprint);
    assert!(!voice.orb_hint().working_ring);
    release.send(()).unwrap();
    let start = Instant::now();
    while voice.is_busy() {
        assert!(voice.try_finish().unwrap().is_none());
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::yield_now();
    }
    assert!(!voice.orb_hint().working_ring);
    assert!(voice.try_poll_updates(&away).is_some());
}
