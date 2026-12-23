//! Minimal Rust trait boundaries for the three parallel downstream implementation tasks:
//!
//! 1. `t_1869ca55` — [`ContextPersistence`], [`TokenEstimator`], [`LocalContextWindow`]
//! 2. `t_242ea898` — [`MnemosyneTransport`], [`MnemosyneAdapter`]
//! 3. `t_d34bffe9` — [`ModelProvider`], [`ProviderContinuityRouter`]
//!
//! Downstream tasks should implement these traits inside their own disjoint modules
//! (`src/context/`, `src/mnemosyne/`, `src/provider/`) without altering shared signatures.

use crate::continuity::privacy::{ExportTarget, PrivacyGuard, SensitivityReason};
use crate::continuity::types::{
    CircuitState, Clock, ContextMode, ContextTurn, ConversationId, CorrectionAction,
    CorrectionReceipt, DegradedState, FallbackPolicy, MemoryCid, MemoryError, MemoryRecord,
    ModelRole, ObservationId, PendingObservation, PlatformProfile, ProviderError, ProviderId,
    ProviderRoute, RetractionReason, TurnId,
};
use std::fmt;

// ============================================================================
// 1. Local Context Window Boundary (`t_1869ca55`)
// ============================================================================

/// Typed errors for bounded local context operations and abstract snapshot persistence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContextError {
    /// A single turn or request exceeds the configured hard token/byte ceiling.
    BudgetExceeded {
        /// Estimated tokens required.
        required: usize,
        /// Hard ceiling configured for the window.
        ceiling: usize,
    },
    /// Target turn identifier does not exist in this conversation window.
    TurnNotFound(TurnId),
    /// Requested lifecycle transition is invalid (e.g., amending a tombstoned turn).
    InvalidTransition(String),
    /// Turn or export violated privacy isolation boundaries.
    PrivacyBlocked(Vec<SensitivityReason>),
    /// Abstract persistence boundary returned an I/O or lock error.
    Persistence(String),
    /// Serialized snapshot failed integrity, checksum, or format validation.
    CorruptSnapshot(String),
    /// Snapshot schema version is unsupported by this reader.
    UnsupportedSchemaVersion(u32),
    /// Placeholder error returned by reconciliation stubs.
    Unimplemented(&'static str),
}

impl fmt::Display for ContextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BudgetExceeded { required, ceiling } => {
                write!(
                    f,
                    "context budget exceeded: need {required}, ceiling {ceiling}"
                )
            }
            Self::TurnNotFound(id) => write!(f, "turn {} not found", id.0),
            Self::InvalidTransition(msg) => write!(f, "invalid turn transition: {msg}"),
            Self::PrivacyBlocked(reasons) => {
                write!(
                    f,
                    "context operation blocked by privacy policy: {reasons:?}"
                )
            }
            Self::Persistence(msg) => write!(f, "context persistence error: {msg}"),
            Self::CorruptSnapshot(msg) => write!(f, "corrupt context snapshot: {msg}"),
            Self::UnsupportedSchemaVersion(v) => {
                write!(f, "unsupported context snapshot schema version {v}")
            }
            Self::Unimplemented(item) => write!(f, "unimplemented stub: {item}"),
        }
    }
}

impl std::error::Error for ContextError {}

/// Current version for serialized `ContextSnapshot` envelopes.
pub const CONTEXT_SNAPSHOT_SCHEMA_VERSION: u32 = 1;

/// Versioned, platform-aware serialized snapshot passed across [`ContextPersistence`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextSnapshot {
    /// Envelope schema version (currently [`CONTEXT_SNAPSHOT_SCHEMA_VERSION`]).
    pub schema_version: u32,
    /// Platform profile that authored this snapshot (for CRLF/LF & path parity tests).
    pub platform: PlatformProfile,
    /// Deterministic UTF-8/byte payload (zero credentials, zero ephemeral session grants).
    pub payload: Vec<u8>,
    /// Deterministic 64-bit FNV-1a checksum over `payload` for corruption detection.
    pub checksum_fnv64: u64,
}

