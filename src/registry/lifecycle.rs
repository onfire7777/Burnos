//! Execution lifecycle types: progress updates, cooperative cancellation tokens,
//! and canonical terminal result states.
//!
//! Strictly single-invocation and in-memory: job continuity (persistence and
//! cross-restart resumption) is deliberately excluded from this module.

use super::descriptor::{EntryId, EntryKind, Version};
use super::schema::{MissingField, ValidationError};
use super::scope::ScopeDenial;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

/// Maximum message length stored in a single progress update.
pub const MAX_PROGRESS_MESSAGE_LEN: usize = 256;

/// High-level lifecycle stage of an invocation (`HERMES.md`: distinguish proposed, running, verified, failed, outcome unknown).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionStage {
    Proposed,
    Validating,
    Authorizing,
    Running,
    Cancelling,
    Completed,
}

/// Reason why a cooperative cancellation signal was triggered.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancellationReason {
    UserRequested,
    VoiceStopInterrupt,
    Timeout,
    ScopeRevoked,
    Superseded,
    ParentCancelled,
    SystemShutdown,
    Custom(String),
}

impl fmt::Display for CancellationReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UserRequested => f.write_str("cancelled by user"),
            Self::VoiceStopInterrupt => f.write_str("interrupted by voice stop"),
            Self::Timeout => f.write_str("timed out"),
            Self::ScopeRevoked => f.write_str("scope or consent revoked"),
            Self::Superseded => f.write_str("superseded by a newer request"),
            Self::ParentCancelled => f.write_str("parent invocation cancelled"),
            Self::SystemShutdown => f.write_str("application shutting down"),
            Self::Custom(msg) => f.write_str(msg),
        }
    }
}

type CancelListener = Box<dyn FnOnce(&CancellationReason) + Send + 'static>;

struct CancellationInner {
    flag: Arc<AtomicBool>,
    state: Mutex<CancellationState>,
}

struct CancellationState {
    reason: Option<CancellationReason>,
    children: Vec<Weak<CancellationInner>>,
    listeners: Vec<CancelListener>,
}

/// Thread-safe, idempotent, hierarchical cooperative cancellation token.
///
/// Cancelling a parent token propagates `CancellationReason::ParentCancelled` to
/// all live child tokens; cancelling a child does not affect its parent.
/// Interoperates with BurnOS's `crate::tools::Cancel` (`Arc<AtomicBool>`) via
/// [`CancellationToken::cancel_flag`].
#[derive(Clone)]
pub struct CancellationToken {
    inner: Arc<CancellationInner>,
}

impl Default for CancellationToken {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for CancellationToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CancellationToken")
            .field("cancelled", &self.is_cancelled())
            .field("reason", &self.reason())
            .finish()
    }
}

impl CancellationToken {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(CancellationInner {
                flag: Arc::new(AtomicBool::new(false)),
                state: Mutex::new(CancellationState {
                    reason: None,
                    children: Vec::new(),
                    listeners: Vec::new(),
                }),
            }),
        }
    }

    /// Creates a child token that automatically cancels if `self` is cancelled.
    pub fn child(&self) -> Self {
        let child = Self::new();
        let mut parent_state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if parent_state.reason.is_some() || self.inner.flag.load(Ordering::Acquire) {
            drop(parent_state);
            child.cancel(CancellationReason::ParentCancelled);
            return child;
        }
        parent_state.children.retain(|w| w.strong_count() > 0);
        parent_state.children.push(Arc::downgrade(&child.inner));
        child
    }

    /// Signals cancellation with `reason`.
    ///
    /// Idempotent: returns `true` only on the first transition from active to
    /// cancelled and preserves the original reason across concurrent/repeated calls.
    pub fn cancel(&self, reason: CancellationReason) -> bool {
        let (children, listeners, effective_reason) = {
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if state.reason.is_some() {
                return false;
            }
            state.reason = Some(reason.clone());
            self.inner.flag.store(true, Ordering::Release);
            let children: Vec<Arc<CancellationInner>> = state
                .children
                .drain(..)
                .filter_map(|w| w.upgrade())
                .collect();
            let listeners = std::mem::take(&mut state.listeners);
            (children, listeners, reason)
        };

        for listener in listeners {
            listener(&effective_reason);
        }
        for child_inner in children {
            let child = Self { inner: child_inner };
            child.cancel(CancellationReason::ParentCancelled);
        }
        true
    }

    /// Fast lock-free check whether cancellation has been signalled.
    pub fn is_cancelled(&self) -> bool {
        self.inner.flag.load(Ordering::Acquire)
    }

    /// Returns the original cancellation reason, if cancelled.
    pub fn reason(&self) -> Option<CancellationReason> {
        let state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(reason) = &state.reason {
            Some(reason.clone())
        } else if self.inner.flag.load(Ordering::Acquire) {
            Some(CancellationReason::UserRequested)
        } else {
            None
        }
    }

    /// Returns `Err(reason)` if cancelled, otherwise `Ok(())`.
    pub fn check(&self) -> Result<(), CancellationReason> {
        if let Some(reason) = self.reason() {
            Err(reason)
        } else {
            Ok(())
        }
    }

    /// Returns a shared `Arc<AtomicBool>` compatible with `crate::tools::Cancel`.
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.inner.flag)
    }

    /// Registers a one-shot callback invoked once when cancellation fires
    /// (or immediately if already cancelled).
    pub fn on_cancel<F>(&self, callback: F)
    where
        F: FnOnce(&CancellationReason) + Send + 'static,
    {
        let already = {
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(reason) = &state.reason {
                Some(reason.clone())
            } else if self.inner.flag.load(Ordering::Acquire) {
                Some(CancellationReason::UserRequested)
            } else {
                state.listeners.push(Box::new(callback));
                return;
            }
        };
        if let Some(reason) = already {
            callback(&reason);
        }
    }
}

