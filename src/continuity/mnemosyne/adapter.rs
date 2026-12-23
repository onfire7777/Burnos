//! Rust-only BurnOS Mnemosyne 1.7.0 adapter implementing [`MnemosyneAdapter`] over
//! the decoupled [`MnemosyneTransport`] seam.
//!
//! Covers:
//! - Pinned server identity & core-tool handshake validation (`mnemosyne-memory` `1.7.0+89d3488b`,
//!   MCP `2025-11-25`, 10 core non-skill tools).
//! - Bounded retrieval with pre-send and post-retrieval privacy, scope, trust-tier,
//!   provenance, abstention, and token/hit budget enforcement.
//! - Deterministic, clock-driven outage retry queue (`[2, 5, 15, 45, 120]`s backoff,
//!   24-hour expiry, eviction & lifecycle cancellation, crash-idempotent `observation_id`).
//! - Verified correction/erasure lifecycle (`Supersede`, `Redact`, `ForgetOne`,
//!   `ForgetMatching`) returning [`CorrectionReceipt`]s for local context propagation.
//! - Clear, credential-free timeout/outage/malformed degradation reporting.

use crate::continuity::mnemosyne::filter::{
    TurnEligibility, clip_chars, enforce_privacy, format_utc_iso8601, is_explicit_preference_text,
    normalize_for_compare, normalize_line_endings, sanitize_memory_error, screen_explicit_capture,
    screen_outgoing_query, screen_replacement_text, screen_turn_for_observation,
    topic_overlap_score, verify_record_for_context,
};
use crate::continuity::privacy::{BaselinePrivacyGuard, ExportTarget, PrivacyGuard};
use crate::continuity::traits::{
    MnemosyneAdapter, MnemosyneRequest, MnemosyneResponse, MnemosyneServerInfo, MnemosyneTransport,
    REQUIRED_CORE_MEMORY_TOOLS, RetrievalOutcome, RetrievalQuery, TokenEstimator,
    WhitespaceTokenEstimator,
};
use crate::continuity::types::{
    BURNOS_OWNER_ID, BURNOS_TENANT_ID, Clock, ContextTurn, ConversationId, CorrectionAction,
    CorrectionReceipt, EXTENDED_CONTEXT_TURNS, MNEMOSYNE_MCP_PROTOCOL, MNEMOSYNE_PINNED_VERSION,
    MNEMOSYNE_SERVER_NAME, MemoryCid, MemoryError, MemoryOrigin, MemoryRecord,
    OBSERVATION_BACKOFF_SCHEDULE_SECS, OBSERVATION_RETRY_WINDOW_SECS, ObservationId,
    PendingObservation, PlatformProfile,
};

/// Default foreground RPC timeout in milliseconds (matches `Burnos/src/mcp.rs:192`).
pub const DEFAULT_RPC_TIMEOUT_MS: u64 = 12_000;
/// Default background conversational retrieval budget in milliseconds (matches `docs/v2/MEMORY.md`).
pub const DEFAULT_BACKGROUND_RETRIEVAL_TIMEOUT_MS: u64 = 125;
/// Default health/handshake probe timeout in milliseconds (matches `Burnos/src/memory.rs:471`).
pub const DEFAULT_HEALTH_TIMEOUT_MS: u64 = 6_000;
/// Default maximum character length for a retrieved statement (matches `Burnos/src/memory.rs:323`).
pub const DEFAULT_MAX_RECORD_CHARS: usize = 512;
/// Default maximum character length for an outgoing search query (matches `Burnos/src/memory.rs:609`).
pub const DEFAULT_MAX_QUERY_CHARS: usize = 600;
/// Default maximum UTF-8 byte length for explicit saves (matches `Burnos/src/memory.rs:545`).
pub const DEFAULT_MAX_EXPLICIT_CAPTURE_BYTES: usize = 2_048;
/// Default maximum UTF-8 byte length for correction replacements (matches `Burnos/src/memory/revision.rs:22`).
pub const DEFAULT_MAX_REPLACEMENT_BYTES: usize = 240;

/// Configuration governing [`BurnosMnemosyneAdapter`] scoping, budgets, timeouts, and retries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MnemosyneAdapterConfig {
    /// Expected Mnemosyne tenant scope (defaults to `"burnos"`).
    pub tenant_id: String,
    /// Expected Mnemosyne user/owner scope (defaults to `"owner"`).
    pub user_id: String,
    /// Expected Mnemosyne branch (defaults to `"main"`).
    pub branch: String,
    /// Target desktop platform profile (`MacOs` or `Windows`).
    pub platform: PlatformProfile,
    /// Default RPC timeout for explicit memory mutations and reads (ms).
    pub default_timeout_ms: u64,
    /// Background retrieval budget used when building local chat context (ms).
    pub background_timeout_ms: u64,
    /// Timeout budget for health/liveness checks (ms).
    pub health_timeout_ms: u64,
    /// Maximum characters admitted per retrieved record.
    pub max_record_chars: usize,
    /// Maximum characters sent in a search query.
    pub max_query_chars: usize,
    /// Maximum byte size accepted for explicit `capture` text.
    pub max_explicit_capture_bytes: usize,
    /// Maximum byte size accepted for `supersede` replacement text.
    pub max_replacement_bytes: usize,
    /// Maximum queued pending observations retained across outages.
    pub max_pending_observations: usize,
    /// Expiry horizon for retrying pending turn observations (seconds; default 24h).
    pub retry_window_secs: u64,
    /// Progressive backoff delays between failed observation retries (seconds).
    pub backoff_schedule_secs: [u64; 5],
}

impl Default for MnemosyneAdapterConfig {
    fn default() -> Self {
        Self::for_platform(PlatformProfile::MacOs)
    }
}

impl MnemosyneAdapterConfig {
    /// Construct standard BurnOS configuration for `platform`.
    pub fn for_platform(platform: PlatformProfile) -> Self {
        Self {
            tenant_id: BURNOS_TENANT_ID.to_owned(),
            user_id: BURNOS_OWNER_ID.to_owned(),
            branch: "main".to_owned(),
            platform,
            default_timeout_ms: DEFAULT_RPC_TIMEOUT_MS,
            background_timeout_ms: DEFAULT_BACKGROUND_RETRIEVAL_TIMEOUT_MS,
            health_timeout_ms: DEFAULT_HEALTH_TIMEOUT_MS,
            max_record_chars: DEFAULT_MAX_RECORD_CHARS,
            max_query_chars: DEFAULT_MAX_QUERY_CHARS,
            max_explicit_capture_bytes: DEFAULT_MAX_EXPLICIT_CAPTURE_BYTES,
            max_replacement_bytes: DEFAULT_MAX_REPLACEMENT_BYTES,
            max_pending_observations: EXTENDED_CONTEXT_TURNS,
            retry_window_secs: OBSERVATION_RETRY_WINDOW_SECS,
            backoff_schedule_secs: OBSERVATION_BACKOFF_SCHEDULE_SECS,
        }
    }
}

