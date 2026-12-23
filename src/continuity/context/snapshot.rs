//! Deterministic, pure-Rust versioned serialization and integrity-verified recovery
//! for [`ContextSnapshot`] (`t_1869ca55`).
//!
//! ## Guarantees
//! - Pure `std` Rust (zero third-party dependencies, zero `unsafe`).
//! - Uses `platform.line_ending()` (`\n` for macOS, `\r\n` for Windows) while restoring
//!   either line-ending style identically on both platforms.
//! - Ephemeral session state (`this_launch`, `hosted_grant`, `privacy.allowed_hosted_grant`,
//!   and RAM-only `carry`) is NEVER written to the snapshot payload and ALWAYS cleared on restore.
//! - Runs fail-closed [`StrictContextPrivacyGuard`] checks on serialization and recovery so
//!   sensitive secrets cannot be persisted or smuggled via tampered snapshots.

use crate::continuity::context::policy::StrictContextPrivacyGuard;
use crate::continuity::privacy::{BaselinePrivacyGuard, PrivacyGuard, PrivacyLevel, PrivacyTag};
use crate::continuity::traits::{ContextBudget, ContextError, ContextSnapshot};
use crate::continuity::types::{
    ContextMode, ContextTurn, ConversationId, MemoryCid, ObservationId, PendingObservation,
    PlatformProfile, RetractionReason, TurnId, TurnStatus,
};
use std::collections::BTreeSet;
use std::fmt::Write as _;

const SNAPSHOT_HEADER: &str = "BURNOS-CTX-SNAPSHOT v1";
const SNAPSHOT_FOOTER: &str = "END-BURNOS-CTX-SNAPSHOT";

/// Durable subset of a [`super::BoundedLocalContextWindow`] serialized into a [`ContextSnapshot`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DurableWindowState {
    pub conversation: ConversationId,
    pub budget: ContextBudget,
    pub next_turn_id: u64,
    pub next_sequence: u64,
    pub context_offset: usize,
    pub evicted_archive_count: usize,
    pub focus_topic: Option<String>,
    pub turns: Vec<ContextTurn>,
}

