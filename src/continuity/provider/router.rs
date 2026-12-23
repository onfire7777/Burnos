//! Core [`ContinuityProviderRouter`] implementing [`ProviderContinuityRouter`] (`t_d34bffe9`).

use crate::continuity::privacy::PrivacyGuard;
use crate::continuity::provider::circuit::CircuitBreaker;
use crate::continuity::provider::classify::{
    permits_explicit_fallback, sanitize_provider_error, scrub_voice_text,
};
use crate::continuity::provider::handoff::{build_dispatch_request, build_switch_handoff};
use crate::continuity::provider::retry::{
    AttemptOutcome, AttemptRecord, DispatchTrace, RecordingSleeper, RetrySleeper,
    compute_backoff_ms,
};
use crate::continuity::traits::{
    ContinuityHandoff, LocalContextWindow, ModelProvider, ProviderContinuityRouter,
    ProviderRequest, ProviderResponse, RetryPolicy, SwitchDecision, TokenEstimator,
};
use crate::continuity::types::{
    CircuitState, Clock, DegradedState, FallbackPolicy, MemoryRecord, ModelRole, ProviderError,
    ProviderErrorKind, ProviderId, ProviderRoute, SessionGrantId,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// Pure-Rust model-provider continuity router supporting mid-conversation switching,
/// explicit failure classification, bounded retry/backoff, deterministic circuit breaking,
/// and opt-in fallback policies across macOS and Windows profiles.
pub struct ContinuityProviderRouter {
    providers: BTreeMap<ProviderId, Box<dyn ModelProvider>>,
    circuits: BTreeMap<ProviderId, CircuitBreaker>,
    routes: BTreeMap<ModelRole, ProviderRoute>,
    role_generations: BTreeMap<ModelRole, u64>,
    seen_hosted_grants: BTreeSet<SessionGrantId>,
    revoked_grants: BTreeSet<SessionGrantId>,
    retry_policy: RetryPolicy,
    fallback_policy: FallbackPolicy,
    degraded: DegradedState,
    degraded_history: Vec<DegradedState>,
    last_trace: DispatchTrace,
    sleeper: Box<dyn RetrySleeper>,
    generation: u64,
}

impl Default for ContinuityProviderRouter {
    fn default() -> Self {
        Self::new(RetryPolicy::default(), FallbackPolicy::FailClosed)
    }
}

impl fmt::Debug for ContinuityProviderRouter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let registered: Vec<&ProviderId> = self.providers.keys().collect();
        f.debug_struct("ContinuityProviderRouter")
            .field("registered_providers", &registered)
            .field("routes", &self.routes)
            .field("role_generations", &self.role_generations)
            .field("retry_policy", &self.retry_policy)
            .field("fallback_policy", &self.fallback_policy)
            .field("degraded", &self.degraded)
            .field("generation", &self.generation)
            .finish()
    }
}

impl ContinuityProviderRouter {
    /// Create a new continuity router with explicit retry and fallback policies.
    pub fn new(retry_policy: RetryPolicy, fallback_policy: FallbackPolicy) -> Self {
        let mut router = Self {
            providers: BTreeMap::new(),
            circuits: BTreeMap::new(),
            routes: BTreeMap::new(),
            role_generations: BTreeMap::new(),
            seen_hosted_grants: BTreeSet::new(),
            revoked_grants: BTreeSet::new(),
            retry_policy,
            fallback_policy: FallbackPolicy::FailClosed,
            degraded: DegradedState::Healthy,
            degraded_history: Vec::new(),
            last_trace: DispatchTrace::default(),
            sleeper: Box::new(RecordingSleeper::new()),
            generation: 0,
        };
        router.set_fallback_policy(fallback_policy);
        router
    }

    /// Attach a custom [`RetrySleeper`] (e.g., [`crate::continuity::provider::retry::VirtualClockSleeper`]).
    pub fn with_sleeper(mut self, sleeper: Box<dyn RetrySleeper>) -> Self {
        self.sleeper = sleeper;
        self
    }

