//! Bounded local conversation context window (`t_1869ca55`).
//!
//! ## Ownership & Boundaries
//! - Owned by Kanban task `t_1869ca55` (parallel with `t_242ea898` and `t_d34bffe9`).
//! - Implements [`LocalContextWindow`] via [`BoundedLocalContextWindow`] and a
//!   synthetic-only [`ContextPersistence`] fixture store ([`InMemoryContextPersistence`])
//!   for offline tests (do NOT implement the separate concrete storage backend card).
//! - Covers deterministic retention bounds (`Short`/`Standard`/`Extended`), token/turn
//!   compaction with protected recent exchanges and topic-aware recaps, durable versioned
//!   snapshot/restore across [`PlatformProfile::MacOs`] and [`PlatformProfile::Windows`],
//!   in-place turn amendment, tombstoning/retraction, Mnemosyne correction propagation
//!   (`apply_memory_correction`), and fail-closed privacy isolation.

pub mod policy;
pub mod recap;
mod snapshot;

pub use policy::{
    StrictContextPrivacyGuard, TurnExportDecision, evaluate_turn_for_target,
    hosted_grant_authorized, strip_ansi_and_controls,
};
pub use recap::{
    CarriedStatement, MAX_CARRIED_STATEMENTS, MAX_RECAP_CHARS, MAX_RECAP_EXCERPTS,
    build_recap_excerpts, clip_normalized, contains_topic, is_recap_statement, topic_terms,
};

use crate::continuity::context::policy::push_unique_field;
use crate::continuity::context::recap::maybe_carry_turn;
use crate::continuity::context::snapshot::{
    DurableWindowState, decode_snapshot, encode_snapshot, validate_budget,
};
use crate::continuity::privacy::{
    BaselinePrivacyGuard, ExportTarget, PrivacyDecision, PrivacyGuard, PrivacyLevel, PrivacyTag,
    SensitivityReason,
};
use crate::continuity::traits::{
    ContextBudget, ContextError, ContextPersistence, ContextSnapshot, ContextView,
    LocalContextWindow, TokenEstimator,
};
use crate::continuity::types::{
    ContextMode, ContextTurn, ConversationId, CorrectionReceipt, PendingObservation,
    PlatformProfile, RetractionReason, SessionGrantId, TurnId, TurnStatus,
};
use std::collections::{BTreeMap, BTreeSet};

/// Hard per-turn byte cap preventing unbounded allocation during ingest or amendment.
pub const MAX_TURN_BYTES: usize = 256 * 1024;

/// Maximum focus-topic length in characters (matches `Burnos/src/harness/conversation.rs:139`).
pub const MAX_FOCUS_TOPIC_CHARS: usize = 100;

/// Placeholder stored when a turn's text is purged due to Mnemosyne erasure.
pub const MEMORY_ERASED_PLACEHOLDER: &str = "[memory erased]";

/// Backwards-compatible alias preserving `tests/contract_smoke.rs` imports.
pub type StubContextWindow = BoundedLocalContextWindow;

/// Bounded, privacy-enforced local conversation context window for BurnOS 2.0.
///
/// ## Invariants
/// - `turns` is strictly bounded by `budget.max_archive_turns` on ingest/amendment and
///   always kept in monotonic non-decreasing `sequence` order (`Active` turns have strictly
///   increasing unique `sequence` numbers).
/// - `amend_turn` supersedes an active turn in place while preserving chronological order,
///   retiring pending observations, and scrubbing stale rollover statements.
/// - `tombstone_turn` and `apply_memory_correction` prevent retracted, superseded, erased,
///   or privacy-redacted turns from re-entering prompts, recaps, carried statements, or
///   external exports.
/// - `snapshot` / `restore` strip ephemeral session state (`this_launch`, `hosted_grant`,
///   `privacy.allowed_hosted_grant`, and RAM-only `carry`) while preserving durable history,
///   pending observation markers, tombstones, and amendments across macOS and Windows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundedLocalContextWindow {
    conversation: ConversationId,
    budget: ContextBudget,
    turns: Vec<ContextTurn>,
    next_turn_id: u64,
    next_sequence: u64,
    context_offset: usize,
    focus_topic: Option<String>,
    carry: Vec<CarriedStatement>,
    evicted_archive_count: usize,
}

impl BoundedLocalContextWindow {
    /// Construct a new bounded local context window for `conversation` and `mode`.
    pub const fn new(conversation: ConversationId, mode: ContextMode) -> Self {
        Self {
            conversation,
            budget: ContextBudget::for_mode(mode),
            turns: Vec::new(),
            next_turn_id: 1,
            next_sequence: 1,
            context_offset: 0,
            focus_topic: None,
            carry: Vec::new(),
            evicted_archive_count: 0,
        }
    }

    /// Construct a bounded window with a validated custom [`ContextBudget`] (useful for
    /// tight deterministic budget tests).
    pub fn with_budget(
        conversation: ConversationId,
        budget: ContextBudget,
    ) -> Result<Self, ContextError> {
        validate_budget(&budget)?;
        Ok(Self {
            conversation,
            budget,
            turns: Vec::new(),
            next_turn_id: 1,
            next_sequence: 1,
            context_offset: 0,
            focus_topic: None,
            carry: Vec::new(),
            evicted_archive_count: 0,
        })
    }

    /// Inspect the active compaction focus topic, if set.
    pub fn focus_topic(&self) -> Option<&str> {
        self.focus_topic.as_deref()
    }

    /// Number of oldest active turns currently compacted out of the live prompt slice.
    pub const fn context_offset(&self) -> usize {
        self.context_offset
    }

    /// Total count of turns evicted from the bounded archive ring over this window's life.
    pub const fn evicted_archive_count(&self) -> usize {
        self.evicted_archive_count
    }

