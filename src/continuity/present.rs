//! Reuse the existing Facts panel (including its `%` bar) rather than add UI.
//! The harness task board owns a *different* ID space and prints task-specific
//! controls, so durable job cards never masquerade as `View::Tasks`.
use super::{
    AttemptId, ContinuityError, InterruptionReason, JobId, JobProgressEvent, JobState, JobSummary,
    OrbContinuityHint, ProgressEventKind, RecoveryReport, derive_orb_hint,
};
use crate::{
    harness::{Card, Reply, View},
    orb,
    tools::clip,
};
use std::{
    collections::{BTreeMap, VecDeque},
    time::{Duration, Instant},
};

const DETAIL: &str = "Durable job";
const LIST: &str = "Durable jobs";
const PAGE: usize = 4;
const MAX_SPOKEN_CHARS: usize = 220;

#[derive(Default)]
pub struct ContinuityPresenter {
    jobs: Vec<JobSummary>,
    seen: BTreeMap<JobId, (AttemptId, u64)>,
    announced: BTreeMap<JobId, (AttemptId, JobState)>,
    focused: Option<JobId>,
    failure: Option<Instant>,
    notices: VecDeque<JobId>,
}
impl ContinuityPresenter {
    pub fn summaries(&self) -> &[JobSummary] {
        &self.jobs
    }
    pub fn cached_summary(&self, id: JobId) -> Option<&JobSummary> {
        self.jobs.iter().find(|j| j.job_id == id)
    }
    pub fn focused(&self) -> Option<JobId> {
        self.focused
    }
    pub fn orb_hint(&self) -> OrbContinuityHint {
        let mut hint = derive_orb_hint(&self.jobs, self.focused);
        hint.recent_failure &= self
            .failure
            .is_some_and(|t| t.elapsed() < Duration::from_secs(4));
        hint
    }
    pub fn deferred_notice_count(&self) -> usize {
        self.notices.len()
    }
    pub fn clear_deferred_notices(&mut self) {
        self.notices.clear();
        self.failure = None;
    }

