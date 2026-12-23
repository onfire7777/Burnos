//! Isolated Rust-only memory and model-provider continuity boundaries for BurnOS 2.0.
//!
//! This crate lives exclusively in the task scratch snapshot (`t_a72ed369`) with its own
//! isolated build cache (`CARGO_TARGET_DIR` / `CARGO_HOME`) and zero third-party
//! dependencies. It defines the shared types, privacy boundaries, and Rust traits for:
//!
//! - `context` (`t_1869ca55`): bounded local conversation context window, lifecycle,
//!   turn amendment/tombstoning, abstract persistence boundary, and privacy filtering.
//! - `mnemosyne` (`t_242ea898`): Rust-only Mnemosyne 1.7.0+89d3488b adapter,
//!   deterministic synthetic fixture harness, correction propagation, and degradation.
//! - `provider` (`t_d34bffe9`): mid-conversation provider switching handoff, failure
//!   classification, bounded retry/backoff, circuit breaking, and opt-in fallback.
//! - `orchestrator` (`t_ec8ae289`): cross-platform synthetic integration seam.
//!
//! Strictly out of scope here: agent task scheduling, skills registry, concrete storage
//! backend implementation, live Mnemosyne subprocess packaging, live cloud credentials,
//! and any mutation of the active Codex checkout.

#![forbid(unsafe_code)]

pub mod assistant;
pub mod backend;
pub mod context;
pub mod contract;
pub mod mnemosyne;
pub mod orchestrator;
pub mod present;
pub mod privacy;
pub mod provider;
pub mod traits;
pub mod types;

pub use contract::*;

pub use privacy::{
    BaselinePrivacyGuard, ExportTarget, PrivacyDecision, PrivacyGuard, PrivacyLevel, PrivacyTag,
    SensitivityReason, strip_ansi_basic,
};
pub use traits::{
    ContextBudget, ContextError, ContextPersistence, ContextSnapshot, ContextView,
    ContinuityHandoff, LocalContextWindow, MnemosyneAdapter, MnemosyneRequest, MnemosyneResponse,
    MnemosyneServerInfo, MnemosyneTransport, ModelProvider, ProviderContinuityRouter,
    ProviderRequest, ProviderResponse, RetrievalOutcome, RetrievalQuery, RetryPolicy,
    SwitchDecision, TokenEstimator, WhitespaceTokenEstimator,
};
pub use types::{
    CircuitState, Clock, ContextMode, ContextTurn, ConversationId, CorrectionAction,
    CorrectionReceipt, DegradedState, FallbackPolicy, MemoryCid, MemoryError, MemoryOrigin,
    MemoryRecord, ModelRole, ObservationId, PendingObservation, PlatformProfile, ProviderError,
    ProviderErrorKind, ProviderId, ProviderRoute, RetractionReason, SessionGrantId, TurnId,
    TurnStatus, VirtualClock,
};

#[cfg(test)]
mod burnos_contract_parity {
    use super::context::StrictContextPrivacyGuard;
    use super::privacy::{ExportTarget, PrivacyDecision, PrivacyGuard};
    use super::types::{
        EXTENDED_CONTEXT_TURNS, MNEMOSYNE_PINNED_REVISION, MNEMOSYNE_PINNED_VERSION,
        STANDARD_CONTEXT_TURNS,
    };

    #[test]
    fn continuity_constants_match_burnos_snapshot_contracts() {
        assert_eq!(MNEMOSYNE_PINNED_REVISION, crate::memory::REVISION);
        assert_eq!(MNEMOSYNE_PINNED_VERSION, crate::memory::VERSION);
        assert_eq!(STANDARD_CONTEXT_TURNS, crate::store::CHAT_HISTORY);
        assert_eq!(EXTENDED_CONTEXT_TURNS, crate::store::EXTENDED_HISTORY);
    }

    #[test]
    fn continuity_privacy_guard_aligns_with_burnos_privacy_gate() {
        let guard = StrictContextPrivacyGuard;
        let sensitive_samples = [
            "AKIA0123456789ABCDEF",
            "eyJexample.eyJexample.signature",
            "redis://demo:sample@local.invalid",
            "mongodb+srv://demo:sample@local.invalid",
            "AP\u{202E}I_\x1b[31mKEY\x1b[0m = \"fixture\"",
            "Authorization: Bearer synthetic_token_12345678",
            "my password is synthetic-passphrase",
            "github_pat_synthetic_1234567890",
        ];
        for sample in sensitive_samples {
            assert!(
                crate::privacy::sensitive(sample),
                "BurnOS privacy::sensitive expected match for {sample:?}"
            );
            assert!(
                !matches!(
                    guard.inspect(sample, ExportTarget::MnemosyneStore),
                    PrivacyDecision::Allow
                ),
                "StrictContextPrivacyGuard expected block for {sample:?}"
            );
        }

        let benign_samples = [
            "How do I connect an API key?",
            "Give me a basic overview of Rust",
            "My token count is high",
            "https://example.com/help",
            "Remember that my notebook is cobalt.",
        ];
        for sample in benign_samples {
            assert!(
                !crate::privacy::sensitive(sample),
                "BurnOS privacy::sensitive false positive on {sample:?}"
            );
            assert_eq!(
                guard.inspect(sample, ExportTarget::MnemosyneStore),
                PrivacyDecision::Allow,
                "StrictContextPrivacyGuard false positive on {sample:?}"
            );
        }
    }
}