/// Phase reported on a structured progress update.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgressPhase {
    Queued,
    Validating,
    Authorizing,
    Starting,
    Running,
    Verifying,
    Cancelling,
    Finalizing,
}

/// Structured, monotonic progress event emitted during an invocation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgressUpdate {
    pub invocation_id: String,
    pub entry_id: EntryId,
    pub sequence: u64,
    pub phase: ProgressPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_steps: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_steps: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent: Option<u8>,
    pub message: String,
    pub timestamp_ms: u64,
}

impl ProgressUpdate {
    pub fn new(
        invocation_id: impl Into<String>,
        entry_id: EntryId,
        sequence: u64,
        phase: ProgressPhase,
        message: impl Into<String>,
        timestamp_ms: u64,
    ) -> Self {
        Self {
            invocation_id: invocation_id.into(),
            entry_id,
            sequence,
            phase,
            completed_steps: None,
            total_steps: None,
            percent: None,
            message: clip_progress_message(&message.into()),
            timestamp_ms,
        }
    }

    pub fn with_steps(mut self, completed: u32, total: u32) -> Self {
        self.completed_steps = Some(completed);
        self.total_steps = Some(total);
        if total > 0 {
            let pct = ((u64::from(completed).min(u64::from(total)) * 100) / u64::from(total)) as u8;
            self.percent = Some(pct);
        }
        self
    }

    pub fn with_percent(mut self, percent: u8) -> Self {
        self.percent = Some(percent.min(100));
        self
    }
}

fn clip_progress_message(message: &str) -> String {
    let cleaned = message.trim();
    if cleaned.len() <= MAX_PROGRESS_MESSAGE_LEN {
        return cleaned.to_owned();
    }
    let ellipsis_len = '…'.len_utf8();
    let end = cleaned.floor_char_boundary(MAX_PROGRESS_MESSAGE_LEN.saturating_sub(ellipsis_len));
    format!("{}…", cleaned[..end].trim_end())
}

/// Sink receiving progress updates during tool or skill execution.
pub trait ProgressSink: Send + Sync {
    fn emit(&self, update: ProgressUpdate);
}

/// Progress sink that discards all updates.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopProgressSink;

impl ProgressSink for NoopProgressSink {
    fn emit(&self, _update: ProgressUpdate) {}
}

/// Closure-backed [`ProgressSink`] for streaming hooks or focused tests.
pub struct FnProgressSink<F>(pub F);

impl<F> ProgressSink for FnProgressSink<F>
where
    F: Fn(ProgressUpdate) + Send + Sync,
{
    fn emit(&self, update: ProgressUpdate) {
        (self.0)(update);
    }
}

/// Bounded in-memory progress collector that drops oldest events once full.
pub struct BoundedProgressBuffer {
    capacity: usize,
    inner: Mutex<BoundedProgressState>,
}

struct BoundedProgressState {
    events: VecDeque<ProgressUpdate>,
    dropped: u64,
}

