//! Rust-only Mnemosyne long-term memory adapter & synthetic fixture harness (`t_242ea898`).
//!
//! ## Ownership & Boundaries
//! - Owned by Kanban task `t_242ea898` (parallel with `t_1869ca55` and `t_d34bffe9`).
//! - Defers subprocess packaging, CPython runtime, stdio launcher, HMAC signing, and
//!   offline v0.27 SQLite importer already owned by Codex (`src/mcp.rs`, `src/memory.rs`,
//!   `src/bin/memory_*.rs`).
//! - Implements [`BurnosMnemosyneAdapter`] (implementing [`MnemosyneAdapter`] over
//!   [`MnemosyneTransport`]) plus [`SyntheticMnemosyneTransport`] and [`SyntheticFixtures`]
//!   covering handshake validation (`1.7.0+89d3488b` / [`REQUIRED_CORE_MEMORY_TOOLS`]),
//!   bounded retrieval, correction propagation (`Supersede`, `Redact`, `ForgetOne`,
//!   `ForgetMatching`), pre/post privacy barriers, deterministic outage retries, and
//!   timeout/malformed degradation without ever touching real user memory or credentials.
//! - Skills catalog tools (`skill_*`, `framework_import`), agent task scheduling, and
//!   concrete storage backends are strictly OUT OF SCOPE.

pub mod adapter;
pub mod filter;
pub mod synthetic;

pub use adapter::{
    AdapterHealth, BurnosMnemosyneAdapter, DEFAULT_BACKGROUND_RETRIEVAL_TIMEOUT_MS,
    DEFAULT_HEALTH_TIMEOUT_MS, DEFAULT_MAX_EXPLICIT_CAPTURE_BYTES, DEFAULT_MAX_QUERY_CHARS,
    DEFAULT_MAX_RECORD_CHARS, DEFAULT_MAX_REPLACEMENT_BYTES, DEFAULT_RPC_TIMEOUT_MS,
    ForgetPreviewSummary, MnemosyneAdapterConfig,
};
pub use filter::{
    TurnEligibility, clip_chars, extract_topic_terms, format_utc_iso8601, is_copied_request,
    is_explicit_preference_text, normalize_for_compare, normalize_line_endings,
    sanitize_memory_error, strip_legacy_user_envelope, topic_overlap_score,
    verify_record_for_context,
};
pub use synthetic::{
    FixtureCatalog, SyntheticFixtures, SyntheticMnemosyneTransport, TransportFault, sha256_hex,
};

use crate::continuity::privacy::PrivacyGuard;
use crate::continuity::traits::{
    MnemosyneAdapter, MnemosyneRequest, MnemosyneResponse, MnemosyneServerInfo, MnemosyneTransport,
    REQUIRED_CORE_MEMORY_TOOLS, RetrievalOutcome, RetrievalQuery,
};
use crate::continuity::types::{
    Clock, ContextTurn, ConversationId, CorrectionAction, CorrectionReceipt,
    MNEMOSYNE_MCP_PROTOCOL, MNEMOSYNE_PINNED_VERSION, MNEMOSYNE_SERVER_NAME, MemoryCid,
    MemoryError, ObservationId, PendingObservation,
};

/// Minimal reconciliation stub retained for backward compatibility with `tests/contract_smoke.rs`.
///
/// New code and `t_ec8ae289` integration should use [`BurnosMnemosyneAdapter`].
#[derive(Debug)]
pub struct StubMnemosyneAdapter<T: MnemosyneTransport> {
    transport: T,
    paused: bool,
}

impl<T: MnemosyneTransport> StubMnemosyneAdapter<T> {
    /// Wrap a [`MnemosyneTransport`] implementation.
    pub const fn new(transport: T) -> Self {
        Self {
            transport,
            paused: false,
        }
    }

    /// Borrow the underlying transport for diagnostics/testing.
    pub const fn transport(&self) -> &T {
        &self.transport
    }
}

