//! Model-provider continuity, switching handoff, and outage-retry/fallback layer (`t_d34bffe9`).
//!
//! ## Ownership & Boundaries
//! - Owned by Kanban task `t_d34bffe9` (parallel with `t_1869ca55` and `t_242ea898`).
//! - Defers model catalog discovery, GGUF loading, OS HTTPS clients (`NSURLSession`/
//!   `WinHTTP`), and protected API-key fields already built by Codex (`src/models.rs`,
//!   `src/cloud/*`, `src/harness/providers.rs`).
//! - Implements [`ProviderContinuityRouter`] and synthetic [`crate::continuity::traits::ModelProvider`] test
//!   doubles covering mid-conversation route switching without leaking local-only turns
//!   or Mnemosyne memories to hosted routes, typed failure classification, bounded
//!   retry/backoff, deterministic circuit breaking, explicit opt-in fallback policy
//!   (never silent unrequested fallback), and privacy-safe voice diagnostics across
//!   both [`crate::continuity::types::PlatformProfile::MacOs`] and [`crate::continuity::types::PlatformProfile::Windows`].

pub mod circuit;
pub mod classify;
pub mod handoff;
pub mod mock;
pub mod retry;
pub mod router;

pub use circuit::CircuitBreaker;
pub use classify::{
    MacOsTransportError, PlatformTransportError, WindowsTransportError, classify_http_status,
    classify_platform_transport_error, counts_toward_circuit, default_voice_notice,
    parse_retry_after_ms, permits_explicit_fallback, sanitize_provider_error, scrub_voice_text,
    validate_model_id,
};
pub use handoff::{
    MAX_HOSTED_PROMPT_BYTES, build_dispatch_request, build_switch_handoff,
    is_memory_eligible_for_local, is_turn_eligible_for_hosted, is_turn_eligible_for_local,
};
pub use mock::{MockBehavior, MockProviderHandle, RecordedCall, ScriptedMockProvider};
pub use retry::{
    AttemptOutcome, AttemptRecord, DispatchTrace, RecordingSleeper, RetrySleeper,
    VirtualClockSleeper, compute_backoff_ms,
};
pub use router::ContinuityProviderRouter;

use crate::continuity::privacy::PrivacyGuard;
use crate::continuity::traits::{
    ContinuityHandoff, LocalContextWindow, ProviderContinuityRouter, ProviderResponse, RetryPolicy,
    SwitchDecision, TokenEstimator,
};
use crate::continuity::types::{
    CircuitState, Clock, DegradedState, FallbackPolicy, MemoryRecord, ModelRole, ProviderError,
    ProviderErrorKind, ProviderId, ProviderRoute,
};
use std::collections::BTreeMap;

/// Compilable interface stub for `t_d34bffe9` to replace with the continuity router.
#[derive(Debug)]
pub struct StubProviderRouter {
    routes: BTreeMap<ModelRole, ProviderRoute>,
    retry_policy: RetryPolicy,
    fallback_policy: FallbackPolicy,
    degraded: DegradedState,
    generation: u64,
}

impl Default for StubProviderRouter {
    fn default() -> Self {
        Self::new(RetryPolicy::default(), FallbackPolicy::FailClosed)
    }
}

impl StubProviderRouter {
    /// Create a stub router with explicit retry and fallback policies.
    pub fn new(retry_policy: RetryPolicy, fallback_policy: FallbackPolicy) -> Self {
        Self {
            routes: BTreeMap::new(),
            retry_policy,
            fallback_policy,
            degraded: DegradedState::Healthy,
            generation: 0,
        }
    }

    /// Inspect configured retry policy.
    pub const fn retry_policy(&self) -> RetryPolicy {
        self.retry_policy
    }

    /// Inspect current handoff generation counter.
    pub const fn generation(&self) -> u64 {
        self.generation
    }
}

impl ProviderContinuityRouter for StubProviderRouter {
    fn active_route(&self, role: ModelRole) -> Option<&ProviderRoute> {
        self.routes.get(&role)
    }

    fn switch_route(
        &mut self,
        _role: ModelRole,
        next: ProviderRoute,
        _context: &dyn LocalContextWindow,
        _memory_bindings: &[MemoryRecord],
        _guard: &dyn PrivacyGuard,
        _estimator: &dyn TokenEstimator,
    ) -> Result<(SwitchDecision, ContinuityHandoff), ProviderError> {
        Err(ProviderError::new(
            ProviderErrorKind::Unimplemented,
            next.provider,
            "t_d34bffe9: switch_route",
        ))
    }

    fn dispatch(
        &mut self,
        handoff: &ContinuityHandoff,
        _user_prompt: &str,
        _max_output_tokens: usize,
        _clock: &dyn Clock,
        _guard: &dyn PrivacyGuard,
    ) -> Result<ProviderResponse, ProviderError> {
        Err(ProviderError::new(
            ProviderErrorKind::Unimplemented,
            handoff.active_route.provider.clone(),
            "t_d34bffe9: dispatch",
        ))
    }

    fn circuit_state(&self, _provider: &ProviderId, _clock: &dyn Clock) -> CircuitState {
        CircuitState::Closed
    }

    fn degraded_state(&self) -> &DegradedState {
        &self.degraded
    }

    fn fallback_policy(&self) -> &FallbackPolicy {
        &self.fallback_policy
    }

    fn set_fallback_policy(&mut self, policy: FallbackPolicy) {
        self.fallback_policy = policy;
    }

    fn revoke_session_grants(&mut self) {
        self.generation = self.generation.saturating_add(1);
        self.routes.retain(|_, r| !r.provider.is_hosted());
        if let FallbackPolicy::ApprovedChain(ref mut chain) = self.fallback_policy {
            chain.retain(|r| !r.provider.is_hosted());
        }
    }
}
