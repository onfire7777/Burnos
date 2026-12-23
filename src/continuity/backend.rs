//! Durable agent job continuity backend for BurnOS 2.0.
//!
//! IDs are local to the continuity store, not the live harness task board.
//! Bind a reviewed root once and pass its WorkspaceBinding fingerprint to the caller.
//! The single-use approval field must come only from the desktop review owner.
//!
//! Implements `crate::continuity::ContinuityBackend` with:
//! - Real bounded workspace agent execution (`BurnosWorkspaceExecutor`) over BurnOS's existing
//!   Rust primitives (`tools::{resolve, read, list, search, clip, Edit}`, `OpenFolder`).
//! - Versioned, SHA-256-sealed, fsync'd, atomically replaced checkpoints safe on macOS & Windows.
//! - Startup recovery that cleans leftover `.partial` writes, transitions active jobs cleanly to
//!   `Interrupted` (`InterruptionReason::ProcessRestart`), preserves terminal/interrupted states,
//!   and quarantines corrupt or schema-incompatible checkpoints without crashing startup.
//! - Cooperative interruption at safe step boundaries, terminal cancellation, and safe resume
//!   without silently repeating committed side effects.
//! - Zero unnecessary approval prompts for ordinary lifecycle controls while preserving explicit
//!   transient approval boundaries (`AwaitingApproval` + `ResumeJobRequest::approved_step_id`).

mod executor;
mod storage;

pub use executor::workspace_audit_plan;
use executor::{
    BurnosWorkspaceExecutor, Review, ReviewedAction, StepExecutionContext, StepExecutionError,
    StepExecutionOutput, StepExecutor, safe_plan,
};
#[cfg(test)]
use storage::StorageFaultMode;
mod worker;
use worker::{commit_step, fail, run_job_worker, save};

use crate::{
    continuity::contract::{
        AttemptId, CompletedStep, ContinuityBackend, ContinuityError, ContractResult,
        ControlDisposition, ControlOutcome, InterruptionReason, JobCheckpoint, JobId,
        JobListFilter, JobProgressEvent, JobState, JobSummary, MAX_SUMMARY_BYTES,
        ProgressEventKind, RecoveryReport, ResumeJobRequest, StartJobRequest, validate_transition,
    },
    platform::folders::OpenFolder,
    store::now,
    tools::clip,
};
use executor::{bounded_evidence, contains_sensitive_material};
use std::{
    collections::{BTreeMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use storage::{CheckpointStore, FaultController};

/// Configuration knobs for `DurableContinuityBackend`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendConfig {
    /// Maximum number of concurrently active jobs (`Queued | Running | Interrupting | AwaitingApproval`).
    /// Defaults to `4` to align with BurnOS's existing bounded background worker slots.
    pub max_active_jobs: usize,
    /// Optional bounded step quantum per execution attempt. When reached with steps remaining,
    /// the job pauses cleanly with `InterruptionReason::BudgetBoundary`.
    pub max_steps_per_attempt: Option<u32>,
    /// Maximum number of unpolled events buffered in memory before oldest non-milestone ticks drop.
    pub max_pending_events: usize,
}

impl Default for BackendConfig {
    fn default() -> Self {
        Self {
            max_active_jobs: 4,
            max_steps_per_attempt: None,
            max_pending_events: 4096,
        }
    }
}

/// Verified workspace directory registration returned by `DurableContinuityBackend::register_workspace`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceBinding {
    pub label: String,
    pub fingerprint: String,
    pub canonical_path: PathBuf,
}

/// Include volume and native file identity, not just the normalized path. Recreating
/// a directory at the same path must not inherit the old project's jobs.
pub fn workspace_fingerprint(path: &Path) -> ContractResult<String> {
    let folder = OpenFolder::open(path).map_err(|_| invalid("Choose a local project folder."))?;
    fingerprint(&folder)
}

fn invalid(reason: &str) -> ContinuityError {
    ContinuityError::InvalidRequest(reason.into())
}

fn fingerprint(folder: &OpenFolder) -> ContractResult<String> {
    serde_json::to_vec(&folder.folder)
        .map(|identity| crate::hash_bytes(&identity))
        .map_err(|_| invalid("Cannot identify the selected workspace."))
}

