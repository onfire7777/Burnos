//! Extended pure-Rust privacy guard and per-turn export boundary enforcement for
//! BurnOS's bounded local context window (`t_1869ca55`).
//!
//! Unifies BurnOS's spoken secret phrases (`src/harness.rs::sensitive()`) with the
//! broader credential, header, token, URL-auth, PEM, and ANSI-obfuscation rules from
//! `src/tools/output/scrub.rs` using zero external dependencies and `#![forbid(unsafe_code)]`.

use crate::continuity::privacy::{
    BaselinePrivacyGuard, ExportTarget, PrivacyDecision, PrivacyGuard, PrivacyLevel,
    SensitivityReason,
};
use crate::continuity::types::{ContextTurn, SessionGrantId};

/// Strip 7-bit ANSI CSI/OSC/DCS/SOS/PM/APC sequences, 8-bit C1 controls, and
/// Unicode bidirectional override characters without regex dependencies.
pub fn strip_ansi_and_controls(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];
        if b == 0x1b {
            i += 1;
            if i >= bytes.len() {
                break;
            }
            match bytes[i] {
                b'[' => {
                    // CSI: ESC [ params intermediates final(0x40..=0x7e)
                    i += 1;
                    while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                        i += 1;
                    }
                    if i < bytes.len() {
                        i += 1;
                    }
                }
                b']' => {
                    // OSC: ESC ] ... (BEL | ESC \)
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                b'P' | b'X' | b'^' | b'_' => {
                    // DCS / SOS / PM / APC: ESC <intro> ... ESC \
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                0x20..=0x2f => {
                    // nF sequence: intermediates followed by 0x30..=0x7e
                    i += 1;
                    while i < bytes.len() && (0x20..=0x2f).contains(&bytes[i]) {
                        i += 1;
                    }
                    if i < bytes.len() && (0x30..=0x7e).contains(&bytes[i]) {
                        i += 1;
                    }
                }
                0x30..=0x7e => {
                    // Two-byte Fp / Fe / Fs sequence
                    i += 1;
                }
                _ => {}
            }
            continue;
        }

        let Some(ch) = input[i..].chars().next() else {
            break;
        };
        let ch_len = ch.len_utf8();

        // 8-bit C1 CSI (U+009B)
        if ch == '\u{9b}' {
            i += ch_len;
            while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
            }
            continue;
        }

        // 8-bit C1 OSC (U+009D) terminated by BEL or ST (U+009C)
        if ch == '\u{9d}' {
            i += ch_len;
            while i < bytes.len() {
                if bytes[i] == 0x07 {
                    i += 1;
                    break;
                }
                if let Some(next_ch) = input[i..].chars().next() {
                    i += next_ch.len_utf8();
                    if next_ch == '\u{9c}' {
                        break;
                    }
                } else {
                    break;
                }
            }
            continue;
        }

        // Other C1 control chars and Unicode bidirectional override controls
        if ('\u{80}'..='\u{9f}').contains(&ch)
            || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        {
            i += ch_len;
            continue;
        }

        out.push(ch);
        i += ch_len;
    }

    out
}

/// Strict zero-dependency [`PrivacyGuard`] extending [`BaselinePrivacyGuard`] with
/// full parity to BurnOS's `src/tools/output/scrub.rs` and `src/harness.rs::sensitive()`.
#[derive(Clone, Debug, Default)]
pub struct StrictContextPrivacyGuard;

