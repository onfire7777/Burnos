//! Unified privacy classification and boundary enforcement contracts.
//!
//! Read-only audit finding (`docs/RECONCILIATION.md`):
//! Codex's `src/harness.rs::sensitive()` covers 35 spoken/key phrases while
//! `src/tools/output/scrub.rs` catches broader secret families (AWS keys, JWTs,
//! URL credentials, Stripe keys, Google keys, PEM blocks, ANSI-obfuscated secrets).
//! This module defines one shared Rust-only privacy contract for local context,
//! Mnemosyne pre/post gates, and hosted provider egress.

use crate::continuity::types::SessionGrantId;

/// Sensitivity tier attached to every local context turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrivacyLevel {
    /// Ordinary non-sensitive conversation content.
    Ordinary,
    /// Explicitly restricted to this device; must never leave local execution.
    LocalOnly,
    /// Detected credential or sensitive secret; blocked from prompts, memory, and exports.
    SensitiveBlocked,
}

/// Destination boundary being checked before emitting or persisting text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportTarget {
    /// Durable local conversation snapshot through `ContextPersistence`.
    LocalPersistence,
    /// On-device local model prompt assembly.
    LocalModelPrompt,
    /// Local private Mnemosyne MCP store (`capture` / `observe_turn`).
    MnemosyneStore,
    /// External hosted model provider under a specific session-only approval grant.
    HostedProvider {
        /// Active session grant authorizing this hosted route.
        grant: SessionGrantId,
    },
    /// Voice-first status / error diagnostics spoken or displayed next to the orb.
    VoiceDiagnostics,
}

/// Machine-readable reason why the privacy guard redacted or blocked data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SensitivityReason {
    /// API key prefix (`sk-`, `sk_live_`, `ghp_`, `github_pat_`, `xoxb-`, `AKIA`, `AIza`, etc.).
    ApiKeyPattern,
    /// Authorization / Bearer / Cookie header or token assignment.
    BearerOrAuthHeader,
    /// PEM private key header/footer marker.
    PrivateKeyBlock,
    /// Embedded credentials inside a URL (`scheme://user:pass@host`).
    UrlCredentials,
    /// Compact JWT (`eyJ...eyJ...`).
    JwtToken,
    /// Spoken secret phrase (`my password is`, `my api key is`, `passcode is`, etc.).
    SpokenSecretPhrase,
    /// Secret hidden behind ANSI escape sequences or control characters.
    AnsiObfuscatedSecret,
    /// Turn explicitly tagged `LocalOnly` attempted to cross a hosted boundary.
    ExplicitLocalOnlyTag,
    /// Turn was created under a different or absent hosted session grant.
    GrantMismatch,
    /// Record belonged to a different tenant/user/branch than `burnos`/`owner`/`main`.
    CrossTenantOrOwner,
    /// Mnemosyne record carried `sensitivity > 0`.
    ElevatedSensitivityTier,
    /// Record came from an untrusted or non-user actor where user evidence was required.
    UntrustedOrigin,
}

/// Per-turn privacy metadata governing retention, memory capture, and provider egress.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrivacyTag {
    /// Coarse privacy classification.
    pub level: PrivacyLevel,
    /// Whether the turn is eligible for automatic Mnemosyne observation when memory is active.
    pub allow_mnemosyne: bool,
    /// Optional session grant under which this turn may be re-sent to the same hosted chat.
    pub allowed_hosted_grant: Option<SessionGrantId>,
    /// Names of fields that have already been scrubbed/redacted (metadata only, never secret text).
    pub redacted_fields: Vec<String>,
}

impl Default for PrivacyTag {
    fn default() -> Self {
        Self {
            level: PrivacyLevel::Ordinary,
            allow_mnemosyne: true,
            allowed_hosted_grant: None,
            redacted_fields: Vec::new(),
        }
    }
}

impl PrivacyTag {
    /// Construct a strict local-only tag that cannot leave the device.
    pub fn local_only() -> Self {
        Self {
            level: PrivacyLevel::LocalOnly,
            allow_mnemosyne: false,
            allowed_hosted_grant: None,
            redacted_fields: Vec::new(),
        }
    }

    /// Construct a blocked sensitive tag.
    pub fn sensitive_blocked(field: impl Into<String>) -> Self {
        Self {
            level: PrivacyLevel::SensitiveBlocked,
            allow_mnemosyne: false,
            allowed_hosted_grant: None,
            redacted_fields: vec![field.into()],
        }
    }
}

/// Decision returned by `PrivacyGuard::inspect`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrivacyDecision {
    /// Text is safe for the requested destination boundary.
    Allow,
    /// Text may cross only in redacted form.
    Redact {
        /// Credential-free redacted text.
        redacted_text: String,
        /// Triggered policy reasons.
        reasons: Vec<SensitivityReason>,
    },
    /// Text is strictly blocked from crossing the destination boundary.
    Block {
        /// Triggered policy reasons.
        reasons: Vec<SensitivityReason>,
    },
}

/// Pure-Rust privacy boundary evaluator shared by local context, Mnemosyne adapter,
/// and provider continuity modules.
pub trait PrivacyGuard: Send + Sync {
    /// Inspect `text` before it crosses `target`.
    fn inspect(&self, text: &str, target: ExportTarget) -> PrivacyDecision;