fn bind(profile: &Path, path: &Path) -> ContractResult<(WorkspaceBinding, OpenFolder)> {
    let open = OpenFolder::open(path).map_err(|_| invalid("Choose a local project folder."))?;
    let canonical_path = open.folder.path.clone();
    if profile.starts_with(&canonical_path)
        || (canonical_path.starts_with(profile)
            && !canonical_path.starts_with(profile.join("workspace")))
    {
        return Err(invalid("Project must not include BurnOS profile data."));
    }
    Ok((
        WorkspaceBinding {
            label: open.folder.label(),
            fingerprint: fingerprint(&open)?,
            canonical_path,
        },
        open,
    ))
}

#[derive(Default)]
struct Control {
    review: Option<(Instant, Review)>,
    // Bounded, process-local idempotency window. Never persist approval requests.
    requests: VecDeque<String>,
}

#[derive(Clone)]
struct AttemptSignals {
    attempt: AttemptId,
    interrupt: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
}

impl AttemptSignals {
    fn new(attempt: AttemptId) -> Self {
        Self {
            attempt,
            interrupt: Arc::new(AtomicBool::new(false)),
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }
}

struct JobRuntime {
    /// Serializes state transitions & on-disk checkpoint writes for THIS job only.
    /// Lock ordering invariant: ALWAYS acquire `job.control_lock` BEFORE `shared.state`.
    control_lock: Mutex<Control>,
}

struct JobEntry {
    checkpoint: JobCheckpoint,
    runtime: Arc<JobRuntime>,
    signals: Option<AttemptSignals>,
    event_seq: u64,
}

struct SharedState {
    jobs: BTreeMap<JobId, JobEntry>,
    next_job_id: u64,
    reserved_active: usize,
    events: VecDeque<JobProgressEvent>,
    workspaces: BTreeMap<String, OpenFolder>,
    default_workspace: Option<WorkspaceBinding>,
}

impl SharedState {
    fn active_count(&self) -> usize {
        self.jobs
            .values()
            .filter(|entry| entry.checkpoint.state.is_active())
            .count()
            + self.reserved_active
    }

    fn push_event(&mut self, event: JobProgressEvent, max_pending: usize) {
        if self.events.len() >= max_pending {
            // Prefer dropping oldest non-milestone tick before dropping milestone events.
            if let Some(pos) = self
                .events
                .iter()
                .position(|ev| !ev.kind.speak_by_default())
            {
                self.events.remove(pos);
            } else {
                self.events.pop_front();
            }
        }
        self.events.push_back(event);
    }

    fn emit_for_entry(
        &mut self,
        job_id: JobId,
        kind: ProgressEventKind,
        message: String,
        max_pending: usize,
    ) {
        let Some(entry) = self.jobs.get_mut(&job_id) else {
            return;
        };
        // Reserve eight sequence numbers per checkpoint (at most four emissions).
        // The first post-restart event thus sorts after even an unpolled old step.
        entry.event_seq = (entry.event_seq + 1).max(entry.checkpoint.checkpoint_seq * 8);
        let cp = &entry.checkpoint;
        let event = JobProgressEvent {
            job_id: cp.job_id,
            attempt: cp.attempt,
            seq: entry.event_seq,
            timestamp_epoch_secs: now(),
            state: cp.state,
            kind,
            completed_steps: cp.completed_steps.len() as u32,
            total_steps: cp.steps.len() as u32,
            current_step_label: cp.next_pending_step().map(|(_, s)| s.label.clone()),
            checkpoint_seq: cp.checkpoint_seq,
            resumable: can_resume(cp),
            message: clip(&message, MAX_SUMMARY_BYTES),
        };
        self.push_event(event, max_pending);
    }
}

struct BackendCore {
    store: CheckpointStore,
    config: BackendConfig,
    executor: Arc<dyn StepExecutor>,
    #[cfg(test)]
    faults: Arc<FaultController>,
    mutation: Mutex<()>,
    recovery_report: RecoveryReport,
    cleaned_partials: usize,
    shutting_down: Arc<AtomicBool>,
    state: Mutex<SharedState>,
    state_changed: Condvar,
}

impl BackendCore {
    fn lock_state(&self) -> std::sync::MutexGuard<'_, SharedState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn notify_state_change(&self) {
        self.state_changed.notify_all();
    }

