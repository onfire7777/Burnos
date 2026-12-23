//! Canonical domain types shared across the local context, Mnemosyne adapter, and
//! model-provider continuity modules.
//!
//! Constants and formats intentionally mirror the read-only BurnOS 2.0 snapshot
//! (`codex/burnos-2-rust` @ `73217088`) and Mnemosyne (`89d3488b`, `1.7.0+89d3488b`)
//! so integration after Codex's branches settle requires zero schema translation.

use crate::continuity::privacy::{PrivacyTag, SensitivityReason};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};

/// Default standard local conversation window turn limit (matches `Burnos/src/store.rs::CHAT_HISTORY`).
pub const STANDARD_CONTEXT_TURNS: usize = 16;
/// Extended local conversation window turn limit (matches `Burnos/src/store.rs::EXTENDED_HISTORY`).
pub const EXTENDED_CONTEXT_TURNS: usize = 40;
/// Short/compact conversation window turn limit (matches `Burnos/src/harness/conversation.rs`).
pub const SHORT_CONTEXT_TURNS: usize = 3;
/// Protected recent exchanges retained during compaction (matches `Burnos/src/brain/pressure.rs`).
pub const PROTECTED_RECENT_TURNS: usize = 2;
/// Observation outage retry window in seconds (24 hours, matches `Burnos/src/harness/recall/delivery.rs`).
pub const OBSERVATION_RETRY_WINDOW_SECS: u64 = 24 * 60 * 60;
/// Default observation retry backoff schedule in seconds (matches `delivery.rs`).
pub const OBSERVATION_BACKOFF_SCHEDULE_SECS: [u64; 5] = [2, 5, 15, 45, 120];
/// Expected Mnemosyne upstream Git revision (`onfire7777/Mnemosyne@main`).
pub const MNEMOSYNE_PINNED_REVISION: &str = "89d3488b22d0da992f6bfe1bd6d0008e19b68592";
/// Expected Mnemosyne MCP server version string (matches `Burnos/src/memory.rs::VERSION`).
pub const MNEMOSYNE_PINNED_VERSION: &str = "1.7.0+89d3488b";
/// Expected Mnemosyne MCP server name (matches `Burnos/src/memory.rs`).
pub const MNEMOSYNE_SERVER_NAME: &str = "mnemosyne-memory";
/// Expected MCP protocol version used with Mnemosyne (matches `Burnos/src/mcp.rs`).
pub const MNEMOSYNE_MCP_PROTOCOL: &str = "2025-11-25";
/// Fixed tenant identifier used by BurnOS (matches `Burnos/src/memory.rs::TENANT`).
pub const BURNOS_TENANT_ID: &str = "burnos";
/// Fixed owner identifier used by BurnOS (matches `Burnos/src/memory.rs::OWNER`).
pub const BURNOS_OWNER_ID: &str = "owner";
/// Fixed agent identifier used by BurnOS.
pub const BURNOS_AGENT_ID: &str = "burnos";

/// Target desktop platform profile exercised by cross-platform continuity tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PlatformProfile {
    /// Apple Silicon / macOS (`~/Library/Application Support/BurnOS 2`, `NSURLSession`, LF).
    MacOs,
    /// Windows x64 (`%LOCALAPPDATA%\BurnOS 2`, `WinHTTP`, CRLF-tolerant).
    Windows,
}

impl PlatformProfile {
    /// Canonical line ending assumed when testing platform-specific serialization fixtures.
    pub const fn line_ending(self) -> &'static str {
        match self {
            Self::MacOs => "\n",
            Self::Windows => "\r\n",
        }
    }

    /// Relative user-profile root convention (for synthetic fixture path modeling only).
    pub const fn profile_dir_convention(self) -> &'static str {
        match self {
            Self::MacOs => "Library/Application Support/BurnOS 2",
            Self::Windows => r"AppData\Local\BurnOS 2",
        }
    }

    /// Normalize Windows/POSIX path separators to forward slashes and reject traversal.
    pub fn normalize_relative_key(raw: &str) -> Option<String> {
        let replaced = raw.replace('\\', "/");
        if replaced.is_empty()
            || replaced.starts_with('/')
            || replaced.contains('\0')
            || replaced.contains(':')
        {
            return None;
        }
        let mut parts = Vec::new();
        for seg in replaced.split('/') {
            if seg.is_empty() || seg == "." || seg == ".." {
                return None;
            }
            parts.push(seg);
        }
        Some(parts.join("/"))
    }
}