    /// Register a [`ModelProvider`] implementation and initialize its circuit breaker.
    pub fn register_provider(&mut self, provider: Box<dyn ModelProvider>) {
        let id = provider.id().clone();
        self.circuits
            .entry(id.clone())
            .or_insert_with(|| CircuitBreaker::new(self.retry_policy));
        self.providers.insert(id, provider);
    }

    /// Unregister a previously registered provider by identifier.
    pub fn unregister_provider(&mut self, id: &ProviderId) -> bool {
        self.circuits.remove(id);
        self.providers.remove(id).is_some()
    }

    /// Inspect configured [`RetryPolicy`].
    pub const fn retry_policy(&self) -> RetryPolicy {
        self.retry_policy
    }

    /// Inspect the monotonic global generation counter.
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Inspect the active generation bound to `role`, if any.
    pub fn role_generation(&self, role: ModelRole) -> Option<u64> {
        self.role_generations.get(&role).copied()
    }

    /// Returns `true` if `grant` has been explicitly revoked via [`Self::revoke_session_grants`].
    pub fn is_grant_revoked(&self, grant: SessionGrantId) -> bool {
        self.revoked_grants.contains(&grant)
    }

    /// Inspect the privacy-safe trace of the most recent [`Self::dispatch`] call.
    pub fn last_dispatch_trace(&self) -> &DispatchTrace {
        &self.last_trace
    }

    /// Inspect chronological [`DegradedState`] transitions observed across dispatches.
    pub fn degraded_history(&self) -> &[DegradedState] {
        &self.degraded_history
    }

    /// Clear accumulated degraded-state transition history.
    pub fn clear_degraded_history(&mut self) {
        self.degraded_history.clear();
    }

    /// Manually reset a provider's circuit breaker back to `Closed`.
    pub fn reset_circuit(&mut self, provider: &ProviderId) {
        if let Some(breaker) = self.circuits.get_mut(provider) {
            breaker.reset();
        }
    }

    fn record_degraded(&mut self, state: DegradedState) {
        self.degraded = state.clone();
        self.degraded_history.push(state);
    }

    fn validate_route_registration(&self, route: &ProviderRoute) -> Result<(), ProviderError> {
        if route.provider.is_hosted() {
            let grant = route.grant.ok_or_else(|| {
                ProviderError::new(
                    ProviderErrorKind::AuthDenied,
                    route.provider.clone(),
                    format!(
                        "{} requires an active session approval grant.",
                        route.provider.display_name()
                    ),
                )
            })?;
            if self.revoked_grants.contains(&grant) {
                return Err(ProviderError::new(
                    ProviderErrorKind::AuthDenied,
                    route.provider.clone(),
                    format!(
                        "Session approval for {} has ended. Re-approve or use local.",
                        route.provider.display_name()
                    ),
                ));
            }
        }
        let Some(provider) = self.providers.get(&route.provider) else {
            return Err(ProviderError::new(
                ProviderErrorKind::CapabilityMismatch,
                route.provider.clone(),
                format!(
                    "{} is not available on this router.",
                    route.provider.display_name()
                ),
            ));
        };
        if !provider.supports_role(route.role) {
            return Err(ProviderError::new(
                ProviderErrorKind::CapabilityMismatch,
                route.provider.clone(),
                format!(
                    "{} does not support the requested role.",
                    route.provider.display_name()
                ),
            ));
        }
        if !provider.supports_platform(route.platform) {
            return Err(ProviderError::new(
                ProviderErrorKind::CapabilityMismatch,
                route.provider.clone(),
                format!(
                    "{} is unavailable on this platform profile.",
                    route.provider.display_name()
                ),
            ));
        }
        Ok(())
    }