/// High-level health summary of [`BurnosMnemosyneAdapter`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdapterHealth {
    /// Handshake has not yet been verified.
    Unverified,
    /// Handshake succeeded and recent operations are healthy.
    Healthy {
        /// Pinned server version confirmed during handshake.
        verified_version: String,
        /// Number of tools advertised by `tools/list`.
        advertised_tools: usize,
    },
    /// User explicitly paused long-term memory reads and writes.
    Paused,
    /// Last operation hit a transport, protocol, or server error.
    Degraded {
        /// Latest sanitized error.
        last_error: MemoryError,
        /// Consecutive failure count since the last successful RPC.
        consecutive_failures: u32,
    },
}

/// Privacy-screened dry-run preview returned before confirming `ForgetMatching`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForgetPreviewSummary {
    /// Normalized query that was previewed.
    pub query: String,
    /// Exact match count reported by Mnemosyne.
    pub count: u64,
    /// Validated 64-hex change-bound confirmation token.
    pub confirm_token: String,
    /// Up to 3 clipped, privacy-safe sample snippets.
    pub snippets: Vec<String>,
    /// Number of returned snippets suppressed by the privacy guard.
    pub filtered_snippet_count: usize,
}

/// Production Rust-only BurnOS Mnemosyne adapter over any [`MnemosyneTransport`].
#[derive(Debug)]
pub struct BurnosMnemosyneAdapter<T: MnemosyneTransport> {
    transport: T,
    config: MnemosyneAdapterConfig,
    verified_info: Option<MnemosyneServerInfo>,
    paused: bool,
    record_turns: bool,
    consecutive_failures: u32,
    last_error: Option<MemoryError>,
}

impl<T: MnemosyneTransport> BurnosMnemosyneAdapter<T> {
    /// Wrap `transport` with default BurnOS scoping and timeout settings.
    pub fn new(transport: T) -> Self {
        Self::with_config(transport, MnemosyneAdapterConfig::default())
    }

    /// Wrap `transport` with explicit [`MnemosyneAdapterConfig`].
    pub fn with_config(transport: T, config: MnemosyneAdapterConfig) -> Self {
        Self {
            transport,
            config,
            verified_info: None,
            paused: false,
            record_turns: true,
            consecutive_failures: 0,
            last_error: None,
        }
    }

    /// Inspect active adapter configuration.
    pub const fn config(&self) -> &MnemosyneAdapterConfig {
        &self.config
    }

    /// Borrow the underlying transport for diagnostics or test assertions.
    pub const fn transport(&self) -> &T {
        &self.transport
    }

    /// Mutably borrow the underlying transport (for synthetic fault injection in tests).
    pub fn transport_mut(&mut self) -> &mut T {
        &mut self.transport
    }

    /// Return cached server handshake metadata, if `verify_handshake` has succeeded.
    pub const fn verified_info(&self) -> Option<&MnemosyneServerInfo> {
        self.verified_info.as_ref()
    }

    /// Whether automatic turn observation (`observe_turn`) is enabled.
    pub const fn record_turns(&self) -> bool {
        self.record_turns
    }

    /// Toggle automatic turn observation (mirrors "Only remember what I ask" /
    /// "Remember conversations"). Explicit saves and reads remain available.
    pub fn set_record_turns(&mut self, enabled: bool) {
        self.record_turns = enabled;
    }