/// Deterministic clock abstraction so retry/backoff/expiry/TTL tests never sleep.
pub trait Clock: Send + Sync {
    /// Current epoch timestamp in milliseconds.
    fn now_millis(&self) -> u64;

    /// Current epoch timestamp in whole seconds.
    fn now_secs(&self) -> u64 {
        self.now_millis() / 1_000
    }
}

/// Thread-safe synthetic clock for deterministic unit and integration tests.
#[derive(Debug)]
pub struct VirtualClock {
    millis: AtomicU64,
}

impl VirtualClock {
    /// Create a virtual clock anchored at `initial_secs` (converted to milliseconds).
    pub const fn from_secs(initial_secs: u64) -> Self {
        Self {
            millis: AtomicU64::new(initial_secs.saturating_mul(1_000)),
        }
    }

    /// Create a virtual clock anchored at `initial_millis`.
    pub const fn from_millis(initial_millis: u64) -> Self {
        Self {
            millis: AtomicU64::new(initial_millis),
        }
    }

    /// Advance the clock by `delta_ms` milliseconds and return the new timestamp.
    pub fn advance_millis(&self, delta_ms: u64) -> u64 {
        self.millis
            .fetch_add(delta_ms, Ordering::SeqCst)
            .saturating_add(delta_ms)
    }

    /// Advance the clock by `delta_secs` seconds and return the new timestamp in seconds.
    pub fn advance_secs(&self, delta_secs: u64) -> u64 {
        self.advance_millis(delta_secs.saturating_mul(1_000)) / 1_000
    }
}

impl Clock for VirtualClock {
    fn now_millis(&self) -> u64 {
        self.millis.load(Ordering::SeqCst)
    }
}

/// Non-zero conversation identifier matching BurnOS's `Profile.conversation`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ConversationId(u64);

impl ConversationId {
    /// Construct a validated non-zero conversation identifier.
    pub const fn new(raw: u64) -> Option<Self> {
        if raw == 0 { None } else { Some(Self(raw)) }
    }

    /// Underlying numeric identifier.
    pub const fn get(self) -> u64 {
        self.0
    }

    /// Mnemosyne session identifier (`voice-{id}`, matching `Burnos/src/harness/recall/delivery.rs`).
    pub fn mnemosyne_session_id(self) -> String {
        format!("voice-{}", self.0)
    }
}

/// Monotonically increasing turn identifier within a conversation window.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TurnId(pub u64);

/// Ephemeral session-scoped approval grant for hosted provider access.
/// Never persisted across application restarts (matches `Burnos/src/store.rs::Dialogue::hosted`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionGrantId(pub u64);

/// Content-addressed 64-hex Mnemosyne record identifier (matches `Burnos/src/memory.rs::id`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MemoryCid(String);

impl MemoryCid {
    /// Validate and construct a 64-character ASCII hexadecimal CID.
    pub fn parse(raw: impl Into<String>) -> Result<Self, MemoryError> {
        let s = raw.into();
        if s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
            Ok(Self(s.to_ascii_lowercase()))
        } else {
            Err(MemoryError::MalformedResponse(
                "invalid 64-hex Mnemosyne CID".into(),
            ))
        }
    }

    /// Borrow the canonical lowercase 64-hex string.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Short 12-character display prefix used in BurnOS voice citations.
    pub fn short(&self) -> &str {
        &self.0[..12]
    }
}

impl fmt::Display for MemoryCid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Idempotent observation key for outage-resilient `observe_turn` delivery.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ObservationId(pub String);

impl ObservationId {
    /// Build a deterministic BurnOS observation key matching `delivery.rs`.
    pub fn for_turn(conversation: ConversationId, turn: TurnId, run: u64) -> Self {
        Self(format!(
            "burnos-{}-{}-{}",
            conversation.mnemosyne_session_id(),
            turn.0,
            run
        ))
    }
}

/// Local context window retention preset (matches `Burnos/docs/v2/MEMORY.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContextMode {
    /// Compact 3-turn / 1,024-token target window.
    Short,
    /// Standard 16-turn / 2,048-token target window.
    Standard,
    /// Extended 40-turn / 4,096-token target window.
    Extended,
}