impl ContextSnapshot {
    /// Compute deterministic 64-bit FNV-1a checksum in pure `std` Rust.
    pub fn fnv1a_64(bytes: &[u8]) -> u64 {
        const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
        const PRIME: u64 = 0x0100_0000_01b3;
        let mut hash = OFFSET;
        for &b in bytes {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(PRIME);
        }
        hash
    }

    /// Construct a new verified snapshot envelope.
    pub fn new(platform: PlatformProfile, payload: Vec<u8>) -> Self {
        let checksum_fnv64 = Self::fnv1a_64(&payload);
        Self {
            schema_version: CONTEXT_SNAPSHOT_SCHEMA_VERSION,
            platform,
            payload,
            checksum_fnv64,
        }
    }

    /// Verify schema version and payload checksum before deserializing.
    pub fn verify(&self) -> Result<(), ContextError> {
        if self.schema_version != CONTEXT_SNAPSHOT_SCHEMA_VERSION {
            return Err(ContextError::UnsupportedSchemaVersion(self.schema_version));
        }
        let actual = Self::fnv1a_64(&self.payload);
        if actual != self.checksum_fnv64 {
            return Err(ContextError::CorruptSnapshot(
                "snapshot checksum mismatch".into(),
            ));
        }
        Ok(())
    }
}

/// Abstract persistence boundary for durable local context snapshots.
///
/// NOTE: Concrete storage backend implementation (SQLite, encrypted profile DB, etc.)
/// belongs to its own separate Kanban card and is strictly OUT OF SCOPE here.
/// Downstream task `t_1869ca55` should supply only an in-memory / scratch synthetic
/// implementation for unit tests.
pub trait ContextPersistence: Send + Sync {
    /// Atomically persist a verified context snapshot for `conversation`.
    fn save_snapshot(
        &mut self,
        conversation: ConversationId,
        snapshot: &ContextSnapshot,
    ) -> Result<(), ContextError>;

    /// Load the latest persisted snapshot for `conversation`, if present.
    fn load_snapshot(
        &self,
        conversation: ConversationId,
    ) -> Result<Option<ContextSnapshot>, ContextError>;

    /// Delete any stored snapshot for `conversation` (e.g., on clear-history).
    fn delete_snapshot(&mut self, conversation: ConversationId) -> Result<(), ContextError>;
}

/// Deterministic token estimator decoupled from Frink's GGUF BPE tokenizer.
pub trait TokenEstimator: Send + Sync {
    /// Estimate token usage for `text`.
    fn estimate_tokens(&self, text: &str) -> usize;
}

/// Lightweight deterministic word/character estimator for offline synthetic tests.
#[derive(Clone, Copy, Debug, Default)]
pub struct WhitespaceTokenEstimator;

impl TokenEstimator for WhitespaceTokenEstimator {
    fn estimate_tokens(&self, text: &str) -> usize {
        if text.trim().is_empty() {
            return 0;
        }
        let words = text.split_whitespace().count();
        let char_floor = text.chars().count().div_ceil(4);
        words.max(char_floor)
    }
}

/// Bounded local window configuration mirroring BurnOS's `Short`/`Standard`/`Extended` modes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextBudget {
    /// Active retention mode (`Short`, `Standard`, `Extended`).
    pub mode: ContextMode,
    /// Maximum turns retained in the active prompt window.
    pub max_active_turns: usize,
    /// Maximum turns retained in the local archive ring (`16`..=`40`).
    pub max_archive_turns: usize,
    /// Hard prompt token ceiling (<= `4096`).
    pub token_ceiling: usize,
    /// Tokens reserved for the assistant reply.
    pub reserved_reply_tokens: usize,
    /// Minimum recent active exchanges protected during compaction (`2`).
    pub protected_recent_turns: usize,
}

