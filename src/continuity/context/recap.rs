//! Pure-Rust topic matching, rollover carry tracking, and bounded recap builder
//! for BurnOS's local context window (`t_1869ca55`).
//!
//! Aligns with BurnOS's `src/brain/window.rs::carry`, `src/brain/pressure.rs::recap`,
//! and `src/memory/context.rs::contains_topic`, while closing the per-turn retraction
//! and scrubbing gap identified in `docs/RECONCILIATION.md`.

use crate::continuity::context::policy::StrictContextPrivacyGuard;
use crate::continuity::privacy::{ExportTarget, PrivacyDecision, PrivacyGuard, PrivacyLevel};
use crate::continuity::types::{ContextTurn, MemoryCid, TurnId};
use std::cmp::Reverse;

/// Maximum brief user statements retained in RAM across local transcript rollovers
/// (matches `Burnos/src/brain/window.rs:131`).
pub const MAX_CARRIED_STATEMENTS: usize = 5;

/// Maximum earlier recap excerpts injected into a single local model prompt
/// (matches `Burnos/src/brain/pressure.rs:60`).
pub const MAX_RECAP_EXCERPTS: usize = 3;

/// Maximum characters retained per clipped recap excerpt (matches `pressure.rs:54`).
pub const MAX_RECAP_CHARS: usize = 180;

/// Ephemeral brief user statement carried across local transcript rollovers.
///
/// Unlike BurnOS's flat `Window.carry`, every entry retains its originating [`TurnId`]
/// and any linked [`MemoryCid`]s so in-place amendment, turn tombstoning, or Mnemosyne
/// correction immediately scrubs stale or retracted text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CarriedStatement {
    /// Turn that originated this carried statement.
    pub origin_turn: TurnId,
    /// Clipped, privacy-screened user statement text.
    pub text: String,
    /// Optional source CIDs linked to the turn (normally empty for carried local statements).
    pub source_cids: Vec<MemoryCid>,
    /// Timestamp when the originating turn was created.
    pub created_at_secs: u64,
}

/// Normalize text to lowercase alphanumeric words with conservative English plural stemming.
///
/// Whole-word only so `"tea"` never falsely matches `"team"` or `"teach"`.
pub fn topic_terms(text: &str) -> Vec<String> {
    const STOP_WORDS: &[&str] = &[
        "a", "an", "the", "of", "for", "to", "with", "in", "from", "at", "on", "by", "about",
        "and", "but", "or", "that", "this", "these", "those", "do", "does", "did", "is", "was",
        "are", "were", "will", "can", "could", "should", "would", "i", "im", "me", "my", "mine",
        "we", "us", "our", "it", "its", "you", "your", "they", "their", "them", "what", "whats",
        "which", "how", "where", "when", "who", "why", "tell", "say", "remember", "know", "please",
        "like", "prefer", "kind", "type", "have", "has", "want", "give", "make", "some", "more",
        "any", "another",
    ];

    let lower = text.to_ascii_lowercase();
    let mut words = Vec::new();
    for raw in lower.split(|c: char| !c.is_alphanumeric()) {
        if raw.is_empty() || STOP_WORDS.contains(&raw) {
            continue;
        }
        let stem = stem_plural(raw);
        if !words.contains(&stem) {
            words.push(stem);
        }
    }
    words
}

fn stem_plural(word: &str) -> String {
    if word.len() > 4 {
        if let Some(root) = word.strip_suffix("ies") {
            return format!("{root}y");
        }
        if ["sses", "xes", "ches", "shes"]
            .iter()
            .any(|suffix| word.ends_with(suffix))
        {
            return word[..word.len() - 2].to_owned();
        }
    }
    if word.len() > 3
        && !["ss", "us", "is"]
            .iter()
            .any(|suffix| word.ends_with(suffix))
        && let Some(root) = word.strip_suffix('s')
    {
        return root.to_owned();
    }
    word.to_owned()
}

/// Return `true` when every meaningful whole-word term in `topic` appears in `text`.
pub fn contains_topic(topic: &str, text: &str) -> bool {
    let needed = topic_terms(topic);
    if needed.is_empty() {
        let lower_topic: Vec<String> = topic
            .to_ascii_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| w.len() >= 2)
            .map(stem_plural)
            .collect();
        if lower_topic.is_empty() {
            return false;
        }
        let raw_found: Vec<String> = text
            .to_ascii_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(stem_plural)
            .collect();
        return lower_topic.iter().all(|w| raw_found.contains(w));
    }
    let found = topic_terms(text);
    needed.iter().all(|term| found.contains(term))
}

/// Normalize consecutive whitespace and clip to `max_chars` safely on a UTF-8 boundary.
pub fn clip_normalized(text: &str, max_chars: usize) -> String {
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.chars().count() <= max_chars {
        return normalized;
    }
    if max_chars <= 3 {
        return normalized.chars().take(max_chars).collect();
    }
    let mut clipped: String = normalized.chars().take(max_chars - 3).collect();
    if let Some(last_space) = clipped.rfind(' ')
        && last_space >= max_chars / 2
    {
        clipped.truncate(last_space);
    }
    clipped.push_str("...");
    clipped
}

