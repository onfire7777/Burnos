//! Spoken-friendly formatters and coalescing adapters for progress updates,
//! cancellation feedback, and canonical terminal result states.
//!
//! Aligns with `docs/v2/HERMES.md`:
//! - Speak meaningful transitions and errors without narrating animation.
//! - Preserve the distinction between verified, unverified, failed, cancelled
//!   (with side-effect state), and outcome unknown.

use super::super::descriptor::{Descriptor, EntryId};
use super::super::lifecycle::{
    CancellationReason, ExecutionErrorCode, InvocationResult, ProgressPhase, ProgressSink,
    ProgressUpdate, SideEffectState, TerminalOutcome, VerificationStatus,
};
use super::metadata::{
    MAX_SPOKEN_UTTERANCE_LEN, ensure_sentence_end, humanize_identifier, sanitize_spoken_text,
};
use super::prompt::{build_parameter_prompt, format_scope_denial, format_validation_correction};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::Mutex;

/// Coalescing and verbosity policy for adapting raw [`ProgressUpdate`] events
/// into concise spoken updates without narrating rapid spinner ticks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpokenProgressPolicy {
    /// Minimum elapsed milliseconds between repeated `Running` updates unless phase or percent jumps.
    pub min_interval_ms: u64,
    /// Minimum percent change that triggers a spoken milestone during `Running`.
    pub min_percent_delta: u8,
    /// Whether to speak `Queued` updates.
    pub speak_queued: bool,
    /// Whether to speak internal `Validating` updates.
    pub speak_validating: bool,
    /// Whether to speak `Finalizing` updates (usually immediately followed by terminal summary).
    pub speak_finalizing: bool,
    /// Maximum UTF-8 bytes per emitted spoken progress utterance.
    pub max_spoken_bytes: usize,
}

impl Default for SpokenProgressPolicy {
    fn default() -> Self {
        Self {
            min_interval_ms: 1_000,
            min_percent_delta: 25,
            speak_queued: false,
            speak_validating: false,
            speak_finalizing: false,
            max_spoken_bytes: MAX_SPOKEN_UTTERANCE_LEN,
        }
    }
}

/// Concise, TTS-ready progress event emitted by [`SpokenProgressAdapter`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpokenProgressEvent {
    pub invocation_id: String,
    pub entry_id: EntryId,
    pub sequence: u64,
    pub phase: ProgressPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent: Option<u8>,
    pub spoken_text: String,
    pub timestamp_ms: u64,
}

/// Sink receiving concise spoken progress events.
pub trait SpokenProgressSink: Send + Sync {
    fn emit_spoken(&self, event: SpokenProgressEvent);
}

/// Spoken progress sink that discards all events.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopSpokenProgressSink;

impl SpokenProgressSink for NoopSpokenProgressSink {
    fn emit_spoken(&self, _event: SpokenProgressEvent) {}
}

/// Closure-backed [`SpokenProgressSink`].
pub struct FnSpokenProgressSink<F>(pub F);

impl<F> SpokenProgressSink for FnSpokenProgressSink<F>
where
    F: Fn(SpokenProgressEvent) + Send + Sync,
{
    fn emit_spoken(&self, event: SpokenProgressEvent) {
        (self.0)(event);
    }
}

/// Bounded in-memory collector of spoken progress events (drops oldest when full).
pub struct SpokenProgressBuffer {
    capacity: usize,
    inner: Mutex<SpokenProgressBufferState>,
}

struct SpokenProgressBufferState {
    events: VecDeque<SpokenProgressEvent>,
    dropped: u64,
}

impl SpokenProgressBuffer {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            inner: Mutex::new(SpokenProgressBufferState {
                events: VecDeque::with_capacity(capacity.clamp(1, 64)),
                dropped: 0,
            }),
        }
    }

    pub fn snapshot(&self) -> Vec<SpokenProgressEvent> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .events
            .iter()
            .cloned()
            .collect()
    }

    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .events
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn dropped_count(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .dropped
    }
}