impl ContextBudget {
    /// Build a standard budget from a [`ContextMode`].
    pub const fn for_mode(mode: ContextMode) -> Self {
        let max_archive_turns = match mode {
            ContextMode::Extended => crate::continuity::types::EXTENDED_CONTEXT_TURNS,
            ContextMode::Short | ContextMode::Standard => {
                crate::continuity::types::STANDARD_CONTEXT_TURNS
            }
        };
        Self {
            mode,
            max_active_turns: mode.max_turns(),
            max_archive_turns,
            token_ceiling: mode.target_tokens(),
            reserved_reply_tokens: 256,
            protected_recent_turns: crate::continuity::types::PROTECTED_RECENT_TURNS,
        }
    }
}

/// Privacy-filtered, bounded projection of the local context window ready for model or export use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextView {
    /// Owning conversation identifier.
    pub conversation: ConversationId,
    /// Ordered active turns permitted for the requested [`ExportTarget`].
    pub turns: Vec<ContextTurn>,
    /// Bounded recap excerpts from earlier eligible turns (never sent to hosted providers).
    pub recap_excerpts: Vec<String>,
    /// Total estimated prompt tokens across `turns` + `recap_excerpts`.
    pub estimated_tokens: usize,
    /// Number of older turns excluded by compaction/retention bounds.
    pub compacted_count: usize,
    /// Number of turns filtered out by tombstones, amendments, or privacy guards.
    pub filtered_count: usize,
}

/// Core local conversation context window contract implemented by `t_1869ca55`.
pub trait LocalContextWindow: Send + Sync {
    /// Owning conversation identifier.
    fn conversation_id(&self) -> ConversationId;

    /// Current budget configuration.
    fn budget(&self) -> ContextBudget;

    /// Update retention mode (`Short` / `Standard` / `Extended`) without corrupting ordering.
    fn set_mode(&mut self, mode: ContextMode);

    /// Append a new turn, enforcing privacy guards, monotonic ordering, and archive bounds.
    fn append_turn(
        &mut self,
        turn: ContextTurn,
        guard: &dyn PrivacyGuard,
    ) -> Result<TurnId, ContextError>;

    /// Amend an existing active turn cleanly without breaking ordering or budget invariants.
    fn amend_turn(
        &mut self,
        target: TurnId,
        new_user_text: String,
        new_assistant_text: Option<String>,
        now_secs: u64,
        guard: &dyn PrivacyGuard,
    ) -> Result<TurnId, ContextError>;

    /// Tombstone/retract a turn so it can never re-enter prompts, recaps, or exports.
    fn tombstone_turn(
        &mut self,
        target: TurnId,
        reason: RetractionReason,
        now_secs: u64,
    ) -> Result<(), ContextError>;

    /// Propagate a confirmed Mnemosyne correction/erasure receipt into linked local turns
    /// and pending observation markers; returns count of affected turns.
    fn apply_memory_correction(
        &mut self,
        receipt: &CorrectionReceipt,
        now_secs: u64,
    ) -> Result<usize, ContextError>;

    /// Deterministically compact the window to satisfy token/turn budgets while preserving
    /// protected recent exchanges and optional topic focus.
    fn compact(
        &mut self,
        focus_topic: Option<&str>,
        estimator: &dyn TokenEstimator,
    ) -> Result<usize, ContextError>;

    /// Export a privacy-enforced, bounded [`ContextView`] for `target`.
    fn export_view(
        &self,
        target: ExportTarget,
        guard: &dyn PrivacyGuard,
        estimator: &dyn TokenEstimator,
    ) -> Result<ContextView, ContextError>;

    /// Serialize durable local context state into a versioned [`ContextSnapshot`].
    /// Ephemeral session grants and `this_launch` flags MUST NOT be persisted.
    fn snapshot(&self, platform: PlatformProfile) -> Result<ContextSnapshot, ContextError>;

