//! Durable-job capability. Call after the normal wake, input, dictation, privacy and
//! foreground-review gates. Only the explicit `job` namespace belongs here. Task,
//! agent, bare stop/cancel and confirmation phrases stay with the harness.
//!
//! `dispatch`, recovery and desktop authorization are control-worker operations:
//! they may touch disk. `VoiceJobs` keeps these off the audio and render paths.
//! The backend owns execution. No step is run, joined or retried here.

use super::{
    ContinuityBackend, ContinuityError as Error, ContractResult, ControlDisposition,
    ControlOutcome, EffectKind, JobCheckpoint, JobId, JobListFilter, JobSelector, JobState,
    JobSummary, OrbContinuityHint, ResumeJobRequest, StartJobRequest, StepSpec,
    backend::{BackendConfig, DurableContinuityBackend, WorkspaceBinding},
    normalize_workspace_fingerprint,
    present::{self, ContinuityPresenter},
    select_job,
};
use crate::{
    commands,
    harness::{Card, Reply},
    orb,
    tools::{normal, number},
};
use serde_json::json;
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    time::Instant,
};

pub const APPROVAL_TTL_SECS: u64 = 30;

pub trait ContinuityClock: Send + Sync {
    fn now_secs(&self) -> u64;
}
struct Clock(Instant);
impl ContinuityClock for Clock {
    fn now_secs(&self) -> u64 {
        self.0.elapsed().as_secs()
    }
}

/// Capability callers may supply their authorized, bounded agent planner instead.
pub trait StepPlanner: Send + Sync {
    fn plan(&self, goal: &str, workspace_fingerprint: &str) -> ContractResult<Vec<StepSpec>>;
}

/// The local fallback only understands inventory and single-file inspections.
/// Never infer an effect from free text, or claim to have planned a different goal.
pub struct DefaultStepPlanner;
impl StepPlanner for DefaultStepPlanner {
    fn plan(&self, goal: &str, _: &str) -> ContractResult<Vec<StepSpec>> {
        let invalid = || {
            Error::InvalidRequest(
                "Try ‘start a job to count files’ or ‘start a job to inspect docs’.".into(),
            )
        };
        let goal = goal.trim();
        let folded = goal.to_ascii_lowercase();
        let (path, file) = match folded.as_str() {
            "audit workspace"
            | "inspect workspace"
            | "inspect the project"
            | "count files"
            | "list files" => ("", false),
            _ => {
                let prefix = [
                    "count files in ",
                    "list files in ",
                    "inspect ",
                    "audit ",
                    "read ",
                ]
                .into_iter()
                .find(|prefix| folded.starts_with(prefix))
                .ok_or_else(invalid)?;
                let path = &goal[prefix.len()..];
                if path.len() > 180
                    || path.split('/').any(|s| {
                        s.is_empty()
                            || s.starts_with('.')
                            || s.ends_with('.')
                            || !s
                                .chars()
                                .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.'))
                    })
                {
                    return Err(invalid());
                }
                let file = prefix == "read "
                    || (!prefix.ends_with("in ")
                        && path.rsplit('/').next().is_some_and(|n| n.contains('.')));
                (path, file)
            }
        };
        let step = |id: &str, label: &str, payload| StepSpec {
            step_id: id.into(),
            label: label.into(),
            payload,
            effect_kind: if id == "summary" {
                EffectKind::Synthesis
            } else {
                EffectKind::ReadOnly
            },
            effect_key: None,
            requires_approval: false,
        };
        let mut steps = if file {
            vec![step(
                "read",
                &format!("Read {path}"),
                json!({"op":"read","path":path}),
            )]
        } else {
            vec![
                step("list", "List files", json!({"op":"list","path":path})),
                step(
                    "count",
                    "Count files and folders",
                    json!({"op":"count","path":path}),
                ),
            ]
        };
        steps.push(step(
            "summary",
            "Summarize results",
            json!({"op":"summarize"}),
        ));
        Ok(steps)
    }
}

/// Active voice and workspace context passed into continuity command dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceContext {
    pub workspace_label: String,
    pub workspace_fingerprint: String,
    pub wake_phrase: Option<String>,
    pub voice_busy: bool,
}

impl VoiceContext {
    /// Construct a context for a local workspace path (cross-platform normalized).
    pub fn for_path(workspace_label: impl Into<String>, workspace_path: &Path) -> Self {
        Self {
            workspace_label: workspace_label.into(),
            workspace_fingerprint: normalize_workspace_fingerprint(workspace_path),
            wake_phrase: None,
            voice_busy: false,
        }
    }

    /// Construct a context directly from a pre-normalized workspace fingerprint.
    pub fn for_fingerprint(
        workspace_label: impl Into<String>,
        workspace_fingerprint: impl Into<String>,
    ) -> Self {
        Self {
            workspace_label: workspace_label.into(),
            workspace_fingerprint: workspace_fingerprint.into(),
            wake_phrase: None,
            voice_busy: false,
        }
    }

    /// Construct a context from a verified `DurableContinuityBackend` workspace binding
    /// (preserving its native `OpenFolder` volume/file identity fingerprint).
    pub fn from_binding(binding: &WorkspaceBinding) -> Self {
        Self::for_fingerprint(binding.label.clone(), binding.fingerprint.clone())
    }
}