    fn job_runtime(&self, job_id: JobId) -> ContractResult<Arc<JobRuntime>> {
        let state = self.lock_state();
        state
            .jobs
            .get(&job_id)
            .map(|entry| entry.runtime.clone())
            .ok_or(ContinuityError::JobNotFound(job_id))
    }

    fn resolve_workspace_handle(&self, fingerprint: &str) -> Option<OpenFolder> {
        let state = self.lock_state();
        state.workspaces.get(fingerprint).cloned()
    }
}

/// Asynchronous, single-profile continuity service. Share through `Arc` as needed.
pub struct DurableContinuityBackend {
    core: Arc<BackendCore>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

impl Drop for DurableContinuityBackend {
    fn drop(&mut self) {
        self.core.shutting_down.store(true, Ordering::Release);
        {
            let state = self.core.lock_state();
            for entry in state.jobs.values() {
                if let Some(signals) = &entry.signals {
                    signals.cancel.store(true, Ordering::Release);
                }
            }
        }
        self.core.notify_state_change();
        let handles = {
            let mut guard = self.workers.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        for handle in handles {
            let _ = handle.join();
        }
    }
}

impl DurableContinuityBackend {
    /// Open a durable continuity backend backed by `BurnosWorkspaceExecutor` with default config.
    pub fn open(
        profile_dir: impl AsRef<Path>,
        workspace_dir: impl AsRef<Path>,
    ) -> ContractResult<Self> {
        Self::open_with_config(profile_dir, workspace_dir, BackendConfig::default())
    }

    /// Open a durable continuity backend backed by `BurnosWorkspaceExecutor` with custom config.
    pub fn open_with_config(
        profile_dir: impl AsRef<Path>,
        workspace_dir: impl AsRef<Path>,
        config: BackendConfig,
    ) -> ContractResult<Self> {
        Self::open_with_executor(
            profile_dir,
            Some(workspace_dir.as_ref()),
            config,
            Arc::new(BurnosWorkspaceExecutor),
        )
    }

    /// Open a durable continuity backend with an explicit `StepExecutor` (real or custom).
    fn open_with_executor(
        profile_dir: impl AsRef<Path>,
        workspace_dir: Option<&Path>,
        config: BackendConfig,
        executor: Arc<dyn StepExecutor>,
    ) -> ContractResult<Self> {
        if !(1..=4).contains(&config.max_active_jobs) || config.max_steps_per_attempt == Some(0) {
            return Err(ContinuityError::InvalidRequest(
                "Choose 1..=4 active jobs and a positive step budget.".into(),
            ));
        }
        if config.max_pending_events == 0 {
            return Err(ContinuityError::InvalidRequest(
                "max_pending_events must be at least 1.".into(),
            ));
        }

        let faults = Arc::new(FaultController::default());
        let (store, scan) = CheckpointStore::open(profile_dir.as_ref(), faults.clone())?;

        let mut workspaces = BTreeMap::new();
        let mut default_workspace = None;
        if let Some(ws) = workspace_dir {
            let (binding, open) = bind(store.profile_dir(), ws)?;
            workspaces.insert(binding.fingerprint.clone(), open);
            default_workspace = Some(binding);
        }

        let mut report = RecoveryReport {
            recovered_interrupted: Vec::new(),
            loaded_intact: Vec::new(),
            quarantined: scan.quarantined,
        };
        let mut jobs = BTreeMap::new();
        let mut startup_events = Vec::new();

        for (job_id, mut cp) in scan.checkpoints {
            if cp.state.is_active() {
                let prior_state = cp.state;
                validate_transition(job_id, prior_state, JobState::Interrupted, "recover")?;
                cp.state = JobState::Interrupted;
                cp.interruption_reason = Some(InterruptionReason::ProcessRestart);
                cp.checkpoint_seq = cp.checkpoint_seq.saturating_add(1);
                cp.updated_at_epoch_secs = now();
                cp.last_progress_message = if unresolved_effect(&cp).is_some() {
                    "A change may have run. Verify the workspace; replay is blocked.".into()
                } else if prior_state == JobState::AwaitingApproval {
                    "Approval closed on restart. Resume to confirm again.".into()
                } else {
                    format!(
                        "Recovered after restart ({}/{} steps complete).",
                        cp.completed_steps.len(),
                        cp.steps.len()
                    )
                };
                store.write_checkpoint(&cp)?;
                report.recovered_interrupted.push(job_id);
                startup_events.push((
                    job_id,
                    ProgressEventKind::Recovered { prior_state },
                    cp.last_progress_message.clone(),
                ));
            } else {
                report.loaded_intact.push(job_id);
            }

            jobs.insert(
                job_id,
                JobEntry {
                    checkpoint: cp,
                    runtime: Arc::new(JobRuntime {
                        control_lock: Mutex::default(),
                    }),
                    signals: None,
                    event_seq: 0,
                },
            );
        }

        let mut shared = SharedState {
            jobs,
            next_job_id: scan.highest_seen_id.saturating_add(1).max(1),
            reserved_active: 0,
            events: VecDeque::new(),
            workspaces,
            default_workspace,
        };
        for (job_id, kind, msg) in startup_events {
            shared.emit_for_entry(job_id, kind, msg, config.max_pending_events);
        }

        let core = Arc::new(BackendCore {
            store,
            config,
            executor,
            #[cfg(test)]
            faults,
            mutation: Mutex::new(()),
            recovery_report: report,
            cleaned_partials: scan.cleaned_partials,
            shutting_down: Arc::new(AtomicBool::new(false)),
            state: Mutex::new(shared),
            state_changed: Condvar::new(),
        });

        Ok(Self {
            core,
            workers: Mutex::new(Vec::new()),
        })
    }