impl ContextMode {
    /// Maximum active model window turns for this mode.
    pub const fn max_turns(self) -> usize {
        match self {
            Self::Short => SHORT_CONTEXT_TURNS,
            Self::Standard => STANDARD_CONTEXT_TURNS,
            Self::Extended => EXTENDED_CONTEXT_TURNS,
        }
    }

    /// Token target matching `Burnos/src/brain/window.rs::for_chat`.
    pub const fn target_tokens(self) -> usize {
        match self {
            Self::Short => 1_024,
            Self::Standard => 2_048,
            Self::Extended => 4_096,
        }
    }
}

/// Reason why a local context turn was tombstoned/retracted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RetractionReason {
    /// User explicitly retracted or forgot the turn.
    UserRetracted,
    /// Underlying Mnemosyne source was superseded by a newer statement.
    MemorySuperseded {
        /// Retired Mnemosyne evidence CID.
        old_cid: MemoryCid,
    },
    /// Underlying Mnemosyne source was permanently forgotten/erased.
    MemoryErased {
        /// Erased Mnemosyne evidence CID.
        cid: MemoryCid,
    },
    /// Privacy guard flagged or redacted sensitive content retroactively.
    PrivacyRedacted,
    /// User amended the turn; superseded by a replacement turn.
    UserAmended,
}

/// Explicit lifecycle state for every turn inside the bounded local context window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnStatus {
    /// Turn is active and eligible for prompt inclusion (subject to privacy policy).
    Active,
    /// Turn was superseded in place by a newer corrected turn while preserving audit order.
    Amended {
        /// Identifier of the replacement turn.
        replaced_by: TurnId,
        /// Timestamp when the amendment occurred.
        amended_at_secs: u64,
    },
    /// Turn is tombstoned and MUST be excluded from prompts, recaps, and exports.
    Tombstoned {
        /// Reason for retraction.
        reason: RetractionReason,
        /// Timestamp when the tombstone was applied.
        tombstoned_at_secs: u64,
    },
}

impl TurnStatus {
    /// Returns `true` only when the turn is active and not amended or tombstoned.
    pub const fn is_active(&self) -> bool {
        matches!(self, Self::Active)
    }
}

/// Retry marker attached directly to an eligible local turn awaiting Mnemosyne confirmation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingObservation {
    /// Idempotent observation ID reused across retries and crash recovery.
    pub observation_id: ObservationId,
    /// Original UTC epoch seconds when the user spoke the turn.
    pub said_at_secs: u64,
    /// Number of failed delivery attempts so far.
    pub attempts: u8,
    /// Earliest timestamp (seconds) for the next retry attempt.
    pub next_retry_at_secs: u64,
}

/// A single turn stored in BurnOS's bounded local conversation context window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextTurn {
    /// Unique turn identifier within the conversation.
    pub id: TurnId,
    /// Owning conversation identifier.
    pub conversation: ConversationId,
    /// Monotonic ordering index (never corrupted by amendments or tombstones).
    pub sequence: u64,
    /// Original user utterance (or redacted placeholder if tombstoned for privacy).
    pub user_text: String,
    /// Assistant reply (may be empty if turn is user-only or redacted).
    pub assistant_text: String,
    /// Epoch seconds when the turn was recorded.
    pub created_at_secs: u64,
    /// Ephemeral marker cleared on restart (matches `Dialogue.this_launch`).
    pub this_launch: bool,
    /// Whether this turn may be referenced by follow-up memory lookups.
    pub allow_memory_lookup: bool,
    /// Full Mnemosyne source CIDs consulted when answering this turn.
    pub source_cids: Vec<MemoryCid>,
    /// Explicit lifecycle state (`Active`, `Amended`, or `Tombstoned`).
    pub status: TurnStatus,
    /// Privacy and export classification tag.
    pub privacy: PrivacyTag,
    /// Ephemeral hosted approval grant under which this turn was produced, if any.
    pub hosted_grant: Option<SessionGrantId>,
    /// Unconfirmed Mnemosyne observation delivery marker, if pending.
    pub pending_observation: Option<PendingObservation>,
}