/// Scope filter for voice job listing commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListScope {
    All,
    Active,
    Resumable,
}

/// Target selector for status inspection commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusTarget {
    /// Inspect the focused/current active or sole resumable job.
    FocusedOrCurrent,
    /// Inspect an explicitly targeted job.
    Selector(JobSelector),
}

/// Parsed continuity command routed from voice speech or capability dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContinuityCommand {
    Start { goal: String },
    List { scope: ListScope },
    Status { target: StatusTarget },
    Interrupt { selector: JobSelector },
    Cancel { selector: JobSelector },
    Resume { selector: JobSelector },
    RecoveryStatus,
    InvalidJobId(u64),
    InvalidTarget,
    Sensitive,
}

/// Give this to the desktop owner to preview the exact step and its inputs. Not
/// serializable, cloneable, a spoken challenge, or itself evidence of consent.
pub struct StepReview {
    checkpoint: JobCheckpoint,
    expires: u64,
    owner: Arc<AtomicU64>,
    generation: u64,
}
impl StepReview {
    pub fn step(&self) -> &StepSpec {
        // Only constructed for a verified pending step. No mutable access.
        &self.checkpoint.steps[self.checkpoint.next_step_index as usize]
    }
    pub fn checkpoint(&self) -> &JobCheckpoint {
        &self.checkpoint
    }
}

pub struct AssistantTurn {
    pub command: ContinuityCommand,
    pub reply: Reply,
    pub orb_hint: OrbContinuityHint,
    pub target_job: Option<JobId>,
    pub review: Option<StepReview>,
}

/// Structured outcome of one non-blocking event polling tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollResult {
    pub accepted_events: usize,
    pub ignored_stale_events: usize,
    pub reply: Option<Reply>,
    pub orb_hint: OrbContinuityHint,
}

pub struct ContinuityAssistant<B> {
    backend: B,
    presenter: ContinuityPresenter,
    planner: Box<dyn StepPlanner>,
    clock: Box<dyn ContinuityClock>,
    generation: Arc<AtomicU64>,
    workspace: Option<String>,
}

type Response = ContractResult<(Reply, Option<JobId>, Option<StepReview>)>;

impl<B: ContinuityBackend> ContinuityAssistant<B> {
    pub fn new(backend: B) -> Self {
        Self::with_components(
            backend,
            Box::new(DefaultStepPlanner),
            Box::new(Clock(Instant::now())),
        )
    }
    pub fn with_components(
        backend: B,
        planner: Box<dyn StepPlanner>,
        clock: Box<dyn ContinuityClock>,
    ) -> Self {
        Self {
            backend,
            planner,
            clock,
            presenter: ContinuityPresenter::default(),
            generation: Arc::default(),
            workspace: None,
        }
    }
    pub fn backend(&self) -> &B {
        &self.backend
    }
    pub fn presenter(&self) -> &ContinuityPresenter {
        &self.presenter
    }
    pub fn orb_hint(&self) -> OrbContinuityHint {
        self.presenter.orb_hint()
    }
    pub fn project_orb_state(&self, base: orb::State) -> orb::State {
        present::project_orb_state(base, self.orb_hint())
    }
    pub fn refresh_visible_reply(&self, reply: &mut Reply) -> bool {
        self.presenter.refresh_reply(reply)
    }

    fn workspace_jobs(&mut self, ctx: &VoiceContext) -> ContractResult<Vec<JobSummary>> {
        let mut jobs = self.backend.list_jobs(JobListFilter {
            workspace_fingerprint: Some(ctx.workspace_fingerprint.clone()),
            ..Default::default()
        })?;
        jobs.retain(|j| j.workspace_fingerprint == ctx.workspace_fingerprint);
        self.presenter.sync_summaries(&jobs);
        Ok(jobs)
    }