/// Encode durable local window state into a verified, checksummed [`ContextSnapshot`].
pub(crate) fn encode_snapshot(
    state: &DurableWindowState,
    platform: PlatformProfile,
) -> Result<ContextSnapshot, ContextError> {
    let eol = platform.line_ending();
    let mut out = String::new();

    if let Some(ref topic) = state.focus_topic
        && let Some(reason) = StrictContextPrivacyGuard.detect_sensitivity(topic)
    {
        return Err(ContextError::PrivacyBlocked(vec![reason]));
    }

    let _ = write!(out, "{SNAPSHOT_HEADER}{eol}");
    let _ = write!(out, "platform={}{eol}", platform_str(platform));
    let _ = write!(out, "conversation={}{eol}", state.conversation.get());
    let _ = write!(out, "mode={}{eol}", mode_str(state.budget.mode));
    let _ = write!(
        out,
        "max_active_turns={}{eol}",
        state.budget.max_active_turns
    );
    let _ = write!(
        out,
        "max_archive_turns={}{eol}",
        state.budget.max_archive_turns
    );
    let _ = write!(out, "token_ceiling={}{eol}", state.budget.token_ceiling);
    let _ = write!(
        out,
        "reserved_reply_tokens={}{eol}",
        state.budget.reserved_reply_tokens
    );
    let _ = write!(
        out,
        "protected_recent_turns={}{eol}",
        state.budget.protected_recent_turns
    );
    let _ = write!(out, "next_turn_id={}{eol}", state.next_turn_id);
    let _ = write!(out, "next_sequence={}{eol}", state.next_sequence);
    let _ = write!(out, "context_offset={}{eol}", state.context_offset);
    let _ = write!(
        out,
        "evicted_archive_count={}{eol}",
        state.evicted_archive_count
    );
    match &state.focus_topic {
        Some(topic) => {
            let _ = write!(out, "focus_topic=some:{}{eol}", escape_field(topic));
        }
        None => {
            let _ = write!(out, "focus_topic=none{eol}");
        }
    }
    let _ = write!(out, "turn_count={}{eol}", state.turns.len());

    for turn in &state.turns {
        let (safe_user, safe_assistant, safe_allow_mnemosyne) = prepare_turn_for_persistence(turn)?;

        let _ = write!(out, "BEGIN-TURN{eol}");
        let _ = write!(out, "id={}{eol}", turn.id.0);
        let _ = write!(out, "conversation={}{eol}", turn.conversation.get());
        let _ = write!(out, "sequence={}{eol}", turn.sequence);
        let _ = write!(out, "created_at_secs={}{eol}", turn.created_at_secs);
        let _ = write!(out, "allow_memory_lookup={}{eol}", turn.allow_memory_lookup);
        let _ = write!(out, "status={}{eol}", encode_status(&turn.status));
        let _ = write!(
            out,
            "privacy_level={}{eol}",
            privacy_level_str(turn.privacy.level)
        );
        let _ = write!(out, "allow_mnemosyne={}{eol}", safe_allow_mnemosyne);
        let escaped_redacted: Vec<String> = turn
            .privacy
            .redacted_fields
            .iter()
            .map(|f| escape_field(f))
            .collect();
        let _ = write!(out, "redacted_fields={}{eol}", escaped_redacted.join(","));
        let cids: Vec<&str> = turn.source_cids.iter().map(MemoryCid::as_str).collect();
        let _ = write!(out, "source_cids={}{eol}", cids.join(","));
        match &turn.pending_observation {
            Some(pending)
                if turn.status.is_active()
                    && turn.privacy.level == PrivacyLevel::Ordinary
                    && safe_allow_mnemosyne =>
            {
                let _ = write!(
                    out,
                    "pending_observation=some:{}:{}:{}:{}{eol}",
                    pending.said_at_secs,
                    pending.attempts,
                    pending.next_retry_at_secs,
                    escape_field(&pending.observation_id.0)
                );
            }
            _ => {
                let _ = write!(out, "pending_observation=none{eol}");
            }
        }
        let _ = write!(out, "user_text={}{eol}", escape_field(&safe_user));
        let _ = write!(out, "assistant_text={}{eol}", escape_field(&safe_assistant));
        let _ = write!(out, "END-TURN{eol}");
    }

    let _ = write!(out, "{SNAPSHOT_FOOTER}{eol}");

    Ok(ContextSnapshot::new(platform, out.into_bytes()))
}

fn prepare_turn_for_persistence(
    turn: &ContextTurn,
) -> Result<(String, String, bool), ContextError> {
    if turn.privacy.level == PrivacyLevel::SensitiveBlocked {
        let user = if turn.user_text.is_empty() {
            String::new()
        } else {
            BaselinePrivacyGuard::REDACTED_PLACEHOLDER.to_owned()
        };
        let assistant = if turn.assistant_text.is_empty() {
            String::new()
        } else {
            BaselinePrivacyGuard::REDACTED_PLACEHOLDER.to_owned()
        };
        return Ok((user, assistant, false));
    }

    if let Some(reason) = StrictContextPrivacyGuard.detect_sensitivity(&turn.user_text) {
        return Err(ContextError::PrivacyBlocked(vec![reason]));
    }
    if let Some(reason) = StrictContextPrivacyGuard.detect_sensitivity(&turn.assistant_text) {
        return Err(ContextError::PrivacyBlocked(vec![reason]));
    }

    let allow_mnemosyne = turn.privacy.allow_mnemosyne
        && turn.privacy.level == PrivacyLevel::Ordinary
        && turn.status.is_active();
    Ok((
        turn.user_text.clone(),
        turn.assistant_text.clone(),
        allow_mnemosyne,
    ))
}