    /// Register an additional verified local workspace directory for bounded execution.
    pub fn register_workspace(&self, path: impl AsRef<Path>) -> ContractResult<WorkspaceBinding> {
        let (binding, open) = bind(self.profile_dir(), path.as_ref())?;
        self.core
            .lock_state()
            .workspaces
            .insert(binding.fingerprint.clone(), open);
        Ok(binding)
    }

    /// Return the default registered workspace binding, if configured at open time.
    pub fn default_workspace_binding(&self) -> Option<WorkspaceBinding> {
        self.core.lock_state().default_workspace.clone()
    }

    /// Return the canonical profile root directory used for continuity storage.
    pub fn profile_dir(&self) -> &Path {
        self.core.store.profile_dir()
    }

    /// Number of leftover `.partial` temporary write files cleaned during startup recovery.
    pub fn cleaned_partial_files(&self) -> usize {
        self.core.cleaned_partials
    }

    /// Configure deterministic storage fault injection (primarily for persistence-failure testing).
    #[cfg(test)]
    fn inject_storage_fault(&self, mode: StorageFaultMode) {
        self.core.faults.set_mode(mode);
    }

    /// Block deterministically on the backend `Condvar` until `predicate(job.state)` holds
    /// or `timeout` elapses. Useful for tests and synchronous CLI harnesses without sleep polling.
    pub fn wait_for_state(
        &self,
        job_id: JobId,
        predicate: impl Fn(JobState) -> bool,
        timeout: Duration,
    ) -> ContractResult<JobSummary> {
        let deadline = Instant::now() + timeout;
        let mut state = self.core.lock_state();
        loop {
            let summary = state
                .jobs
                .get(&job_id)
                .map(|entry| summary(&entry.checkpoint))
                .ok_or(ContinuityError::JobNotFound(job_id))?;
            if predicate(summary.state) {
                return Ok(summary);
            }
            let now_instant = Instant::now();
            if now_instant >= deadline {
                return Err(ContinuityError::ExecutionFailure {
                    detail: format!(
                        "Timed out waiting for job {job_id} state transition (last state: {}).",
                        summary.state.label()
                    ),
                });
            }
            let remaining = deadline - now_instant;
            let (guard, _) = self
                .core
                .state_changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(|e| e.into_inner());
            state = guard;
        }
    }

    /// Block deterministically until the job reaches a non-running state
    /// (`Interrupted`, `AwaitingApproval`, `Cancelled`, `Completed`, or `Failed`).
    pub fn wait_for_idle(&self, job_id: JobId, timeout: Duration) -> ContractResult<JobSummary> {
        self.wait_for_state(
            job_id,
            |s| {
                matches!(
                    s,
                    JobState::Interrupted
                        | JobState::AwaitingApproval
                        | JobState::Cancelled
                        | JobState::Completed
                        | JobState::Failed
                )
            },
            timeout,
        )
    }