impl<T: MnemosyneTransport> MnemosyneAdapter for StubMnemosyneAdapter<T> {
    fn verify_handshake(&mut self) -> Result<MnemosyneServerInfo, MemoryError> {
        let info = self.transport.server_info()?;
        if info.name != MNEMOSYNE_SERVER_NAME || info.version != MNEMOSYNE_PINNED_VERSION {
            return Err(MemoryError::VersionMismatch {
                expected: format!("{MNEMOSYNE_SERVER_NAME} {MNEMOSYNE_PINNED_VERSION}"),
                actual: format!("{} {}", info.name, info.version),
            });
        }
        if info.protocol_version != MNEMOSYNE_MCP_PROTOCOL {
            return Err(MemoryError::VersionMismatch {
                expected: MNEMOSYNE_MCP_PROTOCOL.into(),
                actual: info.protocol_version,
            });
        }
        let missing: Vec<String> = REQUIRED_CORE_MEMORY_TOOLS
            .iter()
            .filter(|req| !info.advertised_tools.iter().any(|t| t == *req))
            .map(|s| (*s).to_owned())
            .collect();
        if !missing.is_empty() {
            return Err(MemoryError::MissingRequiredTools(missing));
        }
        Ok(info)
    }

    fn retrieve(&mut self, _query: RetrievalQuery, _guard: &dyn PrivacyGuard) -> RetrievalOutcome {
        RetrievalOutcome {
            hits: Vec::new(),
            abstained: false,
            degraded: Some(MemoryError::Unimplemented("t_242ea898: retrieve")),
            filtered_out_count: 0,
        }
    }

    fn save_explicit(
        &mut self,
        _text: &str,
        _conversation: ConversationId,
        _guard: &dyn PrivacyGuard,
    ) -> Result<MemoryCid, MemoryError> {
        Err(MemoryError::Unimplemented("t_242ea898: save_explicit"))
    }

    fn deliver_or_enqueue_turn(
        &mut self,
        _turn: &ContextTurn,
        _clock: &dyn Clock,
        _guard: &dyn PrivacyGuard,
    ) -> Result<Option<PendingObservation>, MemoryError> {
        Err(MemoryError::Unimplemented(
            "t_242ea898: deliver_or_enqueue_turn",
        ))
    }

    fn drain_pending_retries(
        &mut self,
        _pending: &mut Vec<PendingObservation>,
        _turns: &[ContextTurn],
        _clock: &dyn Clock,
        _guard: &dyn PrivacyGuard,
    ) -> Vec<(ObservationId, Result<(), MemoryError>)> {
        Vec::new()
    }

    fn apply_correction(
        &mut self,
        _action: CorrectionAction,
        _guard: &dyn PrivacyGuard,
    ) -> Result<CorrectionReceipt, MemoryError> {
        Err(MemoryError::Unimplemented("t_242ea898: apply_correction"))
    }

    fn pause(&mut self) {
        self.paused = true;
    }

    fn resume(&mut self) {
        self.paused = false;
    }

    fn is_paused(&self) -> bool {
        self.paused
    }
}

/// Minimal synthetic transport stub retained for backward compatibility with `tests/contract_smoke.rs`.
///
/// New code and `t_ec8ae289` integration should use [`SyntheticMnemosyneTransport`].
#[derive(Debug, Clone)]
pub struct StubSyntheticTransport {
    info: MnemosyneServerInfo,
}

impl Default for StubSyntheticTransport {
    fn default() -> Self {
        Self {
            info: MnemosyneServerInfo {
                name: MNEMOSYNE_SERVER_NAME.into(),
                version: MNEMOSYNE_PINNED_VERSION.into(),
                protocol_version: MNEMOSYNE_MCP_PROTOCOL.into(),
                advertised_tools: REQUIRED_CORE_MEMORY_TOOLS
                    .iter()
                    .map(|s| (*s).to_owned())
                    .collect(),
            },
        }
    }
}

impl MnemosyneTransport for StubSyntheticTransport {
    fn server_info(&self) -> Result<MnemosyneServerInfo, MemoryError> {
        Ok(self.info.clone())
    }

    fn send(
        &mut self,
        _request: MnemosyneRequest,
        _timeout_ms: u64,
    ) -> Result<MnemosyneResponse, MemoryError> {
        Err(MemoryError::Unimplemented(
            "t_242ea898: synthetic transport send",
        ))
    }
}
