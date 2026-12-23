//! Clean, object-safe Rust router and handler trait contracts.
//!
//! Designed so bounded routing (`t_8f195e57`) and voice-first discovery/access
//! (`t_f8956f71`) can be implemented in parallel against one stable contract,
//! with zero async runtime, platform adapter, or job-continuity coupling.

use super::descriptor::{Descriptor, Version};
use super::lifecycle::{
    CancellationReason, CancellationToken, ExecutionErrorCode, InvocationResult,
    NoopProgressSink, ProgressPhase, ProgressSink, ProgressUpdate, SideEffectState,
    VerificationStatus,
};
use super::schema::{MissingField, ValidationError};
use super::scope::{ScopeContext, ScopeDenial};
use super::store::{ListQuery, Registry};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::atomic::{AtomicU64, Ordering};

/// Bounded execution limits enforced by concrete [`ToolSkillRouter`] implementations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouterLimits {
    pub max_concurrent_invocations: usize,
    pub default_timeout_ms: u64,
    pub default_max_output_bytes: usize,
    pub default_max_steps: u32,
    pub max_progress_events: usize,
}

impl Default for RouterLimits {
    fn default() -> Self {
        Self {
            max_concurrent_invocations: 8,
            default_timeout_ms: 30_000,
            default_max_output_bytes: 12 * 1024,
            default_max_steps: 16,
            max_progress_events: 128,
        }
    }
}

/// Request submitted to [`ToolSkillRouter::preflight`] or [`ToolSkillRouter::invoke`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InvocationRequest {
    pub invocation_id: String,
    /// Canonical `EntryId` or formal alias.
    pub target: String,
    pub input: Value,
    pub scope: ScopeContext,
    /// Optional expected version pin; rejects invocation if registered version differs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_version: Option<Version>,
    /// Optional expected skill SHA-256 content hash; rejects invocation on drift.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_content_hash: Option<String>,
    /// Optional per-call timeout cap (cannot exceed router/descriptor policy).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Optional per-call output byte budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_bytes: Option<usize>,
}

impl InvocationRequest {
    pub fn new(
        invocation_id: impl Into<String>,
        target: impl Into<String>,
        input: Value,
        scope: ScopeContext,
    ) -> Self {
        Self {
            invocation_id: invocation_id.into(),
            target: target.into(),
            input,
            scope,
            expected_version: None,
            expected_content_hash: None,
            timeout_ms: None,
            max_output_bytes: None,
        }
    }

    pub fn with_expected_version(mut self, version: Version) -> Self {
        self.expected_version = Some(version);
        self
    }

    pub fn with_expected_content_hash(mut self, hash: impl Into<String>) -> Self {
        self.expected_content_hash = Some(hash.into());
        self
    }

    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }

    pub fn with_max_output_bytes(mut self, max_output_bytes: usize) -> Self {
        self.max_output_bytes = Some(max_output_bytes);
        self
    }
}

/// Runtime context handed to a [`ToolHandler`] during dispatch.
pub struct ExecutionContext<'a> {
    pub invocation_id: &'a str,
    pub descriptor: &'a Descriptor,
    pub scope: &'a ScopeContext,
    pub cancel: &'a CancellationToken,
    progress: &'a dyn ProgressSink,
    pub max_output_bytes: usize,
    pub max_steps: u32,
    next_sequence: AtomicU64,
}