    // Caller holds this job's control lock. Never wait for the worker here.
    fn spawn_worker(
        &self,
        job_id: JobId,
        signals: AttemptSignals,
        approved_read: bool,
        done: u32,
    ) -> ContractResult<()> {
        let core = self.core.clone();
        let attempt = signals.attempt;
        let worker = thread::Builder::new()
            .name(format!("continuity-{job_id}-{attempt}"))
            .spawn(move || run_job_worker(&core, job_id, signals, approved_read, done));
        let Ok(handle) = worker else {
            fail(
                &self.core,
                self.core.snapshot(job_id),
                "Could not start job worker.",
            )?;
            return Err(ContinuityError::ExecutionFailure {
                detail: "Could not start job worker.".into(),
            });
        };
        let mut workers = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        workers.retain(|h| !h.is_finished());
        workers.push(handle);
        Ok(())
    }

    fn stop(&self, id: JobId, cancel: bool) -> ContractResult<ControlOutcome> {
        let runtime = self.core.job_runtime(id)?;
        let mut control = runtime
            .control_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut cp = self.core.snapshot(id);
        let state = cp.state;
        if (cancel && state == JobState::Cancelled)
            || (!cancel && matches!(state, JobState::Interrupting | JobState::Interrupted))
        {
            return Ok(outcome(&cp, ControlDisposition::AlreadyInState, 0));
        }
        let (next, kind, msg, disposition) = if cancel {
            (
                JobState::Cancelled,
                ProgressEventKind::Cancelled,
                "Cancelled by request.",
                ControlDisposition::Applied,
            )
        } else if state == JobState::Running {
            (
                JobState::Interrupting,
                ProgressEventKind::InterruptRequested,
                "Pausing at the next safe boundary.",
                ControlDisposition::PendingBoundary,
            )
        } else {
            (
                JobState::Interrupted,
                ProgressEventKind::Interrupted {
                    reason: InterruptionReason::UserRequested,
                },
                "Paused by request.",
                ControlDisposition::Applied,
            )
        };
        validate_transition(id, state, next, if cancel { "cancel" } else { "interrupt" })?;
        cp.state = next;
        cp.interruption_reason =
            (next == JobState::Interrupted).then_some(InterruptionReason::UserRequested);
        cp.last_progress_message = msg.into();
        advance(&mut cp);
        // No stop is acknowledged, nor is a live review consumed, until durable.
        self.core.store.write_checkpoint(&cp)?;
        control.review = None;
        let mut shared = self.core.lock_state();
        if let Some(sig) = &shared.jobs[&id].signals {
            if cancel {
                sig.cancel.store(true, Ordering::Release);
            }
            sig.interrupt.store(true, Ordering::Release);
        }
        self.core.publish(&mut shared, &cp, kind);
        Ok(outcome(&cp, disposition, 0))
    }
}

fn outcome(
    cp: &JobCheckpoint,
    disposition: ControlDisposition,
    skipped_completed_steps: u32,
) -> ControlOutcome {
    ControlOutcome {
        disposition,
        summary: summary(cp),
        skipped_completed_steps,
        message: cp.last_progress_message.clone(),
    }
}

fn advance(cp: &mut JobCheckpoint) {
    cp.checkpoint_seq += 1;
    cp.updated_at_epoch_secs = now();
}

// A reserved key without a receipt means the effect's outcome is unknown, not
// that it succeeded. Do not infer success or retry from current file contents.
fn unresolved_effect(cp: &JobCheckpoint) -> Option<&str> {
    let (_, step) = cp.next_pending_step()?;
    step.effect_key
        .as_deref()
        .filter(|key| cp.is_effect_committed(key))
}

// The contract knows about lifecycle states but not this executor's replay
// fence. Keep an uncertain outcome visible, without offering a doomed resume.
fn can_resume(cp: &JobCheckpoint) -> bool {
    cp.state.is_resumable() && unresolved_effect(cp).is_none()
}

fn summary(cp: &JobCheckpoint) -> JobSummary {
    JobSummary {
        resumable: can_resume(cp),
        ..cp.summary()
    }
}

impl BackendCore {
    // Entries are never removed while the service is open. Caller has obtained a job runtime.
    fn snapshot(&self, id: JobId) -> JobCheckpoint {
        self.lock_state().jobs[&id].checkpoint.clone()
    }