impl BoundedProgressBuffer {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            inner: Mutex::new(BoundedProgressState {
                events: VecDeque::with_capacity(capacity.clamp(1, 64)),
                dropped: 0,
            }),
        }
    }

    pub fn snapshot(&self) -> Vec<ProgressUpdate> {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.events.iter().cloned().collect()
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn dropped_count(&self) -> u64 {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).dropped
    }
}

impl ProgressSink for BoundedProgressBuffer {
    fn emit(&self, update: ProgressUpdate) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if state.events.len() >= self.capacity {
            state.events.pop_front();
            state.dropped += 1;
        }
        state.events.push_back(update);
    }
}

/// Verification status attached to a successful result (`HERMES.md`: never confuse dispatch with verified completion).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum VerificationStatus {
    Verified {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        evidence: Vec<String>,
    },
    Unverified {
        note: String,
    },
    NotApplicable,
}

/// Side-effect state reported when an invocation is cancelled mid-flight.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SideEffectState {
    None,
    ConfirmedReverted,
    Applied,
    Unknown,
}

/// Normalized failure classification for `TerminalOutcome::Error`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionErrorCode {
    HandlerFailed,
    InvalidOutput,
    TimedOut,
    LimitExceeded,
    Unavailable,
    VersionMismatch,
    ContentDrift,
    Internal,
}

/// Canonical terminal result states across every routing/execution path.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum TerminalOutcome {
    Success {
        output: Value,
        verification: VerificationStatus,
        summary: String,
    },
    InvalidInput {
        errors: Vec<ValidationError>,
        missing_required: Vec<MissingField>,
    },
    ScopeDenied {
        denial: ScopeDenial,
    },
    NotFound {
        requested_id: String,
    },
    Cancelled {
        reason: CancellationReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        partial_output: Option<Value>,
        side_effect_state: SideEffectState,
    },
    Error {
        code: ExecutionErrorCode,
        message: String,
        retryable: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        details: Option<Value>,
    },
    /// Preserves `docs/v2/HERMES.md` "outcome unknown" when dispatch or side effects cannot be verified.
    OutcomeUnknown {
        message: String,
        possible_side_effect: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        evidence: Vec<String>,
    },
}

impl TerminalOutcome {
    pub const fn status_label(&self) -> &'static str {
        match self {
            Self::Success {
                verification: VerificationStatus::Verified { .. },
                ..
            } => "verified",
            Self::Success { .. } => "succeeded",
            Self::InvalidInput { .. } => "invalid_input",
            Self::ScopeDenied { .. } => "scope_denied",
            Self::NotFound { .. } => "not_found",
            Self::Cancelled { .. } => "cancelled",
            Self::Error { .. } => "error",
            Self::OutcomeUnknown { .. } => "outcome_unknown",
        }
    }
}

/// Structured terminal envelope returned by [`super::router::ToolSkillRouter::invoke`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InvocationResult {
    pub invocation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_id: Option<EntryId>,
    pub requested_target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_version: Option<Version>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_kind: Option<EntryKind>,
    pub outcome: TerminalOutcome,
    pub progress_emitted: u64,
    pub elapsed_ms: u64,
    #[serde(default)]
    pub output_truncated: bool,
}

impl InvocationResult {
    pub fn is_success(&self) -> bool {
        matches!(self.outcome, TerminalOutcome::Success { .. })
    }

    pub fn is_verified(&self) -> bool {
        matches!(
            self.outcome,
            TerminalOutcome::Success {
                verification: VerificationStatus::Verified { .. },
                ..
            }
        )
    }

    pub fn is_cancelled(&self) -> bool {
        matches!(self.outcome, TerminalOutcome::Cancelled { .. })
    }

    pub fn is_scope_denied(&self) -> bool {
        matches!(self.outcome, TerminalOutcome::ScopeDenied { .. })
    }

    pub fn is_invalid_input(&self) -> bool {
        matches!(self.outcome, TerminalOutcome::InvalidInput { .. })
    }

    pub fn is_not_found(&self) -> bool {
        matches!(self.outcome, TerminalOutcome::NotFound { .. })
    }

    pub fn is_outcome_unknown(&self) -> bool {
        matches!(self.outcome, TerminalOutcome::OutcomeUnknown { .. })
    }

    pub const fn status_label(&self) -> &'static str {
        self.outcome.status_label()
    }
}