    fn validate_handoff_freshness(&self, handoff: &ContinuityHandoff) -> Result<(), ProviderError> {
        let route = &handoff.active_route;
        if route.provider.is_hosted() {
            match route.grant {
                None => {
                    return Err(ProviderError::new(
                        ProviderErrorKind::AuthDenied,
                        route.provider.clone(),
                        format!(
                            "{} requires an active session approval grant.",
                            route.provider.display_name()
                        ),
                    ));
                }
                Some(grant) if self.revoked_grants.contains(&grant) => {
                    return Err(ProviderError::new(
                        ProviderErrorKind::AuthDenied,
                        route.provider.clone(),
                        format!(
                            "Session approval for {} has ended. Say use local or re-approve.",
                            route.provider.display_name()
                        ),
                    ));
                }
                _ => {}
            }
        }

        let current_route = self.routes.get(&route.role);
        let current_gen = self.role_generations.get(&route.role).copied();
        if current_route != Some(route) || current_gen != Some(handoff.generation) {
            if route.provider.is_hosted() && current_route.is_none() {
                return Err(ProviderError::new(
                    ProviderErrorKind::AuthDenied,
                    route.provider.clone(),
                    format!(
                        "Session approval for {} is no longer active.",
                        route.provider.display_name()
                    ),
                ));
            }
            return Err(ProviderError::new(
                ProviderErrorKind::Cancelled,
                route.provider.clone(),
                "Stale provider handoff was superseded by a newer route switch.",
            ));
        }
        Ok(())
    }

    fn validate_response(
        &self,
        mut response: ProviderResponse,
        guard: &dyn PrivacyGuard,
    ) -> Result<ProviderResponse, ProviderError> {
        if response.text.trim().is_empty() || response.text.contains('\0') {
            return Err(ProviderError::new(
                ProviderErrorKind::MalformedStream,
                response.provider,
                "The provider returned an empty or corrupted reply.",
            ));
        }
        if guard.detect_sensitivity(&response.text).is_some() {
            return Err(ProviderError::new(
                ProviderErrorKind::PrivacyBlocked,
                response.provider,
                "The response may contain a sensitive credential and was blocked.",
            ));
        }
        response.text = response.text.trim().to_owned();
        Ok(response)
    }