    /// Next monotonic [`TurnId`] that will be allocated automatically.
    pub const fn next_turn_id(&self) -> TurnId {
        TurnId(self.next_turn_id)
    }

    /// Look up any retained turn (active, amended, or tombstoned) by [`TurnId`].
    pub fn get_turn(&self, id: TurnId) -> Option<&ContextTurn> {
        self.turns.iter().find(|turn| turn.id == id)
    }

    /// Inspect ephemeral rollover statements currently carried in RAM for local recaps.
    pub fn carried_statements(&self) -> Vec<&str> {
        self.carry.iter().map(|entry| entry.text.as_str()).collect()
    }

    /// Clear temporary compaction focus, offset, and carried rollover statements without
    /// deleting archived turns (mirrors BurnOS `"Clear context summary"`).
    pub fn clear_recap(&mut self) {
        self.context_offset = 0;
        self.focus_topic = None;
        self.carry.clear();
    }

    /// Attach or clear a crash-idempotent [`PendingObservation`] on a retained turn.
    ///
    /// Refuses to attach a pending observation to any non-active, `LocalOnly`,
    /// `SensitiveBlocked`, or `!allow_mnemosyne` turn.
    pub fn set_pending_observation(
        &mut self,
        target: TurnId,
        pending: Option<PendingObservation>,
    ) -> Result<(), ContextError> {
        let Some(turn) = self.turns.iter_mut().find(|t| t.id == target) else {
            return Err(ContextError::TurnNotFound(target));
        };
        if pending.is_some() {
            if !turn.status.is_active() {
                return Err(ContextError::InvalidTransition(
                    "cannot attach pending observation to non-active turn".into(),
                ));
            }
            if turn.privacy.level != PrivacyLevel::Ordinary || !turn.privacy.allow_mnemosyne {
                return Err(ContextError::PrivacyBlocked(vec![
                    SensitivityReason::ExplicitLocalOnlyTag,
                ]));
            }
        }
        turn.pending_observation = pending;
        Ok(())
    }

    /// Cancel all pending automatic Mnemosyne observations (e.g., on `"Pause memory"` or
    /// `"Only remember what I ask"`), returning the number of cleared markers.
    pub fn clear_all_pending_observations(&mut self) -> usize {
        let mut cleared = 0;
        for turn in &mut self.turns {
            if turn.pending_observation.take().is_some() {
                cleared += 1;
            }
        }
        cleared
    }

    /// List all retained active turns that currently carry a pending observation marker.
    pub fn pending_observations(&self) -> Vec<(TurnId, PendingObservation)> {
        self.turns
            .iter()
            .filter(|t| t.status.is_active())
            .filter_map(|t| t.pending_observation.clone().map(|obs| (t.id, obs)))
            .collect()
    }

    /// Update the privacy tag on a retained turn (for example, tightening an ordinary
    /// turn to `LocalOnly` or revoking hosted re-send permission).
    ///
    /// Refuses to downgrade a `SensitiveBlocked` turn back to `Ordinary` or `LocalOnly`.
    pub fn set_turn_privacy_tag(
        &mut self,
        target: TurnId,
        mut tag: PrivacyTag,
    ) -> Result<(), ContextError> {
        let Some(turn) = self.turns.iter_mut().find(|t| t.id == target) else {
            return Err(ContextError::TurnNotFound(target));
        };
        if turn.privacy.level == PrivacyLevel::SensitiveBlocked
            && tag.level != PrivacyLevel::SensitiveBlocked
        {
            return Err(ContextError::PrivacyBlocked(vec![
                SensitivityReason::ElevatedSensitivityTier,
            ]));
        }
        if tag.level == PrivacyLevel::LocalOnly || tag.level == PrivacyLevel::SensitiveBlocked {
            tag.allow_mnemosyne = false;
            tag.allowed_hosted_grant = None;
            turn.hosted_grant = None;
            turn.pending_observation = None;
        }
        if !tag.allow_mnemosyne {
            turn.pending_observation = None;
        }
        if tag.level == PrivacyLevel::SensitiveBlocked {
            if !turn.user_text.is_empty() {
                turn.user_text = BaselinePrivacyGuard::REDACTED_PLACEHOLDER.to_owned();
                push_unique_field(&mut tag.redacted_fields, "user_text");
            }
            if !turn.assistant_text.is_empty() {
                turn.assistant_text = BaselinePrivacyGuard::REDACTED_PLACEHOLDER.to_owned();
                push_unique_field(&mut tag.redacted_fields, "assistant_text");
            }
            turn.source_cids.clear();
            self.carry.retain(|entry| entry.origin_turn != target);
        }
        turn.privacy = tag;
        Ok(())
    }

    /// Revoke ephemeral hosted session grants across all retained turns (e.g., on
    /// `"Use local"`, disconnect, or grant rotation); returns count of revoked turns.
    pub fn revoke_hosted_grants(&mut self) -> usize {
        let mut revoked = 0;
        for turn in &mut self.turns {
            if turn.hosted_grant.is_some() || turn.privacy.allowed_hosted_grant.is_some() {
                turn.hosted_grant = None;
                turn.privacy.allowed_hosted_grant = None;
                revoked += 1;
            }
        }
        revoked
    }

    /// Serialize and persist this window's durable state through an abstract
    /// [`ContextPersistence`] boundary.
    pub fn persist_to(
        &self,
        store: &mut dyn ContextPersistence,
        platform: PlatformProfile,
    ) -> Result<ContextSnapshot, ContextError> {
        let snap = self.snapshot(platform)?;
        store.save_snapshot(self.conversation, &snap)?;
        Ok(snap)
    }

