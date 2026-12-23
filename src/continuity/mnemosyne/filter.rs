//! Pure-Rust privacy screening, scope enforcement, legacy v0.27 envelope parsing,
//! topic tokenization, and diagnostic redaction for the BurnOS Mnemosyne adapter.

use crate::continuity::privacy::{
    ExportTarget, PrivacyDecision, PrivacyGuard, PrivacyLevel, SensitivityReason,
};
use crate::continuity::types::{ContextTurn, MemoryCid, MemoryError, MemoryOrigin, MemoryRecord};

/// Maximum length of a sanitized error diagnostic string surfaced to voice UX.
const MAX_DIAGNOSTIC_CHARS: usize = 160;

/// Normalize Windows (`\r\n`) and legacy CR (`\r`) line endings to POSIX `\n`.
pub fn normalize_line_endings(input: &str) -> String {
    if !input.contains('\r') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(ch);
        }
    }
    out
}

/// Safely clip `text` to at most `max_chars` Unicode scalar values.
pub fn clip_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    text.chars().take(max_chars).collect()
}

/// Lowercase, punctuation-stripped, whitespace-collapsed normalization for equality
/// and echo checks (mirrors `Burnos/src/tools.rs::normal`).
pub fn normalize_for_compare(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_space = true;
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            prev_space = false;
        } else if (ch.is_whitespace() || ch.is_ascii_punctuation()) && !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Returns `true` when `answer` merely echoes `request` after normalization.
pub fn is_copied_request(request: &str, answer: &str) -> bool {
    let req = normalize_for_compare(request);
    let ans = normalize_for_compare(answer);
    !req.is_empty() && req == ans
}

/// Parse an exact v0.27 ledger timestamp header `[YYYY-MM-DD HH:MM:SS] `.
fn strip_legacy_timestamp(text: &str) -> Option<&str> {
    const STAMP: &[u8] = b"[0000-00-00 00:00:00] ";
    let header = text.as_bytes().get(..STAMP.len())?;
    let valid = header.iter().zip(STAMP).all(|(actual, expected)| {
        if *expected == b'0' {
            actual.is_ascii_digit()
        } else {
            actual == expected
        }
    });
    if valid {
        Some(&text[STAMP.len()..])
    } else {
        None
    }
}

/// Strip an exact legacy v0.27 `[YYYY-MM-DD HH:MM:SS] User: ` prefix AFTER
/// Mnemosyne actor and trust-tier metadata have already been verified.
///
/// Rejects `Burnos: ` and `Remembered: ` assistant/suggestion prefixes by returning
/// `None`, ensuring speaker labels in content can never grant user authorship.
pub fn strip_legacy_user_envelope(text: &str) -> Option<&str> {
    let trimmed = text.trim();
    if let Some(body) = strip_legacy_timestamp(trimmed) {
        if body.starts_with("Burnos: ") || body.starts_with("Remembered: ") {
            return None;
        }
        return Some(body.strip_prefix("User: ").unwrap_or(trimmed).trim());
    }
    Some(trimmed)
}