    /// Restore durable local context state from a verified [`ContextSnapshot`].
    fn restore(&mut self, snapshot: &ContextSnapshot) -> Result<(), ContextError>;

    /// Count of currently active (non-amended, non-tombstoned) turns in the window.
    fn active_turn_count(&self) -> usize;

    /// Read-only inspection of all retained turns in chronological sequence order.
    fn all_turns(&self) -> &[ContextTurn];
}

// ============================================================================
// 2. Mnemosyne Adapter & Synthetic Transport Boundary (`t_242ea898`)
// ============================================================================

/// Handshake identity returned by Mnemosyne MCP `initialize` + `tools/list`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MnemosyneServerInfo {
    /// Expected `"mnemosyne-memory"`.
    pub name: String,
    /// Expected `"1.7.0+89d3488b"`.
    pub version: String,
    /// Expected `"2025-11-25"`.
    pub protocol_version: String,
    /// Tool names advertised by `tools/list`.
    pub advertised_tools: Vec<String>,
}

/// Core non-skill Mnemosyne operations required by BurnOS memory continuity.
///
/// NOTE: Skill catalog tools (`skill_search`, `skill_get`, `framework_import`,
/// `skill_forget`, `skill_outcome`) are explicitly OUT OF SCOPE (separate skills card).
pub const REQUIRED_CORE_MEMORY_TOOLS: &[&str] = &[
    "capture",
    "supersede",
    "get",
    "observe_turn",
    "search",
    "list_memories",
    "forget_matching",
    "forget",
    "profile_context",
    "profile_record_explicit",
];

/// Typed request sent across [`MnemosyneTransport`], mirroring Mnemosyne 1.7.0 MCP tools.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MnemosyneRequest {
    /// Signed health/liveness check (`list_memories` limit 1).
    HealthCheck {
        /// Tenant scope (`"burnos"`).
        tenant_id: String,
        /// User scope (`"owner"`).
        user_id: String,
    },
    /// Explicit save of a user fact or approved proposal (`capture`).
    Capture {
        /// Tenant scope.
        tenant_id: String,
        /// User scope.
        user_id: String,
        /// Session ID (`"voice"` or `"voice-{id}"`).
        session_id: String,
        /// Statement text (already pre-screened by `PrivacyGuard`).
        content: String,
        /// `"user"` or `"assistant"`.
        actor: String,
        /// `true` only for direct user-authored statements (trust tier 0).
        fresh_user_statement: bool,
    },
    /// Idempotent observation of a completed voice turn (`observe_turn`).
    ObserveTurn {
        /// Tenant scope.
        tenant_id: String,
        /// User scope.
        user_id: String,
        /// Session ID (`"voice-{id}"`).
        session_id: String,
        /// Idempotent observation key.
        observation_id: ObservationId,
        /// UTC ISO-8601 timestamp of the original utterance.
        mentioned_at_utc: String,
        /// Screened user utterance.
        user_text: String,
        /// Screened assistant reply.
        assistant_text: String,
    },
    /// Bounded semantic/hybrid recall (`search`).
    Search {
        /// Tenant scope.
        tenant_id: String,
        /// User scope.
        user_id: String,
        /// Optional session scope for working-memory boost.
        session_id: Option<String>,
        /// Clipped query string.
        query: String,
        /// Token budget ceiling (BurnOS uses `650`).
        token_budget: usize,
        /// Maximum admitted trust tier (`1` for user evidence).
        max_trust_tier: u8,
        /// Maximum admitted sensitivity (`0`).
        max_sensitivity: u8,
    },
    /// Fetch one currently valid record by exact CID (`get`).
    GetRecord {
        /// Tenant scope.
        tenant_id: String,
        /// User scope.
        user_id: String,
        /// Target 64-hex CID.
        cid: MemoryCid,
        /// Branch (`"main"`).
        branch: String,
        /// Maximum admitted sensitivity (`0`).
        max_sensitivity: u8,
    },
    /// Read active explicit profile preferences (`profile_context`).
    ProfileContext {
        /// Tenant scope.
        tenant_id: String,
        /// User scope.
        user_id: String,
    },
    /// Record an explicit source-backed preference (`profile_record_explicit`).
    ProfileRecordExplicit {
        /// Tenant scope.
        tenant_id: String,
        /// User scope.
        user_id: String,
        /// Statement wording.
        statement: String,
        /// Exact backing user evidence CID.
        source_cid: MemoryCid,
    },
    /// Supersede an exact user evidence record (`supersede`).
    Supersede {
        /// Tenant scope.
        tenant_id: String,
        /// User scope.
        user_id: String,
        /// Exact CID being superseded.
        prior_cid: MemoryCid,
        /// Replacement wording.
        replacement: String,
        /// Branch (`"main"`).
        branch: String,
    },
    /// Redact sensitive content on an existing record (privacy lifecycle extension).
    Redact {
        /// Tenant scope.
        tenant_id: String,
        /// User scope.
        user_id: String,
        /// Target CID.
        cid: MemoryCid,
        /// Privacy-safe reason string.
        reason: String,
    },
    /// Forget one exact reviewed record (`forget`).
    ForgetOne {
        /// Tenant scope.
        tenant_id: String,
        /// User scope.
        user_id: String,
        /// Target CID.
        cid: MemoryCid,
        /// Branch (`"main"`).
        branch: String,
        /// Remove copies across branches (`true`).
        all_branches: bool,
    },
    /// Preview or confirm topic erasure (`forget_matching`).
    ForgetMatching {
        /// Tenant scope.
        tenant_id: String,
        /// User scope.
        user_id: String,
        /// Topic query.
        query: String,
        /// `true` for preview + token generation; `false` to execute erasure.
        dry_run: bool,
        /// Confirmation token required when `dry_run == false`.
        confirm_token: Option<String>,
    },
}