    /// Consecutive transport/protocol failures since the last successful call.
    pub const fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }

    /// Most recent sanitized error observed by the adapter, if currently degraded.
    pub const fn last_error(&self) -> Option<&MemoryError> {
        self.last_error.as_ref()
    }

    /// Current health snapshot of the adapter.
    pub fn health(&self) -> AdapterHealth {
        if self.paused {
            return AdapterHealth::Paused;
        }
        if let Some(err) = &self.last_error {
            return AdapterHealth::Degraded {
                last_error: err.clone(),
                consecutive_failures: self.consecutive_failures,
            };
        }
        if let Some(info) = &self.verified_info {
            return AdapterHealth::Healthy {
                verified_version: info.version.clone(),
                advertised_tools: info.advertised_tools.len(),
            };
        }
        AdapterHealth::Unverified
    }

    /// Concise, credential-free voice notice when memory is paused or degraded.
    pub fn degraded_voice_notice(&self, guard: &dyn PrivacyGuard) -> Option<String> {
        if self.paused {
            return Some(
                "Long-term memory is paused. Local conversation remains active.".to_owned(),
            );
        }
        let err = self.last_error.as_ref()?;
        let raw = match err {
            MemoryError::Timeout { operation, .. } => format!(
                "Long-term memory timed out during {operation}. You can still chat locally."
            ),
            MemoryError::Unavailable(_) => {
                "Mnemosyne MCP is unavailable. You can still chat locally. Say memory status to check the connection.".to_owned()
            }
            MemoryError::MalformedResponse(_) => {
                "Mnemosyne returned an unexpected response and was ignored. Local chat remains active.".to_owned()
            }
            MemoryError::VersionMismatch { .. } | MemoryError::MissingRequiredTools(_) => {
                "Memory version mismatch. Check the BurnOS installation.".to_owned()
            }
            MemoryError::Paused => {
                "Long-term memory is paused. Local conversation remains active.".to_owned()
            }
            MemoryError::QueueFull => {
                "Memory is busy. Say memory status or try again.".to_owned()
            }
            MemoryError::PrivacyBlocked(_)
            | MemoryError::ScopeViolation(_)
            | MemoryError::StaleSource(_)
            | MemoryError::Conflict(_)
            | MemoryError::Unimplemented(_) => {
                "Long-term memory declined that request. Local conversation remains active."
                    .to_owned()
            }
        };
        Some(guard.redact_for_diagnostics(&raw))
    }

    /// Execute a signed health check (`list_memories` limit 1).
    ///
    /// Mirrors BurnOS's `"Memory status"` command: permitted even while memory is paused.
    pub fn health_check(&mut self, guard: &dyn PrivacyGuard) -> Result<u64, MemoryError> {
        let req = MnemosyneRequest::HealthCheck {
            tenant_id: self.config.tenant_id.clone(),
            user_id: self.config.user_id.clone(),
        };
        match self.send_checked(req, self.config.health_timeout_ms, guard)? {
            MnemosyneResponse::Healthy { total_records } => Ok(total_records),
            _ => {
                let err = MemoryError::MalformedResponse(
                    "unexpected response variant for health check".into(),
                );
                self.record_failure(&err);
                Err(err)
            }
        }
    }

    /// Fetch and privacy-verify one currently valid record by exact CID (`get`).
    pub fn get_verified_record(
        &mut self,
        cid: &MemoryCid,
        guard: &dyn PrivacyGuard,
    ) -> Result<Option<MemoryRecord>, MemoryError> {
        if self.paused {
            return Err(MemoryError::Paused);
        }
        let validated_cid = MemoryCid::parse(cid.as_str())?;
        let req = MnemosyneRequest::GetRecord {
            tenant_id: self.config.tenant_id.clone(),
            user_id: self.config.user_id.clone(),
            cid: validated_cid.clone(),
            branch: self.config.branch.clone(),
            max_sensitivity: 0,
        };
        match self.send_checked(req, self.config.default_timeout_ms, guard)? {
            MnemosyneResponse::Record(None) => Ok(None),
            MnemosyneResponse::Record(Some(rec)) => {
                if rec.cid != validated_cid {
                    let err = MemoryError::MalformedResponse(
                        "get returned record with mismatched CID".into(),
                    );
                    self.record_failure(&err);
                    return Err(err);
                }
                let verified = verify_record_for_context(
                    &rec,
                    &self.config.tenant_id,
                    &self.config.user_id,
                    &self.config.branch,
                    1,
                    self.config.max_record_chars,
                    guard,
                )?;
                Ok(Some(verified))
            }
            _ => {
                let err = MemoryError::MalformedResponse(
                    "unexpected response variant for get record".into(),
                );
                self.record_failure(&err);
                Err(err)
            }
        }
    }

    /// List active, source-backed explicit preferences (`profile_context`) with full
    /// scope, sensitivity, provenance, and privacy filtering.
    pub fn list_preferences(
        &mut self,
        guard: &dyn PrivacyGuard,
    ) -> Result<Vec<MemoryRecord>, MemoryError> {
        if self.paused {
            return Err(MemoryError::Paused);
        }
        self.fetch_verified_preferences(guard)
    }

    /// Link an explicit preference to an already-verified user evidence CID (`profile_record_explicit`)
    /// and verify readback through `profile_context`.
    pub fn record_explicit_preference(
        &mut self,
        statement: &str,
        source_cid: MemoryCid,
        guard: &dyn PrivacyGuard,
    ) -> Result<bool, MemoryError> {
        if self.paused {
            return Err(MemoryError::Paused);
        }
        let clean = screen_explicit_capture(statement, self.config.max_replacement_bytes, guard)?;
        let Some(backing) = self.get_verified_record(&source_cid, guard)? else {
            return Err(MemoryError::StaleSource(
                "backing evidence record for preference was not found".into(),
            ));
        };
        if normalize_for_compare(&backing.text) != normalize_for_compare(&clean) {
            return Err(MemoryError::StaleSource(
                "preference statement does not match backing evidence record".into(),
            ));
        }
        let req = MnemosyneRequest::ProfileRecordExplicit {
            tenant_id: self.config.tenant_id.clone(),
            user_id: self.config.user_id.clone(),
            statement: clean.clone(),
            source_cid: source_cid.clone(),
        };
        match self.send_checked(req, self.config.default_timeout_ms, guard)? {
            MnemosyneResponse::PreferenceRecorded { active } => {
                if !active {
                    return Ok(false);
                }
                let prefs = self.fetch_verified_preferences(guard)?;
                let confirmed = prefs.iter().any(|pref| {
                    (pref.cid == source_cid || pref.provenance.contains(&source_cid))
                        && normalize_for_compare(&pref.text) == normalize_for_compare(&clean)
                });
                Ok(confirmed)
            }
            _ => {
                let err = MemoryError::MalformedResponse(
                    "unexpected response variant for profile_record_explicit".into(),
                );
                self.record_failure(&err);
                Err(err)
            }
        }
    }

    /// Run a dry-run preview of `forget_matching`, validating the change-bound 64-hex token
    /// and stripping sensitive snippets before showing any review card to the user.
    pub fn preview_forget_matching(
        &mut self,
        query: &str,
        guard: &dyn PrivacyGuard,
    ) -> Result<ForgetPreviewSummary, MemoryError> {
        if self.paused {
            return Err(MemoryError::Paused);
        }
        let normalized = normalize_line_endings(query);
        let trimmed = normalized.trim();
        if trimmed.is_empty() {
            return Err(MemoryError::Conflict(
                "forget preview query is empty".into(),
            ));
        }
        let clipped_query = clip_chars(trimmed, self.config.max_query_chars);
        let req = MnemosyneRequest::ForgetMatching {
            tenant_id: self.config.tenant_id.clone(),
            user_id: self.config.user_id.clone(),
            query: clipped_query.clone(),
            dry_run: true,
            confirm_token: None,
        };
        match self.send_checked(req, self.config.default_timeout_ms, guard)? {
            MnemosyneResponse::ForgetPreview {
                count,
                confirm_token,
                snippets,
            } => {
                let token = MemoryCid::parse(confirm_token)?;
                let mut safe_snippets = Vec::new();
                let mut filtered_snippet_count = 0usize;
                for raw in snippets {
                    let norm = normalize_line_endings(&raw);
                    if guard.detect_sensitivity(&raw).is_some()
                        || guard.detect_sensitivity(&norm).is_some()
                    {
                        filtered_snippet_count += 1;
                        continue;
                    }
                    let clean = norm.trim();
                    if clean.is_empty() {
                        filtered_snippet_count += 1;
                        continue;
                    }
                    if safe_snippets.len() < 3 {
                        safe_snippets.push(clip_chars(clean, 120));
                    }
                }
                Ok(ForgetPreviewSummary {
                    query: clipped_query,
                    count,
                    confirm_token: token.as_str().to_owned(),
                    snippets: safe_snippets,
                    filtered_snippet_count,
                })
            }
            _ => {
                let err = MemoryError::MalformedResponse(
                    "unexpected response variant for forget_matching preview".into(),
                );
                self.record_failure(&err);
                Err(err)
            }
        }
    }

    /// Discard all queued automatic turn observations (used on "Pause memory",
    /// "Only remember what I ask", or "Clear history", matching `delivery.rs::abandon_delivery`).
    pub fn cancel_pending_observations(pending: &mut Vec<PendingObservation>) -> usize {
        let dropped = pending.len();
        pending.clear();
        dropped
    }

    /// Propagate a confirmed [`CorrectionReceipt`] into the pending observation retry queue,
    /// cancelling any pending observation whose turn cites a retired CID or matches a
    /// scrubbed topic query. Returns the number of cancelled observations.
    pub fn reconcile_pending_with_receipt(
        pending: &mut Vec<PendingObservation>,
        turns: &[ContextTurn],
        receipt: &CorrectionReceipt,
    ) -> usize {
        let before = pending.len();
        pending.retain(|entry| {
            let Some(turn) = find_turn_for_observation(turns, &entry.observation_id) else {
                return false;
            };
            if !turn.status.is_active() {
                return false;
            }
            let cites_retired = turn
                .source_cids
                .iter()
                .any(|cid| receipt.retired_cids.contains(cid));
            if cites_retired {
                return false;
            }
            if let Some(query) = &receipt.scrubbed_query
                && (topic_overlap_score(query, &turn.user_text) > 0
                    || topic_overlap_score(query, &turn.assistant_text) > 0)
            {
                return false;
            }
            true
        });
        before.saturating_sub(pending.len())
    }

    fn send_checked(
        &mut self,
        request: MnemosyneRequest,
        timeout_ms: u64,
        guard: &dyn PrivacyGuard,
    ) -> Result<MnemosyneResponse, MemoryError> {
        match self.transport.send(request, timeout_ms) {
            Ok(resp) => {
                self.record_success();
                Ok(resp)
            }
            Err(err) => {
                let sanitized = sanitize_memory_error(err, guard);
                self.record_failure(&sanitized);
                Err(sanitized)
            }
        }
    }

    fn record_success(&mut self) {
        self.consecutive_failures = 0;
        self.last_error = None;
    }

    fn record_failure(&mut self, err: &MemoryError) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        self.last_error = Some(err.clone());
    }

    fn backoff_delay_secs(&self, attempts: u8) -> u64 {
        let idx = usize::from(attempts.saturating_sub(1))
            .min(self.config.backoff_schedule_secs.len() - 1);
        self.config.backoff_schedule_secs[idx]
    }

    fn fetch_verified_preferences(
        &mut self,
        guard: &dyn PrivacyGuard,
    ) -> Result<Vec<MemoryRecord>, MemoryError> {
        let req = MnemosyneRequest::ProfileContext {
            tenant_id: self.config.tenant_id.clone(),
            user_id: self.config.user_id.clone(),
        };
        match self.send_checked(req, self.config.default_timeout_ms, guard)? {
            MnemosyneResponse::Preferences(entries) => {
                let mut verified = Vec::new();
                for entry in entries {
                    if entry.origin != MemoryOrigin::ExplicitPreference {
                        continue;
                    }
                    if let Ok(clean) = verify_record_for_context(
                        &entry,
                        &self.config.tenant_id,
                        &self.config.user_id,
                        &self.config.branch,
                        1,
                        self.config.max_replacement_bytes,
                        guard,
                    ) && !verified.iter().any(|existing: &MemoryRecord| {
                        existing.cid == clean.cid
                            || normalize_for_compare(&existing.text)
                                == normalize_for_compare(&clean.text)
                    }) {
                        verified.push(clean);
                    }
                }
                Ok(verified)
            }
            _ => {
                let err = MemoryError::MalformedResponse(
                    "unexpected response variant for profile_context".into(),
                );
                self.record_failure(&err);
                Err(err)
            }
        }
    }

    fn fetch_raw_preferences(
        &mut self,
        guard: &dyn PrivacyGuard,
    ) -> Result<Vec<MemoryRecord>, MemoryError> {
        let req = MnemosyneRequest::ProfileContext {
            tenant_id: self.config.tenant_id.clone(),
            user_id: self.config.user_id.clone(),
        };
        match self.send_checked(req, self.config.default_timeout_ms, guard)? {
            MnemosyneResponse::Preferences(entries) => Ok(entries),
            _ => {
                let err = MemoryError::MalformedResponse(
                    "unexpected response variant for profile_context".into(),
                );
                self.record_failure(&err);
                Err(err)
            }
        }
    }

    fn apply_supersede(
        &mut self,
        prior_cid: MemoryCid,
        expected_text: String,
        replacement_text: String,
        guard: &dyn PrivacyGuard,
    ) -> Result<CorrectionReceipt, MemoryError> {
        let validated_prior = MemoryCid::parse(prior_cid.as_str())?;
        let replacement = screen_replacement_text(
            &expected_text,
            &replacement_text,
            self.config.max_replacement_bytes,
            guard,
        )?;
        let expected_clean = normalize_line_endings(&expected_text);
        let expected_trimmed = expected_clean.trim();

        // 1. Stale-source and scope re-verification before mutation.
        let Some(current_record) = self.get_verified_record(&validated_prior, guard)? else {
            return Err(MemoryError::StaleSource(
                "prior record was not found or is already retired".into(),
            ));
        };
        if current_record.text != expected_trimmed {
            return Err(MemoryError::StaleSource(
                "prior record text changed between review and execution".into(),
            ));
        }

        // 2. Inspect linked active preferences before superseding.
        let raw_prefs = self.fetch_raw_preferences(guard)?;
        let linked: Vec<&MemoryRecord> = raw_prefs
            .iter()
            .filter(|pref| {
                pref.tenant_id == self.config.tenant_id
                    && pref.user_id == self.config.user_id
                    && (pref.cid == validated_prior || pref.provenance.contains(&validated_prior))
            })
            .collect();
        if linked.len() > 1 {
            return Err(MemoryError::Conflict(
                "multiple active preferences cite the same evidence CID".into(),
            ));
        }
        if current_record.origin == MemoryOrigin::ExplicitPreference && linked.is_empty() {
            return Err(MemoryError::StaleSource(
                "selected explicit preference is no longer active".into(),
            ));
        }
        let should_update_profile = !linked.is_empty() || is_explicit_preference_text(&replacement);

        // 3. Execute Mnemosyne supersede.
        let req = MnemosyneRequest::Supersede {
            tenant_id: self.config.tenant_id.clone(),
            user_id: self.config.user_id.clone(),
            prior_cid: validated_prior.clone(),
            replacement: replacement.clone(),
            branch: self.config.branch.clone(),
        };
        let new_cid = match self.send_checked(req, self.config.default_timeout_ms, guard)? {
            MnemosyneResponse::Superseded {
                prior_cid: resp_prior,
                new_cid,
            } => {
                let parsed_new = MemoryCid::parse(new_cid.as_str())?;
                if resp_prior != validated_prior || parsed_new == validated_prior {
                    let err = MemoryError::MalformedResponse(
                        "supersede receipt returned mismatched or unchanged CID".into(),
                    );
                    self.record_failure(&err);
                    return Err(err);
                }
                parsed_new
            }
            _ => {
                let err = MemoryError::MalformedResponse(
                    "unexpected response variant for supersede".into(),
                );
                self.record_failure(&err);
                return Err(err);
            }
        };

        // 4. Read back replacement record and confirm prior retirement.
        let Some(readback) = self.get_verified_record(&new_cid, guard)? else {
            return Err(MemoryError::MalformedResponse(
                "superseded replacement record could not be read back".into(),
            ));
        };
        if readback.text != replacement {
            return Err(MemoryError::MalformedResponse(
                "superseded replacement text did not match requested wording".into(),
            ));
        }
        let prior_retired = matches!(self.get_verified_record(&validated_prior, guard), Ok(None));

        // 5. Update explicit profile preference if prior was linked or new wording is a preference.
        let profile_verified = if should_update_profile {
            let rec_req = MnemosyneRequest::ProfileRecordExplicit {
                tenant_id: self.config.tenant_id.clone(),
                user_id: self.config.user_id.clone(),
                statement: replacement.clone(),
                source_cid: new_cid.clone(),
            };
            let recorded_active = matches!(
                self.send_checked(rec_req, self.config.default_timeout_ms, guard),
                Ok(MnemosyneResponse::PreferenceRecorded { active: true })
            );
            if recorded_active {
                match self.fetch_raw_preferences(guard) {
                    Ok(prefs) => {
                        let has_new = prefs.iter().any(|p| {
                            p.tenant_id == self.config.tenant_id
                                && p.user_id == self.config.user_id
                                && (p.cid == new_cid || p.provenance.contains(&new_cid))
                        });
                        let cites_old = prefs.iter().any(|p| {
                            p.tenant_id == self.config.tenant_id
                                && p.user_id == self.config.user_id
                                && (p.cid == validated_prior
                                    || p.provenance.contains(&validated_prior))
                        });
                        has_new && !cites_old
                    }
                    Err(_) => false,
                }
            } else {
                false
            }
        } else {
            true
        };

        Ok(CorrectionReceipt {
            retired_cids: vec![validated_prior],
            replacement_cid: Some(new_cid),
            verified: prior_retired && profile_verified,
            scrubbed_query: None,
            privacy_redaction: false,
        })
    }

    fn apply_redact(
        &mut self,
        cid: MemoryCid,
        reason: String,
        guard: &dyn PrivacyGuard,
    ) -> Result<CorrectionReceipt, MemoryError> {
        let validated_cid = MemoryCid::parse(cid.as_str())?;
        enforce_privacy(&reason, ExportTarget::MnemosyneStore, guard)?;
        let norm_reason = normalize_line_endings(&reason);
        enforce_privacy(&norm_reason, ExportTarget::MnemosyneStore, guard)?;
        let trimmed_reason = norm_reason.trim();
        if trimmed_reason.is_empty()
            || trimmed_reason.len() > 160
            || trimmed_reason.chars().any(char::is_control)
        {
            return Err(MemoryError::Conflict(
                "redaction reason must be a short privacy-safe code".into(),
            ));
        }

        let req = MnemosyneRequest::Redact {
            tenant_id: self.config.tenant_id.clone(),
            user_id: self.config.user_id.clone(),
            cid: validated_cid.clone(),
            reason: trimmed_reason.to_owned(),
        };
        match self.send_checked(req, self.config.default_timeout_ms, guard)? {
            MnemosyneResponse::Redacted { cid: got_cid } if got_cid == validated_cid => {}
            MnemosyneResponse::Redacted { .. } => {
                let err =
                    MemoryError::MalformedResponse("redact receipt returned mismatched CID".into());
                self.record_failure(&err);
                return Err(err);
            }
            _ => {
                let err =
                    MemoryError::MalformedResponse("unexpected response variant for redact".into());
                self.record_failure(&err);
                return Err(err);
            }
        }

        // Verify the redacted record is no longer readable at sensitivity 0 and
        // is no longer cited by any active preference.
        let absent_from_reads = matches!(self.get_verified_record(&validated_cid, guard), Ok(None));
        let absent_from_prefs = match self.fetch_raw_preferences(guard) {
            Ok(prefs) => !prefs.iter().any(|p| {
                p.tenant_id == self.config.tenant_id
                    && p.user_id == self.config.user_id
                    && (p.cid == validated_cid || p.provenance.contains(&validated_cid))
            }),
            Err(_) => false,
        };

        Ok(CorrectionReceipt {
            retired_cids: vec![validated_cid],
            replacement_cid: None,
            verified: absent_from_reads && absent_from_prefs,
            scrubbed_query: None,
            privacy_redaction: true,
        })
    }

    fn apply_forget_one(
        &mut self,
        cid: MemoryCid,
        expected_text: String,
        guard: &dyn PrivacyGuard,
    ) -> Result<CorrectionReceipt, MemoryError> {
        let validated_cid = MemoryCid::parse(cid.as_str())?;
        let norm_expected = normalize_line_endings(&expected_text);
        let expected_trimmed = norm_expected.trim();
        if expected_trimmed.is_empty()
            || expected_trimmed.ends_with('…')
            || expected_trimmed.chars().any(char::is_control)
        {
            return Err(MemoryError::StaleSource(
                "expected text for single-record forget must be complete".into(),
            ));
        }

        // Verify exact source still matches before destructive erasure.
        let Some(current) = self.get_verified_record(&validated_cid, guard)? else {
            return Err(MemoryError::StaleSource(
                "selected record was not found".into(),
            ));
        };
        if current.text != expected_trimmed {
            return Err(MemoryError::StaleSource(
                "selected record text changed before forget".into(),
            ));
        }

        let req = MnemosyneRequest::ForgetOne {
            tenant_id: self.config.tenant_id.clone(),
            user_id: self.config.user_id.clone(),
            cid: validated_cid.clone(),
            branch: self.config.branch.clone(),
            all_branches: true,
        };
        match self.send_checked(req, self.config.default_timeout_ms, guard)? {
            MnemosyneResponse::ForgotOne {
                cid: got_cid,
                branches_erased,
                branches_still_holding,
            } => {
                if got_cid != validated_cid {
                    let err = MemoryError::MalformedResponse(
                        "forget receipt returned mismatched CID".into(),
                    );
                    self.record_failure(&err);
                    return Err(err);
                }
                if !branches_erased.iter().any(|b| b == &self.config.branch)
                    || !branches_still_holding.is_empty()
                {
                    return Err(MemoryError::Conflict(
                        "single-record erasure was not confirmed across all branches".into(),
                    ));
                }
            }
            _ => {
                let err =
                    MemoryError::MalformedResponse("unexpected response variant for forget".into());
                self.record_failure(&err);
                return Err(err);
            }
        }

        // Positive receipt received; verify absence without retrying an uncertain erasure.
        let absent_from_reads = matches!(self.get_verified_record(&validated_cid, guard), Ok(None));
        let absent_from_prefs = match self.fetch_raw_preferences(guard) {
            Ok(prefs) => !prefs.iter().any(|p| {
                p.tenant_id == self.config.tenant_id
                    && p.user_id == self.config.user_id
                    && (p.cid == validated_cid || p.provenance.contains(&validated_cid))
            }),
            Err(_) => false,
        };

        Ok(CorrectionReceipt {
            retired_cids: vec![validated_cid],
            replacement_cid: None,
            verified: absent_from_reads && absent_from_prefs,
            scrubbed_query: None,
            privacy_redaction: false,
        })
    }

    fn apply_forget_matching(
        &mut self,
        query: String,
        confirm_token: String,
        expected_count: u64,
        guard: &dyn PrivacyGuard,
    ) -> Result<CorrectionReceipt, MemoryError> {
        let norm_query = normalize_line_endings(&query);
        let trimmed_query = norm_query.trim();
        if trimmed_query.is_empty() {
            return Err(MemoryError::Conflict(
                "forget_matching query is empty".into(),
            ));
        }
        let validated_token = MemoryCid::parse(confirm_token).map_err(|_| {
            MemoryError::Conflict("invalid 64-hex forget confirmation token".into())
        })?;
        let clipped_query = clip_chars(trimmed_query, self.config.max_query_chars);

        let req = MnemosyneRequest::ForgetMatching {
            tenant_id: self.config.tenant_id.clone(),
            user_id: self.config.user_id.clone(),
            query: clipped_query.clone(),
            dry_run: false,
            confirm_token: Some(validated_token.as_str().to_owned()),
        };
        let erased_cids = match self.send_checked(req, self.config.default_timeout_ms, guard)? {
            MnemosyneResponse::ForgotMatching {
                erased_cids,
                refused_count,
                branches_still_holding,
            } => {
                let mut parsed_cids = Vec::with_capacity(erased_cids.len());
                for cid in erased_cids {
                    parsed_cids.push(MemoryCid::parse(cid.as_str())?);
                }
                if parsed_cids.len() as u64 != expected_count
                    || refused_count > 0
                    || !branches_still_holding.is_empty()
                {
                    return Err(MemoryError::Conflict(
                        "full topic erasure was not confirmed; review remaining memories".into(),
                    ));
                }
                parsed_cids
            }
            _ => {
                let err = MemoryError::MalformedResponse(
                    "unexpected response variant for forget_matching".into(),
                );
                self.record_failure(&err);
                return Err(err);
            }
        };

        // Post-erasure verification: dry-run must report 0 remaining matches and
        // no active preference may still cite any erased CID.
        let mut verified = true;
        let verify_req = MnemosyneRequest::ForgetMatching {
            tenant_id: self.config.tenant_id.clone(),
            user_id: self.config.user_id.clone(),
            query: clipped_query.clone(),
            dry_run: true,
            confirm_token: None,
        };
        match self.send_checked(verify_req, self.config.default_timeout_ms, guard) {
            Ok(MnemosyneResponse::ForgetPreview { count: 0, .. }) => {}
            Ok(MnemosyneResponse::ForgetPreview { count, .. }) => {
                return Err(MemoryError::Conflict(format!(
                    "{count} matching memories still remain after erasure"
                )));
            }
            Ok(_) => {
                return Err(MemoryError::MalformedResponse(
                    "unexpected response variant for post-erasure verification".into(),
                ));
            }
            Err(_) => {
                verified = false;
            }
        }

        match self.fetch_raw_preferences(guard) {
            Ok(prefs) => {
                let still_cited = prefs.iter().any(|p| {
                    p.tenant_id == self.config.tenant_id
                        && p.user_id == self.config.user_id
                        && (erased_cids.contains(&p.cid)
                            || p.provenance.iter().any(|c| erased_cids.contains(c)))
                });
                if still_cited {
                    return Err(MemoryError::Conflict(
                        "active preference still cites an erased record".into(),
                    ));
                }
            }
            Err(_) => {
                verified = false;
            }
        }

        Ok(CorrectionReceipt {
            retired_cids: erased_cids,
            replacement_cid: None,
            verified,
            scrubbed_query: Some(clipped_query),
            privacy_redaction: false,
        })
    }
}