    fn publish(&self, state: &mut SharedState, cp: &JobCheckpoint, kind: ProgressEventKind) {
        let entry = state.jobs.get_mut(&cp.job_id).expect("registered job");
        entry.checkpoint = cp.clone();
        if !matches!(
            cp.state,
            JobState::Running | JobState::Queued | JobState::Interrupting
        ) {
            entry.signals = None;
        }
        state.emit_for_entry(
            cp.job_id,
            kind,
            cp.last_progress_message.clone(),
            self.config.max_pending_events,
        );
        self.notify_state_change();
    }
}

impl ContinuityBackend for DurableContinuityBackend {
    fn start_job(&self, req: StartJobRequest) -> ContractResult<JobSummary> {
        req.validate()?;
        if !safe_plan(&req.goal, &req.workspace_label, &req.steps) {
            return Err(invalid(
                "Provide a bounded workspace plan without sensitive fields.",
            ));
        }
        self.core
            .resolve_workspace_handle(&req.workspace_fingerprint)
            .ok_or_else(|| invalid("Select the job's project first."))?
            .verify()
            .map_err(|_| invalid("The project changed."))?;
        let id = {
            let mut state = self.core.lock_state();
            if state.active_count() >= self.core.config.max_active_jobs {
                return Err(ContinuityError::CapacityExceeded {
                    max_active: self.core.config.max_active_jobs,
                });
            }
            if state.jobs.len() + state.reserved_active >= 100 {
                return Err(invalid("Continuity job history is full."));
            }
            let id = JobId::new(state.next_job_id)?;
            state.next_job_id = state
                .next_job_id
                .checked_add(1)
                .ok_or_else(|| invalid("Job IDs exhausted."))?;
            state.reserved_active += 1;
            id
        };
        let initial = JobCheckpoint::initial(id, &req, now()).and_then(|cp| {
            // Leave ample space for receipts, escaped summaries and checkpoint growth.
            if super::CheckpointEnvelope::seal(&cp)?.to_json_bytes()?.len()
                > super::MAX_CHECKPOINT_BYTES / 4
            {
                return Err(invalid("Plan too large for durable results."));
            }
            self.core.store.write_checkpoint(&cp)?;
            Ok(cp)
        });
        let runtime = Arc::new(JobRuntime {
            control_lock: Mutex::default(),
        });
        let _guard = runtime
            .control_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut shared = self.core.lock_state();
        shared.reserved_active -= 1;
        let cp = initial?;
        let signals = AttemptSignals::new(cp.attempt);
        shared.jobs.insert(
            id,
            JobEntry {
                checkpoint: cp.clone(),
                runtime: runtime.clone(),
                signals: Some(signals.clone()),
                event_seq: 0,
            },
        );
        shared.emit_for_entry(
            id,
            ProgressEventKind::Started,
            format!("Started job {id}: {}", clip(&cp.goal, 120)),
            self.core.config.max_pending_events,
        );
        drop(shared);
        self.core.notify_state_change();
        self.spawn_worker(id, signals, false, 0)?;
        Ok(summary(&cp))
    }

    fn job_status(&self, job_id: JobId) -> ContractResult<JobSummary> {
        let state = self.core.lock_state();
        state
            .jobs
            .get(&job_id)
            .map(|entry| summary(&entry.checkpoint))
            .ok_or(ContinuityError::JobNotFound(job_id))
    }

    fn load_checkpoint(&self, job_id: JobId) -> ContractResult<JobCheckpoint> {
        // Hold per-job lock if this job is known so we don't race against an in-flight rename,
        // while always validating bytes directly from disk.
        let runtime = {
            let state = self.core.lock_state();
            state.jobs.get(&job_id).map(|e| e.runtime.clone())
        };
        let _guard = runtime
            .as_ref()
            .map(|r| r.control_lock.lock().unwrap_or_else(|e| e.into_inner()));
        self.core.store.read_checkpoint(job_id)
    }