/// Verify and decode a [`ContextSnapshot`] into a validated [`DurableWindowState`].
///
/// Accepts both macOS (`\n`) and Windows (`\r\n`) line endings identically.
pub(crate) fn decode_snapshot(
    snapshot: &ContextSnapshot,
) -> Result<DurableWindowState, ContextError> {
    snapshot.verify()?;

    let raw = std::str::from_utf8(&snapshot.payload)
        .map_err(|_| ContextError::CorruptSnapshot("snapshot payload is not valid UTF-8".into()))?;

    let mut lines = raw.lines().peekable();
    let Some(first) = lines.next() else {
        return Err(ContextError::CorruptSnapshot(
            "empty snapshot payload".into(),
        ));
    };
    if first != SNAPSHOT_HEADER {
        return Err(ContextError::CorruptSnapshot(
            "missing or invalid snapshot header".into(),
        ));
    }

    let mut platform_field: Option<PlatformProfile> = None;
    let mut conversation: Option<ConversationId> = None;
    let mut mode: Option<ContextMode> = None;
    let mut max_active_turns: Option<usize> = None;
    let mut max_archive_turns: Option<usize> = None;
    let mut token_ceiling: Option<usize> = None;
    let mut reserved_reply_tokens: Option<usize> = None;
    let mut protected_recent_turns: Option<usize> = None;
    let mut next_turn_id: Option<u64> = None;
    let mut next_sequence: Option<u64> = None;
    let mut context_offset: Option<usize> = None;
    let mut evicted_archive_count: Option<usize> = None;
    let mut focus_topic: Option<Option<String>> = None;
    let mut expected_turn_count: Option<usize> = None;

    while let Some(&line) = lines.peek() {
        if line == "BEGIN-TURN" || line == SNAPSHOT_FOOTER {
            break;
        }
        let line = lines.next().unwrap();
        let (key, value) = split_kv(line)?;
        match key {
            "platform" => {
                set_once(&mut platform_field, parse_platform(value)?, "platform")?;
            }
            "conversation" => {
                let raw_id = parse_u64(value, "conversation")?;
                let cid = ConversationId::new(raw_id).ok_or_else(|| {
                    ContextError::CorruptSnapshot("conversation id must be non-zero".into())
                })?;
                set_once(&mut conversation, cid, "conversation")?;
            }
            "mode" => set_once(&mut mode, parse_mode(value)?, "mode")?,
            "max_active_turns" => {
                set_once(
                    &mut max_active_turns,
                    parse_usize(value, "max_active_turns")?,
                    "max_active_turns",
                )?;
            }
            "max_archive_turns" => {
                set_once(
                    &mut max_archive_turns,
                    parse_usize(value, "max_archive_turns")?,
                    "max_archive_turns",
                )?;
            }
            "token_ceiling" => {
                set_once(
                    &mut token_ceiling,
                    parse_usize(value, "token_ceiling")?,
                    "token_ceiling",
                )?;
            }
            "reserved_reply_tokens" => {
                set_once(
                    &mut reserved_reply_tokens,
                    parse_usize(value, "reserved_reply_tokens")?,
                    "reserved_reply_tokens",
                )?;
            }
            "protected_recent_turns" => {
                set_once(
                    &mut protected_recent_turns,
                    parse_usize(value, "protected_recent_turns")?,
                    "protected_recent_turns",
                )?;
            }
            "next_turn_id" => {
                set_once(
                    &mut next_turn_id,
                    parse_u64(value, "next_turn_id")?,
                    "next_turn_id",
                )?;
            }
            "next_sequence" => {
                set_once(
                    &mut next_sequence,
                    parse_u64(value, "next_sequence")?,
                    "next_sequence",
                )?;
            }
            "context_offset" => {
                set_once(
                    &mut context_offset,
                    parse_usize(value, "context_offset")?,
                    "context_offset",
                )?;
            }
            "evicted_archive_count" => {
                set_once(
                    &mut evicted_archive_count,
                    parse_usize(value, "evicted_archive_count")?,
                    "evicted_archive_count",
                )?;
            }
            "focus_topic" => {
                let parsed = if value == "none" {
                    None
                } else if let Some(rest) = value.strip_prefix("some:") {
                    let topic = unescape_field(rest)?;
                    if let Some(reason) = StrictContextPrivacyGuard.detect_sensitivity(&topic) {
                        return Err(ContextError::PrivacyBlocked(vec![reason]));
                    }
                    Some(topic)
                } else {
                    return Err(ContextError::CorruptSnapshot(
                        "invalid focus_topic field".into(),
                    ));
                };
                set_once(&mut focus_topic, parsed, "focus_topic")?;
            }
            "turn_count" => {
                set_once(
                    &mut expected_turn_count,
                    parse_usize(value, "turn_count")?,
                    "turn_count",
                )?;
            }
            other => {
                return Err(ContextError::CorruptSnapshot(format!(
                    "unknown snapshot header field '{other}'"
                )));
            }
        }
    }

    let declared_platform = require_field(platform_field, "platform")?;
    if declared_platform != snapshot.platform {
        return Err(ContextError::CorruptSnapshot(
            "snapshot payload platform does not match envelope platform".into(),
        ));
    }

    let conversation = require_field(conversation, "conversation")?;
    let budget = ContextBudget {
        mode: require_field(mode, "mode")?,
        max_active_turns: require_field(max_active_turns, "max_active_turns")?,
        max_archive_turns: require_field(max_archive_turns, "max_archive_turns")?,
        token_ceiling: require_field(token_ceiling, "token_ceiling")?,
        reserved_reply_tokens: require_field(reserved_reply_tokens, "reserved_reply_tokens")?,
        protected_recent_turns: require_field(protected_recent_turns, "protected_recent_turns")?,
    };
    validate_budget(&budget)?;

    let next_turn_id = require_field(next_turn_id, "next_turn_id")?;
    let next_sequence = require_field(next_sequence, "next_sequence")?;
    if next_turn_id == 0 || next_sequence == 0 {
        return Err(ContextError::CorruptSnapshot(
            "next_turn_id and next_sequence must be >= 1".into(),
        ));
    }
    let context_offset = require_field(context_offset, "context_offset")?;
    let evicted_archive_count = require_field(evicted_archive_count, "evicted_archive_count")?;
    let focus_topic = require_field(focus_topic, "focus_topic")?;
    let expected_turn_count = require_field(expected_turn_count, "turn_count")?;

    let mut turns = Vec::with_capacity(expected_turn_count.min(budget.max_archive_turns));
    while let Some(&line) = lines.peek() {
        if line == SNAPSHOT_FOOTER {
            break;
        }
        let begin = lines.next().unwrap();
        if begin != "BEGIN-TURN" {
            return Err(ContextError::CorruptSnapshot(format!(
                "expected BEGIN-TURN or footer, found '{begin}'"
            )));
        }
        let turn = decode_turn(&mut lines, conversation)?;
        turns.push(turn);
    }

    match lines.next() {
        Some(line) if line == SNAPSHOT_FOOTER => {}
        _ => {
            return Err(ContextError::CorruptSnapshot(
                "truncated snapshot: missing END-BURNOS-CTX-SNAPSHOT footer".into(),
            ));
        }
    }
    if lines.next().is_some() {
        return Err(ContextError::CorruptSnapshot(
            "unexpected trailing content after snapshot footer".into(),
        ));
    }

    if turns.len() != expected_turn_count {
        return Err(ContextError::CorruptSnapshot(format!(
            "turn_count mismatch: header declared {expected_turn_count}, found {}",
            turns.len()
        )));
    }

    validate_restored_turns(&turns, &budget, next_turn_id, next_sequence, context_offset)?;

    Ok(DurableWindowState {
        conversation,
        budget,
        next_turn_id,
        next_sequence,
        context_offset,
        evicted_archive_count,
        focus_topic,
        turns,
    })
}