impl<T: MnemosyneTransport> MnemosyneAdapter for BurnosMnemosyneAdapter<T> {
    fn verify_handshake(&mut self) -> Result<MnemosyneServerInfo, MemoryError> {
        let baseline_guard = BaselinePrivacyGuard;
        let info = match self.transport.server_info() {
            Ok(info) => info,
            Err(err) => {
                let sanitized = sanitize_memory_error(err, &baseline_guard);
                self.record_failure(&sanitized);
                return Err(sanitized);
            }
        };
        if info.name != MNEMOSYNE_SERVER_NAME || info.version != MNEMOSYNE_PINNED_VERSION {
            let err = MemoryError::VersionMismatch {
                expected: format!("{MNEMOSYNE_SERVER_NAME} {MNEMOSYNE_PINNED_VERSION}"),
                actual: format!("{} {}", info.name, info.version),
            };
            self.record_failure(&err);
            return Err(err);
        }
        if info.protocol_version != MNEMOSYNE_MCP_PROTOCOL {
            let err = MemoryError::VersionMismatch {
                expected: MNEMOSYNE_MCP_PROTOCOL.to_owned(),
                actual: info.protocol_version,
            };
            self.record_failure(&err);
            return Err(err);
        }
        let missing: Vec<String> = REQUIRED_CORE_MEMORY_TOOLS
            .iter()
            .filter(|req| !info.advertised_tools.iter().any(|tool| tool == *req))
            .map(|s| (*s).to_owned())
            .collect();
        if !missing.is_empty() {
            let err = MemoryError::MissingRequiredTools(missing);
            self.record_failure(&err);
            return Err(err);
        }
        self.verified_info = Some(info.clone());
        self.record_success();
        Ok(info)
    }