    fn execute_route_with_retries(
        &mut self,
        request: &ProviderRequest,
        is_fallback: bool,
        clock: &dyn Clock,
        guard: &dyn PrivacyGuard,
    ) -> Result<ProviderResponse, ProviderError> {
        let provider_id = request.route.provider.clone();
        let max_attempts = self.retry_policy.max_attempts.max(1);
        let mut last_error: Option<ProviderError> = None;

        for attempt in 1..=max_attempts {
            let now_ms = clock.now_millis();
            let acquired = self
                .circuits
                .entry(provider_id.clone())
                .or_insert_with(|| CircuitBreaker::new(self.retry_policy))
                .try_acquire(now_ms);

            if !acquired {
                let circuit_after = self.circuit_state(&provider_id, clock);
                let err = ProviderError::new(
                    ProviderErrorKind::HardOutage,
                    provider_id.clone(),
                    format!(
                        "{} is temporarily paused after repeated failures. Try again shortly or say use local.",
                        provider_id.display_name()
                    ),
                );
                self.last_trace.attempts.push(AttemptRecord {
                    provider: provider_id,
                    model_id: request.route.model_id.clone(),
                    attempt: 0,
                    is_fallback,
                    timestamp_ms: now_ms,
                    outcome: AttemptOutcome::Skipped(ProviderErrorKind::HardOutage),
                    scheduled_backoff_ms: None,
                    circuit_after,
                });
                return Err(err);
            }

            let raw_result = match self.providers.get_mut(&provider_id) {
                Some(provider) => provider.complete(request, clock),
                None => Err(ProviderError::new(
                    ProviderErrorKind::CapabilityMismatch,
                    provider_id.clone(),
                    format!(
                        "{} is not available on this router.",
                        provider_id.display_name()
                    ),
                )),
            };

            let outcome = match raw_result {
                Ok(resp) => self.validate_response(resp, guard),
                Err(err) => Err(err),
            };

            let after_ms = clock.now_millis();
            match outcome {
                Ok(verified) => {
                    if let Some(breaker) = self.circuits.get_mut(&provider_id) {
                        breaker.record_success();
                    }
                    let circuit_after = self.circuit_state(&provider_id, clock);
                    self.last_trace.attempts.push(AttemptRecord {
                        provider: provider_id,
                        model_id: request.route.model_id.clone(),
                        attempt,
                        is_fallback,
                        timestamp_ms: now_ms,
                        outcome: AttemptOutcome::Succeeded,
                        scheduled_backoff_ms: None,
                        circuit_after,
                    });
                    if !is_fallback && attempt > 1 {
                        self.last_trace.recovered_after_retry = true;
                    }
                    return Ok(verified);
                }
                Err(raw_err) => {
                    let clean = sanitize_provider_error(raw_err, guard);
                    if let Some(breaker) = self.circuits.get_mut(&provider_id) {
                        breaker.record_failure(clean.kind, after_ms);
                    }
                    let circuit_after = self.circuit_state(&provider_id, clock);
                    let circuit_open = matches!(circuit_after, CircuitState::Open { .. });
                    let will_retry =
                        clean.is_retryable() && attempt < max_attempts && !circuit_open;

                    let scheduled_backoff_ms = if will_retry {
                        let retry_after = match clean.kind {
                            ProviderErrorKind::TransientRateLimit { retry_after_ms } => {
                                retry_after_ms
                            }
                            _ => None,
                        };
                        Some(compute_backoff_ms(&self.retry_policy, attempt, retry_after))
                    } else {
                        None
                    };

                    self.last_trace.attempts.push(AttemptRecord {
                        provider: provider_id.clone(),
                        model_id: request.route.model_id.clone(),
                        attempt,
                        is_fallback,
                        timestamp_ms: now_ms,
                        outcome: AttemptOutcome::Failed(clean.kind),
                        scheduled_backoff_ms,
                        circuit_after,
                    });

                    if let Some(backoff_ms) = scheduled_backoff_ms {
                        self.last_trace.total_backoff_ms =
                            self.last_trace.total_backoff_ms.saturating_add(backoff_ms);
                        let voice_notice = scrub_voice_text(
                            &format!(
                                "{} is temporarily busy. Retrying attempt {} of {}.",
                                provider_id.display_name(),
                                attempt.saturating_add(1),
                                max_attempts
                            ),
                            guard,
                        );
                        self.record_degraded(DegradedState::Retrying {
                            attempt,
                            max_attempts,
                            backoff_ms,
                            voice_notice,
                        });
                        self.sleeper.sleep_ms(backoff_ms);
                        last_error = Some(clean);
                    } else {
                        return Err(clean);
                    }
                }
            }
        }

        Err(last_error.unwrap_or_else(|| {
            ProviderError::new(
                ProviderErrorKind::HardOutage,
                provider_id,
                "Provider retries were exhausted.",
            )
        }))
    }

    fn fallback_voice_notice(
        from: &ProviderId,
        to: &ProviderId,
        reason: ProviderErrorKind,
        guard: &dyn PrivacyGuard,
    ) -> String {
        let cause = match reason {
            ProviderErrorKind::TransientRateLimit { .. } => "hit a rate limit",
            ProviderErrorKind::TransientTimeout => "timed out",
            ProviderErrorKind::HardOutage => "was unavailable",
            ProviderErrorKind::AuthDenied => "rejected session access",
            ProviderErrorKind::BillingExhausted => "ran out of credit",
            ProviderErrorKind::CapabilityMismatch => "could not handle this request",
            ProviderErrorKind::MalformedStream => "returned an incomplete reply",
            ProviderErrorKind::RedirectRefused => "attempted an unsafe redirect",
            ProviderErrorKind::PrivacyBlocked
            | ProviderErrorKind::Cancelled
            | ProviderErrorKind::Unimplemented => "stopped",
        };
        scrub_voice_text(
            &format!(
                "Using {} because {} {cause}.",
                to.display_name(),
                from.display_name()
            ),
            guard,
        )
    }

