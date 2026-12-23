//! Deterministic bounded retry/backoff calculations and virtual-time wait hooks
//! for offline provider continuity testing (`t_d34bffe9`).

use crate::continuity::traits::RetryPolicy;
use crate::continuity::types::{CircuitState, ProviderErrorKind, ProviderId, VirtualClock};
use std::sync::Arc;

/// Compute deterministic bounded exponential backoff (in milliseconds) for a failed
/// 1-based `attempt` index, honoring optional `retry_after_ms` while strictly respecting
/// `policy.max_backoff_ms`.
///
/// Uses saturating arithmetic so extreme attempt counts or multipliers never overflow.
pub fn compute_backoff_ms(policy: &RetryPolicy, attempt: u8, retry_after_ms: Option<u64>) -> u64 {
    let cap = policy.max_backoff_ms;
    let multiplier = policy.backoff_multiplier.max(1);
    let exponent = attempt.saturating_sub(1);
    let mut delay = policy.initial_backoff_ms;
    for _ in 0..exponent {
        delay = delay.saturating_mul(multiplier);
        if delay >= cap {
            delay = cap;
            break;
        }
    }
    let with_hint = match retry_after_ms {
        Some(hint) => delay.max(hint),
        None => delay,
    };
    with_hint.min(cap)
}

/// Decoupled backoff wait hook so retry tests never invoke wall-clock `thread::sleep`.
pub trait RetrySleeper: Send + Sync {
    /// Wait (or advance virtual time) by `backoff_ms` milliseconds between retry attempts.
    fn sleep_ms(&mut self, backoff_ms: u64);
}

/// Zero-sleep recording sleeper used by default in deterministic offline tests.
#[derive(Clone, Debug, Default)]
pub struct RecordingSleeper {
    waits: Vec<u64>,
}

impl RecordingSleeper {
    /// Create an empty recording sleeper.
    pub const fn new() -> Self {
        Self { waits: Vec::new() }
    }

    /// Recorded backoff waits in chronological order.
    pub fn waits_ms(&self) -> &[u64] {
        &self.waits
    }

    /// Clear recorded waits.
    pub fn clear(&mut self) {
        self.waits.clear();
    }
}

impl RetrySleeper for RecordingSleeper {
    fn sleep_ms(&mut self, backoff_ms: u64) {
        self.waits.push(backoff_ms);
    }
}

/// Sleeper backed by a shared [`VirtualClock`] that advances virtual time by every
/// scheduled retry backoff without blocking wall-clock execution.
#[derive(Debug)]
pub struct VirtualClockSleeper {
    clock: Arc<VirtualClock>,
    waits: Vec<u64>,
}

impl VirtualClockSleeper {
    /// Construct a sleeper wired to `clock`.
    pub const fn new(clock: Arc<VirtualClock>) -> Self {
        Self {
            clock,
            waits: Vec::new(),
        }
    }

    /// Recorded backoff waits in chronological order.
    pub fn waits_ms(&self) -> &[u64] {
        &self.waits
    }
}

impl RetrySleeper for VirtualClockSleeper {
    fn sleep_ms(&mut self, backoff_ms: u64) {
        self.waits.push(backoff_ms);
        self.clock.advance_millis(backoff_ms);
    }
}

/// Outcome of one individual provider dispatch attempt inside a [`DispatchTrace`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttemptOutcome {
    /// Provider returned a validated, privacy-safe reply.
    Succeeded,
    /// Provider failed with a classified error kind.
    Failed(ProviderErrorKind),
    /// Candidate was skipped without calling the provider (e.g., open circuit, missing grant).
    Skipped(ProviderErrorKind),
}

/// Auditable, privacy-safe telemetry for one attempt during a `dispatch()` call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttemptRecord {
    /// Candidate provider targeted by this attempt.
    pub provider: ProviderId,
    /// Model ID targeted by this attempt.
    pub model_id: String,
    /// 1-based attempt number on this candidate (`0` if skipped before invocation).
    pub attempt: u8,
    /// Whether this candidate was a fallback route rather than the primary route.
    pub is_fallback: bool,
    /// Timestamp (ms) observed on the clock when this attempt ran.
    pub timestamp_ms: u64,
    /// Classified outcome of this attempt.
    pub outcome: AttemptOutcome,
    /// Backoff delay scheduled immediately after this attempt (`None` if no retry followed).
    pub scheduled_backoff_ms: Option<u64>,
    /// Provider circuit-breaker state observed after this attempt.
    pub circuit_after: CircuitState,
}

/// Complete privacy-safe trace of the most recent `dispatch()` execution.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DispatchTrace {
    /// Ordered list of every attempt and skipped candidate evaluated during dispatch.
    pub attempts: Vec<AttemptRecord>,
    /// Total backoff milliseconds scheduled across all transient retries.
    pub total_backoff_ms: u64,
    /// Whether dispatch ultimately completed on an approved fallback route.
    pub used_fallback: bool,
    /// Whether dispatch succeeded after at least one transient failure on the primary route.
    pub recovered_after_retry: bool,
}