/// Attribution class of a Mnemosyne record (matches `Burnos/src/memory.rs::Origin`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryOrigin {
    /// Direct user statement (`actor = "user"`, `trust_tier <= 1`).
    UserStatement,
    /// Active source-backed explicit preference (`profile_context`).
    ExplicitPreference,
    /// User-approved assistant suggestion (`trust_tier == 2`, kept separate from facts).
    ApprovedProposal,
    /// Verified prior assistant answer (`what did you say about...`, never promoted to fact).
    AssistantReply,
}

/// Verified, privacy-screened record returned by the Rust Mnemosyne adapter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoryRecord {
    /// Validated 64-hex content identifier.
    pub cid: MemoryCid,
    /// Clean, clipped statement text (legacy prefixes stripped after actor check).
    pub text: String,
    /// ISO-8601 creation date/timestamp reported by Mnemosyne.
    pub created_at: String,
    /// Attribution class.
    pub origin: MemoryOrigin,
    /// Source trust tier (`0` = fresh user statement, `1` = observed user turn, `2` = proposal, `4` = assistant).
    pub trust_tier: u8,
    /// Sensitivity level (`0` = normal; `> 0` must be blocked from BurnOS context).
    pub sensitivity: u8,
    /// Tenant scope verified against `BURNOS_TENANT_ID`.
    pub tenant_id: String,
    /// User scope verified against `BURNOS_OWNER_ID`.
    pub user_id: String,
    /// Mnemosyne branch (expected `"main"`).
    pub branch: String,
    /// Provenance CIDs returned by Mnemosyne search/get.
    pub provenance: Vec<MemoryCid>,
}

/// Explicit correction or erasure mutation routed through the Mnemosyne adapter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CorrectionAction {
    /// Supersede one exact user statement or preference with reviewed replacement wording.
    Supersede {
        /// Exact CID of the record being superseded.
        prior_cid: MemoryCid,
        /// Exact text shown to the user during review (stale-source guard).
        expected_text: String,
        /// Reviewed replacement wording.
        replacement_text: String,
    },
    /// Redact a specific record's content due to privacy/sensitivity policy.
    Redact {
        /// Exact CID to redact.
        cid: MemoryCid,
        /// Privacy-safe reason code.
        reason: String,
    },
    /// Forget one exact reviewed record across branches without touching nearby facts.
    ForgetOne {
        /// Exact CID to forget.
        cid: MemoryCid,
        /// Exact reviewed text (stale-source guard).
        expected_text: String,
    },
    /// Forget all records matching a previewed topic using Mnemosyne's change-bound token.
    ForgetMatching {
        /// Previewed topic query.
        query: String,
        /// Change-bound confirmation token from `dry_run = true`.
        confirm_token: String,
        /// Expected match count from preview.
        expected_count: u64,
    },
}

/// Structured outcome of a confirmed Mnemosyne correction/erasure, used to propagate
/// tombstones and delivery cancellations cleanly into BurnOS's local context window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CorrectionReceipt {
    /// All CIDs retired, redacted, or erased by this operation.
    pub retired_cids: Vec<MemoryCid>,
    /// Replacement CID created by `Supersede`, if applicable.
    pub replacement_cid: Option<MemoryCid>,
    /// Whether post-mutation readback confirmed the expected state.
    pub verified: bool,
    /// Optional topic query scrubbed by `ForgetMatching`.
    pub scrubbed_query: Option<String>,
    /// Whether the mutation was a privacy redaction.
    pub privacy_redaction: bool,
}

/// Typed, privacy-safe error classification for the Mnemosyne adapter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MemoryError {
    /// Operation exceeded its latency/RPC budget.
    Timeout {
        /// Logical operation name.
        operation: &'static str,
        /// Configured budget in milliseconds.
        budget_ms: u64,
    },
    /// Mnemosyne service is unreachable, disconnected, or crashed.
    Unavailable(String),
    /// Server returned invalid JSON, missing receipt fields, or invalid CIDs.
    MalformedResponse(String),
    /// Server name/version did not match pinned `mnemosyne-memory` `1.7.0+89d3488b`.
    VersionMismatch {
        /// Expected version string.
        expected: String,
        /// Reported server version string.
        actual: String,
    },
    /// Required core memory tools were missing from `tools/list`.
    MissingRequiredTools(Vec<String>),
    /// Pre-send or post-retrieval privacy barrier blocked sensitive content.
    PrivacyBlocked(SensitivityReason),
    /// Record belonged to another tenant, user, branch, or disallowed trust tier.
    ScopeViolation(String),
    /// Target record changed or disappeared between review and execution.
    StaleSource(String),
    /// Server refused or partially applied a destructive mutation.
    Conflict(String),
    /// Bounded worker queue is saturated.
    QueueFull,
    /// Long-term memory is paused by the user.
    Paused,
    /// Placeholder error returned by unimplemented reconciliation stubs.
    Unimplemented(&'static str),
}