impl SpokenProgressSink for SpokenProgressBuffer {
    fn emit_spoken(&self, event: SpokenProgressEvent) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if state.events.len() >= self.capacity {
            state.events.pop_front();
            state.dropped += 1;
        }
        state.events.push_back(event);
    }
}

/// Bridges raw [`ProgressSink`] updates from a [`super::super::router::ToolSkillRouter`]
/// into coalesced, concise [`SpokenProgressEvent`] emissions.
pub struct SpokenProgressAdapter<'a> {
    spoken_name: String,
    policy: SpokenProgressPolicy,
    sink: &'a dyn SpokenProgressSink,
    state: Mutex<ProgressAdapterState>,
}

#[derive(Default)]
struct ProgressAdapterState {
    last_phase: Option<ProgressPhase>,
    last_timestamp_ms: Option<u64>,
    last_percent: Option<u8>,
    last_spoken_text: Option<String>,
    received: u64,
    suppressed: u64,
}

impl<'a> SpokenProgressAdapter<'a> {
    pub fn new(
        spoken_name: impl Into<String>,
        policy: SpokenProgressPolicy,
        sink: &'a dyn SpokenProgressSink,
    ) -> Self {
        let cleaned = sanitize_spoken_text(&spoken_name.into(), 80);
        Self {
            spoken_name: if cleaned.is_empty() {
                "Task".to_owned()
            } else {
                cleaned
            },
            policy,
            sink,
            state: Mutex::new(ProgressAdapterState::default()),
        }
    }

    pub fn received_count(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .received
    }

    pub fn suppressed_count(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .suppressed
    }
}

impl ProgressSink for SpokenProgressAdapter<'_> {
    fn emit(&self, update: ProgressUpdate) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.received += 1;

        let phase_allowed = match update.phase {
            ProgressPhase::Queued => self.policy.speak_queued,
            ProgressPhase::Validating => self.policy.speak_validating,
            ProgressPhase::Finalizing => self.policy.speak_finalizing,
            ProgressPhase::Authorizing
            | ProgressPhase::Starting
            | ProgressPhase::Running
            | ProgressPhase::Verifying
            | ProgressPhase::Cancelling => true,
        };
        if !phase_allowed {
            state.suppressed += 1;
            return;
        }

        let urgent_phase = matches!(
            update.phase,
            ProgressPhase::Cancelling | ProgressPhase::Authorizing
        );
        let phase_changed = state.last_phase != Some(update.phase);
        let percent_jumped = match (state.last_percent, update.percent) {
            (Some(prev), Some(curr)) => {
                curr >= prev.saturating_add(self.policy.min_percent_delta) || (curr == 100 && prev < 100)
            }
            (None, Some(_)) => true,
            _ => false,
        };
        let interval_elapsed = match state.last_timestamp_ms {
            Some(prev_ts) => update.timestamp_ms.saturating_sub(prev_ts) >= self.policy.min_interval_ms,
            None => true,
        };

        let should_emit = urgent_phase
            || phase_changed
            || percent_jumped
            || (interval_elapsed && !update.message.trim().is_empty());

        if !should_emit {
            state.suppressed += 1;
            return;
        }

        let spoken_text = format_progress_update(
            &self.spoken_name,
            &update,
            self.policy.max_spoken_bytes.max(32),
        );
        if spoken_text.is_empty() || state.last_spoken_text.as_deref() == Some(spoken_text.as_str()) {
            state.suppressed += 1;
            return;
        }

        state.last_phase = Some(update.phase);
        state.last_timestamp_ms = Some(update.timestamp_ms);
        state.last_percent = update.percent;
        state.last_spoken_text = Some(spoken_text.clone());
        drop(state);

        self.sink.emit_spoken(SpokenProgressEvent {
            invocation_id: update.invocation_id,
            entry_id: update.entry_id,
            sequence: update.sequence,
            phase: update.phase,
            percent: update.percent,
            spoken_text,
            timestamp_ms: update.timestamp_ms,
        });
    }
}