    /// On backend open or project change, before handing ownership to `VoiceJobs`.
    pub fn sync_startup(&mut self, ctx: &VoiceContext) -> ContractResult<Option<Reply>> {
        self.on_workspace_switched(&ctx.workspace_fingerprint);
        let jobs = self.workspace_jobs(ctx)?;
        let mut report = self.backend.recovery_report();
        report.recovered_interrupted.retain(|id| {
            jobs.iter()
                .any(|j| j.job_id == *id && j.state == JobState::Interrupted)
        });
        report
            .loaded_intact
            .retain(|id| self.presenter.cached_summary(*id).is_some());
        Ok(present::present_recovery_report(&report, &jobs))
    }
    /// Invalidate the desktop review on dismissal, interruption or project change.
    /// This does not imply terminal cancellation of unrelated background work.
    pub fn on_hard_stop(&mut self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.presenter.clear_deferred_notices();
    }
    pub fn on_workspace_switched(&mut self, fp: &str) {
        if self.workspace.as_deref() != Some(fp) {
            if self.workspace.is_some() {
                self.on_hard_stop();
                self.presenter = ContinuityPresenter::default();
            }
            self.workspace = Some(fp.to_owned());
        }
    }
    pub fn handle_utterance(&mut self, raw: &str, ctx: &VoiceContext) -> Option<AssistantTurn> {
        self.on_workspace_switched(&ctx.workspace_fingerprint);
        Some(self.dispatch(parse_command(raw, ctx.wake_phrase.as_deref())?, ctx))
    }
    pub fn dispatch(&mut self, command: ContinuityCommand, ctx: &VoiceContext) -> AssistantTurn {
        self.on_workspace_switched(&ctx.workspace_fingerprint);
        let generation = self.begin_turn();
        self.dispatch_at(command, ctx, generation)
    }
    fn begin_turn(&self) -> u64 {
        self.generation
            .fetch_add(1, Ordering::SeqCst)
            .wrapping_add(1)
    }
    // Check after potentially slow planning/lookup, immediately before handing
    // a mutation to the backend. A stop cannot roll back a call already made.
    fn check_turn(&self, generation: u64) -> ContractResult<()> {
        if self.generation.load(Ordering::SeqCst) != generation {
            return Err(Error::InvalidRequest("Job control stopped.".into()));
        }
        Ok(())
    }
    fn dispatch_at(
        &mut self,
        command: ContinuityCommand,
        ctx: &VoiceContext,
        generation: u64,
    ) -> AssistantTurn {
        let result = self.route(&command, ctx, generation);
        self.turn(command, result)
    }
    fn turn(&self, command: ContinuityCommand, result: Response) -> AssistantTurn {
        let (reply, target_job, review) = result.unwrap_or_else(|err| {
            (
                present::present_error(&err, self.presenter.summaries()),
                None,
                None,
            )
        });
        let command = if matches!(&command,ContinuityCommand::Start{goal} if contains_secret_material(goal))
        {
            ContinuityCommand::Sensitive
        } else {
            command
        };
        AssistantTurn {
            command,
            reply,
            target_job,
            review,
            orb_hint: self.orb_hint(),
        }
    }