impl fmt::Display for MemoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout {
                operation,
                budget_ms,
            } => write!(
                f,
                "Mnemosyne operation '{operation}' timed out after {budget_ms} ms"
            ),
            Self::Unavailable(msg) => write!(f, "Mnemosyne unavailable: {msg}"),
            Self::MalformedResponse(msg) => write!(f, "Malformed Mnemosyne response: {msg}"),
            Self::VersionMismatch { expected, actual } => {
                write!(
                    f,
                    "Mnemosyne version mismatch: expected {expected}, got {actual}"
                )
            }
            Self::MissingRequiredTools(tools) => {
                write!(f, "Mnemosyne missing required tools: {}", tools.join(", "))
            }
            Self::PrivacyBlocked(reason) => {
                write!(f, "Memory blocked by privacy guard: {reason:?}")
            }
            Self::ScopeViolation(msg) => write!(f, "Memory scope violation: {msg}"),
            Self::StaleSource(msg) => write!(f, "Memory source is stale: {msg}"),
            Self::Conflict(msg) => write!(f, "Memory conflict: {msg}"),
            Self::QueueFull => f.write_str("Memory request queue is full"),
            Self::Paused => f.write_str("Long-term memory is paused"),
            Self::Unimplemented(item) => write!(f, "Unimplemented stub: {item}"),
        }
    }
}

impl std::error::Error for MemoryError {}

/// Distinct logical model-provider families supported by BurnOS continuity routing.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProviderId {
    /// Built-in local CPU Qwen3 GGUF decoder (zero network/account required).
    LocalBundled,
    /// User-selected local GGUF or Ollama-discovered local weight.
    LocalCustom(String),
    /// Optional user-approved OpenAI Responses API route.
    HostedOpenAi,
    /// Optional user-approved OpenRouter Responses API route.
    HostedOpenRouter,
    /// Synthetic mock provider used exclusively in offline tests.
    SyntheticMock {
        /// Stable mock identifier.
        name: String,
        /// Whether this mock simulates a hosted (remote) or local provider boundary.
        hosted: bool,
    },
}

impl ProviderId {
    /// Returns `true` if data sent to this provider leaves the local device.
    pub const fn is_hosted(&self) -> bool {
        match self {
            Self::LocalBundled | Self::LocalCustom(_) => false,
            Self::HostedOpenAi | Self::HostedOpenRouter => true,
            Self::SyntheticMock { hosted, .. } => *hosted,
        }
    }

    /// Privacy-safe display name for voice status and diagnostics.
    pub fn display_name(&self) -> String {
        match self {
            Self::LocalBundled => "Local built-in".into(),
            Self::LocalCustom(label) => format!("Local ({label})"),
            Self::HostedOpenAi => "OpenAI".into(),
            Self::HostedOpenRouter => "OpenRouter".into(),
            Self::SyntheticMock { name, .. } => format!("Synthetic ({name})"),
        }
    }
}

/// Independent model role (matches `Burnos/docs/v2/MODELS.md` & `CLOUD.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ModelRole {
    /// Foreground voice conversation model.
    Chat,
    /// Scoped background/foreground agent model.
    Agent,
}

/// Concrete route binding a provider, model ID, role, platform profile, and optional grant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderRoute {
    /// Logical provider identity.
    pub provider: ProviderId,
    /// Validated model identifier (non-secret).
    pub model_id: String,
    /// Role this route is authorized for.
    pub role: ModelRole,
    /// Ephemeral session approval grant (required when `provider.is_hosted()`).
    pub grant: Option<SessionGrantId>,
    /// Target platform profile under which this route runs.
    pub platform: PlatformProfile,
}

/// Explicit fallback policy enforcing `PLAN.md` / `CLOUD.md` ("never route through
/// unrequested fallback providers").
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FallbackPolicy {
    /// Default strict policy: report outage clearly and stay paused until user chooses next step.
    FailClosed,
    /// User explicitly approved falling back to the local model on hosted outage.
    ExplicitLocalFallback {
        /// Local fallback route.
        local_route: ProviderRoute,
    },
    /// User explicitly approved an ordered list of fallback routes (each with its own grant if hosted).
    ApprovedChain(Vec<ProviderRoute>),
}

