//! Authoritative Rust-only tool/skill data model, bounded registry, and router contract.
//!
//! Aligns with `docs/v2/HERMES.md`, `docs/v2/SOURCES.md`, and the Hermes, Universal
//! AI Skills Library, and Vercel Skills conventions using only Rust dependencies
//! (`std`, `serde`, `serde_json`, `sha2`).
//!
//! Explicit architectural boundaries:
//! - Strictly excludes durable job continuity (disk persistence and restart resumption).
//! - Strictly excludes messaging/OS/MCP platform adapters.
//! - Separate from Mnemosyne-backed saved-skill storage (`crate::memory::skills`) and
//!   voice teach/inspect/use/feedback flows (`crate::harness::recall::skills`).

#![forbid(unsafe_code)]

pub mod descriptor;
pub mod engine;
pub mod lifecycle;
pub mod router;
pub mod schema;
pub mod scope;
pub mod store;
pub mod voice;

pub use descriptor::{
    ContentHashAlgorithm, ContentHashScope, Descriptor, DescriptorValidationError,
    DiscoveryMetadata, EntryId, EntryKind, ExecutionHints, OriginSource, ParsedFrontmatter,
    RESERVED_BRIDGE_IDS, SkillBundleMetadata, SkillLifecycleStage, SupportFileKind,
    SupportingFileRef, UniversalManifestEntry, Version, VoiceMetadata,
    compute_bundle_content_hash, is_excluded_skill_path, parse_skill_frontmatter,
};
pub use engine::{
    BoundedRouter, FnToolHandler, HARD_MAX_CONCURRENT_INVOCATIONS, HARD_MAX_CONSUMED_GRANTS,
    HARD_MAX_OUTPUT_BYTES, HARD_MAX_PROGRESS_EVENTS, HARD_MAX_REVOCATIONS, HARD_MAX_STEPS,
    HARD_MAX_TIMEOUT_MS, MAX_ERROR_MESSAGE_LEN, MAX_EVIDENCE_ITEM_LEN, MAX_EVIDENCE_ITEMS,
    MAX_RESULT_SUMMARY_LEN, MIN_OUTPUT_BYTES, ManualRouterClock, RouterClock, RouterError,
    SystemRouterClock, clamp_router_limits,
};
pub use lifecycle::{
    BoundedProgressBuffer, CancellationReason, CancellationToken, ExecutionErrorCode,
    ExecutionStage, FnProgressSink, InvocationResult, MAX_PROGRESS_MESSAGE_LEN, NoopProgressSink,
    ProgressPhase, ProgressSink, ProgressUpdate, SideEffectState, TerminalOutcome,
    VerificationStatus,
};
pub use router::{
    ExecutionContext, HandlerOutcome, InvocationRequest, PreflightOutcome, ResolveOutcome,
    RouterLimits, ScopedCatalog, ScopedCatalogMatch, ToolHandler, ToolSkillRouter,
};
pub use schema::{
    MAX_ENUM_VALUES, MAX_SCHEMA_DEPTH, MAX_SCHEMA_PROPERTIES, MAX_SCHEMA_TEXT_LEN, MissingField,
    Schema, SchemaIssue, SchemaIssueKind, SchemaType, ValidationError, ValidationErrorKind,
};
pub use scope::{
    ApprovalPolicy, Capability, ConsentGrant, PlatformTarget, RiskLevel, ScopeContext,
    ScopeDecision, ScopeDenial, ScopeDenialReason, ScopeLevel, ScopeRequirement,
};
pub use store::{
    CatalogSummary, ListQuery, Registry, RegistryError, RegistryLimits, ScopedEntry,
    ScopedListing, ToolsetDefinition,
};
pub use voice::{
    ConfirmationLevel, DisambiguationOption, DisambiguationPrompt, DiscoveryOutcome,
    FnSpokenProgressSink, MatchReason, NoopSpokenProgressSink, ParameterPreviewEntry,
    SelectionOutcome, SpokenCancellationFeedback, SpokenCatalogPage, SpokenConfirmationPrompt,
    SpokenDenialNotice, SpokenOutcomeKind, SpokenParameterPrompt, SpokenProgressAdapter,
    SpokenProgressBuffer, SpokenProgressEvent, SpokenProgressPolicy, SpokenProgressSink,
    SpokenTerminalSummary, VoiceAccessLayer, VoiceCandidate, VoiceDiscoveryConfig,
    VoiceDispatchResult, VoiceEntryCard, VoiceInvocationResponse, VoiceLookupRequest,
    VoiceMetadataBuilder, VoicePreflightOutcome,
};

#[cfg(test)]
mod engine_tests;
#[cfg(test)]
mod tests;