/// Typed response returned by [`MnemosyneTransport`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MnemosyneResponse {
    /// Service responded to health probe.
    Healthy {
        /// Total records reported in the private store.
        total_records: u64,
    },
    /// Capture succeeded with a verified CID receipt.
    Captured {
        /// Confirmed 64-hex CID.
        cid: MemoryCid,
        /// Whether this was a fresh creation or an idempotent hit.
        idempotent: bool,
    },
    /// Turn observation confirmed with working-memory receipt.
    Observed {
        /// Non-empty episode identifier.
        episode_id: String,
        /// Count of working-memory items emitted.
        working_items: usize,
    },
    /// Search result set (abstained results MUST NOT be promoted to evidence).
    SearchHits {
        /// Candidate records (still subject to adapter-side provenance/privacy checks).
        hits: Vec<MemoryRecord>,
        /// Mnemosyne abstention flag.
        abstained: bool,
    },
    /// Single record lookup result (`None` when missing/superseded/erased).
    Record(Option<MemoryRecord>),
    /// Active explicit preferences from `profile_context`.
    Preferences(Vec<MemoryRecord>),
    /// Explicit preference link acknowledged.
    PreferenceRecorded {
        /// Whether the preference is confirmed active.
        active: bool,
    },
    /// Evidence supersession receipt.
    Superseded {
        /// Previous retired CID.
        prior_cid: MemoryCid,
        /// Newly created replacement CID.
        new_cid: MemoryCid,
    },
    /// Redaction receipt.
    Redacted {
        /// Redacted CID.
        cid: MemoryCid,
    },
    /// Single-record forget receipt.
    ForgotOne {
        /// Erased CID.
        cid: MemoryCid,
        /// Branches erased (must include `"main"`).
        branches_erased: Vec<String>,
        /// Any branches still holding copies (must be empty for full confirmation).
        branches_still_holding: Vec<String>,
    },
    /// Dry-run preview for `forget_matching`.
    ForgetPreview {
        /// Match count.
        count: u64,
        /// Change-bound 64-hex confirmation token.
        confirm_token: String,
        /// Sample snippets (must be privacy-filtered before display).
        snippets: Vec<String>,
    },
    /// Confirmed `forget_matching` erasure receipt.
    ForgotMatching {
        /// Erased CIDs.
        erased_cids: Vec<MemoryCid>,
        /// Number of refused matches (must be 0 for full confirmation).
        refused_count: usize,
        /// Remaining branches holding matches (must be empty for full confirmation).
        branches_still_holding: Vec<String>,
    },
}