fn decode_turn<'a, I>(
    lines: &mut std::iter::Peekable<I>,
    expected_conversation: ConversationId,
) -> Result<ContextTurn, ContextError>
where
    I: Iterator<Item = &'a str>,
{
    let mut id: Option<TurnId> = None;
    let mut conversation: Option<ConversationId> = None;
    let mut sequence: Option<u64> = None;
    let mut created_at_secs: Option<u64> = None;
    let mut allow_memory_lookup: Option<bool> = None;
    let mut status: Option<TurnStatus> = None;
    let mut privacy_level: Option<PrivacyLevel> = None;
    let mut allow_mnemosyne: Option<bool> = None;
    let mut redacted_fields: Option<Vec<String>> = None;
    let mut source_cids: Option<Vec<MemoryCid>> = None;
    let mut pending_observation: Option<Option<PendingObservation>> = None;
    let mut user_text: Option<String> = None;
    let mut assistant_text: Option<String> = None;
    let mut saw_end = false;

    for line in lines.by_ref() {
        if line == "END-TURN" {
            saw_end = true;
            break;
        }
        let (key, value) = split_kv(line)?;
        match key {
            "id" => {
                let raw = parse_u64(value, "id")?;
                if raw == 0 {
                    return Err(ContextError::CorruptSnapshot(
                        "turn id must be non-zero".into(),
                    ));
                }
                set_once(&mut id, TurnId(raw), "id")?;
            }
            "conversation" => {
                let raw = parse_u64(value, "turn.conversation")?;
                let cid = ConversationId::new(raw).ok_or_else(|| {
                    ContextError::CorruptSnapshot("turn conversation id must be non-zero".into())
                })?;
                if cid != expected_conversation {
                    return Err(ContextError::CorruptSnapshot(
                        "turn conversation id does not match snapshot conversation".into(),
                    ));
                }
                set_once(&mut conversation, cid, "conversation")?;
            }
            "sequence" => {
                let raw = parse_u64(value, "sequence")?;
                if raw == 0 {
                    return Err(ContextError::CorruptSnapshot(
                        "turn sequence must be non-zero".into(),
                    ));
                }
                set_once(&mut sequence, raw, "sequence")?;
            }
            "created_at_secs" => {
                set_once(
                    &mut created_at_secs,
                    parse_u64(value, "created_at_secs")?,
                    "created_at_secs",
                )?;
            }
            "allow_memory_lookup" => {
                set_once(
                    &mut allow_memory_lookup,
                    parse_bool(value, "allow_memory_lookup")?,
                    "allow_memory_lookup",
                )?;
            }
            "status" => set_once(&mut status, decode_status(value)?, "status")?,
            "privacy_level" => {
                set_once(
                    &mut privacy_level,
                    parse_privacy_level(value)?,
                    "privacy_level",
                )?;
            }
            "allow_mnemosyne" => {
                set_once(
                    &mut allow_mnemosyne,
                    parse_bool(value, "allow_mnemosyne")?,
                    "allow_mnemosyne",
                )?;
            }
            "redacted_fields" => {
                let list = if value.is_empty() {
                    Vec::new()
                } else {
                    value
                        .split(',')
                        .map(unescape_field)
                        .collect::<Result<Vec<_>, _>>()?
                };
                set_once(&mut redacted_fields, list, "redacted_fields")?;
            }
            "source_cids" => {
                let list = if value.is_empty() {
                    Vec::new()
                } else {
                    value
                        .split(',')
                        .map(|raw| {
                            MemoryCid::parse(raw).map_err(|_| {
                                ContextError::CorruptSnapshot(format!(
                                    "invalid 64-hex source CID '{raw}'"
                                ))
                            })
                        })
                        .collect::<Result<Vec<_>, _>>()?
                };
                set_once(&mut source_cids, list, "source_cids")?;
            }
            "pending_observation" => {
                let parsed = if value == "none" {
                    None
                } else if let Some(rest) = value.strip_prefix("some:") {
                    let mut parts = rest.splitn(4, ':');
                    let said_at_secs = parse_u64(
                        parts.next().ok_or_else(|| {
                            ContextError::CorruptSnapshot("missing pending said_at_secs".into())
                        })?,
                        "pending.said_at_secs",
                    )?;
                    let attempts_u64 = parse_u64(
                        parts.next().ok_or_else(|| {
                            ContextError::CorruptSnapshot("missing pending attempts".into())
                        })?,
                        "pending.attempts",
                    )?;
                    let attempts = u8::try_from(attempts_u64).map_err(|_| {
                        ContextError::CorruptSnapshot("pending attempts overflow u8".into())
                    })?;
                    let next_retry_at_secs = parse_u64(
                        parts.next().ok_or_else(|| {
                            ContextError::CorruptSnapshot(
                                "missing pending next_retry_at_secs".into(),
                            )
                        })?,
                        "pending.next_retry_at_secs",
                    )?;
                    let obs_raw = parts.next().ok_or_else(|| {
                        ContextError::CorruptSnapshot("missing pending observation_id".into())
                    })?;
                    let obs_id = unescape_field(obs_raw)?;
                    if obs_id.is_empty() {
                        return Err(ContextError::CorruptSnapshot(
                            "empty pending observation_id".into(),
                        ));
                    }
                    Some(PendingObservation {
                        observation_id: ObservationId(obs_id),
                        said_at_secs,
                        attempts,
                        next_retry_at_secs,
                    })
                } else {
                    return Err(ContextError::CorruptSnapshot(
                        "invalid pending_observation value".into(),
                    ));
                };
                set_once(&mut pending_observation, parsed, "pending_observation")?;
            }
            "user_text" => set_once(&mut user_text, unescape_field(value)?, "user_text")?,
            "assistant_text" => {
                set_once(
                    &mut assistant_text,
                    unescape_field(value)?,
                    "assistant_text",
                )?;
            }
            other => {
                return Err(ContextError::CorruptSnapshot(format!(
                    "unknown turn field '{other}'"
                )));
            }
        }
    }

    if !saw_end {
        return Err(ContextError::CorruptSnapshot(
            "truncated turn block: missing END-TURN".into(),
        ));
    }

    let level = require_field(privacy_level, "privacy_level")?;
    let status = require_field(status, "status")?;
    let user_text = require_field(user_text, "user_text")?;
    let assistant_text = require_field(assistant_text, "assistant_text")?;

    // Fail-closed privacy barrier on restore so tampered snapshots cannot inject secrets.
    if level != PrivacyLevel::SensitiveBlocked {
        if let Some(reason) = StrictContextPrivacyGuard.detect_sensitivity(&user_text) {
            return Err(ContextError::PrivacyBlocked(vec![reason]));
        }
        if let Some(reason) = StrictContextPrivacyGuard.detect_sensitivity(&assistant_text) {
            return Err(ContextError::PrivacyBlocked(vec![reason]));
        }
    }

    let allow_mnemosyne = require_field(allow_mnemosyne, "allow_mnemosyne")?
        && level == PrivacyLevel::Ordinary
        && status.is_active();
    let pending_observation = if allow_mnemosyne {
        require_field(pending_observation, "pending_observation")?
    } else {
        None
    };

    Ok(ContextTurn {
        id: require_field(id, "id")?,
        conversation: require_field(conversation, "conversation")?,
        sequence: require_field(sequence, "sequence")?,
        user_text,
        assistant_text,
        created_at_secs: require_field(created_at_secs, "created_at_secs")?,
        // Ephemeral launch and hosted session grants are NEVER restored across restarts.
        this_launch: false,
        allow_memory_lookup: require_field(allow_memory_lookup, "allow_memory_lookup")?,
        source_cids: require_field(source_cids, "source_cids")?,
        status,
        privacy: PrivacyTag {
            level,
            allow_mnemosyne,
            allowed_hosted_grant: None,
            redacted_fields: require_field(redacted_fields, "redacted_fields")?,
        },
        hosted_grant: None,
        pending_observation,
    })
}

