//! Cross-platform continuity integration seam (`t_ec8ae289`).
//!
//! ## Ownership & Boundaries
//! - Owned by Kanban task `t_ec8ae289` once `t_1869ca55`, `t_242ea898`, and
//!   `t_d34bffe9` complete.
//! - Wires [`LocalContextWindow`], [`MnemosyneAdapter`], and [`ProviderContinuityRouter`]
//!   together to run end-to-end synthetic verification across macOS and Windows profiles:
//!   full lifecycle/compaction/restart durability, cross-layer correction propagation,
//!   strict privacy isolation under switches/failures, and compound provider + Mnemosyne
//!   outage degradation.

use crate::continuity::context::{
    BoundedLocalContextWindow, StrictContextPrivacyGuard, hosted_turn, local_only_turn, local_turn,
};
use crate::continuity::mnemosyne::{
    BurnosMnemosyneAdapter, DEFAULT_BACKGROUND_RETRIEVAL_TIMEOUT_MS,
};
use crate::continuity::mnemosyne::{TurnEligibility, filter::screen_turn_for_observation};
use crate::continuity::privacy::{BaselinePrivacyGuard, PrivacyGuard, SensitivityReason};
use crate::continuity::provider::ContinuityProviderRouter;
use crate::continuity::traits::{
    LocalContextWindow, MnemosyneAdapter, ProviderContinuityRouter, TokenEstimator,
};
use crate::continuity::types::PlatformProfile;
use crate::continuity::types::{BURNOS_OWNER_ID, BURNOS_TENANT_ID};
use crate::continuity::{
    Clock, ContextPersistence, ExportTarget, FallbackPolicy, MemoryRecord, MnemosyneTransport,
    ModelRole, PrivacyDecision, ProviderErrorKind, ProviderResponse, ProviderRoute, RetrievalQuery,
    SessionGrantId, TurnId,
};
use crate::continuity::{
    ContextSnapshot, ContextTurn, ContinuityHandoff, CorrectionAction, CorrectionReceipt,
    ObservationId, PendingObservation, PrivacyLevel, RetractionReason,
};
use std::collections::BTreeSet;

// Voice chat has no terminal protocol. Refuse its control sequences outright:
// stripping an OSC sequence for detection but forwarding the original bytes can
// disclose its entire hidden payload. Inspect common invisible separators in a
// second copy only; never modify the text or attribution of accepted evidence.
struct VoiceGuard<'a>(&'a StrictContextPrivacyGuard);

impl VoiceGuard<'_> {
    fn hidden(&self, text: &str) -> Option<SensitivityReason> {
        if text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\r' | '\n' | '\t'))
        {
            return Some(SensitivityReason::AnsiObfuscatedSecret);
        }
        let invisible = |c| {
            matches!(c, '\u{ad}' | '\u{61c}' | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
        };
        if text.contains(invisible) {
            return self.0.detect_sensitivity(&text.replace(invisible, ""));
        }
        None
    }
}

impl PrivacyGuard for VoiceGuard<'_> {
    fn detect_sensitivity(&self, text: &str) -> Option<SensitivityReason> {
        self.hidden(text)
            .or_else(|| self.0.detect_sensitivity(text))
    }

    fn inspect(&self, text: &str, target: ExportTarget) -> PrivacyDecision {
        match self.hidden(text) {
            Some(reason) => PrivacyDecision::Block {
                reasons: vec![reason],
            },
            None => self.0.inspect(text, target),
        }
    }

    fn redact_for_diagnostics(&self, text: &str) -> String {
        if self.hidden(text).is_some() {
            BaselinePrivacyGuard::REDACTED_PLACEHOLDER.to_owned()
        } else {
            self.0.redact_for_diagnostics(text)
        }
    }
}