    /// Load and restore durable state for this window's conversation through an abstract
    /// [`ContextPersistence`] boundary. Returns `Ok(false)` if no snapshot exists.
    pub fn restore_from(&mut self, store: &dyn ContextPersistence) -> Result<bool, ContextError> {
        match store.load_snapshot(self.conversation)? {
            Some(snap) => {
                self.restore(&snap)?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Clear in-memory conversation state and remove its persisted snapshot.
    pub fn clear_and_delete(
        &mut self,
        store: &mut dyn ContextPersistence,
    ) -> Result<(), ContextError> {
        store.delete_snapshot(self.conversation)?;
        self.turns.clear();
        self.context_offset = 0;
        self.focus_topic = None;
        self.carry.clear();
        Ok(())
    }

    fn enforce_archive_limit(&mut self, protect_id: Option<TurnId>) {
        while self.turns.len() > self.budget.max_archive_turns {
            let evict_idx = if let Some(keep_id) = protect_id {
                self.turns
                    .iter()
                    .position(|t| !t.status.is_active() && t.id != keep_id)
                    .unwrap_or(0)
            } else {
                0
            };
            let evicted = self.turns.remove(evict_idx);
            self.evicted_archive_count = self.evicted_archive_count.saturating_add(1);
            if evicted.status.is_active() {
                maybe_carry_turn(&mut self.carry, &evicted, self.focus_topic.as_deref());
                // Only decrement context_offset if the evicted active turn was within the
                // compacted prefix (counting active turns preceding `evict_idx`).
                let active_before = self.turns[..evict_idx]
                    .iter()
                    .filter(|t| t.status.is_active())
                    .count();
                if active_before < self.context_offset {
                    self.context_offset = self.context_offset.saturating_sub(1);
                }
            }
        }
        self.context_offset = self.context_offset.min(self.active_turn_count());
    }

    fn active_indices(&self) -> Vec<usize> {
        self.turns
            .iter()
            .enumerate()
            .filter_map(|(idx, turn)| turn.status.is_active().then_some(idx))
            .collect()
    }
}

impl LocalContextWindow for BoundedLocalContextWindow {
    fn conversation_id(&self) -> ConversationId {
        self.conversation
    }

    fn budget(&self) -> ContextBudget {
        self.budget
    }

    fn set_mode(&mut self, mode: ContextMode) {
        self.budget = ContextBudget::for_mode(mode);
        self.context_offset = self.context_offset.min(self.active_turn_count());
    }

    fn append_turn(
        &mut self,
        mut turn: ContextTurn,
        guard: &dyn PrivacyGuard,
    ) -> Result<TurnId, ContextError> {
        if turn.conversation != self.conversation {
            return Err(ContextError::InvalidTransition(format!(
                "turn belongs to conversation {}, expected {}",
                turn.conversation.get(),
                self.conversation.get()
            )));
        }
        if !turn.status.is_active() {
            return Err(ContextError::InvalidTransition(
                "only Active turns may be appended via append_turn".into(),
            ));
        }

        let byte_len = turn
            .user_text
            .len()
            .saturating_add(turn.assistant_text.len());
        if byte_len > MAX_TURN_BYTES {
            return Err(ContextError::BudgetExceeded {
                required: byte_len,
                ceiling: MAX_TURN_BYTES,
            });
        }

        if turn.privacy.level == PrivacyLevel::SensitiveBlocked {
            let mut reasons = Vec::new();
            if let Some(r) = guard.detect_sensitivity(&turn.user_text) {
                reasons.push(r);
            }
            if let Some(r) = guard.detect_sensitivity(&turn.assistant_text)
                && !reasons.contains(&r)
            {
                reasons.push(r);
            }
            if reasons.is_empty() {
                reasons.push(SensitivityReason::ElevatedSensitivityTier);
            }
            return Err(ContextError::PrivacyBlocked(reasons));
        }

        if let (Some(produced), Some(allowed)) =
            (turn.hosted_grant, turn.privacy.allowed_hosted_grant)
            && produced != allowed
        {
            return Err(ContextError::PrivacyBlocked(vec![
                SensitivityReason::GrantMismatch,
            ]));
        }

        let mut redacted = false;
        turn.user_text = screen_ingest_field(
            &turn.user_text,
            "user_text",
            guard,
            &mut turn.privacy.redacted_fields,
            &mut redacted,
        )?;
        if !turn.assistant_text.is_empty() {
            turn.assistant_text = screen_ingest_field(
                &turn.assistant_text,
                "assistant_text",
                guard,
                &mut turn.privacy.redacted_fields,
                &mut redacted,
            )?;
        }

        if redacted {
            turn.privacy.level = PrivacyLevel::LocalOnly;
        }
        if turn.privacy.level == PrivacyLevel::LocalOnly {
            turn.privacy.allow_mnemosyne = false;
            turn.privacy.allowed_hosted_grant = None;
            turn.hosted_grant = None;
            turn.pending_observation = None;
        }
        if !turn.privacy.allow_mnemosyne {
            turn.pending_observation = None;
        }

        // Validate/assign monotonic TurnId and sequence before mutating state.
        let assigned_id = if turn.id.0 == 0 {
            TurnId(self.next_turn_id)
        } else if turn.id.0 < self.next_turn_id || self.turns.iter().any(|t| t.id == turn.id) {
            return Err(ContextError::InvalidTransition(format!(
                "duplicate or non-monotonic turn id {}",
                turn.id.0
            )));
        } else {
            turn.id
        };

        let assigned_seq = if turn.sequence == 0 {
            self.next_sequence
        } else if turn.sequence < self.next_sequence {
            return Err(ContextError::InvalidTransition(format!(
                "non-monotonic turn sequence {} (expected >= {})",
                turn.sequence, self.next_sequence
            )));
        } else {
            turn.sequence
        };

        turn.id = assigned_id;
        turn.sequence = assigned_seq;

        // Prefix-reuse rollover when a standard/extended active window reaches turn capacity
        // (mirrors BurnOS `src/store.rs:382-386`).
        let active_indices = self.active_indices();
        let active_total = active_indices.len();
        if self.budget.max_active_turns > 4
            && active_total.saturating_sub(self.context_offset) >= self.budget.max_active_turns
        {
            let new_offset = active_total.saturating_sub(3);
            for &turn_idx in &active_indices[self.context_offset..new_offset] {
                maybe_carry_turn(
                    &mut self.carry,
                    &self.turns[turn_idx],
                    self.focus_topic.as_deref(),
                );
            }
            self.context_offset = new_offset;
        }

        self.turns.push(turn);
        self.next_turn_id = assigned_id.0.saturating_add(1);
        self.next_sequence = assigned_seq.saturating_add(1);

        self.enforce_archive_limit(None);
        Ok(assigned_id)
    }

    fn amend_turn(
        &mut self,
        target: TurnId,
        new_user_text: String,
        new_assistant_text: Option<String>,
        now_secs: u64,
        guard: &dyn PrivacyGuard,
    ) -> Result<TurnId, ContextError> {
        let Some(idx) = self.turns.iter().position(|t| t.id == target) else {
            return Err(ContextError::TurnNotFound(target));
        };

        match &self.turns[idx].status {
            TurnStatus::Active => {}
            TurnStatus::Amended { replaced_by, .. } => {
                return Err(ContextError::InvalidTransition(format!(
                    "turn {} was already amended by turn {}",
                    target.0, replaced_by.0
                )));
            }
            TurnStatus::Tombstoned { .. } => {
                return Err(ContextError::InvalidTransition(format!(
                    "cannot amend tombstoned turn {}",
                    target.0
                )));
            }
        }

        let candidate_assistant =
            new_assistant_text.unwrap_or_else(|| self.turns[idx].assistant_text.clone());
        let byte_len = new_user_text
            .len()
            .saturating_add(candidate_assistant.len());
        if byte_len > MAX_TURN_BYTES {
            return Err(ContextError::BudgetExceeded {
                required: byte_len,
                ceiling: MAX_TURN_BYTES,
            });
        }

        let mut next_privacy = self.turns[idx].privacy.clone();
        let mut redacted = false;
        let screened_user = screen_ingest_field(
            &new_user_text,
            "user_text",
            guard,
            &mut next_privacy.redacted_fields,
            &mut redacted,
        )?;
        let screened_assistant = if candidate_assistant.is_empty() {
            String::new()
        } else {
            screen_ingest_field(
                &candidate_assistant,
                "assistant_text",
                guard,
                &mut next_privacy.redacted_fields,
                &mut redacted,
            )?
        };

        let mut next_hosted_grant = self.turns[idx].hosted_grant;
        let mut next_source_cids = self.turns[idx].source_cids.clone();
        let mut next_allow_lookup = self.turns[idx].allow_memory_lookup;

        if redacted {
            next_privacy.level = PrivacyLevel::LocalOnly;
            next_privacy.allow_mnemosyne = false;
            next_privacy.allowed_hosted_grant = None;
            next_hosted_grant = None;
            next_source_cids.clear();
            next_allow_lookup = false;
        } else if next_privacy.level == PrivacyLevel::LocalOnly {
            next_privacy.allow_mnemosyne = false;
            next_privacy.allowed_hosted_grant = None;
            next_hosted_grant = None;
        }

        let replacement_id = TurnId(self.next_turn_id);
        self.next_turn_id = self.next_turn_id.saturating_add(1);

        let orig_seq = self.turns[idx].sequence;
        let replacement = ContextTurn {
            id: replacement_id,
            conversation: self.conversation,
            sequence: orig_seq,
            user_text: screened_user,
            assistant_text: screened_assistant,
            created_at_secs: now_secs,
            this_launch: true,
            allow_memory_lookup: next_allow_lookup,
            source_cids: next_source_cids,
            status: TurnStatus::Active,
            privacy: next_privacy,
            hosted_grant: next_hosted_grant,
            pending_observation: None,
        };

        // Supersede original turn in place and retire its pending observation / grants.
        {
            let orig = &mut self.turns[idx];
            orig.status = TurnStatus::Amended {
                replaced_by: replacement_id,
                amended_at_secs: now_secs,
            };
            orig.pending_observation = None;
            orig.hosted_grant = None;
            orig.privacy.allowed_hosted_grant = None;
            orig.privacy.allow_mnemosyne = false;
            orig.allow_memory_lookup = false;
        }

        // Scrub any carried rollover statement from the superseded turn so old wording cannot
        // resurface in future local recaps.
        self.carry.retain(|entry| entry.origin_turn != target);

        // Insert replacement immediately after original to preserve exact logical ordering.
        self.turns.insert(idx + 1, replacement);

        self.enforce_archive_limit(Some(target));
        Ok(replacement_id)
    }

    fn tombstone_turn(
        &mut self,
        target: TurnId,
        reason: RetractionReason,
        now_secs: u64,
    ) -> Result<(), ContextError> {
        let Some(idx) = self.turns.iter().position(|t| t.id == target) else {
            return Err(ContextError::TurnNotFound(target));
        };

        let was_active = match &self.turns[idx].status {
            TurnStatus::Active => true,
            TurnStatus::Amended { .. } => false,
            TurnStatus::Tombstoned {
                reason: existing, ..
            } => {
                if matches!(reason, RetractionReason::PrivacyRedacted)
                    && !matches!(existing, RetractionReason::PrivacyRedacted)
                {
                    false
                } else {
                    return Err(ContextError::InvalidTransition(format!(
                        "turn {} is already tombstoned",
                        target.0
                    )));
                }
            }
        };

        if was_active {
            let active_before = self.turns[..idx]
                .iter()
                .filter(|t| t.status.is_active())
                .count();
            if active_before < self.context_offset {
                self.context_offset = self.context_offset.saturating_sub(1);
            }
        }

        let scrub_cid = match &reason {
            RetractionReason::MemoryErased { cid } => Some(cid.clone()),
            RetractionReason::MemorySuperseded { old_cid } => Some(old_cid.clone()),
            _ => None,
        };

        apply_tombstone_to_turn(&mut self.turns[idx], reason, now_secs);

        self.carry.retain(|entry| {
            entry.origin_turn != target
                && scrub_cid
                    .as_ref()
                    .is_none_or(|cid| !entry.source_cids.contains(cid))
        });

        self.context_offset = self.context_offset.min(self.active_turn_count());
        Ok(())
    }

    fn apply_memory_correction(
        &mut self,
        receipt: &CorrectionReceipt,
        now_secs: u64,
    ) -> Result<usize, ContextError> {
        if !receipt.verified && !receipt.privacy_redaction {
            return Err(ContextError::InvalidTransition(
                "cannot propagate unverified correction receipt".into(),
            ));
        }

        let mut affected_ids = BTreeSet::new();
        let mut active_ordinal = 0usize;
        let mut offset_decrement = 0usize;

        for turn in &mut self.turns {
            let was_active = turn.status.is_active();
            let current_active_pos = active_ordinal;
            if was_active {
                active_ordinal += 1;
            }

            let matched_cid = turn
                .source_cids
                .iter()
                .find(|cid| receipt.retired_cids.contains(cid))
                .cloned();
            let matched_topic = receipt.scrubbed_query.as_deref().is_some_and(|query| {
                !query.trim().is_empty()
                    && (contains_topic(query, &turn.user_text)
                        || contains_topic(query, &turn.assistant_text))
            });

            if matched_cid.is_none() && !matched_topic {
                continue;
            }

            let reason = if receipt.privacy_redaction {
                RetractionReason::PrivacyRedacted
            } else if receipt.replacement_cid.is_some() {
                if let Some(cid) = matched_cid.or_else(|| receipt.retired_cids.first().cloned()) {
                    RetractionReason::MemorySuperseded { old_cid: cid }
                } else {
                    RetractionReason::UserRetracted
                }
            } else if let Some(cid) = matched_cid.or_else(|| receipt.retired_cids.first().cloned())
            {
                RetractionReason::MemoryErased { cid }
            } else {
                RetractionReason::UserRetracted
            };

            let should_apply = match &turn.status {
                TurnStatus::Active | TurnStatus::Amended { .. } => true,
                TurnStatus::Tombstoned {
                    reason: existing, ..
                } => {
                    receipt.privacy_redaction
                        && !matches!(existing, RetractionReason::PrivacyRedacted)
                }
            };

            if !should_apply {
                continue;
            }

            if was_active && current_active_pos < self.context_offset {
                offset_decrement += 1;
            }

            apply_tombstone_to_turn(turn, reason, now_secs);
            // Topic-level ForgetMatching erasure with zero server CIDs also scrubs residual text
            // so erased statements cannot linger in persisted snapshots.
            if receipt.scrubbed_query.is_some()
                && receipt.replacement_cid.is_none()
                && !receipt.privacy_redaction
            {
                turn.user_text = MEMORY_ERASED_PLACEHOLDER.to_owned();
                turn.assistant_text.clear();
            }

            affected_ids.insert(turn.id);
        }

        // Scrub live rollover statements linked to affected turns, retired CIDs, or topic query.
        self.carry.retain(|entry| {
            if affected_ids.contains(&entry.origin_turn) {
                return false;
            }
            if entry
                .source_cids
                .iter()
                .any(|cid| receipt.retired_cids.contains(cid))
            {
                return false;
            }
            if let Some(query) = receipt.scrubbed_query.as_deref()
                && !query.trim().is_empty()
                && contains_topic(query, &entry.text)
            {
                return false;
            }
            true
        });

        self.context_offset = self
            .context_offset
            .saturating_sub(offset_decrement)
            .min(self.active_turn_count());

        Ok(affected_ids.len())
    }

    fn compact(
        &mut self,
        focus_topic: Option<&str>,
        estimator: &dyn TokenEstimator,
    ) -> Result<usize, ContextError> {
        let mut explicit_focus = false;
        let next_focus = match focus_topic {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    if trimmed.chars().count() > MAX_FOCUS_TOPIC_CHARS {
                        return Err(ContextError::BudgetExceeded {
                            required: trimmed.chars().count(),
                            ceiling: MAX_FOCUS_TOPIC_CHARS,
                        });
                    }
                    if let Some(reason) = StrictContextPrivacyGuard.detect_sensitivity(trimmed) {
                        return Err(ContextError::PrivacyBlocked(vec![reason]));
                    }
                    explicit_focus = true;
                    Some(trimmed.to_owned())
                }
            }
            None => self.focus_topic.clone(),
        };

        let active_indices = self.active_indices();
        let n = active_indices.len();
        if n == 0 {
            self.focus_topic = next_focus;
            self.context_offset = 0;
            return Ok(0);
        }

        let prompt_limit = self
            .budget
            .token_ceiling
            .saturating_sub(self.budget.reserved_reply_tokens);
        if prompt_limit == 0 {
            let newest = &self.turns[*active_indices.last().unwrap()];
            return Err(ContextError::BudgetExceeded {
                required: estimate_turn_tokens(newest, estimator).max(1),
                ceiling: 0,
            });
        }

        let old_offset = self.context_offset.min(n);
        let protected = self.budget.protected_recent_turns.min(n);
        let max_evictable_offset = n.saturating_sub(protected);

        // Enforce active turn bound first.
        let mut new_offset = old_offset.max(n.saturating_sub(self.budget.max_active_turns));

        // Explicit focus compaction collapses older turns down to protected recent exchanges
        // (matching BurnOS `"Compress context around <topic>"`).
        if explicit_focus {
            new_offset = new_offset.max(max_evictable_offset);
        }

        let threshold = prompt_limit * 4 / 5;
        let target_band = prompt_limit * 7 / 10;

        let active_turns_vec: Vec<ContextTurn> = active_indices
            .iter()
            .map(|&idx| self.turns[idx].clone())
            .collect();

        let eval_tokens = |offset: usize, with_recap: bool| -> usize {
            let live_tokens: usize = active_turns_vec[offset..]
                .iter()
                .map(|t| estimate_turn_tokens(t, estimator))
                .sum();
            if !with_recap {
                return live_tokens;
            }
            let recap = build_recap_excerpts(
                &self.carry,
                &active_turns_vec[..offset],
                next_focus.as_deref(),
                ExportTarget::LocalModelPrompt,
                &StrictContextPrivacyGuard,
            );
            let recap_tokens: usize = recap
                .iter()
                .map(|line| estimator.estimate_tokens(line))
                .sum();
            live_tokens.saturating_add(recap_tokens)
        };

        // When pressure exceeds 80% threshold (or hard limit), compact toward 70% band while
        // preserving protected recent exchanges.
        if eval_tokens(new_offset, true) > threshold {
            while new_offset < max_evictable_offset && eval_tokens(new_offset, true) > target_band {
                new_offset += 1;
            }
        }

        // If protected turns alone still exceed hard prompt_limit (even after dropping recap),
        // evict down to the single newest active turn; fail with BudgetExceeded if even it
        // cannot fit.
        while new_offset + 1 < n && eval_tokens(new_offset, false) > prompt_limit {
            new_offset += 1;
        }
        let min_required = eval_tokens(new_offset, false);
        if min_required > prompt_limit {
            return Err(ContextError::BudgetExceeded {
                required: min_required,
                ceiling: prompt_limit,
            });
        }

        for &turn_idx in &active_indices[old_offset..new_offset] {
            maybe_carry_turn(
                &mut self.carry,
                &self.turns[turn_idx],
                next_focus.as_deref(),
            );
        }

        self.focus_topic = next_focus;
        self.context_offset = new_offset;
        Ok(new_offset.saturating_sub(old_offset))
    }

    fn export_view(
        &self,
        target: ExportTarget,
        guard: &dyn PrivacyGuard,
        estimator: &dyn TokenEstimator,
    ) -> Result<ContextView, ContextError> {
        let mut filtered_count = 0usize;
        let mut earlier_eligible = Vec::new();
        let mut live_eligible = Vec::new();
        let mut active_ordinal = 0usize;

        for turn in &self.turns {
            if !turn.status.is_active() {
                filtered_count += 1;
                continue;
            }
            let this_ordinal = active_ordinal;
            active_ordinal += 1;

            match evaluate_turn_for_target(turn, target, guard) {
                TurnExportDecision::Allow(projected) => {
                    if this_ordinal < self.context_offset {
                        earlier_eligible.push(*projected);
                    } else {
                        live_eligible.push(*projected);
                    }
                }
                TurnExportDecision::Block(_) => {
                    filtered_count += 1;
                }
            }
        }

        let mut compacted_count = earlier_eligible.len();

        // Enforce active turn count limit (`max_active_turns`).
        if live_eligible.len() > self.budget.max_active_turns {
            let excess = live_eligible.len() - self.budget.max_active_turns;
            let overflow: Vec<ContextTurn> = live_eligible.drain(..excess).collect();
            compacted_count += overflow.len();
            earlier_eligible.extend(overflow);
        }

        let allows_recap = matches!(
            target,
            ExportTarget::LocalModelPrompt | ExportTarget::VoiceDiagnostics
        );

        let build_recap = |earlier: &[ContextTurn]| -> Vec<String> {
            if !allows_recap {
                return Vec::new();
            }
            build_recap_excerpts(
                &self.carry,
                earlier,
                self.focus_topic.as_deref(),
                target,
                guard,
            )
        };

        let mut recap_excerpts = build_recap(&earlier_eligible);

        let prompt_limit = self
            .budget
            .token_ceiling
            .saturating_sub(self.budget.reserved_reply_tokens);

        let count_tokens = |turns: &[ContextTurn], recap: &[String]| -> usize {
            let t_sum: usize = turns
                .iter()
                .map(|t| estimate_turn_tokens(t, estimator))
                .sum();
            let r_sum: usize = recap.iter().map(|s| estimator.estimate_tokens(s)).sum();
            t_sum.saturating_add(r_sum)
        };

        if count_tokens(&live_eligible, &recap_excerpts) > prompt_limit {
            let protected = self.budget.protected_recent_turns;
            let mut moved_any = false;
            while live_eligible.len() > protected
                && count_tokens(&live_eligible, &recap_excerpts) > prompt_limit
            {
                let oldest = live_eligible.remove(0);
                earlier_eligible.push(oldest);
                compacted_count += 1;
                moved_any = true;
            }
            if moved_any {
                recap_excerpts = build_recap(&earlier_eligible);
            }
            // Drop least-relevant recap excerpts from the tail first.
            while !recap_excerpts.is_empty()
                && count_tokens(&live_eligible, &recap_excerpts) > prompt_limit
            {
                recap_excerpts.pop();
            }
            // If still over budget, trim older protected turns down to at least the newest turn.
            while live_eligible.len() > 1
                && count_tokens(&live_eligible, &recap_excerpts) > prompt_limit
            {
                let oldest = live_eligible.remove(0);
                earlier_eligible.push(oldest);
                compacted_count += 1;
            }
            let remaining = count_tokens(&live_eligible, &recap_excerpts);
            if remaining > prompt_limit {
                return Err(ContextError::BudgetExceeded {
                    required: remaining,
                    ceiling: prompt_limit,
                });
            }
        }

        let estimated_tokens = count_tokens(&live_eligible, &recap_excerpts);

        Ok(ContextView {
            conversation: self.conversation,
            turns: live_eligible,
            recap_excerpts,
            estimated_tokens,
            compacted_count,
            filtered_count,
        })
    }

    fn snapshot(&self, platform: PlatformProfile) -> Result<ContextSnapshot, ContextError> {
        let state = DurableWindowState {
            conversation: self.conversation,
            budget: self.budget,
            next_turn_id: self.next_turn_id,
            next_sequence: self.next_sequence,
            context_offset: self.context_offset,
            evicted_archive_count: self.evicted_archive_count,
            focus_topic: self.focus_topic.clone(),
            turns: self.turns.clone(),
        };
        encode_snapshot(&state, platform)
    }

    fn restore(&mut self, snapshot: &ContextSnapshot) -> Result<(), ContextError> {
        // Validate and decode completely into a temporary value before mutating `self`
        // so failed restores never corrupt existing in-memory state.
        let decoded = decode_snapshot(snapshot)?;

        self.conversation = decoded.conversation;
        self.budget = decoded.budget;
        self.turns = decoded.turns;
        self.next_turn_id = decoded.next_turn_id;
        self.next_sequence = decoded.next_sequence;
        self.context_offset = decoded.context_offset;
        self.focus_topic = decoded.focus_topic;
        self.evicted_archive_count = decoded.evicted_archive_count;
        // Ephemeral RAM carry never survives restart.
        self.carry.clear();
        Ok(())
    }

    fn active_turn_count(&self) -> usize {
        self.turns.iter().filter(|t| t.status.is_active()).count()
    }

    fn all_turns(&self) -> &[ContextTurn] {
        &self.turns
    }
}

fn screen_ingest_field(
    text: &str,
    field_name: &str,
    guard: &dyn PrivacyGuard,
    redacted_fields: &mut Vec<String>,
    redacted: &mut bool,
) -> Result<String, ContextError> {
    let mut current = text.to_owned();
    for target in [
        ExportTarget::LocalPersistence,
        ExportTarget::LocalModelPrompt,
    ] {
        match guard.inspect(&current, target) {
            PrivacyDecision::Allow => {}
            PrivacyDecision::Redact { redacted_text, .. } => {
                current = redacted_text;
                push_unique_field(redacted_fields, field_name);
                *redacted = true;
            }
            PrivacyDecision::Block { reasons } => {
                return Err(ContextError::PrivacyBlocked(reasons));
            }
        }
    }
    Ok(current)
}

fn apply_tombstone_to_turn(turn: &mut ContextTurn, reason: RetractionReason, now_secs: u64) {
    turn.pending_observation = None;
    turn.hosted_grant = None;
    turn.privacy.allowed_hosted_grant = None;
    turn.privacy.allow_mnemosyne = false;
    turn.allow_memory_lookup = false;

    match &reason {
        RetractionReason::PrivacyRedacted => {
            if !turn.user_text.is_empty() {
                turn.user_text = BaselinePrivacyGuard::REDACTED_PLACEHOLDER.to_owned();
                push_unique_field(&mut turn.privacy.redacted_fields, "user_text");
            }
            if !turn.assistant_text.is_empty() {
                turn.assistant_text = BaselinePrivacyGuard::REDACTED_PLACEHOLDER.to_owned();
                push_unique_field(&mut turn.privacy.redacted_fields, "assistant_text");
            }
            turn.privacy.level = PrivacyLevel::SensitiveBlocked;
            turn.source_cids.clear();
        }
        RetractionReason::MemoryErased { .. } => {
            turn.user_text = MEMORY_ERASED_PLACEHOLDER.to_owned();
            turn.assistant_text.clear();
        }
        RetractionReason::UserRetracted
        | RetractionReason::MemorySuperseded { .. }
        | RetractionReason::UserAmended => {}
    }

    turn.status = TurnStatus::Tombstoned {
        reason,
        tombstoned_at_secs: now_secs,
    };
}

fn estimate_turn_tokens(turn: &ContextTurn, estimator: &dyn TokenEstimator) -> usize {
    estimator
        .estimate_tokens(&turn.user_text)
        .saturating_add(estimator.estimate_tokens(&turn.assistant_text))
}

/// Construct an ordinary local [`ContextTurn`] with auto-assigned ID/sequence (`0`).
pub fn local_turn(
    conversation: ConversationId,
    user_text: impl Into<String>,
    assistant_text: impl Into<String>,
    created_at_secs: u64,
) -> ContextTurn {
    ContextTurn {
        id: TurnId(0),
        conversation,
        sequence: 0,
        user_text: user_text.into(),
        assistant_text: assistant_text.into(),
        created_at_secs,
        this_launch: true,
        allow_memory_lookup: true,
        source_cids: Vec::new(),
        status: TurnStatus::Active,
        privacy: PrivacyTag::default(),
        hosted_grant: None,
        pending_observation: None,
    }
}

/// Construct a strict `LocalOnly` [`ContextTurn`] that cannot leave the device.
pub fn local_only_turn(
    conversation: ConversationId,
    user_text: impl Into<String>,
    assistant_text: impl Into<String>,
    created_at_secs: u64,
) -> ContextTurn {
    ContextTurn {
        allow_memory_lookup: false,
        privacy: PrivacyTag::local_only(),
        ..local_turn(conversation, user_text, assistant_text, created_at_secs)
    }
}

/// Construct a hosted-session [`ContextTurn`] bound to `grant` (setting both
/// `hosted_grant` and `privacy.allowed_hosted_grant`).
pub fn hosted_turn(
    conversation: ConversationId,
    user_text: impl Into<String>,
    assistant_text: impl Into<String>,
    created_at_secs: u64,
    grant: SessionGrantId,
) -> ContextTurn {
    ContextTurn {
        hosted_grant: Some(grant),
        privacy: PrivacyTag {
            level: PrivacyLevel::Ordinary,
            allow_mnemosyne: true,
            allowed_hosted_grant: Some(grant),
            redacted_fields: Vec::new(),
        },
        ..local_turn(conversation, user_text, assistant_text, created_at_secs)
    }
}

/// Pure in-memory synthetic [`ContextPersistence`] test double for isolated unit tests.
///
/// NOTE: Concrete storage backend implementation (SQLite, encrypted DB, profile I/O) is
/// intentionally excluded (separate Kanban card). This double models platform-relative
/// key normalization and synthetic fault/corruption injection solely in memory.
#[derive(Clone, Debug)]
pub struct InMemoryContextPersistence {
    platform: PlatformProfile,
    snapshots: BTreeMap<ConversationId, ContextSnapshot>,
    keys: BTreeMap<ConversationId, String>,
    save_count: usize,
    fail_next_save: Option<String>,
    fail_next_load: Option<String>,
}

impl Default for InMemoryContextPersistence {
    fn default() -> Self {
        Self::with_platform(PlatformProfile::MacOs)
    }
}

impl InMemoryContextPersistence {
    /// Create an empty in-memory synthetic persistence store (defaulting to macOS profile).
    pub fn new() -> Self {
        Self::default()
    }