/// Decoupled transport seam separating BurnOS's Rust Mnemosyne adapter logic from
/// Codex's subprocess stdio MCP connection (`src/mcp.rs`).
///
/// Downstream task `t_242ea898` implements a pure-Rust deterministic synthetic mock
/// transport covering retrieval, correction, privacy, timeout, crash, and malformed
/// response scenarios with zero access to real Mnemosyne stores or credentials.
pub trait MnemosyneTransport: Send + Sync {
    /// Return handshake metadata (`initialize` + `tools/list`).
    fn server_info(&self) -> Result<MnemosyneServerInfo, MemoryError>;

    /// Execute one signed request within `timeout_ms`.
    fn send(
        &mut self,
        request: MnemosyneRequest,
        timeout_ms: u64,
    ) -> Result<MnemosyneResponse, MemoryError>;
}

/// Bounded retrieval request from BurnOS context into Mnemosyne.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetrievalQuery {
    /// User query text (screened by `PrivacyGuard` before leaving BurnOS).
    pub query: String,
    /// Owning local conversation ID (`voice-{id}`).
    pub conversation: ConversationId,
    /// Maximum verified records admitted into BurnOS context.
    pub max_hits: usize,
    /// Mnemosyne retrieval token budget.
    pub token_budget: usize,
    /// Hard timeout budget in milliseconds (e.g., `125` ms background / `12_000` ms explicit).
    pub timeout_ms: u64,
}

/// Result of a bounded retrieval with explicit degradation & privacy accounting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetrievalOutcome {
    /// Verified, privacy-cleared records safe to bind to local BurnOS context.
    pub hits: Vec<MemoryRecord>,
    /// `true` if Mnemosyne abstained (adapter never promotes abstained hits).
    pub abstained: bool,
    /// Present when Mnemosyne timed out, errored, was paused, or returned malformed data.
    pub degraded: Option<MemoryError>,
    /// Count of records dropped by adapter-side trust, scope, provenance, or privacy filters.
    pub filtered_out_count: usize,
}

/// High-level Rust-only BurnOS Mnemosyne adapter contract implemented by `t_242ea898`.
pub trait MnemosyneAdapter: Send + Sync {
    /// Validate pinned server identity (`mnemosyne-memory`, `1.7.0+89d3488b`), MCP protocol,
    /// and presence of all [`REQUIRED_CORE_MEMORY_TOOLS`].
    fn verify_handshake(&mut self) -> Result<MnemosyneServerInfo, MemoryError>;

    /// Retrieve bounded, privacy-screened memory hits with explicit outage degradation.
    fn retrieve(&mut self, query: RetrievalQuery, guard: &dyn PrivacyGuard) -> RetrievalOutcome;

    /// Explicitly capture a non-sensitive user statement and verify the returned CID receipt.
    fn save_explicit(
        &mut self,
        text: &str,
        conversation: ConversationId,
        guard: &dyn PrivacyGuard,
    ) -> Result<MemoryCid, MemoryError>;

    /// Deliver an eligible completed turn via `observe_turn`, or return a retryable
    /// [`PendingObservation`] when Mnemosyne is temporarily unavailable.
    fn deliver_or_enqueue_turn(
        &mut self,
        turn: &ContextTurn,
        clock: &dyn Clock,
        guard: &dyn PrivacyGuard,
    ) -> Result<Option<PendingObservation>, MemoryError>;