pub(crate) fn validate_budget(budget: &ContextBudget) -> Result<(), ContextError> {
    if budget.max_active_turns == 0 || budget.max_archive_turns == 0 {
        return Err(ContextError::CorruptSnapshot(
            "budget turn limits must be >= 1".into(),
        ));
    }
    if budget.token_ceiling == 0 || budget.token_ceiling <= budget.reserved_reply_tokens {
        return Err(ContextError::CorruptSnapshot(
            "budget token_ceiling must exceed reserved_reply_tokens".into(),
        ));
    }
    Ok(())
}

fn validate_restored_turns(
    turns: &[ContextTurn],
    budget: &ContextBudget,
    next_turn_id: u64,
    next_sequence: u64,
    context_offset: usize,
) -> Result<(), ContextError> {
    let archive_cap = if budget.max_archive_turns < crate::continuity::types::STANDARD_CONTEXT_TURNS
    {
        budget.max_archive_turns
    } else {
        budget
            .max_archive_turns
            .max(crate::continuity::types::EXTENDED_CONTEXT_TURNS)
    };
    if turns.len() > archive_cap {
        return Err(ContextError::CorruptSnapshot(format!(
            "snapshot contains {} turns exceeding archive bound {}",
            turns.len(),
            archive_cap
        )));
    }

    let mut seen_ids = BTreeSet::new();
    let mut prev_seq = 0u64;
    let mut prev_active_seq = 0u64;
    let mut active_count = 0usize;

    for turn in turns {
        if !seen_ids.insert(turn.id) {
            return Err(ContextError::CorruptSnapshot(format!(
                "duplicate turn id {}",
                turn.id.0
            )));
        }
        if turn.id.0 >= next_turn_id {
            return Err(ContextError::CorruptSnapshot(format!(
                "turn id {} >= next_turn_id {}",
                turn.id.0, next_turn_id
            )));
        }
        if turn.sequence >= next_sequence {
            return Err(ContextError::CorruptSnapshot(format!(
                "turn sequence {} >= next_sequence {}",
                turn.sequence, next_sequence
            )));
        }
        if turn.sequence < prev_seq {
            return Err(ContextError::CorruptSnapshot(
                "turn sequence ordering is corrupted".into(),
            ));
        }
        prev_seq = turn.sequence;

        if turn.status.is_active() {
            if turn.sequence <= prev_active_seq {
                return Err(ContextError::CorruptSnapshot(
                    "active turns do not have strictly increasing sequence numbers".into(),
                ));
            }
            prev_active_seq = turn.sequence;
            active_count += 1;
        }
    }

    if context_offset > active_count {
        return Err(ContextError::CorruptSnapshot(format!(
            "context_offset {} exceeds active turn count {}",
            context_offset, active_count
        )));
    }

    Ok(())
}