/// Structured failure taxonomy for model providers across macOS and Windows transports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderErrorKind {
    /// HTTP 429 or transient quota/rate limit (retryable with bounded backoff / Retry-After).
    TransientRateLimit {
        /// Optional provider-supplied backoff hint in milliseconds.
        retry_after_ms: Option<u64>,
    },
    /// Request or stream timed out before completion (retryable up to policy cap).
    TransientTimeout,
    /// Provider unreachable, 5xx sustained failure, or open circuit breaker.
    HardOutage,
    /// HTTP 401/403 authentication or missing session grant (never retried automatically).
    AuthDenied,
    /// HTTP 402 insufficient credit (never retried automatically).
    BillingExhausted,
    /// Model does not support requested role, context ceiling, or capability (never retried).
    CapabilityMismatch,
    /// Request or response blocked by BurnOS privacy/secret barrier (never retried or leaked).
    PrivacyBlocked,
    /// Incomplete, corrupted, or tampered SSE/output stream.
    MalformedStream,
    /// Provider attempted an HTTP 3xx redirect (strictly refused by BurnOS policy).
    RedirectRefused,
    /// User issued voice stop / hard-stop / disconnect cancellation.
    Cancelled,
    /// Placeholder error returned by reconciliation stubs.
    Unimplemented,
}

impl ProviderErrorKind {
    /// Returns `true` only for transient failure classes eligible for bounded retry.
    pub const fn is_retryable(self) -> bool {
        matches!(
            self,
            Self::TransientRateLimit { .. } | Self::TransientTimeout
        )
    }
}

/// Privacy-safe structured error emitted by `ModelProvider` and `ProviderContinuityRouter`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderError {
    /// Machine-readable classification.
    pub kind: ProviderErrorKind,
    /// Provider that produced the error.
    pub provider: ProviderId,
    /// Concise, credential-free message suitable for voice-first UX.
    pub safe_summary: String,
}

impl ProviderError {
    /// Construct a new typed provider error.
    pub fn new(
        kind: ProviderErrorKind,
        provider: ProviderId,
        safe_summary: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            provider,
            safe_summary: safe_summary.into(),
        }
    }

    /// Whether bounded retry is permitted for this error.
    pub const fn is_retryable(&self) -> bool {
        self.kind.is_retryable()
    }
}

impl fmt::Display for ProviderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} ({:?}): {}",
            self.provider.display_name(),
            self.kind,
            self.safe_summary
        )
    }
}

impl std::error::Error for ProviderError {}

/// Deterministic per-provider circuit-breaker state driven by `Clock`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CircuitState {
    /// Normal operation; requests allowed.
    Closed,
    /// Breaker tripped after consecutive failures; requests short-circuit until cooldown elapses.
    Open {
        /// Timestamp (ms) when breaker opened.
        opened_at_ms: u64,
        /// Cooldown duration (ms) before probing `HalfOpen`.
        cooldown_ms: u64,
    },
    /// Cooldown elapsed; a single probe request is permitted to verify recovery.
    HalfOpen,
}

/// Concise, privacy-safe degraded-state indicator designed for voice-first orb reporting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DegradedState {
    /// Primary route is healthy.
    Healthy,
    /// Experiencing transient failure and retrying under bounded backoff.
    Retrying {
        /// Current attempt index (1-based).
        attempt: u8,
        /// Configured attempt cap.
        max_attempts: u8,
        /// Backoff wait scheduled before next attempt (ms).
        backoff_ms: u64,
        /// Short spoken status string (zero credentials or raw server internals).
        voice_notice: String,
    },
    /// Switched deterministically to an approved fallback route after primary failure.
    FallenBack {
        /// Failed primary provider.
        from: ProviderId,
        /// Active approved fallback provider.
        to: ProviderId,
        /// Classified root failure on primary.
        reason: ProviderErrorKind,
        /// Short spoken explanation for the user.
        voice_notice: String,
    },
    /// No approved route could complete the request.
    Unavailable {
        /// Classified terminal failure.
        reason: ProviderErrorKind,
        /// Short spoken explanation + next action for the user.
        voice_notice: String,
    },
}