    /// Drive deterministic outage retries for pending observations, honoring backoff and 24h expiry.
    fn drain_pending_retries(
        &mut self,
        pending: &mut Vec<PendingObservation>,
        turns: &[ContextTurn],
        clock: &dyn Clock,
        guard: &dyn PrivacyGuard,
    ) -> Vec<(ObservationId, Result<(), MemoryError>)>;

    /// Execute a reviewed `Supersede`, `Redact`, `ForgetOne`, or `ForgetMatching` action
    /// and return a [`CorrectionReceipt`] for local context propagation.
    fn apply_correction(
        &mut self,
        action: CorrectionAction,
        guard: &dyn PrivacyGuard,
    ) -> Result<CorrectionReceipt, MemoryError>;

    /// Pause long-term reads and captures while keeping local context operational.
    fn pause(&mut self);

    /// Resume long-term reads and captures.
    fn resume(&mut self);

    /// Whether long-term memory is currently paused.
    fn is_paused(&self) -> bool;
}

// ============================================================================
// 3. Model-Provider Continuity & Outage-Retry Boundary (`t_d34bffe9`)
// ============================================================================

/// Privacy-checked inference request passed to [`ModelProvider`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderRequest {
    /// Owning conversation ID.
    pub conversation: ConversationId,
    /// Target role (`Chat` or `Agent`).
    pub role: ModelRole,
    /// Selected provider route.
    pub route: ProviderRoute,
    /// Eligible context turns permitted for `route` (never includes `LocalOnly` or other-grant turns on hosted routes).
    pub turns: Vec<ContextTurn>,
    /// Verified Mnemosyne memory bindings (MUST be empty on hosted routes per `CLOUD.md`).
    pub memory_bindings: Vec<MemoryRecord>,
    /// Bounded earlier recap excerpts (MUST be empty on hosted routes per `MEMORY.md`).
    pub recap_excerpts: Vec<String>,
    /// Current user prompt text.
    pub user_prompt: String,
    /// Reply token cap.
    pub max_output_tokens: usize,
}

/// Completed inference response with privacy-safe telemetry and degradation status.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderResponse {
    /// Provider that ultimately satisfied the request.
    pub provider: ProviderId,
    /// Model identifier that satisfied the request.
    pub model_id: String,
    /// Verified, privacy-screened assistant text.
    pub text: String,
    /// Measured input token count, if reported.
    pub input_tokens: Option<usize>,
    /// Measured output token count, if reported.
    pub output_tokens: Option<usize>,
    /// Degraded-state report (e.g., `Healthy`, `Retrying`, or `FallenBack`).
    pub degraded: DegradedState,
}

/// Decoupled model-provider inference seam (wraps Codex's `cloud::Route` / `brain::Dispatcher`
/// on integration, and deterministic synthetic mock providers in `t_d34bffe9`).
pub trait ModelProvider: Send + Sync {
    /// Provider identifier.
    fn id(&self) -> &ProviderId;

    /// Whether this provider supports `role`.
    fn supports_role(&self, role: ModelRole) -> bool;

    /// Whether this provider is available under `platform`.
    fn supports_platform(&self, platform: PlatformProfile) -> bool;

    /// Execute one bounded inference request using `clock` for timeout/latency accounting.
    fn complete(
        &mut self,
        request: &ProviderRequest,
        clock: &dyn Clock,
    ) -> Result<ProviderResponse, ProviderError>;
}