/// Conservative English plural stemmer matching `Burnos/src/memory/context.rs`.
fn stem_word(word: &str) -> String {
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

/// Extract unique, stop-word-filtered, stemmed topic terms from `text`.
pub fn extract_topic_terms(text: &str) -> Vec<String> {
    const COMMON: &[&str] = &[
        "a", "an", "the", "of", "for", "to", "with", "in", "from", "at", "on", "by", "about",
        "and", "but", "or", "that", "this", "these", "those", "do", "does", "did", "is", "was",
        "are", "were", "will", "can", "could", "should", "would", "i", "im", "me", "my", "mine",
        "we", "us", "our", "it", "its", "you", "your", "they", "their", "them", "what", "whats",
        "which", "how", "where", "when", "who", "why", "tell", "say", "remember", "know", "please",
        "like", "prefer", "kind", "type", "have", "has", "want", "give", "make", "some", "more",
        "any", "another",
    ];
    let normalized = normalize_for_compare(text);
    let mut terms = Vec::new();
    for word in normalized.split(|c: char| !c.is_alphanumeric()) {
        if word.is_empty() || COMMON.contains(&word) {
            continue;
        }
        let key = stem_word(word);
        if !terms.contains(&key) {
            terms.push(key);
        }
    }
    terms
}

/// Count whole-word topic overlaps between `query` and `text`.
pub fn topic_overlap_score(query: &str, text: &str) -> usize {
    let q_terms = extract_topic_terms(query);
    if q_terms.is_empty() {
        return 0;
    }
    let t_terms = extract_topic_terms(text);
    q_terms.iter().filter(|term| t_terms.contains(term)).count()
}

/// Check whether `text` expresses an explicit user preference (mirrors `Burnos/src/memory/voice.rs`).
pub fn is_explicit_preference_text(text: &str) -> bool {
    let norm = normalize_for_compare(text);
    norm.starts_with("i prefer ")
        || matches!(
            norm.as_str(),
            "keep answers short"
                | "keep your answers short"
                | "give me detailed answers"
                | "use detailed answers"
                | "use normal answers"
                | "stop using my nickname"
        )
        || norm.starts_with("always call me ")
        || norm.starts_with("call me ")
}

/// Format Unix epoch seconds into canonical UTC ISO-8601 (`YYYY-MM-DDTHH:MM:SSZ`),
/// matching `Burnos/src/harness/recall/delivery.rs::timestamp`.
pub fn format_utc_iso8601(seconds: u64) -> String {
    let mut days = seconds / 86_400;
    let mut year: u64 = 1970;
    let is_leap = |y: u64| y.is_multiple_of(4) && (!y.is_multiple_of(100) || y.is_multiple_of(400));
    loop {
        let days_in_year = 365 + u64::from(is_leap(year));
        if days < days_in_year {
            break;
        }
        days -= days_in_year;
        year += 1;
    }
    let mut month: u64 = 1;
    for days_in_month in [
        31,
        28 + u64::from(is_leap(year)),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ] {
        if days < days_in_month {
            break;
        }
        days -= days_in_month;
        month += 1;
    }
    format!(
        "{year:04}-{month:02}-{:02}T{:02}:{:02}:{:02}Z",
        days + 1,
        (seconds / 3_600) % 24,
        (seconds / 60) % 60,
        seconds % 60
    )
}

/// Check text against `guard` for `target` and convert any block/redaction into
/// `MemoryError::PrivacyBlocked`.
pub fn enforce_privacy(
    text: &str,
    target: ExportTarget,
    guard: &dyn PrivacyGuard,
) -> Result<(), MemoryError> {
    match guard.inspect(text, target) {
        PrivacyDecision::Allow => Ok(()),
        PrivacyDecision::Block { reasons } | PrivacyDecision::Redact { reasons, .. } => {
            let reason = reasons
                .into_iter()
                .next()
                .unwrap_or(SensitivityReason::SpokenSecretPhrase);
            Err(MemoryError::PrivacyBlocked(reason))
        }
    }
}

/// Screen an outgoing retrieval query before sending it to Mnemosyne.
pub fn screen_outgoing_query(
    query: &str,
    max_chars: usize,
    guard: &dyn PrivacyGuard,
) -> Result<String, MemoryError> {
    // Check raw query first so ANSI-obfuscated secrets are caught cleanly.
    enforce_privacy(query, ExportTarget::MnemosyneStore, guard)?;
    let normalized = normalize_line_endings(query);
    enforce_privacy(&normalized, ExportTarget::MnemosyneStore, guard)?;
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return Err(MemoryError::Conflict("retrieval query is empty".into()));
    }
    Ok(clip_chars(trimmed, max_chars))
}

/// Screen an explicit user statement before `capture`.
pub fn screen_explicit_capture(
    text: &str,
    max_bytes: usize,
    guard: &dyn PrivacyGuard,
) -> Result<String, MemoryError> {
    enforce_privacy(text, ExportTarget::MnemosyneStore, guard)?;
    let normalized = normalize_line_endings(text);
    enforce_privacy(&normalized, ExportTarget::MnemosyneStore, guard)?;
    let trimmed = normalized.trim();
    if trimmed.is_empty() || trimmed.len() > max_bytes {
        return Err(MemoryError::Conflict(
            "statement must be non-empty and within byte limit".into(),
        ));
    }
    if trimmed
        .chars()
        .any(|c| c.is_control() && c != '\n' && c != '\t')
    {
        return Err(MemoryError::Conflict(
            "statement contains disallowed control characters".into(),
        ));
    }
    Ok(trimmed.to_owned())
}