impl<'a> ExecutionContext<'a> {
    pub fn new(
        invocation_id: &'a str,
        descriptor: &'a Descriptor,
        scope: &'a ScopeContext,
        cancel: &'a CancellationToken,
        progress: &'a dyn ProgressSink,
        max_output_bytes: usize,
        max_steps: u32,
    ) -> Self {
        Self {
            invocation_id,
            descriptor,
            scope,
            cancel,
            progress,
            max_output_bytes,
            max_steps,
            next_sequence: AtomicU64::new(1),
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    pub fn check_cancelled(&self) -> Result<(), CancellationReason> {
        self.cancel.check()
    }

    /// Emits a monotonically sequenced progress update.
    pub fn emit_progress(
        &self,
        phase: ProgressPhase,
        completed_steps: Option<u32>,
        total_steps: Option<u32>,
        message: impl Into<String>,
        timestamp_ms: u64,
    ) -> u64 {
        let seq = self.next_sequence.fetch_add(1, Ordering::AcqRel);
        let mut update = ProgressUpdate::new(
            self.invocation_id,
            self.descriptor.id.clone(),
            seq,
            phase,
            message,
            timestamp_ms,
        );
        if let (Some(done), Some(total)) = (completed_steps, total_steps) {
            update = update.with_steps(done, total);
        }
        self.progress.emit(update);
        seq
    }

    /// Number of progress events emitted through this execution context so far.
    pub fn progress_emitted(&self) -> u64 {
        self.next_sequence.load(Ordering::Acquire).saturating_sub(1)
    }
}

/// Result returned by a concrete [`ToolHandler`] prior to router normalization.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum HandlerOutcome {
    Success {
        output: Value,
        verification: VerificationStatus,
        summary: String,
    },
    Cancelled {
        reason: CancellationReason,
        partial_output: Option<Value>,
        side_effect_state: SideEffectState,
    },
    Error {
        code: ExecutionErrorCode,
        message: String,
        retryable: bool,
        details: Option<Value>,
    },
    OutcomeUnknown {
        message: String,
        possible_side_effect: bool,
        evidence: Vec<String>,
    },
}

/// Synchronous, pure-Rust execution handler bound to a registered tool or skill.
pub trait ToolHandler: Send + Sync {
    fn execute(&self, input: Value, ctx: &ExecutionContext<'_>) -> HandlerOutcome;
}

/// Result of resolving a target name/alias within an active [`ScopeContext`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ResolveOutcome {
    Resolved {
        descriptor: Descriptor,
        approval_required: bool,
    },
    ScopeDenied {
        descriptor: Descriptor,
        denial: ScopeDenial,
    },
    NotFound {
        requested: String,
    },
}

/// Non-mutating preflight evaluation separating missing input, approval escalation,
/// scope denial, version/content drift, and ready-to-run state.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum PreflightOutcome {
    Ready {
        descriptor: Descriptor,
        matched_grant_id: Option<String>,
    },
    NeedsInput {
        descriptor: Descriptor,
        missing_required: Vec<MissingField>,
        validation_errors: Vec<ValidationError>,
    },
    NeedsApproval {
        descriptor: Descriptor,
        denial: ScopeDenial,
    },
    ScopeDenied {
        descriptor: Descriptor,
        denial: ScopeDenial,
    },
    VersionMismatch {
        descriptor: Descriptor,
        expected: Version,
        actual: Version,
    },
    ContentDrift {
        descriptor: Descriptor,
        expected_hash: String,
        actual_hash: Option<String>,
    },
    NotFound {
        requested: String,
    },
}

/// Owned entry match returned by [`ToolSkillRouter::discover`] so the trait stays object-safe.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScopedCatalogMatch {
    pub descriptor: Descriptor,
    pub approval_required: bool,
    pub match_score: u32,
}

/// Owned scope-filtered discovery catalog returned through [`ToolSkillRouter`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScopedCatalog {
    pub entries: Vec<ScopedCatalogMatch>,
    pub total_matched: usize,
    pub truncated: bool,
}

/// Object-safe router/invoker contract over the authoritative [`Registry`].
///
/// Concrete routing engines (`t_8f195e57`) implement this trait; voice-first
/// access layers (`t_f8956f71`) depend only on `&dyn ToolSkillRouter` and the
/// data types in `crate::registry`.
pub trait ToolSkillRouter: Send + Sync {
    /// Returns read-only access to the authoritative tool/skill registry.
    fn registry(&self) -> &Registry;

    /// Returns the bounded execution limits configured on this router.
    fn limits(&self) -> &RouterLimits;

    /// Discovers scope-accessible entries matching `query` in deterministic order.
    fn discover(&self, scope: &ScopeContext, query: &ListQuery) -> ScopedCatalog {
        let listing = self.registry().list_for_scope(scope, query);
        ScopedCatalog {
            entries: listing
                .entries
                .into_iter()
                .map(|item| ScopedCatalogMatch {
                    descriptor: item.descriptor.clone(),
                    approval_required: item.approval_required,
                    match_score: item.match_score,
                })
                .collect(),
            total_matched: listing.total_matched,
            truncated: listing.truncated,
        }
    }

    /// Resolves a canonical ID or alias against `scope` without executing it.
    fn resolve(&self, target: &str, scope: &ScopeContext) -> ResolveOutcome;

    /// Validates resolution, version/hash pins, scope/consent, and input schema
    /// without invoking any handler or causing side effects.
    fn preflight(&self, request: &InvocationRequest) -> PreflightOutcome;

    /// Executes a bounded invocation with progress emission, cooperative cancellation,
    /// and canonical terminal result normalization.
    fn invoke(
        &self,
        request: InvocationRequest,
        cancel: CancellationToken,
        progress: &dyn ProgressSink,
    ) -> InvocationResult;

    /// Convenience helper invoking with [`NoopProgressSink`].
    fn invoke_quiet(
        &self,
        request: InvocationRequest,
        cancel: CancellationToken,
    ) -> InvocationResult {
        self.invoke(request, cancel, &NoopProgressSink)
    }
}