    /// For a trusted capability with an existing scoped plan (not model output).
    pub fn start_with_request(&mut self, req: StartJobRequest) -> AssistantTurn {
        self.on_workspace_switched(&req.workspace_fingerprint);
        let generation = self.begin_turn();
        let command = ContinuityCommand::Start {
            goal: req.goal.clone(),
        };
        let result = self.start(req, generation);
        self.turn(command, result)
    }
    fn start(&mut self, req: StartJobRequest, generation: u64) -> Response {
        if contains_secret_material(&req.goal)
            || contains_secret_material(&req.workspace_label)
            || req.steps.iter().any(|s| {
                contains_secret_material(&s.step_id)
                    || s.effect_key
                        .as_deref()
                        .is_some_and(contains_secret_material)
                    || contains_secret_material(&s.label)
                    || contains_secret_material(&s.payload.to_string())
            })
        {
            return Err(private_goal());
        }
        req.validate()?;
        if req
            .steps
            .iter()
            .any(|s| s.effect_kind.has_side_effect() && !s.requires_approval)
        {
            return Err(Error::InvalidRequest(
                "Changes require a desktop review before each effect.".into(),
            ));
        }
        self.check_turn(generation)?;
        let job = self.backend.start_job(req)?;
        let spoken = format!(
            "Started job {} in {}. {} steps.",
            job.job_id,
            present::clip_oneline(&job.workspace_label, 44),
            job.total_steps
        );
        self.detail(job, spoken)
    }
    fn detail(&mut self, job: JobSummary, spoken: String) -> Response {
        let id = job.job_id;
        let reply = present::present_job_detail(&job, Some(spoken));
        self.presenter.acknowledge(job);
        Ok((reply, Some(id), None))
    }
    fn route(&mut self, cmd: &ContinuityCommand, ctx: &VoiceContext, generation: u64) -> Response {
        use ContinuityCommand::*;
        let selector = match cmd {
            Start { goal } => {
                if contains_secret_material(goal) {
                    return Err(private_goal());
                }
                let steps = self.planner.plan(goal, &ctx.workspace_fingerprint)?;
                return self.start(
                    StartJobRequest {
                        goal: goal.clone(),
                        workspace_label: ctx.workspace_label.clone(),
                        workspace_fingerprint: ctx.workspace_fingerprint.clone(),
                        steps,
                    },
                    generation,
                );
            }
            InvalidJobId(id) => return Err(Error::InvalidJobId(*id)),
            Sensitive => return Err(private_goal()),
            InvalidTarget => {
                return Err(Error::InvalidRequest(
                    "Say one job number, or say show jobs.".into(),
                ));
            }
            RecoveryStatus => {
                let reply = self
                    .sync_startup(ctx)?
                    .unwrap_or_else(|| Reply::new(Card::Task, "No jobs needed recovery."));
                return Ok((reply, None, None));
            }
            List { scope } => {
                let mut jobs = self.workspace_jobs(ctx)?;
                jobs.retain(|j| match scope {
                    ListScope::All => true,
                    ListScope::Active => j.state.is_active(),
                    ListScope::Resumable => j.state.is_resumable() && j.resumable,
                });
                let jobs = present::ordered_summaries(jobs);
                return Ok((present::present_job_list(&jobs), None, None));
            }
            Status {
                target: StatusTarget::FocusedOrCurrent,
            } => None,
            Status {
                target: StatusTarget::Selector(s),
            }
            | Interrupt { selector: s }
            | Cancel { selector: s }
            | Resume { selector: s } => Some(s),
        };
        let job = if let Some(JobSelector::Explicit(id)) = selector {
            self.backend.job_status(*id)?
        } else {
            let jobs = self.workspace_jobs(ctx)?;
            let default = if jobs.iter().any(|j| j.state.is_active()) {
                JobSelector::CurrentActive
            } else if jobs.iter().any(|j| j.state.is_resumable() && j.resumable) {
                JobSelector::LatestResumable
            } else if let Some(id) = self.presenter.focused().or(match jobs.as_slice() {
                [j] => Some(j.job_id),
                _ => None,
            }) {
                JobSelector::Explicit(id)
            } else {
                JobSelector::CurrentActive
            };
            select_job(&jobs, selector.unwrap_or(&default))?.clone()
        };
        let id = job.job_id;
        if job.workspace_fingerprint != ctx.workspace_fingerprint {
            // Explicit numbers span a profile, but details and controls never do.
            let mismatch = Error::WorkspaceMismatch {
                job_id: id,
                expected: job.workspace_fingerprint.clone(),
                actual: ctx.workspace_fingerprint.clone(),
            };
            return Ok((present::present_error(&mismatch, &[job]), None, None));
        }
        self.presenter.upsert_summary(job.clone());
        if matches!(cmd, Status { .. }) {
            let spoken = format!(
                "Job {id} is {} at {} percent, {} of {} steps.",
                job.state.label().to_lowercase(),
                job.progress_percent(),
                job.completed_steps,
                job.total_steps
            );
            return self.detail(job, spoken);
        }
        self.check_turn(generation)?;
        let state = job.state;
        match cmd {
            Interrupt { .. } if state.can_request_interrupt() => {
                self.control(self.backend.interrupt_job(id)?, "pause")
            }
            Cancel { .. } if state == JobState::Cancelled => {
                self.detail(job, format!("Job {id} is already cancelled."))
            }
            Cancel { .. } if state.can_cancel() => {
                self.control(self.backend.cancel_job(id)?, "cancel")
            }
            Resume { .. } => {
                if !matches!(state, JobState::Interrupted | JobState::AwaitingApproval) {
                    return Err(Error::NotResumable { job_id: id, state });
                }
                let req = ResumeJobRequest::for_workspace(&ctx.workspace_fingerprint);
                match self.backend.resume_job(id, req) {
                    Ok(out) => self.control(out, "resume"),
                    Err(Error::ApprovalRequired {
                        job_id, step_id, ..
                    }) if id == job_id => {
                        let cp = self.backend.load_checkpoint(id)?;
                        cp.validate()?;
                        if cp.job_id != id
                            || cp.workspace_fingerprint != ctx.workspace_fingerprint
                            || !matches!(
                                cp.state,
                                JobState::Interrupted | JobState::AwaitingApproval
                            )
                            || cp.attempt != job.attempt
                            || cp.completed_steps.len() as u32 != job.completed_steps
                            || cp.checkpoint_seq < job.checkpoint_seq
                            || cp
                                .next_pending_step()
                                .is_none_or(|(_, s)| s.step_id != step_id)
                        {
                            return Err(changed(id));
                        }
                        let summary = cp.summary();
                        let review = StepReview {
                            checkpoint: cp,
                            expires: self.clock.now_secs().saturating_add(APPROVAL_TTL_SECS),
                            owner: self.generation.clone(),
                            generation,
                        };
                        // A routing notice only. The owner must render the
                        // actual structured step, not a backend prompt string.
                        let mut reply =
                            Reply::new(Card::Approval, format!("Job {id} needs desktop approval."));
                        reply.text.push(' ');
                        reply
                            .text
                            .push_str(&present::clip_oneline(&review.step().label, 130));
                        self.presenter.acknowledge(summary);
                        Ok((reply, Some(id), Some(review)))
                    }
                    Err(err) => Err(err),
                }
            }
            _ => {
                let (action, to) = if matches!(cmd, Interrupt { .. }) {
                    ("pause", JobState::Interrupted)
                } else {
                    ("cancel", JobState::Cancelled)
                };
                Err(Error::InvalidTransition {
                    job_id: id,
                    from: state,
                    to,
                    action,
                })
            }
        }
    }