/// Screen replacement wording for `CorrectionAction::Supersede` (matches `revision.rs`).
pub fn screen_replacement_text(
    expected_text: &str,
    replacement_text: &str,
    max_bytes: usize,
    guard: &dyn PrivacyGuard,
) -> Result<String, MemoryError> {
    enforce_privacy(replacement_text, ExportTarget::MnemosyneStore, guard)?;
    let norm_expected = normalize_line_endings(expected_text);
    let norm_replacement = normalize_line_endings(replacement_text);
    enforce_privacy(&norm_replacement, ExportTarget::MnemosyneStore, guard)?;

    let exp_trimmed = norm_expected.trim();
    let rep_trimmed = norm_replacement.trim();
    if exp_trimmed.is_empty()
        || exp_trimmed.ends_with('…')
        || exp_trimmed.chars().any(char::is_control)
    {
        return Err(MemoryError::StaleSource(
            "expected source text must be complete and unclipped".into(),
        ));
    }
    if rep_trimmed.is_empty()
        || rep_trimmed.len() > max_bytes
        || rep_trimmed.starts_with('[')
        || rep_trimmed.ends_with('…')
        || rep_trimmed.chars().any(char::is_control)
    {
        return Err(MemoryError::Conflict(
            "replacement wording must be a short, plain statement".into(),
        ));
    }
    if normalize_for_compare(exp_trimmed) == normalize_for_compare(rep_trimmed) {
        return Err(MemoryError::Conflict(
            "replacement wording matches the existing statement".into(),
        ));
    }
    Ok(rep_trimmed.to_owned())
}

/// Eligibility outcome for automatic turn observation (`observe_turn`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnEligibility {
    /// Turn is eligible; carries normalized user and assistant text.
    Eligible {
        /// Screened user utterance.
        user_text: String,
        /// Screened assistant reply.
        assistant_text: String,
    },
    /// Turn is intentionally skipped without error (e.g., inactive, empty, echoed, or opted out).
    Skip(&'static str),
}

/// Evaluate whether a `ContextTurn` may be sent to Mnemosyne via `observe_turn`.
pub fn screen_turn_for_observation(
    turn: &ContextTurn,
    guard: &dyn PrivacyGuard,
) -> Result<TurnEligibility, MemoryError> {
    if !turn.status.is_active() {
        return Ok(TurnEligibility::Skip("turn is amended or tombstoned"));
    }
    if !turn.allow_memory_lookup {
        return Ok(TurnEligibility::Skip("turn opted out of memory lookup"));
    }
    match turn.privacy.level {
        PrivacyLevel::LocalOnly => {
            return Err(MemoryError::PrivacyBlocked(
                SensitivityReason::ExplicitLocalOnlyTag,
            ));
        }
        PrivacyLevel::SensitiveBlocked => {
            let detected = guard
                .detect_sensitivity(&turn.user_text)
                .or_else(|| guard.detect_sensitivity(&turn.assistant_text))
                .unwrap_or(SensitivityReason::SpokenSecretPhrase);
            return Err(MemoryError::PrivacyBlocked(detected));
        }
        PrivacyLevel::Ordinary => {}
    }
    if !turn.privacy.allow_mnemosyne {
        return Err(MemoryError::PrivacyBlocked(
            SensitivityReason::ExplicitLocalOnlyTag,
        ));
    }
    if !turn.privacy.redacted_fields.is_empty() {
        return Err(MemoryError::PrivacyBlocked(
            SensitivityReason::SpokenSecretPhrase,
        ));
    }

    // Pre-send secret screening on raw AND normalized text for both speakers.
    enforce_privacy(&turn.user_text, ExportTarget::MnemosyneStore, guard)?;
    enforce_privacy(&turn.assistant_text, ExportTarget::MnemosyneStore, guard)?;
    let user_norm = normalize_line_endings(&turn.user_text);
    let assistant_norm = normalize_line_endings(&turn.assistant_text);
    enforce_privacy(&user_norm, ExportTarget::MnemosyneStore, guard)?;
    enforce_privacy(&assistant_norm, ExportTarget::MnemosyneStore, guard)?;

    let user_trimmed = user_norm.trim();
    let assistant_trimmed = assistant_norm.trim();
    if user_trimmed.is_empty() || assistant_trimmed.is_empty() {
        return Ok(TurnEligibility::Skip("empty user or assistant utterance"));
    }
    if is_copied_request(user_trimmed, assistant_trimmed) {
        return Ok(TurnEligibility::Skip("assistant reply echoes user request"));
    }

    Ok(TurnEligibility::Eligible {
        user_text: user_trimmed.to_owned(),
        assistant_text: assistant_trimmed.to_owned(),
    })
}