    fn collect_fallback_candidates(&mut self, clock: &dyn Clock) -> Vec<ProviderRoute> {
        match &self.fallback_policy {
            FallbackPolicy::FailClosed => Vec::new(),
            FallbackPolicy::ExplicitLocalFallback { local_route } => {
                if local_route.provider.is_hosted() {
                    let circuit_after = self.circuit_state(&local_route.provider, clock);
                    self.last_trace.attempts.push(AttemptRecord {
                        provider: local_route.provider.clone(),
                        model_id: local_route.model_id.clone(),
                        attempt: 0,
                        is_fallback: true,
                        timestamp_ms: clock.now_millis(),
                        outcome: AttemptOutcome::Skipped(ProviderErrorKind::AuthDenied),
                        scheduled_backoff_ms: None,
                        circuit_after,
                    });
                    Vec::new()
                } else {
                    vec![local_route.clone()]
                }
            }
            FallbackPolicy::ApprovedChain(chain) => chain.clone(),
        }
    }

    fn dispatch_fallbacks(
        &mut self,
        handoff: &ContinuityHandoff,
        primary_err: ProviderError,
        user_prompt: &str,
        max_output_tokens: usize,
        clock: &dyn Clock,
        guard: &dyn PrivacyGuard,
    ) -> Result<ProviderResponse, ProviderError> {
        let primary = &handoff.active_route;
        if !permits_explicit_fallback(primary_err.kind) {
            let notice = scrub_voice_text(&primary_err.safe_summary, guard);
            self.record_degraded(DegradedState::Unavailable {
                reason: primary_err.kind,
                voice_notice: notice,
            });
            return Err(primary_err);
        }

        let candidates = self.collect_fallback_candidates(clock);
        for candidate in candidates {
            if candidate.provider == primary.provider
                && candidate.model_id == primary.model_id
                && candidate.role == primary.role
            {
                continue;
            }
            if candidate.role != primary.role || candidate.platform != primary.platform {
                let circuit_after = self.circuit_state(&candidate.provider, clock);
                self.last_trace.attempts.push(AttemptRecord {
                    provider: candidate.provider.clone(),
                    model_id: candidate.model_id.clone(),
                    attempt: 0,
                    is_fallback: true,
                    timestamp_ms: clock.now_millis(),
                    outcome: AttemptOutcome::Skipped(ProviderErrorKind::CapabilityMismatch),
                    scheduled_backoff_ms: None,
                    circuit_after,
                });
                continue;
            }
            if let Err(reg_err) = self.validate_route_registration(&candidate) {
                let circuit_after = self.circuit_state(&candidate.provider, clock);
                self.last_trace.attempts.push(AttemptRecord {
                    provider: candidate.provider.clone(),
                    model_id: candidate.model_id.clone(),
                    attempt: 0,
                    is_fallback: true,
                    timestamp_ms: clock.now_millis(),
                    outcome: AttemptOutcome::Skipped(reg_err.kind),
                    scheduled_backoff_ms: None,
                    circuit_after,
                });
                continue;
            }
            let fallback_request = match build_dispatch_request(
                handoff,
                &candidate,
                user_prompt,
                max_output_tokens,
                true,
                guard,
            ) {
                Ok(req) => req,
                Err(req_err) => {
                    let clean_req = sanitize_provider_error(req_err, guard);
                    if !permits_explicit_fallback(clean_req.kind) {
                        let notice = scrub_voice_text(&clean_req.safe_summary, guard);
                        self.record_degraded(DegradedState::Unavailable {
                            reason: clean_req.kind,
                            voice_notice: notice,
                        });
                        return Err(clean_req);
                    }
                    let circuit_after = self.circuit_state(&candidate.provider, clock);
                    self.last_trace.attempts.push(AttemptRecord {
                        provider: candidate.provider.clone(),
                        model_id: candidate.model_id.clone(),
                        attempt: 0,
                        is_fallback: true,
                        timestamp_ms: clock.now_millis(),
                        outcome: AttemptOutcome::Skipped(clean_req.kind),
                        scheduled_backoff_ms: None,
                        circuit_after,
                    });
                    continue;
                }
            };

            match self.execute_route_with_retries(&fallback_request, true, clock, guard) {
                Ok(verified) => {
                    let voice_notice = Self::fallback_voice_notice(
                        &primary.provider,
                        &verified.provider,
                        primary_err.kind,
                        guard,
                    );
                    let fallen_back = DegradedState::FallenBack {
                        from: primary.provider.clone(),
                        to: verified.provider.clone(),
                        reason: primary_err.kind,
                        voice_notice,
                    };
                    self.last_trace.used_fallback = true;
                    self.record_degraded(fallen_back.clone());
                    return Ok(ProviderResponse {
                        degraded: fallen_back,
                        ..verified
                    });
                }
                Err(fb_err) => {
                    if !permits_explicit_fallback(fb_err.kind) {
                        let notice = scrub_voice_text(&fb_err.safe_summary, guard);
                        self.record_degraded(DegradedState::Unavailable {
                            reason: fb_err.kind,
                            voice_notice: notice,
                        });
                        return Err(fb_err);
                    }
                }
            }
        }

        let notice = scrub_voice_text(&primary_err.safe_summary, guard);
        self.record_degraded(DegradedState::Unavailable {
            reason: primary_err.kind,
            voice_notice: notice,
        });
        Err(primary_err)
    }
}