    /// Desktop owner ONLY, after exact effect preview and fresh spoken confirmation.
    /// Never call from model dispatch or when a permission card has been hidden.
    pub fn approve_reviewed_step(
        &mut self,
        review: StepReview,
        ctx: &VoiceContext,
    ) -> AssistantTurn {
        let id = review.checkpoint.job_id;
        let command = ContinuityCommand::Resume {
            selector: JobSelector::Explicit(id),
        };
        let result = (|| {
            if !Arc::ptr_eq(&self.generation, &review.owner)
                || review.checkpoint.workspace_fingerprint != ctx.workspace_fingerprint
                || self.backend.load_checkpoint(id)? != review.checkpoint
                || self.clock.now_secs() >= review.expires
                || self
                    .generation
                    .compare_exchange(
                        review.generation,
                        review.generation.wrapping_add(1),
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                    )
                    .is_err()
            {
                return Err(changed(id));
            }
            let req = ResumeJobRequest::for_workspace(&ctx.workspace_fingerprint)
                .with_approved_step(&review.step().step_id);
            self.control(self.backend.resume_job(id, req)?, "resume")
        })();
        self.turn(command, result)
    }
    fn control(&mut self, out: ControlOutcome, action: &str) -> Response {
        let job = out.summary;
        let id = job.job_id;
        let pct = job.progress_percent();
        let n = out.skipped_completed_steps;
        let spoken = match (action, out.disposition, job.state) {
            (_, _, JobState::Completed) => format!("Job {id} completed."),
            (_, ControlDisposition::AlreadyInState, _) => {
                format!("Job {id} is already {}.", job.state.label().to_lowercase())
            }
            ("pause", ControlDisposition::PendingBoundary, _) => {
                format!("Pausing job {id} at the next checkpoint.")
            }
            ("cancel", ControlDisposition::PendingBoundary, _) => {
                format!("Cancelling job {id} at the next checkpoint.")
            }
            ("pause", _, _) => format!("Job {id} paused at {pct} percent."),
            ("cancel", _, _) => format!("Job {id} cancelled."),
            ("resume", _, JobState::Interrupted) => {
                format!("Job {id} paused at {pct} percent. Say resume job {id} for a new review.")
            }
            _ if n > 0 => format!(
                "Resumed job {id}. {n} completed step{} preserved.",
                if n == 1 { "" } else { "s" }
            ),
            _ => format!("Resumed job {id}."),
        };
        self.detail(job, spoken)
    }

    /// Drain only the non-blocking event stream. Never load checkpoints on a frame.
    /// Use silent updates to refresh an existing card, not to open a new one.
    pub fn poll_updates(&mut self, ctx: &VoiceContext) -> PollResult {
        self.on_workspace_switched(&ctx.workspace_fingerprint);
        let events = self.backend.poll_events();
        let total = events.len();
        let mut accepted_events = 0;
        let mut latest = None;
        for e in events {
            // Events carry no workspace identity. Only a scoped snapshot or
            // successful local start can admit an ID; never do disk I/O here.
            if self.presenter.cached_summary(e.job_id).is_some() && self.presenter.ingest_event(&e)
            {
                accepted_events += 1;
                latest = Some(e.job_id);
            }
        }
        let reply = self
            .presenter
            .poll_deferred_notice(ctx.voice_busy)
            .or_else(|| {
                let job = self.presenter.cached_summary(latest?)?;
                Some(present::present_job_detail(job, None))
            });
        PollResult {
            accepted_events,
            ignored_stale_events: total - accepted_events,
            reply,
            orb_hint: self.orb_hint(),
        }
    }
}

impl ContinuityAssistant<DurableContinuityBackend> {
    /// Open the real `DurableContinuityBackend` with default configuration, bind its
    /// native workspace identity, and run startup recovery in one step.
    pub fn open_durable(
        profile_dir: impl AsRef<Path>,
        workspace_dir: impl AsRef<Path>,
    ) -> ContractResult<(Self, VoiceContext, Option<Reply>)> {
        Self::open_durable_with_config(profile_dir, workspace_dir, BackendConfig::default())
    }

    /// Open the real `DurableContinuityBackend` with custom configuration, bind its
    /// native workspace identity, and run startup recovery in one step.
    pub fn open_durable_with_config(
        profile_dir: impl AsRef<Path>,
        workspace_dir: impl AsRef<Path>,
        config: BackendConfig,
    ) -> ContractResult<(Self, VoiceContext, Option<Reply>)> {
        let backend =
            DurableContinuityBackend::open_with_config(profile_dir, workspace_dir, config)?;
        let binding = backend
            .default_workspace_binding()
            .ok_or_else(|| Error::InvalidRequest("Choose a local project folder.".into()))?;
        let ctx = VoiceContext::from_binding(&binding);
        let mut assistant = Self::new(backend);
        let startup_reply = assistant.sync_startup(&ctx)?;
        Ok((assistant, ctx, startup_reply))
    }
}

fn private_goal() -> Error {
    Error::InvalidRequest("Give the job a goal without secrets or credentials.".into())
}
fn changed(job_id: JobId) -> Error {
    Error::ConcurrentConflict {
        job_id,
        detail: "Review invalidated".into(),
    }
}