/// Thin dependency-injected integration harness combining the three continuity traits.
pub struct ContinuityOrchestrator<C, M, P, G, E>
where
    C: LocalContextWindow,
    M: MnemosyneAdapter,
    P: ProviderContinuityRouter,
    G: PrivacyGuard,
    E: TokenEstimator,
{
    /// Target platform profile under verification.
    pub platform: PlatformProfile,
    /// Bounded local context window (`t_1869ca55`).
    pub context: C,
    /// Rust-only Mnemosyne adapter (`t_242ea898`).
    pub memory: M,
    /// Model-provider continuity router (`t_d34bffe9`).
    pub router: P,
    /// Shared privacy guard.
    pub guard: G,
    /// Deterministic token estimator.
    pub estimator: E,
    review_required: bool,
    // Pause starts a new local prompt window without deleting the transcript.
    paused_after: Option<TurnId>,
}

impl<C, M, P, G, E> ContinuityOrchestrator<C, M, P, G, E>
where
    C: LocalContextWindow,
    M: MnemosyneAdapter,
    P: ProviderContinuityRouter,
    G: PrivacyGuard,
    E: TokenEstimator,
{
    /// Assemble the three decoupled continuity components for synthetic verification.
    pub const fn new(
        platform: PlatformProfile,
        context: C,
        memory: M,
        router: P,
        guard: G,
        estimator: E,
    ) -> Self {
        Self {
            platform,
            context,
            memory,
            router,
            guard,
            estimator,
            review_required: false,
            paused_after: None,
        }
    }
}

// Transitional envelope in the *same* atomic slot, never an extra archive.
// A v1-only reader rejects it rather than replaying a possibly erased turn.
const REVIEW: &[u8] = b"BURNOS-CORRECTION-PENDING v1\n";

/// Authority for this utterance, supplied by the owner, not the model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatScope {
    /// On-device chat with eligible memory retrieval and recording.
    Local,
    /// No memory service calls or hosted dispatch for this utterance.
    LocalOnly,
    /// This exact route was approved for the current voice session.
    Hosted(SessionGrantId),
}

/// Policy from BurnOS settings, not a second preference store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryMode {
    /// No long-term reads, writes or retries.
    Paused,
    /// Reads and explicit saves permitted; no automatic captures.
    ExplicitOnly,
    /// Eligible conversation turns may be observed.
    Automatic,
}

/// No raw memory text, service diagnostics or provider bodies in status messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recall {
    /// No lookup requested.
    Skipped,
    /// Verified records available to the local model.
    Hits(usize),
    /// No supported evidence.
    Abstained,
    /// Local chat can continue without a long-term memory answer.
    Unavailable,
}

/// A completed chat, not a claim that memory has already recorded the turn.
#[derive(Debug)]
pub struct ChatOutcome {
    /// Assigned by the local transcript.
    pub turn: TurnId,
    /// Includes the actual responding provider and any explicit fallback notice.
    pub reply: ProviderResponse,
    /// Separate from provider availability.
    pub recall: Recall,
    /// True only when the same durable transcript contains a delivery marker.
    pub queued: bool,
}

/// Counts only: never surface transport strings, observation IDs or prompts.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct DeliveryReport {
    /// Items processed, including terminal rejections.
    pub attempted: usize,
    /// Positive receipts, including idempotent replays.
    pub delivered: usize,
    /// Retained markers after applying the adapter's backoff and expiry rules.
    pub waiting: usize,
}

/// Only stable categories cross the voice-facing error boundary.
#[derive(Debug, PartialEq, Eq)]
pub enum ContinuityError {
    /// Ineligible input, route or authority.
    Policy,
    /// Invalid or inadmissible local state.
    Context,
    /// No durable acknowledgment from the host.
    Persistence,
    /// Memory service unavailable or rejected the operation.
    Memory,
    /// An interrupted correction needs owner reconciliation before further use.
    ReviewRequired,
    /// No complete answer; never record a partial turn.
    Provider(ProviderErrorKind),
}