impl ProviderContinuityRouter for ContinuityProviderRouter {
    fn active_route(&self, role: ModelRole) -> Option<&ProviderRoute> {
        self.routes.get(&role)
    }

    fn switch_route(
        &mut self,
        role: ModelRole,
        next: ProviderRoute,
        context: &dyn LocalContextWindow,
        memory_bindings: &[MemoryRecord],
        guard: &dyn PrivacyGuard,
        estimator: &dyn TokenEstimator,
    ) -> Result<(SwitchDecision, ContinuityHandoff), ProviderError> {
        if next.role != role {
            return Err(ProviderError::new(
                ProviderErrorKind::CapabilityMismatch,
                next.provider,
                "Requested route role does not match target role.",
            ));
        }
        self.validate_route_registration(&next)?;

        let previous = self.routes.get(&role).cloned();
        let next_generation = self.generation.saturating_add(1);
        let (decision, handoff) = build_switch_handoff(
            role,
            previous,
            next.clone(),
            next_generation,
            context,
            memory_bindings,
            guard,
            estimator,
        )?;

        if next.provider.is_hosted()
            && let Some(grant) = next.grant
        {
            self.seen_hosted_grants.insert(grant);
        }
        self.generation = next_generation;
        self.role_generations.insert(role, next_generation);
        self.routes.insert(role, next);
        self.record_degraded(DegradedState::Healthy);

        Ok((decision, handoff))
    }