    fn retrieve(&mut self, query: RetrievalQuery, guard: &dyn PrivacyGuard) -> RetrievalOutcome {
        if self.paused {
            return RetrievalOutcome {
                hits: Vec::new(),
                abstained: false,
                degraded: Some(MemoryError::Paused),
                filtered_out_count: 0,
            };
        }

        let screened_query =
            match screen_outgoing_query(&query.query, self.config.max_query_chars, guard) {
                Ok(q) => q,
                Err(err) => {
                    return RetrievalOutcome {
                        hits: Vec::new(),
                        abstained: false,
                        degraded: Some(err),
                        filtered_out_count: 0,
                    };
                }
            };

        if query.max_hits == 0 || query.token_budget == 0 {
            return RetrievalOutcome {
                hits: Vec::new(),
                abstained: false,
                degraded: None,
                filtered_out_count: 0,
            };
        }

        let timeout_ms = if query.timeout_ms == 0 {
            self.config.background_timeout_ms
        } else {
            query.timeout_ms
        };

        let request = MnemosyneRequest::Search {
            tenant_id: self.config.tenant_id.clone(),
            user_id: self.config.user_id.clone(),
            session_id: Some(query.conversation.mnemosyne_session_id()),
            query: screened_query,
            token_budget: query.token_budget,
            max_trust_tier: 1,
            max_sensitivity: 0,
        };

        let response = match self.send_checked(request, timeout_ms, guard) {
            Ok(resp) => resp,
            Err(err) => {
                return RetrievalOutcome {
                    hits: Vec::new(),
                    abstained: false,
                    degraded: Some(err),
                    filtered_out_count: 0,
                };
            }
        };

        let (raw_hits, abstained) = match response {
            MnemosyneResponse::SearchHits { hits, abstained } => (hits, abstained),
            _ => {
                let err =
                    MemoryError::MalformedResponse("unexpected response variant for search".into());
                self.record_failure(&err);
                return RetrievalOutcome {
                    hits: Vec::new(),
                    abstained: false,
                    degraded: Some(err),
                    filtered_out_count: 0,
                };
            }
        };

        // Never promote abstained results into BurnOS context, even if the server
        // included candidate rows alongside `abstained: true`.
        if abstained {
            return RetrievalOutcome {
                hits: Vec::new(),
                abstained: true,
                degraded: None,
                filtered_out_count: raw_hits.len(),
            };
        }

        let estimator = WhitespaceTokenEstimator;
        let mut admitted: Vec<MemoryRecord> = Vec::new();
        let mut filtered_out_count = 0usize;
        let mut used_tokens = 0usize;

        for record in &raw_hits {
            let verified = match verify_record_for_context(
                record,
                &self.config.tenant_id,
                &self.config.user_id,
                &self.config.branch,
                1,
                self.config.max_record_chars,
                guard,
            ) {
                Ok(v) => v,
                Err(_) => {
                    filtered_out_count += 1;
                    continue;
                }
            };

            let dup = admitted.iter().any(|existing| {
                existing.cid == verified.cid
                    || normalize_for_compare(&existing.text)
                        == normalize_for_compare(&verified.text)
            });
            if dup {
                continue;
            }

            if admitted.len() >= query.max_hits {
                continue;
            }

            let record_tokens = estimator.estimate_tokens(&verified.text);
            if used_tokens.saturating_add(record_tokens) > query.token_budget {
                continue;
            }

            used_tokens = used_tokens.saturating_add(record_tokens);
            admitted.push(verified);
        }

        RetrievalOutcome {
            hits: admitted,
            abstained: false,
            degraded: None,
            filtered_out_count,
        }
    }

