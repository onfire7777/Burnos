//! Deterministic per-provider circuit breaker driven exclusively by [`crate::continuity::types::Clock`]
//! timestamps (zero wall-clock sleeps, zero background threads).

use crate::continuity::provider::classify::counts_toward_circuit;
use crate::continuity::traits::RetryPolicy;
use crate::continuity::types::{CircuitState, ProviderErrorKind};

/// Per-provider deterministic circuit breaker supporting `Closed`, `Open`, and `HalfOpen`
/// recovery probing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CircuitBreaker {
    failure_threshold: u8,
    cooldown_ms: u64,
    consecutive_failures: u8,
    opened_at_ms: Option<u64>,
    half_open_probe_in_flight: bool,
}

impl CircuitBreaker {
    /// Construct a new `Closed` circuit breaker configured from `policy`.
    pub const fn new(policy: RetryPolicy) -> Self {
        let threshold = if policy.circuit_failure_threshold == 0 {
            1
        } else {
            policy.circuit_failure_threshold
        };
        Self {
            failure_threshold: threshold,
            cooldown_ms: policy.circuit_cooldown_ms,
            consecutive_failures: 0,
            opened_at_ms: None,
            half_open_probe_in_flight: false,
        }
    }

    /// Number of consecutive provider-health failures currently recorded.
    pub const fn consecutive_failures(&self) -> u8 {
        self.consecutive_failures
    }

    /// Evaluate the deterministic [`CircuitState`] at `now_ms`.
    pub const fn state(&self, now_ms: u64) -> CircuitState {
        match self.opened_at_ms {
            None => CircuitState::Closed,
            Some(opened_at) => {
                if now_ms.saturating_sub(opened_at) >= self.cooldown_ms {
                    CircuitState::HalfOpen
                } else {
                    CircuitState::Open {
                        opened_at_ms: opened_at,
                        cooldown_ms: self.cooldown_ms,
                    }
                }
            }
        }
    }

    /// Attempt to acquire permission to execute a request at `now_ms`.
    ///
    /// - `Closed`: always returns `true`.
    /// - `Open`: returns `false` (short-circuits immediately).
    /// - `HalfOpen`: returns `true` for a single probe request and `false` while that probe
    ///   is still in flight.
    pub fn try_acquire(&mut self, now_ms: u64) -> bool {
        match self.state(now_ms) {
            CircuitState::Closed => true,
            CircuitState::Open { .. } => false,
            CircuitState::HalfOpen => {
                if self.half_open_probe_in_flight {
                    false
                } else {
                    self.half_open_probe_in_flight = true;
                    true
                }
            }
        }
    }

    /// Record a successful provider response, resetting the circuit back to `Closed`.
    pub fn record_success(&mut self) {
        self.consecutive_failures = 0;
        self.opened_at_ms = None;
        self.half_open_probe_in_flight = false;
    }

    /// Record a classified provider failure at `now_ms`.
    ///
    /// Only infrastructure/provider-health errors (`counts_toward_circuit`) advance the
    /// failure counter or trip/re-open the breaker. Non-health failures (such as
    /// `PrivacyBlocked` or `Cancelled`) leave the circuit healthy and release any in-flight
    /// half-open probe slot.
    pub fn record_failure(&mut self, kind: ProviderErrorKind, now_ms: u64) {
        let was_half_open_probe = self.half_open_probe_in_flight;
        self.half_open_probe_in_flight = false;

        if !counts_toward_circuit(kind) {
            return;
        }

        if was_half_open_probe {
            // Probe failed: immediately re-open for a fresh cooldown period.
            self.consecutive_failures = self.failure_threshold;
            self.opened_at_ms = Some(now_ms);
            return;
        }

        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if self.consecutive_failures >= self.failure_threshold {
            self.opened_at_ms = Some(now_ms);
        }
    }

    /// Reset this circuit breaker back to `Closed` (e.g., on explicit operator reset).
    pub fn reset(&mut self) {
        self.record_success();
    }
}