fn encode_status(status: &TurnStatus) -> String {
    match status {
        TurnStatus::Active => "active".to_owned(),
        TurnStatus::Amended {
            replaced_by,
            amended_at_secs,
        } => format!("amended:{}:{}", replaced_by.0, amended_at_secs),
        TurnStatus::Tombstoned {
            reason,
            tombstoned_at_secs,
        } => {
            let reason_code = match reason {
                RetractionReason::UserRetracted => "user_retracted".to_owned(),
                RetractionReason::MemorySuperseded { old_cid } => {
                    format!("memory_superseded:{}", old_cid.as_str())
                }
                RetractionReason::MemoryErased { cid } => {
                    format!("memory_erased:{}", cid.as_str())
                }
                RetractionReason::PrivacyRedacted => "privacy_redacted".to_owned(),
                RetractionReason::UserAmended => "user_amended".to_owned(),
            };
            format!("tombstoned:{tombstoned_at_secs}:{reason_code}")
        }
    }
}

fn decode_status(raw: &str) -> Result<TurnStatus, ContextError> {
    if raw == "active" {
        return Ok(TurnStatus::Active);
    }
    if let Some(rest) = raw.strip_prefix("amended:") {
        let mut parts = rest.splitn(2, ':');
        let replaced = parse_u64(
            parts.next().ok_or_else(|| {
                ContextError::CorruptSnapshot("missing amended replaced_by".into())
            })?,
            "amended.replaced_by",
        )?;
        let at = parse_u64(
            parts
                .next()
                .ok_or_else(|| ContextError::CorruptSnapshot("missing amended_at_secs".into()))?,
            "amended.amended_at_secs",
        )?;
        if replaced == 0 {
            return Err(ContextError::CorruptSnapshot(
                "amended replaced_by must be non-zero".into(),
            ));
        }
        return Ok(TurnStatus::Amended {
            replaced_by: TurnId(replaced),
            amended_at_secs: at,
        });
    }
    if let Some(rest) = raw.strip_prefix("tombstoned:") {
        let mut parts = rest.splitn(2, ':');
        let at = parse_u64(
            parts.next().ok_or_else(|| {
                ContextError::CorruptSnapshot("missing tombstoned_at_secs".into())
            })?,
            "tombstoned.at",
        )?;
        let reason_raw = parts
            .next()
            .ok_or_else(|| ContextError::CorruptSnapshot("missing tombstone reason".into()))?;
        let reason = if reason_raw == "user_retracted" {
            RetractionReason::UserRetracted
        } else if reason_raw == "privacy_redacted" {
            RetractionReason::PrivacyRedacted
        } else if reason_raw == "user_amended" {
            RetractionReason::UserAmended
        } else if let Some(cid_raw) = reason_raw.strip_prefix("memory_superseded:") {
            let old_cid = MemoryCid::parse(cid_raw).map_err(|_| {
                ContextError::CorruptSnapshot("invalid CID in memory_superseded".into())
            })?;
            RetractionReason::MemorySuperseded { old_cid }
        } else if let Some(cid_raw) = reason_raw.strip_prefix("memory_erased:") {
            let cid = MemoryCid::parse(cid_raw).map_err(|_| {
                ContextError::CorruptSnapshot("invalid CID in memory_erased".into())
            })?;
            RetractionReason::MemoryErased { cid }
        } else {
            return Err(ContextError::CorruptSnapshot(format!(
                "unknown tombstone reason '{reason_raw}'"
            )));
        };
        return Ok(TurnStatus::Tombstoned {
            reason,
            tombstoned_at_secs: at,
        });
    }
    Err(ContextError::CorruptSnapshot(format!(
        "unknown turn status '{raw}'"
    )))
}

