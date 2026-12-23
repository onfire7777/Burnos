//! Voice-first tool and skill discovery, disambiguation, prompting, invocation
//! dispatch, and spoken progress/cancellation/result rendering over
//! [`crate::registry::Registry`] and [`crate::registry::ToolSkillRouter`].
//!
//! Aligns with `docs/v2/HERMES.md`, `docs/v2/SOURCES.md`, and the Hermes,
//! Universal AI Skills Library, and Vercel Skills voice-first ergonomics:
//! - Pure Rust (`std`, `serde`, `serde_json`), `#![forbid(unsafe_code)]`.
//! - Strictly excludes platform/OS/audio/MCP adapters and durable job continuity.
//! - Enforces active scope visibility, negation rejection, sensitive-field
//!   non-dictation/redaction, independent choice vs. host approval, and the
//!   `verified` / `unverified` / `failed` / `cancelled` / `outcome_unknown`
//!   distinctions.

pub mod access;
pub mod discovery;
pub mod format;
pub mod metadata;
pub mod prompt;

pub use access::{VoiceAccessLayer, VoiceDispatchResult, VoiceInvocationResponse};
pub use discovery::{
    DisambiguationOption, DisambiguationPrompt, DiscoveryOutcome, HARD_MAX_SPOKEN_OPTIONS,
    HARD_MAX_VOICE_CANDIDATES, MatchReason, SelectionOutcome, VoiceCandidate, VoiceDiscoveryConfig,
    VoiceLookupRequest, discover_for_voice, is_negated_utterance,
};
pub use format::{
    FnSpokenProgressSink, NoopSpokenProgressSink, SpokenCancellationFeedback, SpokenOutcomeKind,
    SpokenProgressAdapter, SpokenProgressBuffer, SpokenProgressEvent, SpokenProgressPolicy,
    SpokenProgressSink, SpokenTerminalSummary, format_cancellation, format_invocation_result,
    format_progress_update,
};
pub use metadata::{
    DEFAULT_CATALOG_PAGE_SIZE, MAX_CATALOG_PAGE_SIZE, MAX_SPOKEN_UTTERANCE_LEN, SpokenCatalogPage,
    VoiceEntryCard, VoiceMetadataBuilder, format_spoken_catalog, humanize_identifier,
    sanitize_spoken_text,
};
pub use prompt::{
    ConfirmationLevel, MAX_CONFIRMATION_PREVIEW_ITEMS, MAX_SPOKEN_ENUM_CHOICES,
    ParameterPreviewEntry, SpokenConfirmationPrompt, SpokenDenialNotice, SpokenParameterPrompt,
    VoicePreflightOutcome, build_confirmation_prompt, build_parameter_prompt,
    build_preflight_outcome, format_scope_denial, format_validation_correction, redact_input_preview,
};

#[cfg(test)]
mod tests;