/// Formats a single [`ProgressUpdate`] into a concise spoken status line.
pub fn format_progress_update(
    spoken_name: &str,
    update: &ProgressUpdate,
    max_bytes: usize,
) -> String {
    let name = sanitize_spoken_text(spoken_name, 80);
    let name = if name.is_empty() {
        humanize_identifier(update.entry_id.as_str())
    } else {
        name
    };
    let msg = sanitize_spoken_text(&update.message, 160);

    let raw = match update.phase {
        ProgressPhase::Queued => format!("{name} is queued."),
        ProgressPhase::Validating => format!("Checking inputs for {name}."),
        ProgressPhase::Authorizing => format!("Waiting for approval for {name}."),
        ProgressPhase::Starting => {
            if msg.is_empty() {
                format!("Starting {name}.")
            } else {
                format!("Starting {name}: {}", ensure_sentence_end(&msg))
            }
        }
        ProgressPhase::Running => {
            let progress_clause = match (update.completed_steps, update.total_steps, update.percent) {
                (Some(done), Some(total), _) if total > 0 => format!("step {done} of {total}"),
                (_, _, Some(pct)) => format!("{pct} percent"),
                _ => String::new(),
            };
            match (progress_clause.is_empty(), msg.is_empty()) {
                (false, false) => format!("{name}: {progress_clause} — {}", ensure_sentence_end(&msg)),
                (false, true) => format!("{name}: {progress_clause}."),
                (true, false) => format!("{name}: {}", ensure_sentence_end(&msg)),
                (true, true) => format!("{name} is running."),
            }
        }
        ProgressPhase::Verifying => {
            if msg.is_empty() {
                format!("Checking the result of {name}.")
            } else {
                format!("Checking {name}: {}", ensure_sentence_end(&msg))
            }
        }
        ProgressPhase::Cancelling => format!("Stopping {name}."),
        ProgressPhase::Finalizing => format!("Finishing {name}."),
    };
    sanitize_spoken_text(&raw, max_bytes)
}

/// Structured spoken cancellation summary preserving reason and side-effect state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpokenCancellationFeedback {
    pub reason: CancellationReason,
    pub side_effect_state: SideEffectState,
    pub has_partial_output: bool,
    pub needs_inspection: bool,
    pub spoken_text: String,
}

/// Formats a concise spoken cancellation summary that explicitly reports why
/// execution stopped and whether any side effects occurred.
pub fn format_cancellation(
    spoken_name: &str,
    reason: &CancellationReason,
    side_effect_state: SideEffectState,
    has_partial_output: bool,
) -> SpokenCancellationFeedback {
    let name = sanitize_spoken_text(spoken_name, 80);
    let name = if name.is_empty() {
        "the action".to_owned()
    } else {
        name
    };

    let lead = match reason {
        CancellationReason::UserRequested => format!("Cancelled {name}."),
        CancellationReason::VoiceStopInterrupt => format!("Stopped {name}."),
        CancellationReason::Timeout => format!("Stopped {name} because it timed out."),
        CancellationReason::ScopeRevoked => {
            format!("Stopped {name} because permission was revoked.")
        }
        CancellationReason::Superseded => {
            format!("Stopped {name} for your newer request.")
        }
        CancellationReason::ParentCancelled => {
            format!("Stopped {name} because the parent task was cancelled.")
        }
        CancellationReason::SystemShutdown => {
            format!("Stopped {name} because the app is closing.")
        }
        CancellationReason::Custom(custom) => {
            let cleaned = sanitize_spoken_text(custom, 80);
            if cleaned.is_empty() {
                format!("Stopped {name}.")
            } else {
                format!("Stopped {name}: {}", ensure_sentence_end(&cleaned))
            }
        }
    };

    let (effect_sentence, needs_inspection) = match side_effect_state {
        SideEffectState::None => ("Nothing was changed.", false),
        SideEffectState::ConfirmedReverted => ("Changes were reverted.", false),
        SideEffectState::Applied => (
            "Changes had already been applied before it stopped.",
            true,
        ),
        SideEffectState::Unknown => (
            "Some changes may have already taken effect, so check before retrying.",
            true,
        ),
    };

    let partial_clause = if has_partial_output {
        " Partial output is available."
    } else {
        ""
    };

    let spoken_text = sanitize_spoken_text(
        &format!("{lead} {effect_sentence}{partial_clause}"),
        MAX_SPOKEN_UTTERANCE_LEN,
    );

    SpokenCancellationFeedback {
        reason: reason.clone(),
        side_effect_state,
        has_partial_output,
        needs_inspection,
        spoken_text,
    }
}