    /// Check whether `text` contains any recognized sensitive pattern.
    fn detect_sensitivity(&self, text: &str) -> Option<SensitivityReason>;

    /// Scrub any potential secret before surfacing text in voice-first diagnostics.
    fn redact_for_diagnostics(&self, text: &str) -> String;
}

/// Strip common ANSI CSI/OSC escape sequences in pure Rust without regex dependencies.
pub fn strip_ansi_basic(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            i += 1;
            if i < bytes.len() && bytes[i] == b'[' {
                i += 1;
                while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
            } else if i < bytes.len() && bytes[i] == b']' {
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
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Zero-dependency baseline `PrivacyGuard` unifying BurnOS's spoken secret phrases with
/// common token/credential patterns (AWS, JWT, PEM, Bearer, URL auth, OpenAI/GitHub/Slack).
///
/// Downstream task `t_1869ca55` may wrap or extend this guard with additional synthetic
/// policy rules while preserving the `PrivacyGuard` trait contract.
#[derive(Clone, Debug, Default)]
pub struct BaselinePrivacyGuard;

impl BaselinePrivacyGuard {
    /// Placeholder text used when scrubbing sensitive diagnostics.
    pub const REDACTED_PLACEHOLDER: &'static str = "[sensitive content hidden]";

    fn detect_in_plain(plain: &str) -> Option<SensitivityReason> {
        let lower = plain.to_ascii_lowercase();

        if plain.contains("PRIVATE KEY-----") || lower.contains("-----begin private key") {
            return Some(SensitivityReason::PrivateKeyBlock);
        }

        const SPOKEN_PHRASES: &[&str] = &[
            "my password is ",
            "my password ",
            "password is ",
            "passcode is ",
            "my api key is ",
            "api key is ",
            "my key is ",
            "secret key ",
            "token is ",
            "access token is ",
            "auth token ",
            "openai key ",
            "open ai key ",
            "openrouter key ",
            "open router key ",
            "sk proj ",
            "s k proj ",
            "sk or v1 ",
            "s k or v1 ",
        ];
        if SPOKEN_PHRASES.iter().any(|p| lower.contains(p)) {
            return Some(SensitivityReason::SpokenSecretPhrase);
        }

        const AUTH_MARKERS: &[&str] = &[
            "authorization:",
            "proxy-authorization:",
            "x-api-key:",
            "cookie:",
            "set-cookie:",
            "bearer ",
            "password=",
            "password:",
            "passwd=",
            "api_key=",
            "api-key:",
            "api key:",
            "access_token=",
            "client_secret=",
            "secret=",
        ];
        if AUTH_MARKERS.iter().any(|p| lower.contains(p)) {
            return Some(SensitivityReason::BearerOrAuthHeader);
        }

        for scheme in [
            "http://",
            "https://",
            "postgres://",
            "postgresql://",
            "mysql://",
            "mongodb://",
            "redis://",
        ] {
            if let Some(idx) = lower.find(scheme) {
                let tail = &lower[idx + scheme.len()..];
                let authority = tail
                    .split(|c: char| c.is_whitespace() || c == '/')
                    .next()
                    .unwrap_or("");
                if authority.contains('@') {
                    return Some(SensitivityReason::UrlCredentials);
                }
            }
        }

        for token in plain.split(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '"' | '\'' | ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}'
                )
        }) {
            if token.starts_with("eyJ") && token.split('.').count() == 3 && token.len() >= 24 {
                return Some(SensitivityReason::JwtToken);
            }
            let tok_lower = token.to_ascii_lowercase();
            let has_key_prefix = [
                "sk-",
                "sk_live_",
                "sk_test_",
                "rk_live_",
                "rk_test_",
                "ghp_",
                "gho_",
                "ghu_",
                "ghs_",
                "github_pat_",
                "xoxb-",
                "xoxp-",
                "glpat-",
            ]
            .iter()
            .any(|p| tok_lower.starts_with(p) && token.len() >= p.len() + 6);
            if has_key_prefix {
                return Some(SensitivityReason::ApiKeyPattern);
            }
            if (token.starts_with("AKIA") || token.starts_with("ASIA"))
                && token.len() == 20
                && token.bytes().all(|b| b.is_ascii_alphanumeric())
            {
                return Some(SensitivityReason::ApiKeyPattern);
            }
            if token.starts_with("AIza") && token.len() >= 35 {
                return Some(SensitivityReason::ApiKeyPattern);
            }
        }

        None
    }
}

impl PrivacyGuard for BaselinePrivacyGuard {
    fn detect_sensitivity(&self, text: &str) -> Option<SensitivityReason> {
        let stripped = strip_ansi_basic(text);
        let had_ansi = stripped != text;
        let reason = Self::detect_in_plain(&stripped)?;
        if had_ansi && Self::detect_in_plain(text).is_none() {
            Some(SensitivityReason::AnsiObfuscatedSecret)
        } else {
            Some(reason)
        }
    }

    fn inspect(&self, text: &str, target: ExportTarget) -> PrivacyDecision {
        if let Some(reason) = self.detect_sensitivity(text) {
            return match target {
                ExportTarget::VoiceDiagnostics => PrivacyDecision::Redact {
                    redacted_text: Self::REDACTED_PLACEHOLDER.to_owned(),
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
            Self::REDACTED_PLACEHOLDER.to_owned()
        } else {
            strip_ansi_basic(text)
        }
    }
}