    fn save_explicit(
        &mut self,
        text: &str,
        conversation: ConversationId,
        guard: &dyn PrivacyGuard,
    ) -> Result<MemoryCid, MemoryError> {
        if self.paused {
            return Err(MemoryError::Paused);
        }
        let clean = screen_explicit_capture(text, self.config.max_explicit_capture_bytes, guard)?;
        let req = MnemosyneRequest::Capture {
            tenant_id: self.config.tenant_id.clone(),
            user_id: self.config.user_id.clone(),
            session_id: conversation.mnemosyne_session_id(),
            content: clean,
            actor: "user".to_owned(),
            fresh_user_statement: true,
        };
        match self.send_checked(req, self.config.default_timeout_ms, guard)? {
            MnemosyneResponse::Captured { cid, .. } => MemoryCid::parse(cid.as_str()),
            _ => {
                let err = MemoryError::MalformedResponse(
                    "unexpected response variant for explicit capture".into(),
                );
                self.record_failure(&err);
                Err(err)
            }
        }
    }

    fn deliver_or_enqueue_turn(
        &mut self,
        turn: &ContextTurn,
        clock: &dyn Clock,
        guard: &dyn PrivacyGuard,
    ) -> Result<Option<PendingObservation>, MemoryError> {
        if self.paused {
            return Err(MemoryError::Paused);
        }
        if !self.record_turns {
            return Ok(None);
        }

        let (user_text, assistant_text) = match screen_turn_for_observation(turn, guard)? {
            TurnEligibility::Eligible {
                user_text,
                assistant_text,
            } => (user_text, assistant_text),
            TurnEligibility::Skip(_) => return Ok(None),
        };

        let (observation_id, said_at_secs) = match &turn.pending_observation {
            Some(existing) => (existing.observation_id.clone(), existing.said_at_secs),
            None => (
                ObservationId::for_turn(turn.conversation, turn.id, 1),
                turn.created_at_secs,
            ),
        };

        let now_secs = clock.now_secs();
        if now_secs
            .checked_sub(said_at_secs)
            .is_none_or(|age| age > self.config.retry_window_secs)
        {
            return Err(MemoryError::StaleSource(
                "turn is outside the 24-hour observation retry window".into(),
            ));
        }

        let req = MnemosyneRequest::ObserveTurn {
            tenant_id: self.config.tenant_id.clone(),
            user_id: self.config.user_id.clone(),
            session_id: turn.conversation.mnemosyne_session_id(),
            observation_id: observation_id.clone(),
            mentioned_at_utc: format_utc_iso8601(said_at_secs),
            user_text,
            assistant_text,
        };

        match self.send_checked(req, self.config.default_timeout_ms, guard) {
            Ok(MnemosyneResponse::Observed { episode_id, .. }) => {
                if episode_id.trim().is_empty() {
                    let err = MemoryError::MalformedResponse(
                        "observe_turn returned empty episode_id".into(),
                    );
                    self.record_failure(&err);
                    return Err(err);
                }
                Ok(None)
            }
            Ok(_) => {
                let err = MemoryError::MalformedResponse(
                    "unexpected response variant for observe_turn".into(),
                );
                self.record_failure(&err);
                Err(err)
            }
            Err(
                MemoryError::Timeout { .. } | MemoryError::Unavailable(_) | MemoryError::QueueFull,
            ) => {
                let delay = self.backoff_delay_secs(1);
                Ok(Some(PendingObservation {
                    observation_id,
                    said_at_secs,
                    attempts: 1,
                    next_retry_at_secs: now_secs.saturating_add(delay),
                }))
            }
            Err(non_retryable) => Err(non_retryable),
        }
    }