impl<T: MnemosyneTransport, E: TokenEstimator>
    ContinuityOrchestrator<
        BoundedLocalContextWindow,
        BurnosMnemosyneAdapter<T>,
        ContinuityProviderRouter,
        StrictContextPrivacyGuard,
        E,
    >
{
    fn check_review(&self) -> Result<(), ContinuityError> {
        if self.review_required {
            Err(ContinuityError::ReviewRequired)
        } else {
            Ok(())
        }
    }

    /// Disable delivery first. Persist cancellation before allowing another
    /// mode. The host restores the selected mode before admitting new chat.
    pub fn set_memory_mode(
        &mut self,
        mode: MemoryMode,
        store: &mut dyn ContextPersistence,
    ) -> Result<(), ContinuityError> {
        self.check_review()?;
        if mode != MemoryMode::Automatic || self.memory.is_paused() || !self.memory.record_turns() {
            self.memory.pause();
            self.paused_after = None;
            let mut next = self.context.clone();
            for (id, _) in next.pending_observations() {
                next.set_turn_privacy_tag(id, crate::continuity::PrivacyTag::local_only())
                    .map_err(|_| ContinuityError::Context)?;
            }
            if mode == MemoryMode::Paused {
                next.clear_recap();
                next.revoke_hosted_grants();
                self.router.revoke_session_grants();
            }
            self.commit(next, store)?;
        }
        self.memory.set_record_turns(mode == MemoryMode::Automatic);
        if mode == MemoryMode::Paused {
            self.paused_after = Some(self.last_turn_id());
        } else {
            self.memory.resume();
        }
        Ok(())
    }

    fn last_turn_id(&self) -> TurnId {
        self.context.all_turns().last().map_or(TurnId(0), |t| t.id)
    }

    fn memory_ready(&mut self) -> bool {
        let config = self.memory.config();
        !self.memory.is_paused()
            && config.platform == self.platform
            && config.tenant_id == BURNOS_TENANT_ID
            && config.user_id == BURNOS_OWNER_ID
            && config.branch == "main"
            && self.memory.verify_handshake().is_ok()
    }

    fn recall(&mut self, prompt: &str) -> (Recall, Vec<MemoryRecord>) {
        let result = self.memory.retrieve(
            RetrievalQuery {
                query: prompt.to_owned(),
                conversation: self.context.conversation_id(),
                max_hits: 2,
                token_budget: 256,
                timeout_ms: DEFAULT_BACKGROUND_RETRIEVAL_TIMEOUT_MS,
            },
            &VoiceGuard(&self.guard),
        );
        if result.degraded.is_some() {
            (Recall::Unavailable, vec![])
        } else if result.abstained || result.hits.is_empty() {
            (Recall::Abstained, vec![])
        } else {
            (Recall::Hits(result.hits.len()), result.hits)
        }
    }

    // The window budgets historical context, not the new utterance or recall.
    // Fit the actual request here; also bound transitive lineage so a long
    // session cannot grow a single retained turn without limit.
    fn fit(
        &self,
        handoff: &mut ContinuityHandoff,
        scope: ChatScope,
        recordable: bool,
        mut available: usize,
    ) {
        let estimate = |s: &str| self.estimator.estimate_tokens(s);
        let mut sources = BTreeSet::new();
        const MAX_SOURCES: usize = 2 * crate::continuity::types::EXTENDED_CONTEXT_TURNS;
        handoff.memory_bindings.retain(|r| {
            let cost = estimate(&r.text);
            if cost > available || sources.len() + r.provenance.len() > MAX_SOURCES {
                return false;
            }
            sources.extend(r.provenance.iter().cloned());
            available -= cost;
            true
        });
        let history_budget = available;
        let view = &mut handoff.context_view;
        // The service may be absent for an entire session. Keep ordinary
        // unrecorded history usable on-device, never as input to a later
        // capture or hosted dispatch, including via a recap or fallback.
        let local_unrecorded = scope == ChatScope::Local && !recordable && !self.memory.is_paused();
        let eligible = |t: &ContextTurn| {
            if self.memory.is_paused() {
                return self.paused_after.is_some_and(|end| t.id > end)
                    && t.status.is_active()
                    && t.source_cids.is_empty()
                    && t.privacy.level == PrivacyLevel::LocalOnly
                    && !matches!(scope, ChatScope::Hosted(_));
            }
            t.status.is_active()
                && (scope == ChatScope::LocalOnly
                    || (t.privacy.level == PrivacyLevel::Ordinary
                        && (t.privacy.allow_mnemosyne || local_unrecorded)
                        && t.privacy.redacted_fields.is_empty()))
        };
        let before = view.turns.len();
        view.turns.retain(eligible);
        view.filtered_count += before - view.turns.len();
        let mut keep = 0;
        for turn in view.turns.iter().rev() {
            let cost = estimate(&turn.user_text).saturating_add(estimate(&turn.assistant_text));
            if cost > available {
                break;
            }
            sources.extend(turn.source_cids.iter().cloned());
            if sources.len() > MAX_SOURCES {
                break;
            }
            available -= cost;
            keep += 1;
        }
        view.compacted_count += view.turns.len() - keep;
        view.turns.drain(..view.turns.len() - keep);
        // Recaps are plain strings. Require a still-retained eligible source,
        // rather than trusting an unattributed or evicted carry entry.
        view.recap_excerpts.retain(|excerpt| {
            let cost = estimate(excerpt);
            if cost > available
                || !self.context.all_turns().iter().any(|t| {
                    eligible(t)
                        && t.source_cids.is_empty()
                        && crate::continuity::context::clip_normalized(
                            &t.user_text,
                            crate::continuity::context::MAX_RECAP_CHARS,
                        ) == *excerpt
                })
            {
                return false;
            }
            available -= cost;
            true
        });
        view.estimated_tokens = history_budget - available;
    }

    fn authorize(
        &mut self,
        route: &ProviderRoute,
        prompt: &str,
        scope: ChatScope,
    ) -> Result<usize, ContinuityError> {
        let target = match scope {
            ChatScope::Hosted(grant)
                if route.provider.is_hosted()
                    && route.grant == Some(grant)
                    && grant.0 != 0
                    && !self.router.is_grant_revoked(grant) =>
            {
                ExportTarget::HostedProvider { grant }
            }
            ChatScope::Local | ChatScope::LocalOnly
                if !route.provider.is_hosted() && route.grant.is_none() =>
            {
                ExportTarget::LocalModelPrompt
            }
            _ => return Err(ContinuityError::Policy),
        };
        if route.role != ModelRole::Chat
            || route.platform != self.platform
            || prompt.trim().is_empty()
            || VoiceGuard(&self.guard).inspect(prompt, target) != PrivacyDecision::Allow
        {
            return Err(ContinuityError::Policy);
        }
        // A router-wide chain is not consent to send this utterance to a
        // different hosted provider. Use a fresh primary approval instead.
        let local = |r: &ProviderRoute| {
            !r.provider.is_hosted()
                && r.grant.is_none()
                && r.role == ModelRole::Chat
                && r.platform == self.platform
        };
        let allowed = match self.router.fallback_policy() {
            FallbackPolicy::FailClosed => true,
            FallbackPolicy::ExplicitLocalFallback { local_route } => local(local_route),
            FallbackPolicy::ApprovedChain(routes) => routes.iter().all(local),
        };
        if !allowed {
            return Err(ContinuityError::Policy);
        }
        // A grant must not move to a different account, model or provider.
        if let Some(previous) = self.router.active_route(ModelRole::Chat)
            && previous.provider.is_hosted()
            && previous != route
        {
            if previous.grant == route.grant {
                return Err(ContinuityError::Policy);
            }
            self.router.revoke_session_grants();
            self.context.revoke_hosted_grants();
        }
        let budget = self.context.budget();
        let available = budget
            .token_ceiling
            .checked_sub(budget.reserved_reply_tokens)
            .and_then(|n| n.checked_sub(self.estimator.estimate_tokens(prompt)))
            .ok_or(ContinuityError::Context)?;
        Ok(available)
    }

    /// Build a fresh, single-use handoff for every completed chat. The caller owns
    /// cancellation and must supply a previously validated route, never model output.
    pub fn chat(
        &mut self,
        route: ProviderRoute,
        prompt: &str,
        scope: ChatScope,
        clock: &dyn Clock,
        store: &mut dyn ContextPersistence,
    ) -> Result<ChatOutcome, ContinuityError> {
        self.check_review()?;
        let available = self.authorize(&route, prompt, scope)?;
        let budget = self.context.budget();
        let said = clock.now_secs();
        let ready = scope != ChatScope::LocalOnly && self.memory_ready();
        let recordable = ready && self.memory.record_turns();
        let (mut recall, hits) = match scope {
            ChatScope::Local if ready => self.recall(prompt),
            ChatScope::Local if !self.memory.is_paused() => (Recall::Unavailable, vec![]),
            _ => (Recall::Skipped, vec![]),
        };
        self.router.clear_degraded_history();
        let (_, mut handoff) = self
            .router
            .switch_route(
                ModelRole::Chat,
                route,
                &self.context,
                &hits,
                &VoiceGuard(&self.guard),
                &self.estimator,
            )
            .map_err(|e| ContinuityError::Provider(e.kind))?;
        self.fit(&mut handoff, scope, recordable, available);
        if matches!(recall, Recall::Hits(_)) {
            recall = match handoff.memory_bindings.len() {
                0 => Recall::Abstained,
                count => Recall::Hits(count),
            };
        }
        let reply = self
            .router
            .dispatch(
                &handoff,
                prompt,
                self.context.budget().reserved_reply_tokens,
                clock,
                &VoiceGuard(&self.guard),
            )
            .map_err(|e| ContinuityError::Provider(e.kind))?;
        if self.estimator.estimate_tokens(&reply.text) > budget.reserved_reply_tokens {
            return Err(ContinuityError::Context);
        }
        let actual = self
            .router
            .last_dispatch_trace()
            .attempts
            .last()
            .ok_or(ContinuityError::Policy)?;
        if actual.provider != reply.provider || actual.model_id != reply.model_id {
            return Err(ContinuityError::Policy);
        }
        let id = self.context.conversation_id();
        let mut entry = match scope {
            ChatScope::LocalOnly => local_only_turn(id, prompt, &reply.text, said),
            ChatScope::Hosted(grant) if reply.provider.is_hosted() => {
                hosted_turn(id, prompt, &reply.text, said, grant)
            }
            _ if self.memory.is_paused() => local_only_turn(id, prompt, &reply.text, said),
            _ => local_turn(id, prompt, &reply.text, said),
        };
        if !recordable {
            entry.privacy.allow_mnemosyne = false;
            entry.allow_memory_lookup = false;
        }
        // Retire indirect answers too, even when a follow-up had no search hit.
        entry.source_cids = handoff
            .memory_bindings
            .iter()
            .flat_map(|r| &r.provenance)
            .chain(
                handoff
                    .context_view
                    .turns
                    .iter()
                    .flat_map(|t| &t.source_cids),
            )
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let mut next = self.context.clone();
        let turn = next
            .append_turn(entry, &VoiceGuard(&self.guard))
            .map_err(|_| ContinuityError::Context)?;
        // Write ahead of delivery. A failed commit cannot create an orphan
        // observation. Replaying a lost acknowledgment uses the exact same ID.
        let queued = recordable
            && matches!(
                screen_turn_for_observation(
                    next.get_turn(turn).ok_or(ContinuityError::Context)?,
                    &VoiceGuard(&self.guard)
                ),
                Ok(TurnEligibility::Eligible { .. })
            );
        if queued {
            next.set_pending_observation(
                turn,
                Some(PendingObservation {
                    observation_id: ObservationId::for_turn(id, turn, 1),
                    said_at_secs: said,
                    attempts: 0,
                    next_retry_at_secs: said,
                }),
            )
            .map_err(|_| ContinuityError::Context)?;
        }
        self.commit(next, store)?;
        Ok(ChatOutcome {
            turn,
            reply,
            recall,
            queued,
        })
    }

    fn commit(
        &mut self,
        next: BoundedLocalContextWindow,
        store: &mut dyn ContextPersistence,
    ) -> Result<(), ContinuityError> {
        next.persist_to(store, self.platform)
            .map_err(|_| ContinuityError::Persistence)?;
        self.context = next;
        Ok(())
    }

    /// One host-driven delivery pass, never a background job or another queue.
    pub fn flush(
        &mut self,
        clock: &dyn Clock,
        store: &mut dyn ContextPersistence,
    ) -> Result<DeliveryReport, ContinuityError> {
        self.check_review()?;
        let markers = self.context.pending_observations();
        if markers.is_empty() {
            return Ok(DeliveryReport::default());
        }
        if !self.memory_ready() {
            return Err(ContinuityError::Memory);
        }
        let mut pending: Vec<_> = markers.iter().map(|(_, p)| p.clone()).collect();
        let results = self.memory.drain_pending_retries(
            &mut pending,
            self.context.all_turns(),
            clock,
            &VoiceGuard(&self.guard),
        );
        if !results.is_empty() {
            let mut next = self.context.clone();
            for (turn, marker) in markers {
                let survivor = pending
                    .iter()
                    .find(|p| p.observation_id == marker.observation_id);
                next.set_pending_observation(turn, survivor.cloned())
                    .map_err(|_| ContinuityError::Context)?;
            }
            self.commit(next, store)?;
        }
        Ok(DeliveryReport {
            attempted: results.len(),
            delivered: results.iter().filter(|(_, r)| r.is_ok()).count(),
            waiting: pending.len(),
        })
    }

    // Return the original wording for matching statements that predate a CID.
    fn preflight(&mut self, action: &CorrectionAction) -> Result<Option<String>, ContinuityError> {
        let safe = |s: &str| {
            !s.trim().is_empty()
                && VoiceGuard(&self.guard).inspect(s, ExportTarget::MnemosyneStore)
                    == PrivacyDecision::Allow
                && !s.chars().any(char::is_control)
        };
        let exact = match action {
            CorrectionAction::ForgetMatching {
                query,
                confirm_token,
                expected_count,
            } => {
                if !safe(query)
                    || query.trim() != query
                    || query.chars().count() > self.memory.config().max_query_chars
                {
                    return Err(ContinuityError::Policy);
                }
                let preview = self
                    .memory
                    .preview_forget_matching(query, &VoiceGuard(&self.guard))
                    .map_err(|_| ContinuityError::Memory)?;
                if preview.count != *expected_count || preview.confirm_token != *confirm_token {
                    return Err(ContinuityError::Policy);
                }
                None
            }
            CorrectionAction::Supersede {
                prior_cid: cid,
                expected_text,
                ..
            }
            | CorrectionAction::ForgetOne { cid, expected_text } => {
                if !safe(expected_text)
                    || expected_text.ends_with('…')
                    || expected_text.chars().count() >= self.memory.config().max_record_chars
                {
                    return Err(ContinuityError::Policy);
                }
                if let CorrectionAction::Supersede {
                    replacement_text, ..
                } = action
                {
                    crate::continuity::mnemosyne::filter::screen_replacement_text(
                        expected_text,
                        replacement_text,
                        self.memory.config().max_replacement_bytes,
                        &VoiceGuard(&self.guard),
                    )
                    .map_err(|_| ContinuityError::Policy)?;
                }
                let record = self
                    .memory
                    .get_verified_record(cid, &VoiceGuard(&self.guard))
                    .map_err(|_| ContinuityError::Memory)?
                    .ok_or(ContinuityError::Memory)?;
                if record.text != expected_text.trim() {
                    return Err(ContinuityError::Policy);
                }
                Some(record.text)
            }
            CorrectionAction::Redact { cid, reason } => {
                if !safe(reason) || reason.len() > 160 {
                    return Err(ContinuityError::Policy);
                }
                self.memory
                    .get_verified_record(cid, &VoiceGuard(&self.guard))
                    .map_err(|_| ContinuityError::Memory)?
                    .map(|r| r.text)
            }
        };
        Ok(exact)
    }

    /// Execute one previously approved correction. Never publish a replacement
    /// as dialogue: it must be read back through a new, verified retrieval.
    pub fn correct(
        &mut self,
        action: CorrectionAction,
        clock: &dyn Clock,
        store: &mut dyn ContextPersistence,
    ) -> Result<CorrectionReceipt, ContinuityError> {
        self.check_review()?;
        if !self.memory_ready() {
            return Err(ContinuityError::Memory);
        }
        let exact = self.preflight(&action)?;
        // There is no atomic transaction spanning the service and this window.
        // Fence the previous snapshot *before* the first possible write. Do not
        // retry a mutation or release the fence on a partial or ambiguous result.
        let prior = self
            .context
            .snapshot(self.platform)
            .map_err(|_| ContinuityError::Context)?;
        let fence = ContextSnapshot::new(self.platform, [REVIEW, &prior.payload].concat());
        store
            .save_snapshot(self.context.conversation_id(), &fence)
            .map_err(|_| ContinuityError::Persistence)?;
        self.review_required = true;
        let receipt = self
            .memory
            .apply_correction(action, &VoiceGuard(&self.guard))
            .map_err(|_| ContinuityError::ReviewRequired)?;
        if !receipt.verified {
            return Err(ContinuityError::ReviewRequired);
        }
        let now = clock.now_secs();
        let mut next = self.context.clone();
        // Erasure also scrubs inactive copies (e.g. a prior supersession).
        // Only the local projection changes; return the actual service receipt.
        let mut local = receipt.clone();
        local.privacy_redaction |= receipt.replacement_cid.is_none();
        next.apply_memory_correction(&local, now)
            .map_err(|_| ContinuityError::ReviewRequired)?;
        // The original statement may predate its CID. Match complete wording,
        // not loose topic overlap, for a single-record correction.
        if let Some(text) = exact {
            let normalized = crate::continuity::mnemosyne::normalize_for_compare(&text);
            let same = |line: &str| {
                line.trim() == text
                    || (!normalized.is_empty()
                        && crate::continuity::mnemosyne::normalize_for_compare(line) == normalized)
            };
            let ids: Vec<_> = next
                .all_turns()
                .iter()
                .filter(|t| {
                    let eligible = if receipt.replacement_cid.is_some() {
                        t.status.is_active()
                    } else {
                        t.privacy.level != PrivacyLevel::SensitiveBlocked
                    };
                    eligible && (same(&t.user_text) || same(&t.assistant_text))
                })
                .map(|t| t.id)
                .collect();
            for id in ids {
                let reason = if receipt.replacement_cid.is_some() {
                    let old_cid = receipt
                        .retired_cids
                        .first()
                        .ok_or(ContinuityError::ReviewRequired)?
                        .clone();
                    RetractionReason::MemorySuperseded { old_cid }
                } else {
                    RetractionReason::PrivacyRedacted
                };
                next.tombstone_turn(id, reason, now)
                    .map_err(|_| ContinuityError::ReviewRequired)?;
            }
        }
        next.clear_recap();
        self.commit(next, store)
            .map_err(|_| ContinuityError::ReviewRequired)?;
        self.review_required = false;
        Ok(receipt)
    }

    /// Restore into a candidate first. A corrupt or mis-keyed load must not
    /// replace the currently selected conversation.
    pub fn restore_chat(
        &mut self,
        store: &dyn ContextPersistence,
    ) -> Result<bool, ContinuityError> {
        let id = self.context.conversation_id();
        let Some(snapshot) = store
            .load_snapshot(id)
            .map_err(|_| ContinuityError::Persistence)?
        else {
            return Ok(false);
        };
        if snapshot.payload.starts_with(REVIEW) {
            self.review_required = true;
            return Err(ContinuityError::ReviewRequired);
        }
        self.check_review()?;
        let mut next = self.context.clone();
        next.restore(&snapshot)
            .map_err(|_| ContinuityError::Context)?;
        if next.conversation_id() != id
            || next.all_turns().iter().any(|t| {
                t.conversation != id
                    || t.pending_observation.as_ref().is_some_and(|p| {
                        p.observation_id != ObservationId::for_turn(id, t.id, 1)
                            || p.said_at_secs != t.created_at_secs
                    })
            })
        {
            return Err(ContinuityError::Policy);
        }
        self.router.revoke_session_grants();
        self.context = next;
        self.paused_after = self.memory.is_paused().then(|| self.last_turn_id());
        Ok(true)
    }
}