/// Strictly validate a retrieved Mnemosyne record before it may enter BurnOS context.
///
/// Enforces:
/// 1. Valid 64-hex CID.
/// 2. Exact tenant (`burnos`), owner (`owner`), and branch (`main`) isolation.
/// 3. Zero sensitivity (`sensitivity == 0`).
/// 4. Disallowed origin rejection (`ApprovedProposal` and `AssistantReply` never become facts)
///    and trust-tier ceiling (`trust_tier <= max_trust_tier`).
/// 5. Self-provenance check (`provenance` contains `cid`).
/// 6. Post-retrieval `PrivacyGuard` scan on raw and cleaned text.
/// 7. Legacy `[YYYY-MM-DD HH:MM:SS] User:` envelope cleanup without granting authority.
/// 8. Safe UTF-8 length clipping.
pub fn verify_record_for_context(
    record: &MemoryRecord,
    expected_tenant: &str,
    expected_owner: &str,
    expected_branch: &str,
    max_trust_tier: u8,
    max_record_chars: usize,
    guard: &dyn PrivacyGuard,
) -> Result<MemoryRecord, MemoryError> {
    let validated_cid = MemoryCid::parse(record.cid.as_str())?;

    if record.tenant_id != expected_tenant
        || record.user_id != expected_owner
        || record.branch != expected_branch
    {
        return Err(MemoryError::ScopeViolation(
            "record outside active tenant/owner/branch scope".into(),
        ));
    }

    if record.sensitivity > 0 {
        return Err(MemoryError::PrivacyBlocked(
            SensitivityReason::ElevatedSensitivityTier,
        ));
    }

    match record.origin {
        MemoryOrigin::UserStatement | MemoryOrigin::ExplicitPreference => {
            if record.trust_tier > max_trust_tier {
                return Err(MemoryError::ScopeViolation(
                    "record exceeds maximum trust tier".into(),
                ));
            }
        }
        MemoryOrigin::ApprovedProposal | MemoryOrigin::AssistantReply => {
            return Err(MemoryError::PrivacyBlocked(
                SensitivityReason::UntrustedOrigin,
            ));
        }
    }

    if !record.provenance.iter().any(|cid| cid == &validated_cid) {
        return Err(MemoryError::MalformedResponse(
            "record missing self-provenance CID".into(),
        ));
    }

    // Run PrivacyGuard BEFORE stripping legacy prefixes or ANSI so obfuscated secrets
    // cannot escape detection.
    enforce_privacy(&record.text, ExportTarget::LocalModelPrompt, guard)?;
    let normalized = normalize_line_endings(&record.text);
    enforce_privacy(&normalized, ExportTarget::LocalModelPrompt, guard)?;

    let cleaned = strip_legacy_user_envelope(&normalized).ok_or(MemoryError::PrivacyBlocked(
        SensitivityReason::UntrustedOrigin,
    ))?;
    if cleaned.is_empty() {
        return Err(MemoryError::MalformedResponse(
            "retrieved memory record has empty text".into(),
        ));
    }
    enforce_privacy(cleaned, ExportTarget::LocalModelPrompt, guard)?;
    enforce_privacy(cleaned, ExportTarget::MnemosyneStore, guard)?;

    if cleaned
        .chars()
        .any(|c| c.is_control() && c != '\n' && c != '\t')
    {
        return Err(MemoryError::MalformedResponse(
            "retrieved memory record contains raw control characters".into(),
        ));
    }

    let created_at = if record.created_at.trim().is_empty() {
        "undated".to_owned()
    } else {
        clip_chars(record.created_at.trim(), 64)
    };

    Ok(MemoryRecord {
        cid: validated_cid,
        text: clip_chars(cleaned, max_record_chars),
        created_at,
        origin: record.origin,
        trust_tier: record.trust_tier,
        sensitivity: 0,
        tenant_id: expected_tenant.to_owned(),
        user_id: expected_owner.to_owned(),
        branch: expected_branch.to_owned(),
        provenance: record.provenance.clone(),
    })
}

/// Redact any sensitive content from error messages returned by an untrusted or
/// malfunctioning transport so secrets never surface in voice diagnostics.
pub fn sanitize_memory_error(err: MemoryError, guard: &dyn PrivacyGuard) -> MemoryError {
    let scrub = |msg: String| clip_chars(&guard.redact_for_diagnostics(&msg), MAX_DIAGNOSTIC_CHARS);
    match err {
        MemoryError::Unavailable(msg) => MemoryError::Unavailable(scrub(msg)),
        MemoryError::MalformedResponse(msg) => MemoryError::MalformedResponse(scrub(msg)),
        MemoryError::ScopeViolation(msg) => MemoryError::ScopeViolation(scrub(msg)),
        MemoryError::StaleSource(msg) => MemoryError::StaleSource(scrub(msg)),
        MemoryError::Conflict(msg) => MemoryError::Conflict(scrub(msg)),
        MemoryError::VersionMismatch { expected, actual } => MemoryError::VersionMismatch {
            expected: scrub(expected),
            actual: scrub(actual),
        },
        other => other,
    }
}