/// One control in flight, no unbounded backlog or join on the UI thread. Move
/// the adapter (including its presenter) rather than racing two copies of it.
pub struct VoiceJobs<B> {
    available: Option<ContinuityAssistant<B>>,
    tx: mpsc::SyncSender<Work<B>>,
    rx: mpsc::Receiver<(ContinuityAssistant<B>, Option<AssistantTurn>)>,
    generation: Arc<AtomicU64>,
    discard: bool,
    last_hint: OrbContinuityHint,
    pending_workspace: Option<String>,
}
struct Work<B> {
    adapter: ContinuityAssistant<B>,
    request: Request,
    context: VoiceContext,
    generation: u64,
}
enum Request {
    Command(ContinuityCommand),
    Approved(Box<StepReview>),
}
impl<B: ContinuityBackend + 'static> VoiceJobs<B> {
    pub fn new(adapter: ContinuityAssistant<B>) -> std::io::Result<Self> {
        let (tx, work) = mpsc::sync_channel::<Work<B>>(1);
        let (done, rx) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("job-controls".into())
            .spawn(move || {
                while let Ok(Work {
                    mut adapter,
                    request,
                    context,
                    generation,
                }) = work.recv()
                {
                    let turn =
                        (adapter.generation.load(Ordering::SeqCst) == generation).then(|| {
                            match request {
                                Request::Command(cmd) => {
                                    adapter.dispatch_at(cmd, &context, generation)
                                }
                                Request::Approved(review) => {
                                    adapter.approve_reviewed_step(*review, &context)
                                }
                            }
                        });
                    if done.send((adapter, turn)).is_err() {
                        break;
                    }
                }
            })?;
        let last_hint = adapter.orb_hint();
        Ok(Self {
            generation: adapter.generation.clone(),
            available: Some(adapter),
            tx,
            rx,
            discard: false,
            last_hint,
            pending_workspace: None,
        })
    }
    /// True while a control command or approval is executing on the worker thread.
    pub fn is_busy(&self) -> bool {
        self.available.is_none()
    }
    /// Current orb continuity hint without blocking the UI frame loop.
    pub fn orb_hint(&self) -> OrbContinuityHint {
        self.available
            .as_ref()
            .map_or(self.last_hint, ContinuityAssistant::orb_hint)
    }
    /// Project the current (or last in-flight) continuity hint onto `orb::State`.
    pub fn project_orb_state(&self, base: orb::State) -> orb::State {
        present::project_orb_state(base, self.orb_hint())
    }
    /// Non-blocking poll tick when the control worker is idle.
    pub fn try_poll_updates(&mut self, ctx: &VoiceContext) -> Option<PollResult> {
        let adapter = self.available.as_mut()?;
        let poll = adapter.poll_updates(ctx);
        self.last_hint = poll.orb_hint;
        Some(poll)
    }
    /// When idle, call `poll_updates` and refresh only continuity-owned cards.
    pub fn idle(&mut self) -> Option<&mut ContinuityAssistant<B>> {
        self.available.as_mut()
    }
    pub fn try_dispatch(
        &mut self,
        cmd: ContinuityCommand,
        ctx: &VoiceContext,
    ) -> ContractResult<()> {
        self.submit(Request::Command(cmd), ctx)
    }
    /// Same desktop-only precondition as `approve_reviewed_step`.
    pub fn try_approve(&mut self, review: StepReview, ctx: &VoiceContext) -> ContractResult<()> {
        self.submit(Request::Approved(Box::new(review)), ctx)
    }
    fn submit(&mut self, request: Request, ctx: &VoiceContext) -> ContractResult<()> {
        let mut adapter = self.available.take().ok_or_else(|| {
            Error::InvalidRequest("Another job control is finishing. Try again shortly.".into())
        })?;
        adapter.on_workspace_switched(&ctx.workspace_fingerprint);
        self.last_hint = adapter.orb_hint();
        // Pin the generation on submission, not after the worker wakes up.
        let generation = match &request {
            Request::Command(_) => adapter.begin_turn(),
            Request::Approved(_) => self.generation.load(Ordering::SeqCst),
        };
        let work = Work {
            adapter,
            request,
            context: ctx.clone(),
            generation,
        };
        if let Err(err) = self.tx.try_send(work) {
            let (mpsc::TrySendError::Disconnected(w) | mpsc::TrySendError::Full(w)) = err;
            self.last_hint = w.adapter.orb_hint();
            self.available = Some(w.adapter);
            return Err(worker_error());
        }
        Ok(())
    }
    pub fn try_finish(&mut self) -> ContractResult<Option<AssistantTurn>> {
        match self.rx.try_recv() {
            Ok((mut adapter, mut turn)) => {
                if std::mem::take(&mut self.discard) {
                    adapter.on_hard_stop();
                    turn = None;
                }
                if let Some(fp) = self.pending_workspace.take() {
                    adapter.on_workspace_switched(&fp);
                }
                self.last_hint = adapter.orb_hint();
                self.available = Some(adapter);
                Ok(turn)
            }
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => Err(worker_error()),
        }
    }
    /// Clear workspace-scoped visuals and discard any in-flight reply for the old folder.
    pub fn on_workspace_switched(&mut self, fp: &str) {
        if let Some(a) = self.available.as_mut() {
            a.on_workspace_switched(fp);
            self.last_hint = a.orb_hint();
        } else {
            self.discard = true;
            self.pending_workspace = Some(fp.to_owned());
            self.last_hint = OrbContinuityHint::default();
            self.generation.fetch_add(1, Ordering::SeqCst);
        }
    }
    /// Silence an in-flight reply, not a promise to undo a submitted control.
    pub fn on_hard_stop(&mut self) {
        if let Some(a) = self.available.as_mut() {
            a.on_hard_stop();
            self.last_hint = a.orb_hint();
        } else {
            self.discard = true;
            self.last_hint.recent_failure = false;
            self.generation.fetch_add(1, Ordering::SeqCst);
        }
    }
}