const fn platform_str(p: PlatformProfile) -> &'static str {
    match p {
        PlatformProfile::MacOs => "macos",
        PlatformProfile::Windows => "windows",
    }
}

fn parse_platform(raw: &str) -> Result<PlatformProfile, ContextError> {
    match raw {
        "macos" => Ok(PlatformProfile::MacOs),
        "windows" => Ok(PlatformProfile::Windows),
        _ => Err(ContextError::CorruptSnapshot(format!(
            "unknown platform '{raw}'"
        ))),
    }
}

const fn mode_str(m: ContextMode) -> &'static str {
    match m {
        ContextMode::Short => "short",
        ContextMode::Standard => "standard",
        ContextMode::Extended => "extended",
    }
}

fn parse_mode(raw: &str) -> Result<ContextMode, ContextError> {
    match raw {
        "short" => Ok(ContextMode::Short),
        "standard" => Ok(ContextMode::Standard),
        "extended" => Ok(ContextMode::Extended),
        _ => Err(ContextError::CorruptSnapshot(format!(
            "unknown context mode '{raw}'"
        ))),
    }
}

const fn privacy_level_str(level: PrivacyLevel) -> &'static str {
    match level {
        PrivacyLevel::Ordinary => "ordinary",
        PrivacyLevel::LocalOnly => "local_only",
        PrivacyLevel::SensitiveBlocked => "sensitive_blocked",
    }
}