    fn dispatch(
        &mut self,
        handoff: &ContinuityHandoff,
        user_prompt: &str,
        max_output_tokens: usize,
        clock: &dyn Clock,
        guard: &dyn PrivacyGuard,
    ) -> Result<ProviderResponse, ProviderError> {
        self.last_trace = DispatchTrace::default();
        self.validate_handoff_freshness(handoff)
            .map_err(|e| sanitize_provider_error(e, guard))?;

        let primary = &handoff.active_route;

        if max_output_tokens == 0 || user_prompt.trim().is_empty() {
            let msg = if max_output_tokens == 0 {
                "Reply token budget must be greater than zero."
            } else {
                "Prompt text cannot be empty."
            };
            let err = ProviderError::new(
                ProviderErrorKind::CapabilityMismatch,
                primary.provider.clone(),
                msg,
            );
            self.record_degraded(DegradedState::Unavailable {
                reason: err.kind,
                voice_notice: err.safe_summary.clone(),
            });
            return Err(err);
        }

        let primary_result = match self.validate_route_registration(primary) {
            Err(reg_err) => {
                let clean = sanitize_provider_error(reg_err, guard);
                let circuit_after = self.circuit_state(&primary.provider, clock);
                self.last_trace.attempts.push(AttemptRecord {
                    provider: primary.provider.clone(),
                    model_id: primary.model_id.clone(),
                    attempt: 0,
                    is_fallback: false,
                    timestamp_ms: clock.now_millis(),
                    outcome: AttemptOutcome::Skipped(clean.kind),
                    scheduled_backoff_ms: None,
                    circuit_after,
                });
                Err(clean)
            }
            Ok(()) => match build_dispatch_request(
                handoff,
                primary,
                user_prompt,
                max_output_tokens,
                false,
                guard,
            ) {
                Err(req_err) => {
                    let clean = sanitize_provider_error(req_err, guard);
                    let circuit_after = self.circuit_state(&primary.provider, clock);
                    self.last_trace.attempts.push(AttemptRecord {
                        provider: primary.provider.clone(),
                        model_id: primary.model_id.clone(),
                        attempt: 0,
                        is_fallback: false,
                        timestamp_ms: clock.now_millis(),
                        outcome: AttemptOutcome::Skipped(clean.kind),
                        scheduled_backoff_ms: None,
                        circuit_after,
                    });
                    Err(clean)
                }
                Ok(request) => self.execute_route_with_retries(&request, false, clock, guard),
            },
        };

        match primary_result {
            Ok(verified) => {
                self.record_degraded(DegradedState::Healthy);
                Ok(ProviderResponse {
                    degraded: DegradedState::Healthy,
                    ..verified
                })
            }
            Err(primary_err) => self.dispatch_fallbacks(
                handoff,
                primary_err,
                user_prompt,
                max_output_tokens,
                clock,
                guard,
            ),
        }
    }

    fn circuit_state(&self, provider: &ProviderId, clock: &dyn Clock) -> CircuitState {
        self.circuits
            .get(provider)
            .map_or(CircuitState::Closed, |b| b.state(clock.now_millis()))
    }

    fn degraded_state(&self) -> &DegradedState {
        &self.degraded
    }

    fn fallback_policy(&self) -> &FallbackPolicy {
        &self.fallback_policy
    }

    fn set_fallback_policy(&mut self, policy: FallbackPolicy) {
        if let FallbackPolicy::ApprovedChain(ref chain) = policy {
            for route in chain {
                if route.provider.is_hosted()
                    && let Some(grant) = route.grant
                {
                    self.seen_hosted_grants.insert(grant);
                }
            }
        }
        self.fallback_policy = policy;
    }

    fn revoke_session_grants(&mut self) {
        self.generation = self.generation.saturating_add(1);

        let revoked_roles: Vec<ModelRole> = self
            .routes
            .iter()
            .filter_map(|(role, route)| {
                if route.provider.is_hosted() {
                    if let Some(grant) = route.grant {
                        self.revoked_grants.insert(grant);
                    }
                    Some(*role)
                } else {
                    None
                }
            })
            .collect();

        for role in revoked_roles {
            self.routes.remove(&role);
            self.role_generations.remove(&role);
        }

        if let FallbackPolicy::ApprovedChain(ref mut chain) = self.fallback_policy {
            for route in chain.iter() {
                if route.provider.is_hosted()
                    && let Some(grant) = route.grant
                {
                    self.revoked_grants.insert(grant);
                }
            }
            chain.retain(|r| !r.provider.is_hosted());
        }

        self.revoked_grants
            .extend(self.seen_hosted_grants.iter().copied());
    }
}