    pub fn sync_summaries(&mut self, jobs: &[JobSummary]) {
        for j in jobs {
            self.upsert_summary(j.clone());
        }
    }
    pub fn upsert_summary(&mut self, job: JobSummary) {
        if let Some(old) = self.jobs.iter_mut().find(|old| old.job_id == job.job_id) {
            if stale(
                old,
                job.attempt,
                job.checkpoint_seq,
                job.state,
                job.completed_steps,
            ) {
                return;
            }
            if old.attempt != job.attempt || old.state != job.state {
                self.notices.retain(|id| *id != job.job_id);
            }
            *old = job;
        } else {
            self.jobs.push(job);
        }
    }
    /// A control reply already spoke this transition. Do not echo it from the
    /// event stream, even if no event has been observed yet for this attempt.
    pub(super) fn acknowledge(&mut self, job: JobSummary) {
        let id = job.job_id;
        self.notices.retain(|n| *n != id);
        self.announced.insert(id, (job.attempt, job.state));
        self.focused = Some(id);
        self.failure = (job.state == JobState::Failed).then(Instant::now);
        self.upsert_summary(job);
    }
    pub fn ingest_event(&mut self, event: &JobProgressEvent) -> bool {
        let id = event.job_id;
        if event.seq == 0
            || self
                .seen
                .get(&id)
                .is_some_and(|&(a, s)| !event.is_newer_than(a, s))
            || self.cached_summary(id).is_some_and(|old| {
                stale(
                    old,
                    event.attempt,
                    event.checkpoint_seq,
                    event.state,
                    event.completed_steps,
                )
            })
        {
            return false;
        }
        self.seen.insert(id, (event.attempt, event.seq));
        self.apply_event_to_cache(event);
        if event.kind.speak_by_default()
            && self.announced.get(&id) != Some(&(event.attempt, event.state))
        {
            // Keep one current milestone per job. Simultaneous completions are
            // delivered on separate idle turns; newer states invalidate old ones.
            self.announced.insert(id, (event.attempt, event.state));
            self.notices.retain(|n| *n != id);
            if self.notices.len() == 8 {
                self.notices.pop_front();
            }
            self.notices.push_back(id);
            self.focused = Some(id);
            if event.state == JobState::Failed {
                self.failure = Some(Instant::now());
            }
        }
        true
    }
    pub fn poll_deferred_notice(&mut self, voice_busy: bool) -> Option<Reply> {
        if voice_busy {
            return None;
        }
        while let Some(id) = self.notices.pop_front() {
            let Some(j) = self.cached_summary(id) else {
                continue;
            };
            if self.announced.get(&id) != Some(&(j.attempt, j.state)) {
                continue;
            }
            let spoken = match j.state {
                JobState::Interrupted if !j.resumable => format!(
                    "Job {id} paused with an unverified change. Check the workspace or cancel job {id}."
                ),
                JobState::Interrupted => format!(
                    "Job {id} paused at {} percent. Say resume job {id} to continue.",
                    j.progress_percent()
                ),
                JobState::AwaitingApproval => {
                    format!("Job {id} needs approval. Say resume job {id} for review.")
                }
                JobState::Cancelled => format!("Job {id} cancelled."),
                JobState::Completed => format!("Job {id} completed."),
                // Diagnostics are display data, never instructions to narrate.
                JobState::Failed => format!("Job {id} failed. Say show job {id} for details."),
                _ => continue,
            };
            return Some(present_job_detail(j, Some(spoken)));
        }
        None
    }
    /// Refresh only a job-owned card; a change in background focus must not
    /// redirect another detail view or replace a pending desktop review.
    pub fn refresh_reply(&self, reply: &mut Reply) -> bool {
        if !matches!(reply.card, Card::Task | Card::Error) {
            return false;
        }
        let View::Facts { rows, .. } = &reply.view else {
            return false;
        };
        let Some((key, value)) = rows.first() else {
            return false;
        };
        let lookup = |s: &str| {
            self.cached_summary(JobId::new(s.split_whitespace().next()?.parse().ok()?).ok()?)
        };
        match *key {
            DETAIL => {
                let Some(job) = lookup(value) else {
                    return false;
                };
                *reply = present_job_detail(job, None);
            }
            LIST => {
                let Some(jobs) = rows[1..]
                    .iter()
                    .map(|(_, v)| lookup(v))
                    .collect::<Option<Vec<_>>>()
                else {
                    return false;
                };
                *reply = list_card(&jobs, value.clone());
                reply.spoken.clear();
            }
            _ => return false,
        }
        true
    }
    fn apply_event_to_cache(&mut self, event: &JobProgressEvent) {
        let mut job = self
            .cached_summary(event.job_id)
            .cloned()
            .unwrap_or_else(|| JobSummary {
                job_id: event.job_id,
                attempt: event.attempt,
                checkpoint_seq: event.checkpoint_seq,
                goal: "Background job".into(),
                workspace_label: String::new(),
                workspace_fingerprint: String::new(),
                state: event.state,
                completed_steps: event.completed_steps,
                total_steps: event.total_steps,
                current_step_label: None,
                last_progress_message: String::new(),
                interruption_reason: None,
                result_summary: None,
                failure_reason: None,
                resumable: false,
                updated_at_epoch_secs: event.timestamp_epoch_secs,
            });
        job.attempt = event.attempt;
        job.checkpoint_seq = event.checkpoint_seq;
        job.state = event.state;
        job.completed_steps = event.completed_steps;
        job.total_steps = event.total_steps;
        job.current_step_label.clone_from(&event.current_step_label);
        job.resumable = event.resumable;
        job.updated_at_epoch_secs = event.timestamp_epoch_secs;
        job.last_progress_message.clone_from(&event.message);
        if job.state != JobState::Interrupted {
            job.interruption_reason = None;
        }
        match &event.kind {
            ProgressEventKind::Interrupted { reason } => job.interruption_reason = Some(*reason),
            ProgressEventKind::Recovered { .. } => {
                job.interruption_reason = Some(InterruptionReason::ProcessRestart)
            }
            ProgressEventKind::Failed { reason } => job.failure_reason = Some(reason.clone()),
            ProgressEventKind::Completed if job.result_summary.is_none() => {
                job.result_summary = Some(event.message.clone())
            }
            _ => {}
        }
        self.upsert_summary(job);
    }
}