/// Deterministic retry, exponential backoff, and circuit-breaker configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Maximum total attempts including the initial call (must be >= 1).
    pub max_attempts: u8,
    /// Initial retry delay in milliseconds.
    pub initial_backoff_ms: u64,
    /// Hard ceiling for retry backoff in milliseconds.
    pub max_backoff_ms: u64,
    /// Multiplicative factor per retry (typically `2`).
    pub backoff_multiplier: u64,
    /// Consecutive failures required to trip the per-provider circuit breaker to `Open`.
    pub circuit_failure_threshold: u8,
    /// Cooldown duration (ms) before an `Open` breaker probes `HalfOpen`.
    pub circuit_cooldown_ms: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            initial_backoff_ms: 250,
            max_backoff_ms: 4_000,
            backoff_multiplier: 2,
            circuit_failure_threshold: 3,
            circuit_cooldown_ms: 30_000,
        }
    }
}

/// Auditable summary of what survived and what was privacy-stripped during a provider switch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SwitchDecision {
    /// Previous active route, if any.
    pub previous: Option<ProviderRoute>,
    /// Newly activated route.
    pub active: ProviderRoute,
    /// Count of eligible turns carried into the new route's handoff.
    pub preserved_turn_count: usize,
    /// Count of local-only or different-grant turns excluded to prevent leaks.
    pub filtered_turn_count: usize,
    /// Count of verified Mnemosyne memory bindings preserved (local routes only).
    pub preserved_memory_bindings: usize,
    /// Count of memory bindings stripped when switching onto a hosted route.
    pub stripped_memory_bindings: usize,
    /// Short voice-first confirmation summarizing the switch and privacy scope.
    pub voice_notice: String,
}

/// Verified conversation + memory state bound to an active provider route across switches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContinuityHandoff {
    /// Owning conversation ID.
    pub conversation: ConversationId,
    /// Privacy-filtered local context projection valid for `active_route`.
    pub context_view: ContextView,
    /// Verified Mnemosyne bindings valid for `active_route` (empty for hosted routes).
    pub memory_bindings: Vec<MemoryRecord>,
    /// Active route authorized to receive this handoff.
    pub active_route: ProviderRoute,
    /// Monotonic generation bumped on every switch, cancel, or grant revocation.
    pub generation: u64,
}

/// Core model-provider switching, retry, circuit-breaker, and fallback contract (`t_d34bffe9`).
pub trait ProviderContinuityRouter: Send + Sync {
    /// Inspect the currently active route for `role`.
    fn active_route(&self, role: ModelRole) -> Option<&ProviderRoute>;

    /// Switch `role` to `next`, producing a privacy-verified [`ContinuityHandoff`] that
    /// preserves eligible conversation state and memory bindings without leaking local-only
    /// data or prior-grant turns to hosted providers.
    fn switch_route(
        &mut self,
        role: ModelRole,
        next: ProviderRoute,
        context: &dyn LocalContextWindow,
        memory_bindings: &[MemoryRecord],
        guard: &dyn PrivacyGuard,
        estimator: &dyn TokenEstimator,
    ) -> Result<(SwitchDecision, ContinuityHandoff), ProviderError>;

    /// Dispatch a prompt using `handoff`, applying failure classification, bounded retry,
    /// circuit-breaking, and explicit opt-in fallback selection.
    fn dispatch(
        &mut self,
        handoff: &ContinuityHandoff,
        user_prompt: &str,
        max_output_tokens: usize,
        clock: &dyn Clock,
        guard: &dyn PrivacyGuard,
    ) -> Result<ProviderResponse, ProviderError>;

    /// Inspect deterministic circuit-breaker state for `provider` at `clock.now_millis()`.
    fn circuit_state(&self, provider: &ProviderId, clock: &dyn Clock) -> CircuitState;

    /// Inspect latest voice-first degraded-state diagnostic.
    fn degraded_state(&self) -> &DegradedState;

    /// Current explicit fallback policy.
    fn fallback_policy(&self) -> &FallbackPolicy;

    /// Update explicit fallback policy (never implicitly enables unapproved hosted routes).
    fn set_fallback_policy(&mut self, policy: FallbackPolicy);

    /// Revoke all ephemeral session grants (e.g., on disconnect, "use local", or restart).
    fn revoke_session_grants(&mut self);
}