    /// Create an empty in-memory synthetic persistence store modeling `platform` conventions.
    pub fn with_platform(platform: PlatformProfile) -> Self {
        Self {
            platform,
            snapshots: BTreeMap::new(),
            keys: BTreeMap::new(),
            save_count: 0,
            fail_next_save: None,
            fail_next_load: None,
        }
    }

    /// Compute the normalized synthetic relative storage key for `conversation` under this
    /// store's [`PlatformProfile`].
    pub fn synthetic_storage_key(
        &self,
        conversation: ConversationId,
    ) -> Result<String, ContextError> {
        let sep = match self.platform {
            PlatformProfile::MacOs => "/",
            PlatformProfile::Windows => r"\",
        };
        let raw = format!(
            "{}{sep}sessions{sep}{}.ctx",
            self.platform.profile_dir_convention(),
            conversation.mnemosyne_session_id()
        );
        PlatformProfile::normalize_relative_key(&raw).ok_or_else(|| {
            ContextError::Persistence("synthetic storage key failed path normalization".into())
        })
    }

    /// Inspect the normalized synthetic storage key recorded for `conversation`, if saved.
    pub fn stored_key_for(&self, conversation: ConversationId) -> Option<&str> {
        self.keys.get(&conversation).map(String::as_str)
    }