    fn drain_pending_retries(
        &mut self,
        pending: &mut Vec<PendingObservation>,
        turns: &[ContextTurn],
        clock: &dyn Clock,
        guard: &dyn PrivacyGuard,
    ) -> Vec<(ObservationId, Result<(), MemoryError>)> {
        let mut results = Vec::new();
        let now_secs = clock.now_secs();

        // Enforce deterministic FIFO ordering by original utterance timestamp then ID.
        pending.sort_by(|a, b| {
            a.said_at_secs
                .cmp(&b.said_at_secs)
                .then_with(|| a.observation_id.cmp(&b.observation_id))
        });

        // Enforce bounded pending queue cap (evicting oldest excess markers cleanly).
        while pending.len() > self.config.max_pending_observations {
            let evicted = pending.remove(0);
            results.push((
                evicted.observation_id,
                Err(MemoryError::StaleSource(
                    "pending observation evicted by queue ceiling".into(),
                )),
            ));
        }

        // Pass 1: Drop any pending observation whose local turn was evicted, retracted,
        // amended, failed privacy re-screening, expired (> 24h), or when recording is off.
        let mut survivors = Vec::with_capacity(pending.len());
        for entry in pending.drain(..) {
            if !self.record_turns {
                results.push((entry.observation_id, Err(MemoryError::Paused)));
                continue;
            }
            if now_secs
                .checked_sub(entry.said_at_secs)
                .is_none_or(|age| age > self.config.retry_window_secs)
            {
                results.push((
                    entry.observation_id,
                    Err(MemoryError::StaleSource(
                        "observation retry window expired (24h)".into(),
                    )),
                ));
                continue;
            }
            let Some(turn) = find_turn_for_observation(turns, &entry.observation_id) else {
                results.push((
                    entry.observation_id,
                    Err(MemoryError::StaleSource(
                        "local turn evicted from context window".into(),
                    )),
                ));
                continue;
            };
            match screen_turn_for_observation(turn, guard) {
                Ok(TurnEligibility::Eligible { .. }) => survivors.push(entry),
                Ok(TurnEligibility::Skip(reason)) => {
                    results.push((
                        entry.observation_id,
                        Err(MemoryError::StaleSource(reason.to_owned())),
                    ));
                }
                Err(privacy_err) => {
                    results.push((entry.observation_id, Err(privacy_err)));
                }
            }
        }

        // If memory is paused, preserve eligible pending markers without hitting transport.
        if self.paused {
            for entry in &survivors {
                if now_secs >= entry.next_retry_at_secs {
                    results.push((entry.observation_id.clone(), Err(MemoryError::Paused)));
                }
            }
            *pending = survivors;
            return results;
        }

        // Pass 2: Deliver due observations in order; stop sending further items in this tick
        // if the transport reports an outage so we never hammer a down service.
        let mut still_pending = Vec::with_capacity(survivors.len());
        let mut outage_hit = false;

        for mut entry in survivors {
            if outage_hit || now_secs < entry.next_retry_at_secs {
                still_pending.push(entry);
                continue;
            }

            let Some(turn) = find_turn_for_observation(turns, &entry.observation_id) else {
                results.push((
                    entry.observation_id,
                    Err(MemoryError::StaleSource(
                        "local turn evicted from context window".into(),
                    )),
                ));
                continue;
            };

            let (user_text, assistant_text) = match screen_turn_for_observation(turn, guard) {
                Ok(TurnEligibility::Eligible {
                    user_text,
                    assistant_text,
                }) => (user_text, assistant_text),
                Ok(TurnEligibility::Skip(reason)) => {
                    results.push((
                        entry.observation_id,
                        Err(MemoryError::StaleSource(reason.to_owned())),
                    ));
                    continue;
                }
                Err(err) => {
                    results.push((entry.observation_id, Err(err)));
                    continue;
                }
            };

            let req = MnemosyneRequest::ObserveTurn {
                tenant_id: self.config.tenant_id.clone(),
                user_id: self.config.user_id.clone(),
                session_id: turn.conversation.mnemosyne_session_id(),
                observation_id: entry.observation_id.clone(),
                mentioned_at_utc: format_utc_iso8601(entry.said_at_secs),
                user_text,
                assistant_text,
            };

            match self.send_checked(req, self.config.default_timeout_ms, guard) {
                Ok(MnemosyneResponse::Observed { episode_id, .. }) => {
                    if episode_id.trim().is_empty() {
                        let err = MemoryError::MalformedResponse(
                            "observe_turn returned empty episode_id".into(),
                        );
                        self.record_failure(&err);
                        entry.attempts = entry.attempts.saturating_add(1);
                        let delay = self.backoff_delay_secs(entry.attempts);
                        entry.next_retry_at_secs = now_secs.saturating_add(delay);
                        results.push((entry.observation_id.clone(), Err(err)));
                        still_pending.push(entry);
                        outage_hit = true;
                    } else {
                        results.push((entry.observation_id, Ok(())));
                    }
                }
                Ok(_) => {
                    let err = MemoryError::MalformedResponse(
                        "unexpected response variant for observe_turn".into(),
                    );
                    self.record_failure(&err);
                    entry.attempts = entry.attempts.saturating_add(1);
                    let delay = self.backoff_delay_secs(entry.attempts);
                    entry.next_retry_at_secs = now_secs.saturating_add(delay);
                    results.push((entry.observation_id.clone(), Err(err)));
                    still_pending.push(entry);
                    outage_hit = true;
                }
                Err(err) => match &err {
                    MemoryError::Timeout { .. }
                    | MemoryError::Unavailable(_)
                    | MemoryError::QueueFull
                    | MemoryError::MalformedResponse(_) => {
                        entry.attempts = entry.attempts.saturating_add(1);
                        let delay = self.backoff_delay_secs(entry.attempts);
                        entry.next_retry_at_secs = now_secs.saturating_add(delay);
                        results.push((entry.observation_id.clone(), Err(err)));
                        still_pending.push(entry);
                        outage_hit = true;
                    }
                    MemoryError::PrivacyBlocked(_)
                    | MemoryError::ScopeViolation(_)
                    | MemoryError::StaleSource(_)
                    | MemoryError::Conflict(_)
                    | MemoryError::VersionMismatch { .. }
                    | MemoryError::MissingRequiredTools(_)
                    | MemoryError::Paused
                    | MemoryError::Unimplemented(_) => {
                        results.push((entry.observation_id, Err(err)));
                    }
                },
            }
        }

        *pending = still_pending;
        results
    }