impl VoiceJobs<DurableContinuityBackend> {
    /// Open the real `DurableContinuityBackend`, perform startup recovery, and move the
    /// connected assistant onto its dedicated non-blocking control worker.
    pub fn open_durable(
        profile_dir: impl AsRef<Path>,
        workspace_dir: impl AsRef<Path>,
        config: BackendConfig,
    ) -> ContractResult<(Self, VoiceContext, Option<Reply>)> {
        let (assistant, ctx, startup_reply) =
            ContinuityAssistant::open_durable_with_config(profile_dir, workspace_dir, config)?;
        let voice = Self::new(assistant).map_err(|_| worker_error())?;
        Ok((voice, ctx, startup_reply))
    }
}
fn worker_error() -> Error {
    Error::ExecutionFailure {
        detail: "Job control worker unavailable".into(),
    }
}

/// Only for user turns admitted by the harness. Name removal is normalization,
/// not authentication. Preserve the raw case of filenames in a spoken goal.
pub fn parse_command(raw: &str, wake_phrase: Option<&str>) -> Option<ContinuityCommand> {
    use ContinuityCommand::*;
    if raw.len() > super::MAX_GOAL_BYTES {
        return None;
    }
    let line = strip_wake(&normal(raw), wake_phrase);
    let lead = commands::lead(&line);
    for start in [
        "start a durable job",
        "start a job",
        "start job",
        "run a durable job",
        "run a job",
    ] {
        if let Some(goal) = lead
            .strip_prefix(start)
            .and_then(|rest| rest.strip_prefix(" to "))
        {
            let goal = extract_raw_tail(raw.trim(), goal);
            return Some(if contains_secret_material(&goal) {
                Sensitive
            } else {
                Start { goal }
            });
        }
        if lead == start {
            return Some(Start {
                goal: String::new(),
            });
        }
    }
    let cmd = commands::polite(&line);
    match cmd {
        "recovery status" | "job recovery" | "show recovered jobs" => return Some(RecoveryStatus),
        "show jobs" | "list jobs" | "show durable jobs" | "list durable jobs" => {
            return Some(List {
                scope: ListScope::All,
            });
        }
        "show active jobs"
        | "list active jobs"
        | "show running jobs"
        | "which jobs are running" => {
            return Some(List {
                scope: ListScope::Active,
            });
        }
        "show paused jobs"
        | "list paused jobs"
        | "show interrupted jobs"
        | "show resumable jobs"
        | "which jobs are paused" => {
            return Some(List {
                scope: ListScope::Resumable,
            });
        }
        "job status" | "job progress" | "durable job status" => {
            return Some(Status {
                target: StatusTarget::FocusedOrCurrent,
            });
        }
        _ => {}
    }
    let (action, object) = [
        "pause",
        "interrupt",
        "cancel",
        "stop",
        "resume",
        "continue",
        "status of",
        "how far along is",
        "progress of",
        "show",
        "read",
        "review",
    ]
    .into_iter()
    .find_map(|verb| {
        cmd.strip_prefix(verb)?
            .strip_prefix(' ')
            .map(|arg| (verb, arg))
    })?;
    let resume = matches!(action, "resume" | "continue");
    let object = object.strip_prefix("the ").unwrap_or(object);
    let object = object.strip_prefix("durable ").unwrap_or(object);
    let selector = match object {
        "paused job" | "interrupted job" | "resumable job" => JobSelector::LatestResumable,
        "job" | "that job" | "current job" if resume => JobSelector::LatestResumable,
        "job" | "that job" | "current job" | "active job" | "running job" => {
            JobSelector::CurrentActive
        }
        _ if object.starts_with("job ") => {
            let tail = &object[4..];
            let Some(n) = number(tail.strip_prefix("number ").unwrap_or(tail)) else {
                return Some(InvalidTarget);
            };
            let Ok(id) = JobId::new(n) else {
                return Some(InvalidJobId(n));
            };
            JobSelector::Explicit(id)
        }
        _ => {
            let query = object.strip_suffix(" job")?;
            if query.is_empty()
                || query
                    .split_whitespace()
                    .any(|w| matches!(w, "not" | "except" | "and" | "or" | "job" | "task"))
            {
                return Some(InvalidTarget);
            }
            if contains_secret_material(query) {
                return Some(Sensitive);
            }
            JobSelector::ByGoalQuery(query.into())
        }
    };
    Some(match action {
        "pause" | "interrupt" => Interrupt { selector },
        "cancel" | "stop" => Cancel { selector },
        "resume" | "continue" => Resume { selector },
        _ => Status {
            target: StatusTarget::Selector(selector),
        },
    })
}

pub fn contains_secret_material(raw: &str) -> bool {
    // Same full-record guard as the existing reviewed program-input path.
    !crate::tools::ordinary_terminal_text(raw) || raw.to_ascii_lowercase().contains("glpat-")
}

fn strip_wake(line: &str, wake_phrase: Option<&str>) -> String {
    let custom = wake_phrase.map(normal);
    if let Some(ref wake) = custom
        && !wake.is_empty()
        && let Some(rest) = commands::name_prefix(line, wake)
    {
        return rest.to_owned();
    }
    for default_wake in ["hey burnos", "hey burn os", "burnos"] {
        if let Some(rest) = commands::name_prefix(line, default_wake) {
            return rest.to_owned();
        }
    }
    line.to_owned()
}