impl StrictContextPrivacyGuard {
    /// Detect sensitive credentials/secrets in already escape-stripped plain text.
    fn detect_in_plain(plain: &str) -> Option<SensitivityReason> {
        if let Some(reason) = BaselinePrivacyGuard.detect_sensitivity(plain) {
            return Some(reason);
        }

        let lower = plain.to_ascii_lowercase();

        // Additional spoken secret phrases from `Burnos/src/harness.rs::sensitive()`.
        const EXTRA_SPOKEN_PHRASES: &[&str] = &["a p i key ", "my api key ", "api key:"];
        if EXTRA_SPOKEN_PHRASES.iter().any(|p| lower.contains(p)) {
            return Some(SensitivityReason::SpokenSecretPhrase);
        }

        // "api key <12+ char token>" spoken/typed without punctuation (matches `harness.rs:2562`).
        if let Some((_, tail)) = lower.split_once("api key ")
            && tail
                .split_whitespace()
                .next()
                .is_some_and(|w| w.len() >= 12)
        {
            return Some(SensitivityReason::SpokenSecretPhrase);
        }

        // CLI secret flags: --password <val>, --token <val>, --secret <val>, --api-key <val>.
        if has_cli_secret_flag(&lower) {
            return Some(SensitivityReason::BearerOrAuthHeader);
        }

        // Key-value assignments like MY_SECRET=val, DB_PWD: val, SESSION_ID="val", etc.
        if has_secret_key_assignment(&lower) {
            return Some(SensitivityReason::BearerOrAuthHeader);
        }

        // Additional URL scheme (`mongodb+srv://user:pass@host`).
        if let Some(idx) = lower.find("mongodb+srv://") {
            let tail = &lower[idx + "mongodb+srv://".len()..];
            let authority = tail
                .split(|c: char| c.is_whitespace() || c == '/')
                .next()
                .unwrap_or("");
            if authority.contains('@') {
                return Some(SensitivityReason::UrlCredentials);
            }
        }

        // Basic auth credential token (requires base64-like token to avoid benign English prose
        // like "basic architecture").
        if has_basic_auth_token(plain) {
            return Some(SensitivityReason::BearerOrAuthHeader);
        }

        // Additional token formats: ghr_, xoxa-, xoxr-, xoxs-, Telegram bot tokens.
        for token in split_candidate_tokens(plain) {
            let tok_lower = token.to_ascii_lowercase();
            let has_extra_prefix = ["ghr_", "xoxa-", "xoxr-", "xoxs-"]
                .iter()
                .any(|p| tok_lower.starts_with(p) && token.len() >= p.len() + 6);
            if has_extra_prefix {
                return Some(SensitivityReason::ApiKeyPattern);
            }
            if is_telegram_bot_token(token) {
                return Some(SensitivityReason::ApiKeyPattern);
            }
            // Strip leading/trailing punctuation and check prefixed keys inside `k=sk-...`.
            if let Some((_, rhs)) = token.split_once('=') {
                let rhs_clean = rhs.trim_matches(|c: char| matches!(c, '"' | '\''));
                if let Some(reason) = BaselinePrivacyGuard.detect_sensitivity(rhs_clean) {
                    return Some(reason);
                }
                if is_telegram_bot_token(rhs_clean) {
                    return Some(SensitivityReason::ApiKeyPattern);
                }
            }
        }

        None
    }
}

impl PrivacyGuard for StrictContextPrivacyGuard {
    fn detect_sensitivity(&self, text: &str) -> Option<SensitivityReason> {
        let stripped = strip_ansi_and_controls(text);
        let had_escapes = stripped != text;
        let reason = Self::detect_in_plain(&stripped)?;
        if had_escapes {
            // Neutralize ESC bytes so `BaselinePrivacyGuard::strip_ansi_basic` does not
            // strip them while checking whether the secret was visible prior to stripping.
            let raw_unstripped = text.replace('\x1b', "\x01");
            if Self::detect_in_plain(&raw_unstripped).is_none() {
                return Some(SensitivityReason::AnsiObfuscatedSecret);
            }
        }
        Some(reason)
    }

    fn inspect(&self, text: &str, target: ExportTarget) -> PrivacyDecision {
        if let Some(reason) = self.detect_sensitivity(text) {
            return match target {
                ExportTarget::VoiceDiagnostics => PrivacyDecision::Redact {
                    redacted_text: BaselinePrivacyGuard::REDACTED_PLACEHOLDER.to_owned(),
                    reasons: vec![reason],
                },
                ExportTarget::LocalPersistence
                | ExportTarget::LocalModelPrompt
                | ExportTarget::MnemosyneStore
                | ExportTarget::HostedProvider { .. } => PrivacyDecision::Block {
                    reasons: vec![reason],
                },
            };
        }
        PrivacyDecision::Allow
    }

    fn redact_for_diagnostics(&self, text: &str) -> String {
        if self.detect_sensitivity(text).is_some() {
            BaselinePrivacyGuard::REDACTED_PLACEHOLDER.to_owned()
        } else {
            strip_ansi_and_controls(text)
        }
    }
}

fn split_candidate_tokens(plain: &str) -> impl Iterator<Item = &str> {
    plain.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '"' | '\'' | ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}'
            )
    })
}