    /// Count of successful `save_snapshot` calls observed by this synthetic store.
    pub const fn save_count(&self) -> usize {
        self.save_count
    }

    /// Inject a one-shot simulated persistence error on the next `save_snapshot` call.
    pub fn fail_next_save(&mut self, msg: impl Into<String>) {
        self.fail_next_save = Some(msg.into());
    }

    /// Inject a simulated persistence error on `load_snapshot` calls until cleared.
    pub fn set_load_failure(&mut self, msg: Option<String>) {
        self.fail_next_load = msg;
    }

    /// Clear any injected `load_snapshot` failure.
    pub fn clear_load_failure(&mut self) {
        self.fail_next_load = None;
    }

    /// Corrupt one stored byte in place (for corruption-recovery tests).
    pub fn corrupt_stored_payload_byte(
        &mut self,
        conversation: ConversationId,
        offset: usize,
    ) -> bool {
        if let Some(snap) = self.snapshots.get_mut(&conversation)
            && offset < snap.payload.len()
        {
            snap.payload[offset] ^= 0xff;
            return true;
        }
        false
    }

    /// Tamper with a stored snapshot's schema version (for schema-version rejection tests).
    pub fn tamper_stored_schema_version(
        &mut self,
        conversation: ConversationId,
        version: u32,
    ) -> bool {
        if let Some(snap) = self.snapshots.get_mut(&conversation) {
            snap.schema_version = version;
            return true;
        }
        false
    }
}

impl ContextPersistence for InMemoryContextPersistence {
    fn save_snapshot(
        &mut self,
        conversation: ConversationId,
        snapshot: &ContextSnapshot,
    ) -> Result<(), ContextError> {
        if let Some(err) = self.fail_next_save.take() {
            return Err(ContextError::Persistence(err));
        }
        snapshot.verify()?;
        let key = self.synthetic_storage_key(conversation)?;
        self.snapshots.insert(conversation, snapshot.clone());
        self.keys.insert(conversation, key);
        self.save_count = self.save_count.saturating_add(1);
        Ok(())
    }

    fn load_snapshot(
        &self,
        conversation: ConversationId,
    ) -> Result<Option<ContextSnapshot>, ContextError> {
        if let Some(ref err) = self.fail_next_load {
            return Err(ContextError::Persistence(err.clone()));
        }
        Ok(self.snapshots.get(&conversation).cloned())
    }

    fn delete_snapshot(&mut self, conversation: ConversationId) -> Result<(), ContextError> {
        self.snapshots.remove(&conversation);
        self.keys.remove(&conversation);
        Ok(())
    }
}