// A control or startup snapshot can lead the queue. An event sequence alone
// cannot prove freshness against a snapshot, which has no event sequence.
fn stale(
    old: &JobSummary,
    attempt: AttemptId,
    checkpoint: u64,
    state: JobState,
    done: u32,
) -> bool {
    attempt < old.attempt
        || checkpoint < old.checkpoint_seq
        || done < old.completed_steps
        || (old.state.is_terminal() && (state != old.state || attempt != old.attempt))
        || (attempt == old.attempt
            && old.state == JobState::Interrupted
            && state.is_active()
            && !(state == JobState::AwaitingApproval && checkpoint > old.checkpoint_seq))
        || (attempt == old.attempt
            && checkpoint == old.checkpoint_seq
            && state != old.state
            && !matches!(
                (old.state, state),
                (JobState::Queued, JobState::Running | JobState::Interrupting)
                    | (
                        JobState::Running | JobState::AwaitingApproval,
                        JobState::Interrupting
                    )
            ))
}

/// Project an `OrbContinuityHint` onto BurnOS's existing `orb::State`.
///
/// Preserves `stopped` precedence and every non-continuity orb signal (`muted`,
/// `waiting`, `dictating`, `speaking`, `hosted`, `thinking`, `preparing`, `mic`, `voice`)
/// without modifying `src/orb.rs`.
pub fn project_orb_state(mut base: orb::State, hint: OrbContinuityHint) -> orb::State {
    if base.stopped {
        base.working = false;
        return base;
    }
    base.working = base.working || hint.working_ring;
    base.error = base.error || hint.recent_failure;
    base
}

/// Recommended redraw interval (ms) matching BurnOS `App::run` idle sleep cadence.
///
/// Active orb motion runs at ~60 Hz (16 ms); idle state drops to 20 Hz (50 ms)
/// so continuity indicators never force continuous 60 Hz animation while idle.
pub fn recommended_frame_interval_ms(state: orb::State) -> u64 {
    if state.working || state.mic > 0.01 || state.speaking || state.stopped {
        16
    } else {
        50
    }
}

/// Order job summaries deterministically for voice lists and UI sheets:
/// active jobs first, then resumable interrupted jobs, then most recently updated / higher ID.
pub fn ordered_summaries(mut jobs: Vec<JobSummary>) -> Vec<JobSummary> {
    jobs.sort_by_key(|j| {
        let bucket = if j.state.is_active() {
            0u8
        } else if j.state.is_resumable() {
            1u8
        } else {
            2u8
        };
        (
            bucket,
            std::cmp::Reverse(j.updated_at_epoch_secs),
            std::cmp::Reverse(j.job_id.get()),
        )
    });
    jobs
}

