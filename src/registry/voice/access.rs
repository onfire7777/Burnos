//! High-level voice-first discovery, preflight, and invocation facade over
//! [`ToolSkillRouter`].
//!
//! Strictly bounded to pure-Rust in-memory registry/routing access abstractions:
//! no platform adapters, no audio/TTS/STT I/O, and no durable job continuity.

use super::super::descriptor::EntryId;
use super::super::lifecycle::{CancellationToken, InvocationResult};
use super::super::router::{InvocationRequest, ResolveOutcome, ToolSkillRouter};
use super::super::scope::ScopeContext;
use super::super::store::ListQuery;
use super::discovery::{
    DisambiguationPrompt, DiscoveryOutcome, VoiceCandidate, VoiceDiscoveryConfig,
    VoiceLookupRequest, discover_for_voice,
};
use super::format::{
    NoopSpokenProgressSink, SpokenProgressAdapter, SpokenProgressPolicy, SpokenProgressSink,
    SpokenTerminalSummary, format_invocation_result,
};
use super::metadata::{
    DEFAULT_CATALOG_PAGE_SIZE, SpokenCatalogPage, VoiceEntryCard, format_spoken_catalog,
};
use super::prompt::{
    SpokenConfirmationPrompt, SpokenDenialNotice, SpokenParameterPrompt, VoicePreflightOutcome,
    build_preflight_outcome,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Result of invoking a tool or skill through [`VoiceAccessLayer`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VoiceInvocationResponse {
    pub result: InvocationResult,
    pub spoken: SpokenTerminalSummary,
    pub progress_received: u64,
    pub progress_suppressed: u64,
}

/// End-to-end outcome of a single voice-first discovery + preflight + dispatch turn.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum VoiceDispatchResult {
    Negated {
        utterance: String,
        spoken_message: String,
    },
    NoMatch {
        query: String,
        available_in_scope: usize,
        spoken_message: String,
    },
    NeedsDisambiguation {
        candidates: Vec<VoiceCandidate>,
        prompt: DisambiguationPrompt,
    },
    NeedsParameter {
        candidate: VoiceEntryCard,
        prompt: SpokenParameterPrompt,
        missing_count: usize,
        validation_error_count: usize,
    },
    NeedsInputCorrection {
        candidate: VoiceEntryCard,
        error_count: usize,
        spoken_prompt: String,
    },
    NeedsConfirmation {
        candidate: VoiceEntryCard,
        prompt: SpokenConfirmationPrompt,
    },
    Denied {
        notice: SpokenDenialNotice,
    },
    Completed {
        candidate: VoiceEntryCard,
        response: VoiceInvocationResponse,
    },
}

impl VoiceDispatchResult {
    /// Returns the concise spoken text suitable for immediate voice feedback.
    pub fn spoken_text(&self) -> &str {
        match self {
            Self::Negated { spoken_message, .. } => spoken_message,
            Self::NoMatch { spoken_message, .. } => spoken_message,
            Self::NeedsDisambiguation { prompt, .. } => &prompt.spoken_prompt,
            Self::NeedsParameter { prompt, .. } => &prompt.spoken_prompt,
            Self::NeedsInputCorrection { spoken_prompt, .. } => spoken_prompt,
            Self::NeedsConfirmation { prompt, .. } => &prompt.spoken_prompt,
            Self::Denied { notice } => &notice.spoken_message,
            Self::Completed { response, .. } => &response.spoken.spoken_text,
        }
    }
}

/// Voice-first discovery, prompting, and invocation access layer over any
/// object-safe [`ToolSkillRouter`] implementation.
pub struct VoiceAccessLayer<'r> {
    router: &'r dyn ToolSkillRouter,
    discovery_config: VoiceDiscoveryConfig,
    progress_policy: SpokenProgressPolicy,
}

impl<'r> VoiceAccessLayer<'r> {
    pub fn new(router: &'r dyn ToolSkillRouter) -> Self {
        Self {
            router,
            discovery_config: VoiceDiscoveryConfig::default(),
            progress_policy: SpokenProgressPolicy::default(),
        }
    }

    pub fn with_discovery_config(mut self, config: VoiceDiscoveryConfig) -> Self {
        self.discovery_config = config.clamped();
        self
    }