/// High-level spoken classification preserving `HERMES.md` verification and uncertainty states.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpokenOutcomeKind {
    Verified,
    SucceededUnverified,
    Succeeded,
    NeedsInput,
    ScopeDenied,
    NotFound,
    Cancelled,
    Failed,
    OutcomeUnknown,
}

/// Concise, voice-ready rendering of an [`InvocationResult`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpokenTerminalSummary {
    pub invocation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_id: Option<EntryId>,
    pub spoken_name: String,
    pub kind: SpokenOutcomeKind,
    pub retryable: bool,
    pub needs_inspection: bool,
    pub output_truncated: bool,
    pub spoken_text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancellation: Option<SpokenCancellationFeedback>,
}

/// Formats an [`InvocationResult`] into a concise spoken terminal summary.
pub fn format_invocation_result(
    result: &InvocationResult,
    descriptor: Option<&Descriptor>,
) -> SpokenTerminalSummary {
    let spoken_name = descriptor
        .map(|d| sanitize_spoken_text(&d.voice.spoken_name, 80))
        .or_else(|| {
            result
                .entry_id
                .as_ref()
                .map(|id| humanize_identifier(id.as_str()))
        })
        .unwrap_or_else(|| humanize_identifier(&result.requested_target));
    let spoken_name = if spoken_name.is_empty() {
        "the action".to_owned()
    } else {
        spoken_name
    };

    let truncation_cue = if result.output_truncated {
        " Output was trimmed; say read more for details."
    } else {
        ""
    };

    match &result.outcome {
        TerminalOutcome::Success {
            verification,
            summary,
            ..
        } => {
            let clean_summary = sanitize_spoken_text(summary, 180);
            match verification {
                VerificationStatus::Verified { evidence } => {
                    let body = if clean_summary.is_empty() {
                        format!("{spoken_name} finished and was verified.")
                    } else {
                        format!(
                            "{spoken_name} verified: {}",
                            ensure_sentence_end(&clean_summary)
                        )
                    };
                    let evidence_cue = if let Some(first) = evidence.first() {
                        let snippet = sanitize_spoken_text(first, 64);
                        if snippet.is_empty() {
                            String::new()
                        } else {
                            format!(" Verified via {snippet}.")
                        }
                    } else {
                        String::new()
                    };
                    SpokenTerminalSummary {
                        invocation_id: result.invocation_id.clone(),
                        entry_id: result.entry_id.clone(),
                        spoken_name,
                        kind: SpokenOutcomeKind::Verified,
                        retryable: false,
                        needs_inspection: false,
                        output_truncated: result.output_truncated,
                        spoken_text: sanitize_spoken_text(
                            &format!("{body}{evidence_cue}{truncation_cue}"),
                            MAX_SPOKEN_UTTERANCE_LEN,
                        ),
                        cancellation: None,
                    }
                }
                VerificationStatus::Unverified { note } => {
                    let note_clean = sanitize_spoken_text(note, 100);
                    let body = if clean_summary.is_empty() {
                        format!("{spoken_name} ran, but the result was not verified.")
                    } else {
                        format!(
                            "{spoken_name} ran, unverified: {}",
                            ensure_sentence_end(&clean_summary)
                        )
                    };
                    let note_part = if note_clean.is_empty() {
                        String::new()
                    } else {
                        format!(" {}", ensure_sentence_end(&note_clean))
                    };
                    SpokenTerminalSummary {
                        invocation_id: result.invocation_id.clone(),
                        entry_id: result.entry_id.clone(),
                        spoken_name,
                        kind: SpokenOutcomeKind::SucceededUnverified,
                        retryable: false,
                        needs_inspection: true,
                        output_truncated: result.output_truncated,
                        spoken_text: sanitize_spoken_text(
                            &format!("{body}{note_part}{truncation_cue}"),
                            MAX_SPOKEN_UTTERANCE_LEN,
                        ),
                        cancellation: None,
                    }
                }
                VerificationStatus::NotApplicable => {
                    let body = if clean_summary.is_empty() {
                        format!("{spoken_name} finished.")
                    } else {
                        format!("{spoken_name}: {}", ensure_sentence_end(&clean_summary))
                    };
                    SpokenTerminalSummary {
                        invocation_id: result.invocation_id.clone(),
                        entry_id: result.entry_id.clone(),
                        spoken_name,
                        kind: SpokenOutcomeKind::Succeeded,
                        retryable: false,
                        needs_inspection: false,
                        output_truncated: result.output_truncated,
                        spoken_text: sanitize_spoken_text(
                            &format!("{body}{truncation_cue}"),
                            MAX_SPOKEN_UTTERANCE_LEN,
                        ),
                        cancellation: None,
                    }
                }
            }
        }
        TerminalOutcome::InvalidInput {
            errors,
            missing_required,
        } => {
            let spoken_text = if let (Some(desc), Some(first_missing)) =
                (descriptor, missing_required.first())
            {
                build_parameter_prompt(
                    desc,
                    first_missing,
                    missing_required.len().saturating_sub(1),
                )
                .spoken_prompt
            } else if let Some(desc) = descriptor {
                format_validation_correction(desc, errors)
            } else if let Some(first_missing) = missing_required.first() {
                if first_missing.sensitive {
                    format!(
                        "{spoken_name} needs a protected value for {}. Please enter it securely.",
                        humanize_identifier(&first_missing.name)
                    )
                } else {
                    format!(
                        "{spoken_name} needs {} before it can run.",
                        humanize_identifier(&first_missing.name)
                    )
                }
            } else {
                format!("{spoken_name} received invalid inputs.")
            };
            SpokenTerminalSummary {
                invocation_id: result.invocation_id.clone(),
                entry_id: result.entry_id.clone(),
                spoken_name,
                kind: SpokenOutcomeKind::NeedsInput,
                retryable: true,
                needs_inspection: false,
                output_truncated: false,
                spoken_text: sanitize_spoken_text(&spoken_text, MAX_SPOKEN_UTTERANCE_LEN),
                cancellation: None,
            }
        }
        TerminalOutcome::ScopeDenied { denial } => {
            let notice = format_scope_denial(descriptor, denial);
            SpokenTerminalSummary {
                invocation_id: result.invocation_id.clone(),
                entry_id: result.entry_id.clone(),
                spoken_name: notice.spoken_name,
                kind: SpokenOutcomeKind::ScopeDenied,
                retryable: false,
                needs_inspection: false,
                output_truncated: false,
                spoken_text: notice.spoken_message,
                cancellation: None,
            }
        }
        TerminalOutcome::NotFound { requested_id } => {
            let target_name = humanize_identifier(requested_id);
            let shown = if target_name.is_empty() {
                spoken_name.clone()
            } else {
                target_name
            };
            SpokenTerminalSummary {
                invocation_id: result.invocation_id.clone(),
                entry_id: result.entry_id.clone(),
                spoken_name: shown.clone(),
                kind: SpokenOutcomeKind::NotFound,
                retryable: false,
                needs_inspection: false,
                output_truncated: false,
                spoken_text: sanitize_spoken_text(
                    &format!("I couldn't find {shown} in the active scope."),
                    MAX_SPOKEN_UTTERANCE_LEN,
                ),
                cancellation: None,
            }
        }
        TerminalOutcome::Cancelled {
            reason,
            partial_output,
            side_effect_state,
        } => {
            let fb = format_cancellation(
                &spoken_name,
                reason,
                *side_effect_state,
                partial_output.is_some(),
            );
            SpokenTerminalSummary {
                invocation_id: result.invocation_id.clone(),
                entry_id: result.entry_id.clone(),
                spoken_name,
                kind: SpokenOutcomeKind::Cancelled,
                retryable: !fb.needs_inspection,
                needs_inspection: fb.needs_inspection,
                output_truncated: result.output_truncated,
                spoken_text: fb.spoken_text.clone(),
                cancellation: Some(fb),
            }
        }
        TerminalOutcome::Error {
            code,
            message,
            retryable,
            ..
        } => {
            let clean_msg = sanitize_spoken_text(message, 160);
            let prefix = match code {
                ExecutionErrorCode::TimedOut => format!("{spoken_name} timed out"),
                ExecutionErrorCode::LimitExceeded => format!("{spoken_name} hit a safety limit"),
                ExecutionErrorCode::Unavailable => format!("{spoken_name} is currently unavailable"),
                ExecutionErrorCode::VersionMismatch => {
                    format!("{spoken_name} version did not match")
                }
                ExecutionErrorCode::ContentDrift => {
                    format!("{spoken_name} changed since it was last reviewed")
                }
                ExecutionErrorCode::InvalidOutput => {
                    format!("{spoken_name} returned an unexpected output")
                }
                ExecutionErrorCode::HandlerFailed | ExecutionErrorCode::Internal => {
                    format!("{spoken_name} failed")
                }
            };
            let retry_cue = if *retryable {
                " You can try again."
            } else {
                ""
            };
            let body = if clean_msg.is_empty() {
                format!("{prefix}.{retry_cue}")
            } else {
                format!("{prefix}: {}{retry_cue}", ensure_sentence_end(&clean_msg))
            };
            SpokenTerminalSummary {
                invocation_id: result.invocation_id.clone(),
                entry_id: result.entry_id.clone(),
                spoken_name,
                kind: SpokenOutcomeKind::Failed,
                retryable: *retryable,
                needs_inspection: false,
                output_truncated: result.output_truncated,
                spoken_text: sanitize_spoken_text(&body, MAX_SPOKEN_UTTERANCE_LEN),
                cancellation: None,
            }
        }
        TerminalOutcome::OutcomeUnknown {
            message,
            possible_side_effect,
            evidence,
        } => {
            let clean_msg = sanitize_spoken_text(message, 140);
            let lead = if clean_msg.is_empty() {
                format!("I couldn't confirm whether {spoken_name} finished.")
            } else {
                format!(
                    "Outcome unknown for {spoken_name}: {}",
                    ensure_sentence_end(&clean_msg)
                )
            };
            let side_effect_warn = if *possible_side_effect {
                " Changes may have already taken effect, so check before retrying."
            } else {
                " Check the current state before retrying."
            };
            let evidence_note = if let Some(first) = evidence.first() {
                let snippet = sanitize_spoken_text(first, 60);
                if snippet.is_empty() {
                    String::new()
                } else {
                    format!(" Last observed: {snippet}.")
                }
            } else {
                String::new()
            };
            SpokenTerminalSummary {
                invocation_id: result.invocation_id.clone(),
                entry_id: result.entry_id.clone(),
                spoken_name,
                kind: SpokenOutcomeKind::OutcomeUnknown,
                retryable: false,
                needs_inspection: true,
                output_truncated: result.output_truncated,
                spoken_text: sanitize_spoken_text(
                    &format!("{lead}{side_effect_warn}{evidence_note}"),
                    MAX_SPOKEN_UTTERANCE_LEN,
                ),
                cancellation: None,
            }
        }
    }
}