    fn list_jobs(&self, filter: JobListFilter) -> ContractResult<Vec<JobSummary>> {
        let state = self.core.lock_state();
        let mut results = Vec::new();
        for entry in state.jobs.values() {
            let cp = &entry.checkpoint;
            if filter.only_active && !cp.state.is_active() {
                continue;
            }
            if filter.only_resumable && !can_resume(cp) {
                continue;
            }
            if let Some(fp) = &filter.workspace_fingerprint
                && &cp.workspace_fingerprint != fp
            {
                continue;
            }
            results.push(summary(cp));
        }
        Ok(results)
    }

    fn interrupt_job(&self, id: JobId) -> ContractResult<ControlOutcome> {
        self.stop(id, false)
    }
    fn cancel_job(&self, id: JobId) -> ContractResult<ControlOutcome> {
        self.stop(id, true)
    }

    fn resume_job(&self, id: JobId, req: ResumeJobRequest) -> ContractResult<ControlOutcome> {
        let core = &self.core;
        let runtime = core.job_runtime(id)?;
        let mut control = runtime
            .control_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut cp = core.snapshot(id);
        let state = cp.state;
        let not_resumable = || ContinuityError::NotResumable { job_id: id, state };
        if state.is_terminal() {
            return Err(not_resumable());
        }
        let folder = core
            .resolve_workspace_handle(&cp.workspace_fingerprint)
            .filter(|w| {
                req.current_workspace_fingerprint == cp.workspace_fingerprint && w.verify().is_ok()
            })
            .ok_or_else(|| ContinuityError::WorkspaceMismatch {
                job_id: id,
                expected: cp.workspace_fingerprint.clone(),
                actual: req.current_workspace_fingerprint.clone(),
            })?;
        let skipped = cp.next_step_index;
        if let Some(key) = &req.request_id {
            if key.trim().is_empty() || key.len() > 128 {
                return Err(invalid("Invalid resume request ID."));
            }
            if control.requests.contains(key) {
                return Ok(outcome(&cp, ControlDisposition::AlreadyInState, skipped));
            }
        }
        if !matches!(state, JobState::Interrupted | JobState::AwaitingApproval) {
            return Err(not_resumable());
        }
        if core.store.read_checkpoint(id)? != cp {
            return Err(ContinuityError::ConcurrentConflict {
                job_id: id,
                detail: "The saved checkpoint changed. Reopen the profile.".into(),
            });
        }
        if let Some(key) = unresolved_effect(&cp) {
            return Err(ContinuityError::DuplicateEffectPrevented {
                job_id: id,
                effect_key: key.into(),
            });
        }
        let approving = state == JobState::AwaitingApproval;
        if approving {
            let (created, review) = control.review.as_ref().ok_or_else(not_resumable)?;
            let (_, step) = cp.next_pending_step().ok_or_else(not_resumable)?;
            if created.elapsed() >= Duration::from_secs(30) {
                cp.state = JobState::Interrupted;
                cp.interruption_reason = Some(InterruptionReason::ApprovalBoundary);
                cp.last_progress_message = "Review expired. Resume for a new review.".into();
                save(
                    core,
                    &mut cp,
                    ProgressEventKind::Interrupted {
                        reason: InterruptionReason::ApprovalBoundary,
                    },
                )?;
                control.review = None;
                return Ok(outcome(&cp, ControlDisposition::Applied, 0));
            }
            if req.approved_step_id.as_deref() != Some(&step.step_id) {
                return Err(ContinuityError::ApprovalRequired {
                    job_id: id,
                    step_id: step.step_id.clone(),
                    summary: review.preview.clone(),
                });
            }
            // Durable replay fence BEFORE entering the owner-side effect. This
            // transition does not persist approval data or grant a later step.
            if step.effect_kind.has_side_effect() {
                cp.committed_effect_keys
                    .push(step.effect_key.clone().expect("validated effect key"));
            }
        } else if req.approved_step_id.is_some() {
            return Err(not_resumable()); // a stale confirmation is not a resume
        }
        cp.state = if approving {
            JobState::Running
        } else {
            JobState::Queued
        };
        validate_transition(id, state, cp.state, "resume")?;
        cp.attempt = cp.attempt.next()?;
        cp.interruption_reason = None;
        cp.last_progress_message = format!(
            "Resumed job {id} at step {} of {} ({skipped} preserved).",
            skipped + 1,
            cp.steps.len()
        );
        advance(&mut cp);
        if !approving {
            let mut shared = core.lock_state();
            if shared.active_count() >= core.config.max_active_jobs {
                return Err(ContinuityError::CapacityExceeded {
                    max_active: core.config.max_active_jobs,
                });
            }
            shared.reserved_active += 1;
        }
        let persisted = core.store.write_checkpoint(&cp);
        let signals = AttemptSignals::new(cp.attempt);
        {
            let mut shared = core.lock_state();
            if !approving {
                shared.reserved_active -= 1;
            }
            persisted?;
            if let Some(key) = req.request_id {
                if control.requests.len() == 128 {
                    control.requests.pop_front();
                }
                control.requests.push_back(key);
            }
            shared.jobs.get_mut(&id).unwrap().signals = Some(signals.clone());
            core.publish(
                &mut shared,
                &cp,
                ProgressEventKind::Resumed {
                    from_step_index: skipped,
                    skipped_completed_steps: skipped,
                },
            );
        }
        let mut approved_read = false;
        if let Some((_, review)) = control.review.take() {
            match review.action {
                ReviewedAction::Read => approved_read = true,
                change => {
                    // Serialize bounded owner edits; cancellation either precedes approval
                    // or observes the committed receipt. Never hold the shared state lock here.
                    let _mutation = core.mutation.lock().unwrap_or_else(|e| e.into_inner());
                    match change.apply(&folder) {
                        Ok(result) => {
                            commit_step(core, &mut cp, result, 1, false)?;
                        }
                        Err(_) => {
                            fail(
                                core,
                                cp,
                                "Reviewed change could not be verified. Check the project before retrying.",
                            )?;
                            return Err(ContinuityError::ExecutionFailure {
                                detail: "Reviewed change could not be verified.".into(),
                            });
                        }
                    }
                }
            }
        }
        if cp.state.is_active() {
            self.spawn_worker(id, signals, approved_read, cp.next_step_index - skipped)?;
        }
        Ok(outcome(&cp, ControlDisposition::Applied, skipped))
    }