    fn apply_correction(
        &mut self,
        action: CorrectionAction,
        guard: &dyn PrivacyGuard,
    ) -> Result<CorrectionReceipt, MemoryError> {
        if self.paused {
            return Err(MemoryError::Paused);
        }
        match action {
            CorrectionAction::Supersede {
                prior_cid,
                expected_text,
                replacement_text,
            } => self.apply_supersede(prior_cid, expected_text, replacement_text, guard),
            CorrectionAction::Redact { cid, reason } => self.apply_redact(cid, reason, guard),
            CorrectionAction::ForgetOne { cid, expected_text } => {
                self.apply_forget_one(cid, expected_text, guard)
            }
            CorrectionAction::ForgetMatching {
                query,
                confirm_token,
                expected_count,
            } => self.apply_forget_matching(query, confirm_token, expected_count, guard),
        }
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

/// Match a [`PendingObservation`] to its owning [`ContextTurn`] either by exact
/// attached `pending_observation.observation_id` or by deterministic BurnOS key prefix
/// (`burnos-voice-{conversation}-{turn_id}-`).
fn find_turn_for_observation<'a>(
    turns: &'a [ContextTurn],
    observation_id: &ObservationId,
) -> Option<&'a ContextTurn> {
    if let Some(exact) = turns.iter().find(|turn| {
        turn.pending_observation
            .as_ref()
            .is_some_and(|pending| pending.observation_id == *observation_id)
    }) {
        return Some(exact);
    }
    turns.iter().find(|turn| {
        let prefix = format!(
            "burnos-{}-{}-",
            turn.conversation.mnemosyne_session_id(),
            turn.id.0
        );
        observation_id.0.starts_with(&prefix)
    })
}