fn is_telegram_bot_token(token: &str) -> bool {
    let Some((digits, secret)) = token.split_once(':') else {
        return false;
    };
    (8..=12).contains(&digits.len())
        && digits.bytes().all(|b| b.is_ascii_digit())
        && secret.len() >= 30
        && secret
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn has_cli_secret_flag(lower: &str) -> bool {
    let mut words = lower.split_whitespace();
    while let Some(word) = words.next() {
        let flag = word.trim_matches(|c: char| matches!(c, '"' | '\'' | '(' | ')'));
        if matches!(
            flag,
            "--password" | "--token" | "--secret" | "--api-key" | "--api_key"
        ) && words.next().is_some_and(|val| !val.is_empty())
        {
            return true;
        }
        if flag.starts_with("--password=")
            || flag.starts_with("--token=")
            || flag.starts_with("--secret=")
            || flag.starts_with("--api-key=")
            || flag.starts_with("--api_key=")
        {
            return true;
        }
    }
    false
}

fn has_secret_key_assignment(lower: &str) -> bool {
    const SECRET_IDENT_STEMS: &[&str] = &[
        "secret",
        "token",
        "api_key",
        "api-key",
        "apikey",
        "password",
        "passwd",
        "pwd",
        "access_key",
        "access-key",
        "private_key",
        "private-key",
        "client_secret",
        "client-secret",
        "session_id",
        "session-id",
    ];

    let bytes = lower.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b != b'=' && b != b':' {
            continue;
        }
        // Skip URL schemes like `https://` or timestamps like `10:30`.
        if b == b':' && bytes.get(idx + 1) == Some(&b'/') {
            continue;
        }
        // Walk left across optional whitespace and closing quote to find the identifier end.
        let mut end = idx;
        while end > 0 && matches!(bytes[end - 1], b' ' | b'\t') {
            end -= 1;
        }
        if end > 0 && matches!(bytes[end - 1], b'"' | b'\'') {
            end -= 1;
        }
        let mut start = end;
        while start > 0
            && (bytes[start - 1].is_ascii_alphanumeric() || matches!(bytes[start - 1], b'_' | b'-'))
        {
            start -= 1;
        }
        if start == end {
            continue;
        }
        let key = &lower[start..end];
        if !SECRET_IDENT_STEMS.iter().any(|stem| {
            if *stem == "pwd" {
                key == "pwd" || key.ends_with("_pwd") || key.ends_with("-pwd")
            } else {
                key.contains(stem)
            }
        }) {
            continue;
        }
        // Require a non-empty value after `=` or `:`.
        let tail = lower[idx + 1..].trim_start();
        if !tail.is_empty() {
            return true;
        }
    }
    false
}

fn has_basic_auth_token(plain: &str) -> bool {
    let mut words = plain.split_whitespace();
    while let Some(word) = words.next() {
        if word.eq_ignore_ascii_case("basic")
            && let Some(next) = words.next()
        {
            let token = next.trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | ';'));
            let valid_b64 = token.len() >= 8
                && token.bytes().all(|b| {
                    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_')
                });
            let looks_encoded = token.ends_with('=')
                || token.contains('+')
                || token.contains('/')
                || (token.bytes().any(|b| b.is_ascii_uppercase())
                    && token.bytes().any(|b| b.is_ascii_lowercase())
                    && token.bytes().any(|b| b.is_ascii_digit()));
            if valid_b64 && looks_encoded {
                return true;
            }
        }
    }
    false
}

/// Outcome of evaluating a single active [`ContextTurn`] against an [`ExportTarget`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnExportDecision {
    /// Turn is authorized to cross the target boundary in this sanitized form.
    Allow(Box<ContextTurn>),
    /// Turn is blocked from crossing the target boundary with machine-readable reasons.
    Block(Vec<SensitivityReason>),
}