    pub fn with_progress_policy(mut self, policy: SpokenProgressPolicy) -> Self {
        self.progress_policy = policy;
        self
    }

    pub fn router(&self) -> &'r dyn ToolSkillRouter {
        self.router
    }

    pub const fn discovery_config(&self) -> &VoiceDiscoveryConfig {
        &self.discovery_config
    }

    pub const fn progress_policy(&self) -> &SpokenProgressPolicy {
        &self.progress_policy
    }

    /// Discovers scope-accessible tools/skills matching a structured voice lookup request.
    pub fn discover(
        &self,
        request: &VoiceLookupRequest,
        scope: &ScopeContext,
    ) -> DiscoveryOutcome {
        discover_for_voice(self.router, scope, request, self.discovery_config)
    }

    /// Convenience wrapper for utterance-only voice discovery within `scope`.
    pub fn discover_utterance(&self, utterance: &str, scope: &ScopeContext) -> DiscoveryOutcome {
        self.discover(&VoiceLookupRequest::new(utterance), scope)
    }

    /// Returns a paginated, concise spoken catalog overview of scope-accessible entries.
    pub fn catalog_page(
        &self,
        scope: &ScopeContext,
        query: &ListQuery,
        page: usize,
        page_size: usize,
    ) -> SpokenCatalogPage {
        let catalog = self.router.discover(scope, query);
        let size = if page_size == 0 {
            DEFAULT_CATALOG_PAGE_SIZE
        } else {
            page_size
        };
        format_spoken_catalog(
            &catalog.entries,
            catalog.total_matched,
            catalog.truncated,
            page,
            size,
        )
    }

    /// Returns a voice-friendly description card for `target` only when `target`
    /// is accessible inside `scope`.
    pub fn describe(&self, target: &str, scope: &ScopeContext) -> Option<VoiceEntryCard> {
        match self.router.resolve(target, scope) {
            ResolveOutcome::Resolved {
                descriptor,
                approval_required,
            } => Some(VoiceEntryCard::from_descriptor(&descriptor, approval_required)),
            ResolveOutcome::ScopeDenied { .. } | ResolveOutcome::NotFound { .. } => None,
        }
    }

    /// Runs non-mutating router preflight and renders the next voice-first prompt,
    /// confirmation, denial, or ready acknowledgement.
    pub fn preflight(&self, request: &InvocationRequest) -> VoicePreflightOutcome {
        let outcome = self.router.preflight(request);
        build_preflight_outcome(&outcome, &request.input)
    }

    /// Invokes a resolved request via [`ToolSkillRouter::invoke`], adapting raw progress
    /// updates through [`SpokenProgressAdapter`] and rendering the terminal summary.
    pub fn invoke(
        &self,
        request: InvocationRequest,
        cancel: CancellationToken,
        spoken_progress: &dyn SpokenProgressSink,
    ) -> VoiceInvocationResponse {
        let resolved_desc = match self.router.resolve(&request.target, &request.scope) {
            ResolveOutcome::Resolved { descriptor, .. } => Some(descriptor),
            ResolveOutcome::ScopeDenied { descriptor, .. } => Some(descriptor),
            ResolveOutcome::NotFound { .. } => None,
        };
        let spoken_name = resolved_desc
            .as_ref()
            .map(|d| d.voice.spoken_name.clone())
            .unwrap_or_else(|| request.target.clone());

        let adapter = SpokenProgressAdapter::new(spoken_name, self.progress_policy, spoken_progress);
        let result = self.router.invoke(request, cancel, &adapter);
        let descriptor_ref = resolved_desc
            .as_ref()
            .or_else(|| result.entry_id.as_ref().and_then(|id| self.router.registry().get(id.as_str())));
        let spoken = format_invocation_result(&result, descriptor_ref);

        VoiceInvocationResponse {
            result,
            spoken,
            progress_received: adapter.received_count(),
            progress_suppressed: adapter.suppressed_count(),
        }
    }

    /// Convenience wrapper invoking with [`NoopSpokenProgressSink`].
    pub fn invoke_quiet(
        &self,
        request: InvocationRequest,
        cancel: CancellationToken,
    ) -> VoiceInvocationResponse {
        self.invoke(request, cancel, &NoopSpokenProgressSink)
    }

    /// Preflights `request` and invokes it through the router only when ready,
    /// returning structured voice prompts without executing side effects otherwise.
    pub fn dispatch_target(
        &self,
        request: InvocationRequest,
        cancel: CancellationToken,
        spoken_progress: &dyn SpokenProgressSink,
    ) -> VoiceDispatchResult {
        match self.preflight(&request) {
            VoicePreflightOutcome::Ready { entry, .. } => {
                let response = self.invoke(request, cancel, spoken_progress);
                VoiceDispatchResult::Completed {
                    candidate: entry,
                    response,
                }
            }
            VoicePreflightOutcome::NeedsParameter {
                entry,
                prompt,
                missing_count,
                validation_error_count,
            } => VoiceDispatchResult::NeedsParameter {
                candidate: entry,
                prompt,
                missing_count,
                validation_error_count,
            },
            VoicePreflightOutcome::NeedsInputCorrection {
                entry,
                error_count,
                spoken_prompt,
            } => VoiceDispatchResult::NeedsInputCorrection {
                candidate: entry,
                error_count,
                spoken_prompt,
            },
            VoicePreflightOutcome::NeedsConfirmation { entry, prompt } => {
                VoiceDispatchResult::NeedsConfirmation {
                    candidate: entry,
                    prompt,
                }
            }
            VoicePreflightOutcome::Denied { notice } => VoiceDispatchResult::Denied { notice },
        }
    }

    /// Dispatches a specific `EntryId` chosen after disambiguation, pinning the
    /// currently registered version and skill content hash while still enforcing
    /// all input-validation, scope, and host-consent gates (`HERMES.md`: a choice
    /// is independent of action approval).
    pub fn dispatch_selected(
        &self,
        invocation_id: impl Into<String>,
        entry_id: &EntryId,
        input: Value,
        scope: ScopeContext,
        cancel: CancellationToken,
        spoken_progress: &dyn SpokenProgressSink,
    ) -> VoiceDispatchResult {
        let mut req = InvocationRequest::new(invocation_id, entry_id.as_str(), input, scope);
        if let Some(desc) = self.router.registry().get(entry_id.as_str()) {
            req = req.with_expected_version(desc.version.clone());
            if let Some(hash) = desc.skill.as_ref().and_then(|s| s.content_hash.as_ref()) {
                req = req.with_expected_content_hash(hash.clone());
            }
        }
        self.dispatch_target(req, cancel, spoken_progress)
    }

    /// Runs the full voice-first turn: utterance discovery -> disambiguation check ->
    /// preflight parameter/consent check -> router invocation with spoken feedback.
    pub fn dispatch_utterance(
        &self,
        invocation_id: impl Into<String>,
        lookup: &VoiceLookupRequest,
        input: Value,
        scope: ScopeContext,
        cancel: CancellationToken,
        spoken_progress: &dyn SpokenProgressSink,
    ) -> VoiceDispatchResult {
        match self.discover(lookup, &scope) {
            DiscoveryOutcome::Negated {
                utterance,
                spoken_message,
            } => VoiceDispatchResult::Negated {
                utterance,
                spoken_message,
            },
            DiscoveryOutcome::NoMatch {
                query,
                available_in_scope,
                spoken_message,
            } => VoiceDispatchResult::NoMatch {
                query,
                available_in_scope,
                spoken_message,
            },
            DiscoveryOutcome::Ambiguous { candidates, prompt } => {
                VoiceDispatchResult::NeedsDisambiguation { candidates, prompt }
            }
            DiscoveryOutcome::ClearMatch { candidate, .. } => {
                let mut req = InvocationRequest::new(
                    invocation_id,
                    candidate.descriptor.id.as_str(),
                    input,
                    scope,
                )
                .with_expected_version(candidate.descriptor.version.clone());
                if let Some(hash) = candidate
                    .descriptor
                    .skill
                    .as_ref()
                    .and_then(|s| s.content_hash.as_ref())
                {
                    req = req.with_expected_content_hash(hash.clone());
                }
                self.dispatch_target(req, cancel, spoken_progress)
            }
        }
    }
}
