//! One worker per active attempt. No shared map or job lock spans a read.
//! An obsolete worker cannot publish into a new attempt or a terminal job.
use super::*;
use std::panic::{AssertUnwindSafe, catch_unwind};

// If a worker cannot commit, stop in memory and retain the previous sealed
// checkpoint on disk. Recovery will pause it, never auto-retry. No false receipt.
fn persist(core: &BackendCore, cp: &mut JobCheckpoint) -> ContractResult<()> {
    advance(cp);
    if let Err(err) = core.store.write_checkpoint(cp) {
        let mut previous = core.snapshot(cp.job_id);
        previous.state = JobState::Failed;
        let reason =
            "Checkpoint save failed. Reopen the profile to inspect the last durable boundary."
                .to_owned();
        previous.failure_reason = Some(reason.clone());
        previous.interruption_reason = None;
        previous.last_progress_message = reason.clone();
        core.publish(
            &mut core.lock_state(),
            &previous,
            ProgressEventKind::Failed { reason },
        );
        return Err(err);
    }
    Ok(())
}

pub(super) fn save(
    core: &BackendCore,
    cp: &mut JobCheckpoint,
    kind: ProgressEventKind,
) -> ContractResult<()> {
    let from = core.snapshot(cp.job_id).state;
    if from != cp.state {
        validate_transition(cp.job_id, from, cp.state, "checkpoint")?;
    }
    persist(core, cp)?;
    core.publish(&mut core.lock_state(), cp, kind);
    Ok(())
}

pub(super) fn fail(core: &BackendCore, mut cp: JobCheckpoint, reason: &str) -> ContractResult<()> {
    let reason = if reason.trim().is_empty() || contains_sensitive_material(reason) {
        "Operation failed. Sensitive details withheld.".into()
    } else {
        clip(reason, MAX_SUMMARY_BYTES)
    };
    cp.failure_reason = Some(reason.clone());
    cp.interruption_reason = None;
    cp.state = JobState::Failed;
    cp.last_progress_message = clip(&format!("Failed: {reason}"), MAX_SUMMARY_BYTES);
    save(core, &mut cp, ProgressEventKind::Failed { reason })
}

fn pause(core: &BackendCore, cp: &mut JobCheckpoint) -> ContractResult<()> {
    cp.state = JobState::Interrupted;
    let reason = InterruptionReason::UserRequested;
    cp.interruption_reason = Some(reason);
    cp.last_progress_message = format!(
        "Paused with {} of {} steps complete.",
        cp.next_step_index,
        cp.steps.len()
    );
    save(core, cp, ProgressEventKind::Interrupted { reason })
}

pub(super) fn commit_step(
    core: &BackendCore,
    cp: &mut JobCheckpoint,
    output: StepExecutionOutput,
    done: u32,
    timed_out: bool,
) -> ContractResult<()> {
    let (step_index, step) = cp
        .next_pending_step()
        .expect("step selected before execution");
    let effect_committed = step.effect_kind.has_side_effect();
    let step_id = step.step_id.clone();
    let label = step.label.clone();
    cp.completed_steps.push(CompletedStep {
        step_index,
        step_id: step_id.clone(),
        label: label.clone(),
        effect_kind: step.effect_kind,
        effect_key: step.effect_key.clone(),
        effect_committed,
        output_summary: clip(&output.summary, MAX_SUMMARY_BYTES),
        evidence: bounded_evidence(output.evidence),
        completed_at_epoch_secs: now(),
    });
    cp.next_step_index += 1;
    let total = cp.steps.len();
    let finished = cp.next_step_index;
    let message = format!("Finished step {finished} of {total}: {label}");
    let from = cp.state;
    let milestone = if cp.next_pending_step().is_none() {
        cp.state = JobState::Completed;
        cp.result_summary = Some(clip(&output.summary, MAX_SUMMARY_BYTES));
        cp.last_progress_message = format!("Completed all {total} steps.");
        Some(ProgressEventKind::Completed)
    } else if from == JobState::Interrupting
        || timed_out
        || core
            .config
            .max_steps_per_attempt
            .is_some_and(|max| done >= max)
    {
        cp.state = JobState::Interrupted;
        let reason = if from == JobState::Interrupting {
            InterruptionReason::UserRequested
        } else {
            InterruptionReason::BudgetBoundary
        };
        cp.interruption_reason = Some(reason);
        cp.last_progress_message = format!("Paused after step {finished} of {total}.");
        Some(ProgressEventKind::Interrupted { reason })
    } else {
        cp.last_progress_message = message.clone();
        None
    };
    if from != cp.state {
        validate_transition(cp.job_id, from, cp.state, "record step")?;
    }
    persist(core, cp)?;
    let mut state = core.lock_state();
    let cap = core.config.max_pending_events;
    let entry = state.jobs.get_mut(&cp.job_id).unwrap();
    entry.checkpoint = cp.clone();
    if milestone.is_some() {
        entry.signals = None;
    }
    state.emit_for_entry(
        cp.job_id,
        ProgressEventKind::StepCompleted {
            step_index,
            step_id,
            effect_committed,
        },
        message,
        cap,
    );
    state.emit_for_entry(
        cp.job_id,
        ProgressEventKind::CheckpointSaved {
            checkpoint_seq: cp.checkpoint_seq,
        },
        format!("Saved {finished} of {total} steps."),
        cap,
    );
    if let Some(kind) = milestone {
        state.emit_for_entry(cp.job_id, kind, cp.last_progress_message.clone(), cap);
    }
    core.notify_state_change();
    Ok(())
}