/// Evaluate whether an active turn may cross `target` and return a boundary-sanitized copy.
///
/// Enforces fail-closed BurnOS privacy invariants:
/// - Non-active (`Amended` / `Tombstoned`) turns are never exported.
/// - `SensitiveBlocked` turns are never exported to any target.
/// - `LocalOnly` turns never leave the device (`MnemosyneStore`, `HostedProvider`).
/// - `HostedProvider { grant }` requires BOTH `turn.hosted_grant == Some(grant)` AND
///   `turn.privacy.allowed_hosted_grant == Some(grant)`, empty `source_cids`, and clean
///   content inspection.
/// - `MnemosyneStore` requires `PrivacyLevel::Ordinary`, `allow_mnemosyne == true`, and
///   clean content inspection.
pub fn evaluate_turn_for_target(
    turn: &ContextTurn,
    target: ExportTarget,
    guard: &dyn PrivacyGuard,
) -> TurnExportDecision {
    if !turn.status.is_active() {
        return TurnExportDecision::Block(vec![SensitivityReason::ElevatedSensitivityTier]);
    }

    if turn.privacy.level == PrivacyLevel::SensitiveBlocked {
        return TurnExportDecision::Block(vec![SensitivityReason::ElevatedSensitivityTier]);
    }

    match target {
        ExportTarget::LocalPersistence => {}
        ExportTarget::LocalModelPrompt => {}
        ExportTarget::VoiceDiagnostics => {}
        ExportTarget::MnemosyneStore => {
            if turn.privacy.level == PrivacyLevel::LocalOnly {
                return TurnExportDecision::Block(vec![SensitivityReason::ExplicitLocalOnlyTag]);
            }
            if !turn.privacy.allow_mnemosyne {
                return TurnExportDecision::Block(vec![SensitivityReason::ExplicitLocalOnlyTag]);
            }
        }
        ExportTarget::HostedProvider { grant } => {
            if turn.privacy.level == PrivacyLevel::LocalOnly {
                return TurnExportDecision::Block(vec![SensitivityReason::ExplicitLocalOnlyTag]);
            }
            if !hosted_grant_authorized(turn, grant) {
                return TurnExportDecision::Block(vec![SensitivityReason::GrantMismatch]);
            }
            if !turn.source_cids.is_empty() {
                return TurnExportDecision::Block(vec![SensitivityReason::ExplicitLocalOnlyTag]);
            }
        }
    }

    let mut projected = turn.clone();
    let mut blocked_reasons = Vec::new();

    match guard.inspect(&turn.user_text, target) {
        PrivacyDecision::Allow => {
            if matches!(target, ExportTarget::VoiceDiagnostics) {
                projected.user_text = guard.redact_for_diagnostics(&turn.user_text);
            }
        }
        PrivacyDecision::Redact { redacted_text, .. } => {
            projected.user_text = redacted_text;
            push_unique_field(&mut projected.privacy.redacted_fields, "user_text");
        }
        PrivacyDecision::Block { reasons } => blocked_reasons.extend(reasons),
    }

    if !turn.assistant_text.is_empty() {
        match guard.inspect(&turn.assistant_text, target) {
            PrivacyDecision::Allow => {
                if matches!(target, ExportTarget::VoiceDiagnostics) {
                    projected.assistant_text = guard.redact_for_diagnostics(&turn.assistant_text);
                }
            }
            PrivacyDecision::Redact { redacted_text, .. } => {
                projected.assistant_text = redacted_text;
                push_unique_field(&mut projected.privacy.redacted_fields, "assistant_text");
            }
            PrivacyDecision::Block { reasons } => blocked_reasons.extend(reasons),
        }
    }

    if !blocked_reasons.is_empty() {
        return TurnExportDecision::Block(blocked_reasons);
    }

    // Sanitize destination-specific metadata so internal tracking never leaks across boundaries.
    match target {
        ExportTarget::HostedProvider { .. } => {
            projected.source_cids.clear();
            projected.pending_observation = None;
        }
        ExportTarget::MnemosyneStore => {
            projected.hosted_grant = None;
            projected.privacy.allowed_hosted_grant = None;
        }
        ExportTarget::LocalPersistence => {
            projected.this_launch = false;
            projected.hosted_grant = None;
            projected.privacy.allowed_hosted_grant = None;
        }
        ExportTarget::VoiceDiagnostics => {
            projected.hosted_grant = None;
            projected.privacy.allowed_hosted_grant = None;
            projected.pending_observation = None;
        }
        ExportTarget::LocalModelPrompt => {}
    }

    TurnExportDecision::Allow(Box::new(projected))
}

/// Fail-closed check verifying that `turn` was produced under `grant` AND explicitly
/// permitted to be re-sent under that exact `grant`.
pub const fn hosted_grant_authorized(turn: &ContextTurn, grant: SessionGrantId) -> bool {
    matches!(
        (turn.hosted_grant, turn.privacy.allowed_hosted_grant),
        (Some(produced), Some(allowed)) if produced.0 == grant.0 && allowed.0 == grant.0
    )
}

/// Append a field name to `redacted_fields` without duplicates.
pub(crate) fn push_unique_field(fields: &mut Vec<String>, field: &str) {
    if !fields.iter().any(|existing| existing == field) {
        fields.push(field.to_owned());
    }
}