fn extract_raw_tail(raw: &str, folded_tail: &str) -> String {
    let count = folded_tail.split_whitespace().count();
    if count == 0 {
        return String::new();
    }
    let start = raw
        .char_indices()
        .rev()
        .filter(|(i, c)| {
            !c.is_whitespace()
                && !matches!(*c, ',' | ';' | '—')
                && (*i == 0
                    || raw[..*i]
                        .ends_with(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '—')))
        })
        .nth(count.saturating_sub(1));
    if let Some((idx, _)) = start
        && normal(&raw[idx..]) == folded_tail
    {
        raw[idx..]
            .trim()
            .trim_end_matches(['.', '!', '?'])
            .trim()
            .to_owned()
    } else {
        folded_tail.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn do_not_steal_the_harness_ledger_or_unrelated_commands() {
        for input in [
            "pause task one",
            "stop the agent",
            "show tasks",
            "read 2",
            "pause",
            "pick up where we left off",
            "start an agent to count files",
            "cancel 2",
            "stop everything",
            "resume memory",
            "what are you working on",
        ] {
            assert_eq!(parse_command(input, None), None, "{input}");
        }
        for input in [
            "cancel job -1",
            "cancel job 1 and 2",
            "cancel job two except one",
        ] {
            assert!(
                !matches!(
                    parse_command(input, None),
                    Some(ContinuityCommand::Cancel { .. })
                ),
                "{input}"
            );
        }
    }

    #[test]
    fn default_plan_uses_real_workspace_ops_and_scope() {
        let plan = DefaultStepPlanner
            .plan("count files in Docs", "fp")
            .unwrap();
        assert_eq!(
            plan[1].payload,
            serde_json::json!({"op":"count", "path":"Docs"})
        );
        assert_eq!(
            plan[0].payload,
            serde_json::json!({"op":"list", "path":"Docs"})
        );
        assert_eq!(plan[2].payload["op"], "summarize");
        assert!(DefaultStepPlanner.plan("send a message", "fp").is_err());
        assert!(DefaultStepPlanner.plan("delete all files", "fp").is_err());
        assert!(DefaultStepPlanner.plan("inspect ../private", "fp").is_err());
    }

    #[test]
    fn parser_routes_lifecycle_commands_and_preserves_case() {
        assert_eq!(
            parse_command(
                "Hey BurnOS, start a durable job to Inspect Release-Notes.md!",
                None
            ),
            Some(ContinuityCommand::Start {
                goal: "Inspect Release-Notes.md".into(),
            })
        );
        assert_eq!(
            parse_command("Could you pause job twelve please?", None),
            Some(ContinuityCommand::Interrupt {
                selector: JobSelector::Explicit(JobId::new(12).unwrap()),
            })
        );
        assert_eq!(
            parse_command("Cancel the audit job.", None),
            Some(ContinuityCommand::Cancel {
                selector: JobSelector::ByGoalQuery("audit".into()),
            })
        );
        assert_eq!(
            parse_command("Resume the paused job.", None),
            Some(ContinuityCommand::Resume {
                selector: JobSelector::LatestResumable,
            })
        );
        assert_eq!(
            parse_command("How far along is job 3?", None),
            Some(ContinuityCommand::Status {
                target: StatusTarget::Selector(JobSelector::Explicit(JobId::new(3).unwrap())),
            })
        );
        assert_eq!(
            parse_command("Which jobs are running?", None),
            Some(ContinuityCommand::List {
                scope: ListScope::Active,
            })
        );
        assert_eq!(
            parse_command("Show paused jobs", None),
            Some(ContinuityCommand::List {
                scope: ListScope::Resumable,
            })
        );
        assert_eq!(
            parse_command("Recovery status", None),
            Some(ContinuityCommand::RecoveryStatus)
        );
    }

    #[test]
    fn parser_rejects_negations_mentions_and_unrelated_burnos_commands() {
        for ignored in [
            "Do not pause job 1",
            "Don't cancel the audit job",
            "She said pause job 2",
            "Should I cancel job 1?",
            "Pause memory",
            "Resume memory",
            "Resume conversation two",
            "Stop everything",
            "Stop dictation",
            "Cancel",
            "What is the capital of France?",
        ] {
            assert_eq!(
                parse_command(ignored, None),
                None,
                "should ignore: {ignored}"
            );
        }
    }

    #[test]
    fn secret_guard_rejects_credentials_and_allows_ordinary_goals() {
        assert!(contains_secret_material("save my api key sk-1234567890"));
        assert!(contains_secret_material("use password is fictional-pass"));
        assert!(contains_secret_material("store ghp_1234567890abcdef"));
        assert!(!contains_secret_material(
            "inspect Cargo.toml and summarize files"
        ));
    }

    #[test]
    fn voice_plans_never_infer_writes() {
        assert!(
            DefaultStepPlanner
                .plan("write summary.md with findings", "fp")
                .is_err()
        );
        let plan = DefaultStepPlanner.plan("read MyReport.md", "fp").unwrap();
        assert_eq!(plan[0].payload, json!({"op":"read", "path":"MyReport.md"}));
        assert!(
            plan.iter()
                .all(|s| !s.requires_approval && !s.effect_kind.has_side_effect())
        );
    }
}