pub(super) fn run_job_worker(
    core: &BackendCore,
    id: JobId,
    signals: AttemptSignals,
    approved_read: bool,
    done: u32,
) {
    let Ok(runtime) = core.job_runtime(id) else {
        return;
    };
    let result = catch_unwind(AssertUnwindSafe(|| {
        run(core, &runtime, id, &signals, approved_read, done)
    }));
    // persist() already published any disk error. Cover panics and unexpected
    // validation failures without racing cancellation or a later worker.
    if !matches!(result, Ok(Ok(()))) {
        let _guard = runtime
            .control_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cp = core.snapshot(id);
        if live(core, &cp, &signals) {
            let _ = fail(core, cp, "Job worker stopped unexpectedly.");
        }
    }
}

fn live(core: &BackendCore, cp: &JobCheckpoint, signals: &AttemptSignals) -> bool {
    cp.attempt == signals.attempt
        && !core.shutting_down.load(Ordering::Acquire)
        && matches!(
            cp.state,
            JobState::Queued | JobState::Running | JobState::Interrupting
        )
}

fn run(
    core: &BackendCore,
    runtime: &JobRuntime,
    id: JobId,
    signals: &AttemptSignals,
    mut approved_read: bool,
    mut done: u32,
) -> ContractResult<()> {
    let started = Instant::now();
    loop {
        let guard = runtime
            .control_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut cp = core.snapshot(id);
        if !live(core, &cp, signals) {
            return Ok(());
        }
        if cp.state == JobState::Interrupting {
            return pause(core, &mut cp);
        }
        if cp.state == JobState::Queued {
            cp.state = JobState::Running;
            cp.last_progress_message = format!(
                "Running step {} of {}.",
                cp.next_step_index + 1,
                cp.steps.len()
            );
            let checkpoint_seq = cp.checkpoint_seq + 1;
            save(
                core,
                &mut cp,
                ProgressEventKind::CheckpointSaved { checkpoint_seq },
            )?;
        }
        if let Some(key) = unresolved_effect(&cp) {
            let err = ContinuityError::DuplicateEffectPrevented {
                job_id: id,
                effect_key: key.into(),
            };
            return fail(core, cp, &err.to_string());
        }
        let Some(folder) = core.resolve_workspace_handle(&cp.workspace_fingerprint) else {
            return fail(core, cp, "Select the job's workspace first.");
        };
        let Some((step_index, step)) = cp.next_pending_step() else {
            return fail(core, cp, "Missing pending step.");
        };
        drop(guard);
        // No authorization survives an interrupted review, restart or later step.
        let review = if std::mem::take(&mut approved_read) && !step.effect_kind.has_side_effect() {
            Ok(None)
        } else {
            core.executor.review(&cp, &folder)
        };
        let mut guard = runtime
            .control_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut current = core.snapshot(id);
        if !live(core, &current, signals) {
            return Ok(());
        }
        if current.state == JobState::Interrupting {
            return pause(core, &mut current);
        }
        match review {
            Err(_) => {
                return fail(
                    core,
                    current,
                    "Unsupported or unsafe step, or the project changed. No action taken.",
                );
            }
            Ok(Some(review)) => {
                let summary = review.preview.clone();
                current.state = JobState::AwaitingApproval;
                current.interruption_reason = Some(InterruptionReason::ApprovalBoundary);
                current.last_progress_message =
                    format!("Review needed for step {}: {}", step_index + 1, step.label);
                guard.review = Some((Instant::now(), review));
                return save(
                    core,
                    &mut current,
                    ProgressEventKind::ApprovalRequired { summary },
                );
            }
            Ok(None) => {}
        }
        // Only test executors may perform synthetic mutations in a worker.
        // Even there, reserve the replay fence before dispatch.
        if step.effect_kind.has_side_effect() {
            #[cfg(not(test))]
            return fail(core, current, "A change requires owner review.");
            #[cfg(test)]
            {
                current
                    .committed_effect_keys
                    .push(step.effect_key.clone().unwrap());
                let checkpoint_seq = current.checkpoint_seq + 1;
                save(
                    core,
                    &mut current,
                    ProgressEventKind::CheckpointSaved { checkpoint_seq },
                )?;
            }
        }
        core.lock_state().emit_for_entry(
            id,
            ProgressEventKind::StepStarted {
                step_index,
                step_id: step.step_id.clone(),
            },
            format!(
                "Running step {} of {}: {}",
                step_index + 1,
                cp.steps.len(),
                step.label
            ),
            core.config.max_pending_events,
        );
        drop(guard);
        let result = core.executor.execute_step(&StepExecutionContext {
            #[cfg(test)]
            attempt: cp.attempt,
            goal: &cp.goal,
            step,
            completed_steps: &cp.completed_steps,
            workspace: &folder,
            cancel: &signals.cancel,
            interrupt: &signals.interrupt,
        });
        let _guard = runtime
            .control_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut cp = core.snapshot(id);
        if !live(core, &cp, signals) {
            return Ok(());
        }
        match result {
            Ok(output) => {
                done += 1;
                commit_step(
                    core,
                    &mut cp,
                    output,
                    done,
                    started.elapsed() >= Duration::from_secs(30),
                )?;
                if cp.state != JobState::Running {
                    return Ok(());
                }
            }
            Err(StepExecutionError::Interrupted) => {
                if step.effect_kind.has_side_effect() {
                    cp.committed_effect_keys.pop();
                }
                return pause(core, &mut cp);
            }
            Err(StepExecutionError::Cancelled) => {
                cp.state = JobState::Cancelled;
                cp.last_progress_message = "Cancelled.".into();
                return save(core, &mut cp, ProgressEventKind::Cancelled);
            }
            Err(StepExecutionError::Failed(reason)) => return fail(core, cp, &reason),
        }
    }
}