/// Check whether a user utterance is an informative statement suitable for local recap
/// (excludes questions, commands, and very short fragments).
pub fn is_recap_statement(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.ends_with('?') {
        return false;
    }
    if trimmed.split_whitespace().count() < 3 {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    const NON_STATEMENT_PREFIXES: &[&str] = &[
        "what ",
        "whats ",
        "what's ",
        "why ",
        "how ",
        "where ",
        "when ",
        "who ",
        "which ",
        "can you ",
        "could you ",
        "would you ",
        "will you ",
        "do you ",
        "did you ",
        "open ",
        "run ",
        "close ",
        "delete ",
        "forget ",
        "clear ",
        "switch ",
        "stop ",
        "cancel ",
        "pause ",
        "resume ",
        "show ",
        "list ",
        "compact ",
        "compress ",
        "repeat ",
    ];
    !NON_STATEMENT_PREFIXES
        .iter()
        .any(|prefix| lower.starts_with(prefix))
}

/// Attempt to record a rolled-over or evicted local turn into `carry`, respecting the
/// 5-statement cap, first-statement anchor, focus-topic priority, and strict privacy checks.
pub fn maybe_carry_turn(
    carry: &mut Vec<CarriedStatement>,
    turn: &ContextTurn,
    focus_topic: Option<&str>,
) {
    if !turn.status.is_active()
        || turn.hosted_grant.is_some()
        || turn.privacy.level == PrivacyLevel::SensitiveBlocked
        || !turn.source_cids.is_empty()
    {
        return;
    }
    let text = turn.user_text.trim();
    if !is_recap_statement(text) {
        return;
    }
    if StrictContextPrivacyGuard.detect_sensitivity(text).is_some() {
        return;
    }
    let clipped = clip_normalized(text, MAX_RECAP_CHARS);
    if carry
        .iter()
        .any(|existing| existing.origin_turn == turn.id || existing.text == clipped)
    {
        return;
    }
    if carry.len() >= MAX_CARRIED_STATEMENTS {
        let evict_idx = carry
            .iter()
            .enumerate()
            .skip(1)
            .find(|(_, entry)| {
                focus_topic
                    .is_none_or(|topic| topic.is_empty() || !contains_topic(topic, &entry.text))
            })
            .map_or(1, |(idx, _)| idx);
        carry.remove(evict_idx);
    }
    carry.push(CarriedStatement {
        origin_turn: turn.id,
        text: clipped,
        source_cids: turn.source_cids.clone(),
        created_at_secs: turn.created_at_secs,
    });
}

/// Build up to [`MAX_RECAP_EXCERPTS`] deterministic, privacy-screened user-statement
/// recap excerpts from carried statements and compacted earlier active turns.
///
/// Most relevant excerpts are ordered first so dropping from the tail under tight
/// token pressure discards the least relevant background first.
pub fn build_recap_excerpts(
    carry: &[CarriedStatement],
    earlier_turns: &[ContextTurn],
    focus_topic: Option<&str>,
    target: ExportTarget,
    guard: &dyn PrivacyGuard,
) -> Vec<String> {
    let focus = focus_topic.unwrap_or("").trim();
    let mut ranked: Vec<(usize, u8, String)> = Vec::new();
    let mut position = 0usize;

    let mut consider = |raw_text: &str, pos: usize| {
        let trimmed = raw_text.trim();
        if !is_recap_statement(trimmed) {
            return;
        }
        // Fail-closed double check: both the injected guard and the strict baseline must pass.
        if StrictContextPrivacyGuard
            .detect_sensitivity(trimmed)
            .is_some()
        {
            return;
        }
        let screened = match guard.inspect(trimmed, target) {
            PrivacyDecision::Allow => {
                if matches!(target, ExportTarget::VoiceDiagnostics) {
                    guard.redact_for_diagnostics(trimmed)
                } else {
                    trimmed.to_owned()
                }
            }
            PrivacyDecision::Redact { redacted_text, .. } => redacted_text,
            PrivacyDecision::Block { .. } => return,
        };

        let lower = screened.to_ascii_lowercase();
        let targeted = !focus.is_empty() && contains_topic(focus, &screened);
        if !focus.is_empty() && !targeted {
            return;
        }
        let score = if targeted {
            3u8
        } else if lower.starts_with("our goal ") || lower.starts_with("my goal ") {
            2u8
        } else {
            1u8
        };

        let line = clip_normalized(&screened, MAX_RECAP_CHARS);
        if !ranked.iter().any(|(_, _, existing)| existing == &line) {
            ranked.push((pos, score, line));
        }
    };

    for entry in carry {
        consider(&entry.text, position);
        position += 1;
    }
    for turn in earlier_turns {
        if !turn.status.is_active() || turn.privacy.level == PrivacyLevel::SensitiveBlocked {
            continue;
        }
        consider(&turn.user_text, position);
        position += 1;
    }

    ranked.sort_by_key(|(pos, score, _)| Reverse((*score, *pos)));
    ranked.truncate(MAX_RECAP_EXCERPTS);
    ranked.into_iter().map(|(_, _, line)| line).collect()
}