fn parse_privacy_level(raw: &str) -> Result<PrivacyLevel, ContextError> {
    match raw {
        "ordinary" => Ok(PrivacyLevel::Ordinary),
        "local_only" => Ok(PrivacyLevel::LocalOnly),
        "sensitive_blocked" => Ok(PrivacyLevel::SensitiveBlocked),
        _ => Err(ContextError::CorruptSnapshot(format!(
            "unknown privacy level '{raw}'"
        ))),
    }
}

fn escape_field(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\0' => out.push_str("\\0"),
            ',' => out.push_str("\\c"),
            _ => out.push(ch),
        }
    }
    out
}

fn unescape_field(input: &str) -> Result<String, ContextError> {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        let Some(escaped) = chars.next() else {
            return Err(ContextError::CorruptSnapshot(
                "dangling escape sequence in snapshot field".into(),
            ));
        };
        match escaped {
            '\\' => out.push('\\'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            '0' => out.push('\0'),
            'c' => out.push(','),
            other => {
                return Err(ContextError::CorruptSnapshot(format!(
                    "unknown escape sequence '\\{other}'"
                )));
            }
        }
    }
    Ok(out)
}

fn split_kv(line: &str) -> Result<(&str, &str), ContextError> {
    line.split_once('=')
        .ok_or_else(|| ContextError::CorruptSnapshot(format!("malformed key=value line '{line}'")))
}

fn set_once<T>(slot: &mut Option<T>, value: T, name: &str) -> Result<(), ContextError> {
    if slot.is_some() {
        return Err(ContextError::CorruptSnapshot(format!(
            "duplicate field '{name}'"
        )));
    }
    *slot = Some(value);
    Ok(())
}

fn require_field<T>(slot: Option<T>, name: &str) -> Result<T, ContextError> {
    slot.ok_or_else(|| ContextError::CorruptSnapshot(format!("missing required field '{name}'")))
}

fn parse_u64(raw: &str, name: &str) -> Result<u64, ContextError> {
    raw.parse::<u64>()
        .map_err(|_| ContextError::CorruptSnapshot(format!("invalid u64 for '{name}'")))
}

fn parse_usize(raw: &str, name: &str) -> Result<usize, ContextError> {
    raw.parse::<usize>()
        .map_err(|_| ContextError::CorruptSnapshot(format!("invalid usize for '{name}'")))
}

fn parse_bool(raw: &str, name: &str) -> Result<bool, ContextError> {
    match raw {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(ContextError::CorruptSnapshot(format!(
            "invalid bool for '{name}'"
        ))),
    }
}