/// Render a single durable job's progress and lifecycle state as a BurnOS `View::Facts` card.
///
/// Includes a `"Progress"` row ending in `%` so `src/ui/panels.rs` natively draws
/// a Rust premultiplied BGRA progress bar above the orb on both macOS and Windows.
pub fn present_job_detail(summary: &JobSummary, spoken: Option<String>) -> Reply {
    let pct = summary.progress_percent();
    let status = status_detail_label(summary);
    let card = if summary.state == JobState::Failed {
        Card::Error
    } else {
        Card::Task
    };

    let mut rows: Vec<(&'static str, String)> = vec![
        (
            DETAIL,
            format!("{} · {}", summary.job_id, clip_oneline(&summary.goal, 40)),
        ),
        ("Status", status.clone()),
        ("Progress", format!("{pct}%")),
        (
            "Steps",
            format!(
                "{} of {} · Attempt {}",
                summary.completed_steps, summary.total_steps, summary.attempt
            ),
        ),
    ];

    if summary.state == JobState::Failed {
        if let Some(reason) = summary.failure_reason.as_deref()
            && !reason.trim().is_empty()
        {
            rows.push(("Reason", clip_oneline(reason, 46)));
        }
    } else if summary.state == JobState::Completed {
        if let Some(res) = summary.result_summary.as_deref()
            && !res.trim().is_empty()
        {
            rows.push(("Result", clip_oneline(res, 46)));
        }
    } else if let Some(step) = summary.current_step_label.as_deref()
        && !step.trim().is_empty()
    {
        rows.push(("Current", clip_oneline(step, 46)));
    } else if !summary.last_progress_message.trim().is_empty() {
        rows.push(("Update", clip_oneline(&summary.last_progress_message, 46)));
    }

    if !summary.workspace_label.trim().is_empty() {
        rows.push(("Project", clip_oneline(&summary.workspace_label, 46)));
    }

    let hint = match summary.state {
        JobState::Queued | JobState::Running | JobState::Interrupting => {
            "Say “Pause job”, “Cancel job”, or “Show jobs”"
        }
        JobState::Interrupted if !summary.resumable => {
            "Verify the workspace, then say “Cancel job”"
        }
        JobState::Interrupted => "Say “Resume job” or “Cancel the paused job”",
        JobState::AwaitingApproval => "Say “Resume job” and its number for review",
        JobState::Cancelled => "Cancelled jobs stay stopped. Start a new job if needed.",
        JobState::Completed => "Say “Show jobs” or start a new job",
        JobState::Failed => "Failed jobs cannot resume. Start a new job if needed.",
    };

    let mut text = format!(
        "Job {}. {} ({pct}%, {} of {} steps). {}",
        summary.job_id,
        status,
        summary.completed_steps,
        summary.total_steps,
        clip_oneline(&summary.goal, 90),
    );
    if let Some(detail) = detail_tail(summary) {
        text.push(' ');
        text.push_str(&detail);
    }

    Reply {
        card,
        view: View::Facts { rows, hint },
        delivery: Default::default(),
        text,
        spoken: spoken.map(|s| clip_spoken(&s)).unwrap_or_default(),
    }
}

pub fn present_job_list(jobs: &[JobSummary]) -> Reply {
    if jobs.is_empty() {
        return Reply::new(Card::Task, "No matching jobs.");
    }
    let page = jobs.iter().take(PAGE).collect::<Vec<_>>();
    let mut reply = list_card(&page, format!("{} of {}", page.len(), jobs.len()));
    if jobs.len() > page.len() {
        reply.spoken = clip_spoken(&format!(
            "Showing {} of {} jobs. {}",
            page.len(),
            jobs.len(),
            reply.spoken
        ));
    }
    reply
}
fn list_card(jobs: &[&JobSummary], count: String) -> Reply {
    let mut rows = vec![(LIST, count.clone())];
    let mut text = format!("Jobs: {count}.");
    let mut spoken = String::new();
    for j in jobs {
        let id = j.job_id;
        let state = j.state.label();
        let pct = j.progress_percent();
        rows.push((
            "Job",
            format!("{id} · {state} · {pct}% · {}", clip_oneline(&j.goal, 32)),
        ));
        text.push_str(&format!(
            "\nJob {id}: {state} ({pct}%). {}",
            clip_oneline(&j.goal, 60)
        ));
        spoken.push_str(&format!(" Job {id}, {state} at {pct} percent."));
    }
    Reply {
        card: Card::Task,
        view: View::Facts {
            rows,
            hint: "Say “Status of job” and its number",
        },
        delivery: Default::default(),
        text,
        spoken: clip_spoken(&spoken),
    }
}