    fn poll_events(&self) -> Vec<JobProgressEvent> {
        let mut state = self.core.lock_state();
        state.events.drain(..).collect()
    }

    fn recovery_report(&self) -> RecoveryReport {
        self.core.recovery_report.clone()
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod smoke {
    use super::*;
    use crate::continuity::contract::{EffectKind, StepSpec};
    use std::fs;

    #[test]
    fn backend_unit_smoke_roundtrip_and_sensitive_filter() {
        assert!(contains_sensitive_material(
            "my api key is sk-abcdef1234567890"
        ));
        assert!(contains_sensitive_material("-----BEGIN PRIVATE KEY-----"));
        assert!(!contains_sensitive_material(
            "Completed 3 of 4 workspace audit steps."
        ));

        let dir = crate::store::fixture();
        let profile = dir.join("profile");
        let workspace = dir.join("workspace");
        fs::create_dir_all(&profile).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        fs::write(
            workspace.join("readme.md"),
            "BurnOS continuity smoke fixture\n",
        )
        .unwrap();

        let backend = DurableContinuityBackend::open(&profile, &workspace).unwrap();
        let binding = backend.default_workspace_binding().unwrap();
        let req = StartJobRequest {
            goal: "Count files in fixture".into(),
            workspace_label: binding.label,
            workspace_fingerprint: binding.fingerprint,
            steps: vec![StepSpec {
                step_id: "count".into(),
                label: "Count files".into(),
                effect_kind: EffectKind::ReadOnly,
                effect_key: None,
                requires_approval: false,
                payload: serde_json::json!({"op": "count", "path": ""}),
            }],
        };
        let started = backend.start_job(req).unwrap();
        let done = backend
            .wait_for_idle(started.job_id, Duration::from_secs(5))
            .unwrap();
        assert_eq!(done.state, JobState::Completed);
        assert!(
            done.result_summary
                .as_deref()
                .unwrap_or_default()
                .contains("1 file(s)")
        );
        let cp = backend.load_checkpoint(started.job_id).unwrap();
        assert_eq!(cp.state, JobState::Completed);
        drop(backend);
        let _ = fs::remove_dir_all(&dir);
    }
}