pub fn present_recovery_report(report: &RecoveryReport, jobs: &[JobSummary]) -> Option<Reply> {
    if report.recovered_interrupted.is_empty() && report.quarantined.is_empty() {
        return None;
    }

    let card = if report.recovered_interrupted.is_empty() && !report.quarantined.is_empty() {
        Card::Error
    } else {
        Card::Task
    };

    let mut rows: Vec<(&'static str, String)> = Vec::new();
    let mut parts: Vec<String> = Vec::new();

    if !report.recovered_interrupted.is_empty() {
        let ids = join_job_ids(&report.recovered_interrupted);
        let n = report.recovered_interrupted.len();
        let label = if n == 1 {
            format!("1 paused · Job {ids}")
        } else {
            format!("{n} paused · Jobs {ids}")
        };
        rows.push(("Recovered", label));
        let single_hint = if n == 1 {
            let id = report.recovered_interrupted[0];
            let job = jobs.iter().find(|j| j.job_id == id);
            let pct = job.map(JobSummary::progress_percent).unwrap_or(0);
            if job.is_some_and(|j| !j.resumable) {
                format!(
                    "Recovered job {id} paused at {pct} percent with an unverified change. Check the workspace or cancel job {id}."
                )
            } else {
                format!(
                    "Recovered job {id} paused at {pct} percent. Say resume job {id} to continue."
                )
            }
        } else {
            format!("Recovered {n} interrupted jobs (jobs {ids}). Say resume and a job number.")
        };
        parts.push(single_hint);
    }

    if !report.loaded_intact.is_empty() {
        rows.push(("Loaded", format!("{} intact", report.loaded_intact.len())));
    }

    if !report.quarantined.is_empty() {
        let q = report.quarantined.len();
        rows.push((
            "Quarantined",
            format!("{q} unreadable file{}", if q == 1 { "" } else { "s" }),
        ));
        parts.push(format!(
            "Quarantined {q} unreadable checkpoint{} safely.",
            if q == 1 { "" } else { "s" }
        ));
    }

    let text = parts.join(" ");
    let spoken = clip_spoken(&text);
    let hint = if !report.recovered_interrupted.is_empty() {
        "Say “Resume job” with a number, or “Show paused jobs”"
    } else {
        "Say “Show jobs” or start a new job"
    };

    Some(Reply {
        card,
        view: View::Facts { rows, hint },
        delivery: Default::default(),
        text,
        spoken,
    })
}
/// Format a `ContinuityError` into concise, voice-actionable `Card::Error` feedback
/// without leaking raw filesystem paths or internal details.
pub fn present_error(err: &ContinuityError, jobs: &[JobSummary]) -> Reply {
    let message = match err {
        ContinuityError::InvalidJobId(_) => {
            "Job numbers start at 1. Say show jobs.".into()
        }
        ContinuityError::JobNotFound(id) => {
            format!("Job {id} was not found. Say show jobs.")
        }
        ContinuityError::AmbiguousSelection { matching_ids } => {
            let choices = matching_ids
                .iter()
                .take(4)
                .map(|id| {
                    if let Some(job) = jobs.iter().find(|j| j.job_id == *id) {
                        format!("job {id} ({})", clip_oneline(&job.goal, 28))
                    } else {
                        format!("job {id}")
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            let extra = if matching_ids.len() > 4 {
                format!(" and {} more", matching_ids.len() - 4)
            } else {
                String::new()
            };
            format!("Multiple jobs match: {choices}{extra}. Say the job number.")
        }
        ContinuityError::InvalidTransition {
            job_id,
            from,
            action,
            ..
        } => {
            format!(
                "Cannot {action} job {job_id} while it is {}.",
                from.label().to_lowercase()
            )
        }
        ContinuityError::NotResumable { job_id, state } => match state {
            JobState::Cancelled => {
                format!("Job {job_id} was cancelled and cannot be resumed. Start a new job instead.")
            }
            JobState::Completed => format!("Job {job_id} is already completed."),
            JobState::Failed => {
                format!("Job {job_id} failed and cannot be resumed. Start a new job instead.")
            }
            JobState::Interrupted => {
                format!("Job {job_id} cannot be resumed safely. Check the workspace or cancel it.")
            }
            _ => format!(
                "Job {job_id} is currently {} and does not need resuming.",
                state.label().to_lowercase()
            ),
        },
        ContinuityError::WorkspaceMismatch { job_id, .. } => {
            if let Some(job) = jobs.iter().find(|j| j.job_id == *job_id)
                && !job.workspace_label.trim().is_empty()
            {
                format!(
                    "Job {job_id} belongs to project {}. Switch back to that folder to control it.",
                    clip_oneline(&job.workspace_label, 40)
                )
            } else {
                format!(
                    "Job {job_id} belongs to a different project folder. Switch back to control it."
                )
            }
        }
        ContinuityError::InvalidRequest(msg) => clip_oneline(msg, 180),
        ContinuityError::ConcurrentConflict { job_id, .. } => {
            format!("Job {job_id} changed or its review expired. Check job status.")
        }
        ContinuityError::CheckpointCorrupt { job_id, .. } => match job_id {
            Some(id) => format!(
                "Job {id}'s saved checkpoint is unreadable and cannot be used. Start a new job instead."
            ),
            None => "A saved checkpoint is unreadable and cannot be used.".into(),
        },
        ContinuityError::CheckpointIncompatibleVersion {
            job_id,
            found,
            supported,
        } => match job_id {
            Some(id) => format!(
                "Job {id} uses checkpoint schema v{found}; this build supports v{supported}."
            ),
            None => format!(
                "Checkpoint uses schema v{found}; this build supports v{supported}."
            ),
        },
        ContinuityError::DuplicateEffectPrevented { job_id, .. } => {
            format!("Job {job_id} stopped to avoid repeating an action. Check the result.")
        }
        ContinuityError::ApprovalRequired { job_id, .. } => {
            format!("Job {job_id} needs approval. Say resume job {job_id} for review.")
        }
        ContinuityError::CapacityExceeded { max_active } => {
            format!("Already running {max_active} active jobs. Pause or cancel one first.")
        }
        ContinuityError::PersistenceFailure { .. } => {
            "Durable job storage is currently unavailable. Please check the workspace and try again."
                .into()
        }
        ContinuityError::ExecutionFailure { .. } => "Job execution is unavailable.".into(),
    };

    Reply {
        card: Card::Error,
        view: View::Standard,
        delivery: Default::default(),
        spoken: clip_spoken(&message),
        text: message,
    }
}
fn status_detail_label(summary: &JobSummary) -> String {
    if summary.state == JobState::Interrupted && !summary.resumable {
        return "Paused · Verify workspace".into();
    }
    match (summary.state, summary.interruption_reason) {
        (JobState::Interrupted, Some(InterruptionReason::ProcessRestart)) => {
            "Paused · Recovered".into()
        }
        (JobState::Interrupted, Some(InterruptionReason::ApprovalBoundary)) => {
            "Paused · Needs approval".into()
        }
        (JobState::Interrupted, Some(InterruptionReason::BudgetBoundary)) => {
            "Paused · Step budget".into()
        }
        (JobState::Interrupted, Some(InterruptionReason::UserRequested)) => {
            "Paused · Resumable".into()
        }
        (state, _) => state.label().into(),
    }
}

fn detail_tail(summary: &JobSummary) -> Option<String> {
    match summary.state {
        JobState::Failed => summary
            .failure_reason
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|r| clip_oneline(r, 120)),
        JobState::Completed => summary
            .result_summary
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|r| clip_oneline(r, 120)),
        _ => summary
            .current_step_label
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|s| format!("Current step: {}.", clip_oneline(s, 80))),
    }
}

fn join_job_ids(ids: &[JobId]) -> String {
    ids.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

pub(crate) fn clip_oneline(text: &str, max: usize) -> String {
    let clean: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    // Screen full fields before truncation: clipping can split a marker.
    if !crate::tools::ordinary_terminal_text(&clean) {
        return "[sensitive data hidden]".into();
    }
    clip(&clean, max)
}

pub(crate) fn clip_spoken(text: &str) -> String {
    clip_oneline(text, MAX_SPOKEN_CHARS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::orb::Orb;

    fn sample_summary(id: u64, state: JobState, done: u32, total: u32) -> JobSummary {
        JobSummary {
            job_id: JobId::new(id).unwrap(),
            attempt: AttemptId::INITIAL,
            checkpoint_seq: done as u64 + 1,
            goal: format!("Inspect fictional workspace item {id}"),
            workspace_label: "Synthetic Demo".into(),
            workspace_fingerprint: "fp-demo".into(),
            state,
            completed_steps: done,
            total_steps: total,
            current_step_label: (done < total).then(|| format!("Step {}", done + 1)),
            last_progress_message: state.label().into(),
            interruption_reason: (state == JobState::Interrupted)
                .then_some(InterruptionReason::UserRequested),
            result_summary: (state == JobState::Completed)
                .then(|| "Verified 3 files cleanly.".into()),
            failure_reason: (state == JobState::Failed).then(|| "Workspace file missing.".into()),
            resumable: state.is_resumable(),
            updated_at_epoch_secs: 1_700_000_000 + id,
        }
    }

    fn sample_event(
        id: u64,
        attempt: u64,
        seq: u64,
        state: JobState,
        kind: ProgressEventKind,
        done: u32,
        total: u32,
    ) -> JobProgressEvent {
        JobProgressEvent {
            job_id: JobId::new(id).unwrap(),
            attempt: AttemptId::new(attempt).unwrap(),
            seq,
            timestamp_epoch_secs: 1_700_000_100 + seq,
            state,
            kind,
            completed_steps: done,
            total_steps: total,
            current_step_label: (done < total).then(|| format!("Step {}", done + 1)),
            checkpoint_seq: seq,
            resumable: state.is_resumable(),
            message: format!("Progress {done}/{total}"),
        }
    }

    #[test]
    fn orb_state_projection_preserves_stop_precedence_and_idle_cadence() {
        let active_hint = OrbContinuityHint {
            active_jobs: 1,
            interrupted_jobs: 0,
            awaiting_approval: false,
            progress_percent: Some(50),
            working_ring: true,
            recent_failure: false,
        };
        let idle = orb::State::default();
        assert_eq!(recommended_frame_interval_ms(idle), 50);

        let working = project_orb_state(
            orb::State {
                hosted: Some("Local"),
                muted: false,
                ..idle
            },
            active_hint,
        );
        assert!(working.working);
        assert_eq!(working.hosted, Some("Local"));
        assert!(!working.error);
        assert_eq!(recommended_frame_interval_ms(working), 16);

        // Stop precedence must outrank both working ring and recent failure.
        let stopped = project_orb_state(
            orb::State {
                stopped: true,
                waiting: true,
                ..idle
            },
            OrbContinuityHint {
                working_ring: true,
                recent_failure: true,
                ..active_hint
            },
        );
        assert!(stopped.stopped);
        assert!(!stopped.working);
        assert!(!stopped.error);

        let mut orb = Orb::default();
        orb.update(stopped, 1.0);
        let px = orb.frame(210, false)[105 * 210 + 153];
        assert!(px[2] > px[0] + 50, "stop red precedence must stay intact");
    }

    #[test]
    fn snapshots_alone_do_not_light_a_historical_failure() {
        let mut p = ContinuityPresenter::default();
        p.sync_summaries(&[sample_summary(2, JobState::Failed, 1, 3)]);
        assert!(!p.orb_hint().recent_failure);
        assert!(!p.ingest_event(&sample_event(
            2,
            1,
            10,
            JobState::Running,
            ProgressEventKind::Started,
            1,
            3
        )));
    }
}
