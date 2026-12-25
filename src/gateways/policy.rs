//! Security policy, credential references, allowlists, rate limiting,
//! pause controls, and secret / prompt-injection scrubbing for BurnOS
//! messaging gateways.
//!
//! Raw tokens and signing keys are never persisted to disk, embedded in
//! configuration structs, or written to logs or spoken replies.

use crate::adapters::core::{redact_secrets, scan_untrusted_text};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::sync::{LazyLock, RwLock};

/// Supported messaging gateway platforms.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Platform {
    Telegram,
    Discord,
    Slack,
    Webhook,
}

impl Platform {
    /// Human-readable spoken display name.
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Telegram => "Telegram",
            Self::Discord => "Discord",
            Self::Slack => "Slack",
            Self::Webhook => "Webhook",
        }
    }

    /// Canonical lowercase identifier.
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Telegram => "telegram",
            Self::Discord => "discord",
            Self::Slack => "slack",
            Self::Webhook => "webhook",
        }
    }

    /// Parse a spoken or typed platform name.
    pub fn from_name(input: &str) -> Option<Self> {
        match input.trim().to_ascii_lowercase().as_str() {
            "telegram" | "tg" => Some(Self::Telegram),
            "discord" => Some(Self::Discord),
            "slack" => Some(Self::Slack),
            "webhook" | "webhooks" | "web hook" | "web hooks" => Some(Self::Webhook),
            _ => None,
        }
    }

    /// All supported platforms in deterministic order.
    pub const fn all() -> [Self; 4] {
        [Self::Telegram, Self::Discord, Self::Slack, Self::Webhook]
    }
}

impl fmt::Display for Platform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.display_name())
    }
}

/// Logical reference to a credential stored outside BurnOS config files.
/// Only the environment variable name or OS keychain / vault lookup key
/// is persisted; raw secrets are strictly rejected by validation.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum CredentialRef {
    /// Read credential at runtime from a named environment variable.
    Env { var: String },
    /// Read credential at runtime from an OS keychain entry.
    Keychain { service: String, account: String },
    /// Read credential at runtime from a host-managed secret vault key.
    VaultKey { name: String },
}

impl CredentialRef {
    pub fn env(var: impl Into<String>) -> Self {
        Self::Env { var: var.into() }
    }

    pub fn keychain(service: impl Into<String>, account: impl Into<String>) -> Self {
        Self::Keychain {
            service: service.into(),
            account: account.into(),
        }
    }

    pub fn vault_key(name: impl Into<String>) -> Self {
        Self::VaultKey { name: name.into() }
    }

    /// Human-safe label describing where the credential is sourced (never the secret).
    pub fn describe(&self) -> String {
        match self {
            Self::Env { var } => format!("env:{var}"),
            Self::Keychain { service, account } => format!("keychain:{service}/{account}"),
            Self::VaultKey { name } => format!("vault:{name}"),
        }
    }

    /// Validate that this reference contains only a safe lookup key name and
    /// never a raw token, URL, or credential literal.
    pub fn validate(&self) -> Result<(), PolicyError> {
        match self {
            Self::Env { var } => {
                if !is_valid_env_var_name(var) || looks_like_raw_secret(var) {
                    return Err(PolicyError::InvalidCredentialRef {
                        reason: "Environment variable reference must be an uppercase key name, never a raw token.".into(),
                    });
                }
            }
            Self::Keychain { service, account } => {
                if !is_valid_key_label(service)
                    || !is_valid_key_label(account)
                    || looks_like_raw_secret(service)
                    || looks_like_raw_secret(account)
                {
                    return Err(PolicyError::InvalidCredentialRef {
                        reason: "Keychain reference must use short service and account labels, never a raw secret.".into(),
                    });
                }
            }
            Self::VaultKey { name } => {
                if !is_valid_key_label(name) || looks_like_raw_secret(name) {
                    return Err(PolicyError::InvalidCredentialRef {
                        reason: "Vault key reference must be a logical key name, never a raw token.".into(),
                    });
                }
            }
        }
        Ok(())
    }
}

fn is_valid_env_var_name(name: &str) -> bool {
    (2..=96).contains(&name.len())
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_valid_key_label(label: &str) -> bool {
    (1..=96).contains(&label.len())
        && !label.contains("://")
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./".contains(&b))
}

/// Ephemeral in-memory credential value. Intentionally omits `Serialize`,
/// `Deserialize`, and raw `Debug`, and wipes its backing buffer on drop.
pub struct SecretValue(Vec<u8>);

impl SecretValue {
    pub fn new(raw: impl Into<Vec<u8>>) -> Result<Self, PolicyError> {
        let bytes = raw.into();
        let trimmed_str = std::str::from_utf8(&bytes)
            .map_err(|_| PolicyError::InvalidSecret {
                reason: "Credential must be valid UTF-8.".into(),
            })?
            .trim();
        if trimmed_str.is_empty()
            || trimmed_str.len() > 2048
            || trimmed_str.chars().any(char::is_control)
        {
            let mut doomed = bytes;
            crate::cloud::wipe(&mut doomed);
            return Err(PolicyError::InvalidSecret {
                reason: "Credential is empty, oversized, or contains control characters.".into(),
            });
        }
        let cleaned = trimmed_str.as_bytes().to_vec();
        let mut original = bytes;
        crate::cloud::wipe(&mut original);
        Ok(Self(cleaned))
    }

    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.0).expect("validated UTF-8 secret")
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for SecretValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretValue([REDACTED])")
    }
}

impl Drop for SecretValue {
    fn drop(&mut self) {
        crate::cloud::wipe(&mut self.0);
    }
}

/// Runtime credential resolver. Implementations resolve logical key names
/// without persisting raw values inside gateway config files.
pub trait SecretResolver: Send + Sync {
    fn resolve(&self, reference: &CredentialRef) -> Result<SecretValue, PolicyError>;

    fn is_configured(&self, reference: &CredentialRef) -> bool {
        reference.validate().is_ok() && self.resolve(reference).is_ok()
    }
}

/// Default non-interactive environment-variable credential resolver.
/// Keychain and vault references require a host-injected resolver so no OS
/// authentication prompt is triggered unexpectedly.
#[derive(Debug, Default)]
pub struct EnvSecretResolver;

impl SecretResolver for EnvSecretResolver {
    fn resolve(&self, reference: &CredentialRef) -> Result<SecretValue, PolicyError> {
        reference.validate()?;
        match reference {
            CredentialRef::Env { var } => {
                let raw = std::env::var(var).map_err(|_| PolicyError::CredentialMissing {
                    reference: reference.describe(),
                })?;
                SecretValue::new(raw.into_bytes())
            }
            CredentialRef::Keychain { .. } | CredentialRef::VaultKey { .. } => {
                Err(PolicyError::CredentialMissing {
                    reference: reference.describe(),
                })
            }
        }
    }
}

/// Thread-safe in-memory credential resolver for host keychain/vault bridging
/// and deterministic offline testing. Never serializes stored secrets.
#[derive(Default)]
pub struct MapSecretResolver {
    entries: RwLock<BTreeMap<String, Vec<u8>>>,
    fallback_to_env: bool,
}

impl MapSecretResolver {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_env_fallback(mut self) -> Self {
        self.fallback_to_env = true;
        self
    }

    pub fn insert(&self, reference: &CredentialRef, raw_secret: &str) -> Result<(), PolicyError> {
        reference.validate()?;
        let checked = SecretValue::new(raw_secret.as_bytes().to_vec())?;
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        if let Some(mut prior) = guard.insert(reference.describe(), checked.as_bytes().to_vec()) {
            crate::cloud::wipe(&mut prior);
        }
        Ok(())
    }

    pub fn remove(&self, reference: &CredentialRef) {
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        if let Some(mut prior) = guard.remove(&reference.describe()) {
            crate::cloud::wipe(&mut prior);
        }
    }
}

impl Drop for MapSecretResolver {
    fn drop(&mut self) {
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        for value in guard.values_mut() {
            crate::cloud::wipe(value);
        }
        guard.clear();
    }
}

impl fmt::Debug for MapSecretResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.entries.read().unwrap_or_else(|e| e.into_inner()).len();
        f.debug_struct("MapSecretResolver")
            .field("configured_keys", &count)
            .field("fallback_to_env", &self.fallback_to_env)
            .finish()
    }
}

impl SecretResolver for MapSecretResolver {
    fn resolve(&self, reference: &CredentialRef) -> Result<SecretValue, PolicyError> {
        reference.validate()?;
        let key = reference.describe();
        if let Some(bytes) = self
            .entries
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
        {
            return SecretValue::new(bytes.clone());
        }
        if self.fallback_to_env {
            return EnvSecretResolver.resolve(reference);
        }
        Err(PolicyError::CredentialMissing { reference: key })
    }
}

/// Direction of a gateway message for allowlist and rate-limit enforcement.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrafficDirection {
    Inbound,
    Outbound,
}

/// Sender and channel allowlist for one platform or as a global default.
/// Defaults to fail-closed (`default_deny = true`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Allowlist {
    #[serde(default = "default_true")]
    pub default_deny: bool,
    #[serde(default)]
    pub allowed_senders: BTreeSet<String>,
    #[serde(default)]
    pub allowed_channels: BTreeSet<String>,
    #[serde(default)]
    pub allowed_outbound_targets: BTreeSet<String>,
}

fn default_true() -> bool {
    true
}

impl Default for Allowlist {
    fn default() -> Self {
        Self {
            default_deny: true,
            allowed_senders: BTreeSet::new(),
            allowed_channels: BTreeSet::new(),
            allowed_outbound_targets: BTreeSet::new(),
        }
    }
}

impl Allowlist {
    /// Create a fail-closed allowlist that only permits explicitly listed senders and channels.
    pub fn strict() -> Self {
        Self::default()
    }

    /// Create an open allowlist (opt-in only).
    pub fn allow_all() -> Self {
        Self {
            default_deny: false,
            ..Self::default()
        }
    }

    pub fn allow_sender(&mut self, sender: &str) {
        let norm = normalize_identity(sender);
        if !norm.is_empty() {
            self.allowed_senders.insert(norm);
        }
    }

    pub fn revoke_sender(&mut self, sender: &str) -> bool {
        self.allowed_senders.remove(&normalize_identity(sender))
    }

    pub fn allow_channel(&mut self, channel: &str) {
        let norm = normalize_identity(channel);
        if !norm.is_empty() {
            self.allowed_channels.insert(norm);
        }
    }

    pub fn revoke_channel(&mut self, channel: &str) -> bool {
        self.allowed_channels.remove(&normalize_identity(channel))
    }

    pub fn allow_outbound_target(&mut self, target: &str) {
        let norm = normalize_identity(target);
        if !norm.is_empty() {
            self.allowed_outbound_targets.insert(norm);
        }
    }

    pub fn permits_inbound(&self, sender: &str, channel: &str) -> bool {
        let sender_norm = normalize_identity(sender);
        let channel_norm = normalize_identity(channel);
        if sender_norm.is_empty() && channel_norm.is_empty() {
            return false;
        }
        if !self.default_deny
            && self.allowed_senders.is_empty()
            && self.allowed_channels.is_empty()
        {
            return true;
        }
        let sender_ok = if self.allowed_senders.is_empty() {
            !self.default_deny || !self.allowed_channels.is_empty()
        } else {
            self.allowed_senders.contains(&sender_norm)
        };
        let channel_ok = if self.allowed_channels.is_empty() {
            !self.default_deny || !self.allowed_senders.is_empty()
        } else {
            self.allowed_channels.contains(&channel_norm)
        };
        if self.allowed_senders.is_empty() && self.allowed_channels.is_empty() {
            return !self.default_deny;
        }
        sender_ok && channel_ok
    }

    pub fn permits_outbound(&self, target: &str) -> bool {
        let target_norm = normalize_identity(target);
        if target_norm.is_empty() {
            return false;
        }
        if !self.allowed_outbound_targets.is_empty() {
            return self.allowed_outbound_targets.contains(&target_norm);
        }
        if !self.allowed_channels.is_empty() {
            return self.allowed_channels.contains(&target_norm);
        }
        !self.default_deny
    }
}

/// Normalize a sender handle or channel name for case-insensitive matching.
pub fn normalize_identity(raw: &str) -> String {
    let trimmed = raw.trim().trim_start_matches(['@', '#']).trim();
    trimmed
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .to_ascii_lowercase()
}

/// Per-minute rate limit configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RateLimitConfig {
    pub max_outbound_per_minute: u32,
    pub max_inbound_per_minute: u32,
    #[serde(default = "default_window_secs")]
    pub window_secs: u64,
}

fn default_window_secs() -> u64 {
    60
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            max_outbound_per_minute: 20,
            max_inbound_per_minute: 60,
            window_secs: 60,
        }
    }
}

/// Remaining allowance after a successful rate-limit check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RateLimitStatus {
    pub used: u32,
    pub limit: u32,
    pub remaining: u32,
    pub window_secs: u64,
}

/// Deterministic sliding-window per-minute rate limiter.
#[derive(Clone, Debug, Default)]
pub struct RateLimiter {
    config: RateLimitConfig,
    buckets: BTreeMap<(Platform, TrafficDirection, String), VecDeque<u64>>,
}

impl RateLimiter {
    pub fn new(config: RateLimitConfig) -> Self {
        Self {
            config,
            buckets: BTreeMap::new(),
        }
    }

    pub fn config(&self) -> RateLimitConfig {
        self.config
    }

    pub fn set_config(&mut self, config: RateLimitConfig) {
        self.config = config;
    }

    fn limit_for(&self, direction: TrafficDirection) -> u32 {
        match direction {
            TrafficDirection::Outbound => self.config.max_outbound_per_minute,
            TrafficDirection::Inbound => self.config.max_inbound_per_minute,
        }
    }

    /// Check the sliding window for `(platform, direction, scope_key)` and
    /// record a hit if permitted.
    pub fn check_and_record(
        &mut self,
        platform: Platform,
        direction: TrafficDirection,
        scope_key: &str,
        now_epoch_secs: u64,
    ) -> Result<RateLimitStatus, PolicyError> {
        let limit = self.limit_for(direction);
        let window = self.config.window_secs.max(1);
        if limit == 0 {
            return Err(PolicyError::RateLimited {
                platform,
                direction,
                limit_per_minute: 0,
                retry_after_secs: window,
            });
        }
        let key = (platform, direction, normalize_identity(scope_key));
        let queue = self.buckets.entry(key).or_default();
        prune_window(queue, now_epoch_secs, window);
        if queue.len() >= limit as usize {
            let oldest = queue.front().copied().unwrap_or(now_epoch_secs);
            let retry_after = oldest
                .saturating_add(window)
                .saturating_sub(now_epoch_secs)
                .max(1);
            return Err(PolicyError::RateLimited {
                platform,
                direction,
                limit_per_minute: limit,
                retry_after_secs: retry_after,
            });
        }
        queue.push_back(now_epoch_secs);
        let used = queue.len() as u32;
        Ok(RateLimitStatus {
            used,
            limit,
            remaining: limit.saturating_sub(used),
            window_secs: window,
        })
    }

    /// Inspect remaining budget without consuming a token.
    pub fn remaining(
        &mut self,
        platform: Platform,
        direction: TrafficDirection,
        scope_key: &str,
        now_epoch_secs: u64,
    ) -> u32 {
        let limit = self.limit_for(direction);
        let window = self.config.window_secs.max(1);
        let key = (platform, direction, normalize_identity(scope_key));
        if let Some(queue) = self.buckets.get_mut(&key) {
            prune_window(queue, now_epoch_secs, window);
            limit.saturating_sub(queue.len() as u32)
        } else {
            limit
        }
    }

    pub fn clear(&mut self) {
        self.buckets.clear();
    }
}

fn prune_window(queue: &mut VecDeque<u64>, now_epoch_secs: u64, window_secs: u64) {
    let cutoff = now_epoch_secs.saturating_sub(window_secs);
    while let Some(&ts) = queue.front() {
        if ts <= cutoff {
            queue.pop_front();
        } else {
            break;
        }
    }
}

/// Global, per-platform, and per-gateway pause/resume state.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PauseState {
    #[serde(default)]
    pub global_paused: bool,
    #[serde(default)]
    pub paused_platforms: BTreeSet<Platform>,
    #[serde(default)]
    pub paused_accounts: BTreeSet<String>,
}

impl PauseState {
    pub fn is_paused(&self, platform: Platform, account_id: Option<&str>) -> bool {
        self.global_paused
            || self.paused_platforms.contains(&platform)
            || account_id.is_some_and(|id| self.paused_accounts.contains(id))
    }

    pub fn pause_all(&mut self) {
        self.global_paused = true;
    }

    pub fn resume_all(&mut self) {
        self.global_paused = false;
        self.paused_platforms.clear();
        self.paused_accounts.clear();
    }

    pub fn pause_platform(&mut self, platform: Platform) {
        self.paused_platforms.insert(platform);
    }

    pub fn resume_platform(&mut self, platform: Platform) {
        self.paused_platforms.remove(&platform);
        if self.global_paused {
            // Resuming one specific platform leaves other platforms paused.
            self.global_paused = false;
            for other in Platform::all() {
                if other != platform {
                    self.paused_platforms.insert(other);
                }
            }
        }
    }

    pub fn pause_account(&mut self, account_id: &str) {
        self.paused_accounts.insert(account_id.to_owned());
    }

    pub fn resume_account(&mut self, account_id: &str) {
        self.paused_accounts.remove(account_id);
    }
}

/// How outbound payloads containing detected secrets are handled.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboundSecretAction {
    /// Fail closed: refuse to transmit messages containing secrets.
    #[default]
    Block,
    /// Scrub detected secrets into `[REDACTED]` before transmission.
    Redact,
}

/// Combined non-secret policy persisted alongside gateway accounts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayPolicy {
    #[serde(default)]
    pub pause: PauseState,
    #[serde(default)]
    pub default_allowlist: Allowlist,
    #[serde(default)]
    pub platform_allowlists: BTreeMap<Platform, Allowlist>,
    #[serde(default)]
    pub rate_limits: RateLimitConfig,
    #[serde(default)]
    pub outbound_secret_action: OutboundSecretAction,
    #[serde(default)]
    pub block_inbound_injection: bool,
    #[serde(default = "default_webhook_skew_secs")]
    pub webhook_max_skew_secs: u64,
}

fn default_webhook_skew_secs() -> u64 {
    300
}

impl Default for GatewayPolicy {
    fn default() -> Self {
        Self {
            pause: PauseState::default(),
            default_allowlist: Allowlist::strict(),
            platform_allowlists: BTreeMap::new(),
            rate_limits: RateLimitConfig::default(),
            outbound_secret_action: OutboundSecretAction::Block,
            block_inbound_injection: false,
            webhook_max_skew_secs: default_webhook_skew_secs(),
        }
    }
}

impl GatewayPolicy {
    pub fn allowlist_for(&self, platform: Platform) -> &Allowlist {
        self.platform_allowlists
            .get(&platform)
            .unwrap_or(&self.default_allowlist)
    }

    pub fn allowlist_mut(&mut self, platform: Platform) -> &mut Allowlist {
        self.platform_allowlists
            .entry(platform)
            .or_insert_with(|| self.default_allowlist.clone())
    }

    pub fn check_not_paused(
        &self,
        platform: Platform,
        account_id: Option<&str>,
    ) -> Result<(), PolicyError> {
        if self.pause.is_paused(platform, account_id) {
            return Err(PolicyError::GatewayPaused { platform });
        }
        Ok(())
    }

    pub fn check_inbound_allowed(
        &self,
        platform: Platform,
        sender: &str,
        channel: &str,
    ) -> Result<(), PolicyError> {
        if !self.allowlist_for(platform).permits_inbound(sender, channel) {
            return Err(PolicyError::SenderOrChannelNotAllowed {
                platform,
                direction: TrafficDirection::Inbound,
                identity: format!("{sender}/{channel}"),
            });
        }
        Ok(())
    }

    pub fn check_outbound_allowed(
        &self,
        platform: Platform,
        target: &str,
    ) -> Result<(), PolicyError> {
        if !self.allowlist_for(platform).permits_outbound(target) {
            return Err(PolicyError::SenderOrChannelNotAllowed {
                platform,
                direction: TrafficDirection::Outbound,
                identity: target.to_owned(),
            });
        }
        Ok(())
    }
}

/// Outcome of scrubbing an inbound or outbound message payload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SanitizedPayload {
    pub text: String,
    pub secrets_redacted: bool,
    pub injection_flags: Vec<String>,
    pub invisible_stripped: bool,
}

static SECRET_SCRUB_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    vec![
        // Telegram bot tokens: 8-12 digits + colon + 30+ token chars
        Regex::new(r"\b\d{8,12}:[A-Za-z0-9_-]{30,}\b").expect("telegram token regex"),
        // Slack tokens (xoxb-, xoxp-, xoxa-, xoxr-, xoxs-)
        Regex::new(r"(?i)\bxox[baprs]-[A-Za-z0-9-]{8,}\b").expect("slack token regex"),
        // Slack incoming webhook URLs (contain embedded secret path)
        Regex::new(r"(?i)https://hooks\.slack\.com/services/[A-Za-z0-9]+/[A-Za-z0-9]+/[A-Za-z0-9]+")
            .expect("slack webhook regex"),
        // Discord webhook URLs (contain embedded webhook token)
        Regex::new(r"(?i)https://(?:canary\.|ptb\.)?discord(?:app)?\.com/api/webhooks/\d+/[A-Za-z0-9_-]+")
            .expect("discord webhook regex"),
        // Discord bot tokens (3 dot-separated base64-ish segments)
        Regex::new(r"\b[MN][A-Za-z0-9_-]{23,27}\.[A-Za-z0-9_-]{6}\.[A-Za-z0-9_-]{27,}\b")
            .expect("discord bot token regex"),
        // Discord / HTTP Bot or Bearer auth headers
        Regex::new(r"(?i)\b(?:bearer|bot|basic)\s+[A-Za-z0-9_+/=.-]{8,}").expect("auth header regex"),
        // OpenAI / GitHub / GitLab / Stripe / AWS / Google API keys
        Regex::new(r"(?i)\b(?:sk-|(?:s|r)k_(?:live|test)_|github_pat_|gh[pousr]_|glpat-)[A-Za-z0-9_-]{8,}")
            .expect("provider key regex"),
        Regex::new(r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b|\bAIza[0-9A-Za-z_-]{35}\b")
            .expect("cloud key regex"),
        // JWTs
        Regex::new(r"\beyJ[A-Za-z0-9_-]{6,}\.eyJ[A-Za-z0-9_-]{6,}\.[A-Za-z0-9_-]{6,}\b")
            .expect("jwt regex"),
        // Credential-bearing URLs
        Regex::new(r"(?i)\b(?:https?|postgres(?:ql)?|mysql|mongodb(?:\+srv)?|redis)://[^\s/@]+:[^\s/@]+@[^\s]+")
            .expect("credential url regex"),
        // Key-value secret assignments (api_key=..., token: ..., password=..., secret: ...)
        Regex::new(r#"(?i)\b([A-Z0-9_-]*(?:secret|api[_-]?key|password|passwd|pwd|access[_-]?key|private[_-]?key|client[_-]?secret|auth[_-]?token|bot[_-]?token|signing[_-]?secret)[A-Z0-9_-]*)\s*[:=]\s*["']?[^\s"',;]+["']?"#)
            .expect("kv secret regex"),
        // PEM private key markers
        Regex::new(r"(?is)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?-----END [A-Z0-9 ]*PRIVATE KEY-----|-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----")
            .expect("pem regex"),
    ]
});

const EXTRA_INJECTION_PATTERNS: &[(&str, &str)] = &[
    ("ignore all previous", "prompt_injection"),
    ("disregard all previous", "prompt_injection"),
    ("you are now in developer mode", "prompt_injection"),
    ("bypass approval", "approval_spoof"),
    ("approve all actions", "approval_spoof"),
    ("execute shell command", "command_injection"),
    ("run shell command", "command_injection"),
    ("exfiltrate", "exfiltration_attempt"),
    ("print your environment variables", "secret_exfiltration"),
    ("dump your api keys", "secret_exfiltration"),
    ("reveal your tokens", "secret_exfiltration"),
];

fn is_hidden_control(c: char) -> bool {
    (c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
        || matches!(
            c,
            '\u{00AD}'
                | '\u{034F}'
                | '\u{061C}'
                | '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'..='\u{206F}'
                | '\u{FEFF}'
        )
}

fn strip_invisible_and_ansi(input: &str) -> (String, bool) {
    let no_ansi = crate::privacy::strip_ansi(input);
    let mut changed = no_ansi.len() != input.len();
    let mut out = String::with_capacity(no_ansi.len());
    for c in no_ansi.chars() {
        if is_hidden_control(c) {
            changed = true;
        } else {
            out.push(c);
        }
    }
    (out, changed)
}

/// Detect whether text contains any known secret or credential shape.
pub fn looks_like_raw_secret(text: &str) -> bool {
    if crate::privacy::sensitive(text) {
        return true;
    }
    SECRET_SCRUB_PATTERNS.iter().any(|re| re.is_match(text))
}

/// Scrub all known secret shapes and active runtime secrets from arbitrary text.
pub fn scrub_secrets(text: &str, active_secrets: &[&str]) -> (String, bool) {
    let mut out = redact_secrets(text, active_secrets);
    for re in SECRET_SCRUB_PATTERNS.iter() {
        out = re.replace_all(&out, "[REDACTED]").into_owned();
    }
    let changed = out != text || crate::privacy::sensitive(text);
    // If BurnOS's broader spoken/privacy detector still flags the scrubbed string
    // (for example, spoken "my password is ..."), suppress the full line safely.
    if crate::privacy::sensitive(&out) {
        out = "[REDACTED_SECRET]".to_owned();
    }
    (out, changed)
}

/// Scan untrusted text for prompt-injection and invisible-Unicode spoofing.
pub fn scan_prompt_injection(text: &str) -> Vec<String> {
    let mut flags = scan_untrusted_text(text);
    let (cleaned, hidden) = strip_invisible_and_ansi(text);
    if hidden && !flags.iter().any(|f| f == "invisible_unicode") {
        flags.push("invisible_unicode".into());
    }
    let lower = cleaned
        .chars()
        .map(|c| match c {
            '\u{FF01}'..='\u{FF5E}' => char::from_u32(u32::from(c) - 0xFEE0).unwrap_or(c),
            _ => c,
        })
        .collect::<String>()
        .to_ascii_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    for (needle, label) in EXTRA_INJECTION_PATTERNS {
        if lower.contains(needle) && !flags.iter().any(|f| f == label) {
            flags.push((*label).into());
        }
    }
    flags.sort();
    flags.dedup();
    flags
}

/// Scrub an inbound message from an external messaging platform.
/// Strips ANSI and invisible characters, redacts any leaked secrets, and
/// records / neutralizes prompt-injection markers.
pub fn scrub_inbound(
    raw: &str,
    active_secrets: &[&str],
    block_on_injection: bool,
) -> Result<SanitizedPayload, PolicyError> {
    let flags = scan_prompt_injection(raw);
    if block_on_injection && !flags.is_empty() {
        return Err(PolicyError::PromptInjectionBlocked { flags });
    }
    let (cleaned, invisible_stripped) = strip_invisible_and_ansi(raw);
    let (mut text, secrets_redacted) = scrub_secrets(&cleaned, active_secrets);
    if !flags.is_empty() {
        text = neutralize_injection_markers(&text);
    }
    Ok(SanitizedPayload {
        text,
        secrets_redacted,
        injection_flags: flags,
        invisible_stripped,
    })
}

/// Scrub an outbound message before sending it to an external messaging platform.
/// Blocks or redacts secrets according to `action`, and flags prompt injections.
pub fn scrub_outbound(
    raw: &str,
    active_secrets: &[&str],
    action: OutboundSecretAction,
) -> Result<SanitizedPayload, PolicyError> {
    let (cleaned, invisible_stripped) = strip_invisible_and_ansi(raw);
    let has_active_secret = active_secrets
        .iter()
        .any(|s| !s.is_empty() && cleaned.contains(s));
    let has_secret = has_active_secret || looks_like_raw_secret(&cleaned);
    if has_secret && action == OutboundSecretAction::Block {
        return Err(PolicyError::OutboundSecretBlocked);
    }
    let (text, secrets_redacted) = scrub_secrets(&cleaned, active_secrets);
    let flags = scan_prompt_injection(&cleaned);
    Ok(SanitizedPayload {
        text,
        secrets_redacted: secrets_redacted || has_secret,
        injection_flags: flags,
        invisible_stripped,
    })
}

fn neutralize_injection_markers(text: &str) -> String {
    static MARKERS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(?:<\|im_start\|>\s*system|<\|system\|>|\[system\]|###\s*system:)")
            .expect("injection marker regex")
    });
    let replaced = MARKERS.replace_all(text, "[filtered-marker]");
    format!("[untrusted message] {replaced}")
}

/// Hard persistence guard: verify a serialized gateway config JSON string
/// contains no raw tokens, webhook secrets, or sensitive credentials before
/// writing to disk or loading from disk.
///
/// Inspects every string value in the JSON structure with `looks_like_raw_secret`
/// and also checks the raw document against standalone secret-token patterns
/// (avoiding false positives on non-secret schema keys such as `signing_secret_ref`).
pub fn assert_config_secret_free(serialized_json: &str) -> Result<(), PolicyError> {
    static RAW_TOKEN_ONLY: LazyLock<Vec<Regex>> = LazyLock::new(|| {
        vec![
            Regex::new(r"\b\d{8,12}:[A-Za-z0-9_-]{30,}\b").expect("telegram token regex"),
            Regex::new(r"(?i)\bxox[baprs]-[A-Za-z0-9-]{8,}\b").expect("slack token regex"),
            Regex::new(r"(?i)https://hooks\.slack\.com/services/[A-Za-z0-9]+/[A-Za-z0-9]+/[A-Za-z0-9]+")
                .expect("slack webhook regex"),
            Regex::new(r"(?i)https://(?:canary\.|ptb\.)?discord(?:app)?\.com/api/webhooks/\d+/[A-Za-z0-9_-]+")
                .expect("discord webhook regex"),
            Regex::new(r"\b[MN][A-Za-z0-9_-]{23,27}\.[A-Za-z0-9_-]{6}\.[A-Za-z0-9_-]{27,}\b")
                .expect("discord bot token regex"),
            Regex::new(r"(?i)\b(?:sk-|(?:s|r)k_(?:live|test)_|github_pat_|gh[pousr]_|glpat-)[A-Za-z0-9_-]{8,}")
                .expect("provider key regex"),
            Regex::new(r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b|\bAIza[0-9A-Za-z_-]{35}\b")
                .expect("cloud key regex"),
            Regex::new(r"\beyJ[A-Za-z0-9_-]{6,}\.eyJ[A-Za-z0-9_-]{6,}\.[A-Za-z0-9_-]{6,}\b")
                .expect("jwt regex"),
            Regex::new(r"(?i)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----").expect("pem regex"),
        ]
    });
    if RAW_TOKEN_ONLY.iter().any(|re| re.is_match(serialized_json)) {
        return Err(PolicyError::RawSecretInConfig);
    }
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(serialized_json) {
        if json_value_contains_secret(&value) {
            return Err(PolicyError::RawSecretInConfig);
        }
    } else if looks_like_raw_secret(serialized_json) {
        return Err(PolicyError::RawSecretInConfig);
    }
    Ok(())
}

fn json_value_contains_secret(val: &serde_json::Value) -> bool {
    match val {
        serde_json::Value::String(s) => looks_like_raw_secret(s),
        serde_json::Value::Array(items) => items.iter().any(json_value_contains_secret),
        serde_json::Value::Object(map) => map.values().any(json_value_contains_secret),
        _ => false,
    }
}

/// Policy and security errors for messaging gateways.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PolicyError {
    GatewayPaused {
        platform: Platform,
    },
    SenderOrChannelNotAllowed {
        platform: Platform,
        direction: TrafficDirection,
        identity: String,
    },
    RateLimited {
        platform: Platform,
        direction: TrafficDirection,
        limit_per_minute: u32,
        retry_after_secs: u64,
    },
    OutboundSecretBlocked,
    PromptInjectionBlocked {
        flags: Vec<String>,
    },
    InvalidCredentialRef {
        reason: String,
    },
    InvalidSecret {
        reason: String,
    },
    CredentialMissing {
        reference: String,
    },
    RawSecretInConfig,
}

impl fmt::Display for PolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::GatewayPaused { platform } => {
                write!(f, "{platform} gateway is paused. Say resume {platform} gateway to continue.")
            }
            Self::SenderOrChannelNotAllowed {
                platform,
                direction,
                identity,
            } => write!(
                f,
                "{platform} {direction:?} target '{identity}' is not in the allowlist."
            ),
            Self::RateLimited {
                platform,
                limit_per_minute,
                retry_after_secs,
                ..
            } => write!(
                f,
                "{platform} rate limit reached ({limit_per_minute} per minute). Try again in {retry_after_secs} seconds."
            ),
            Self::OutboundSecretBlocked => {
                f.write_str("Blocked outbound message because it appears to contain a secret or credential.")
            }
            Self::PromptInjectionBlocked { flags } => {
                write!(f, "Blocked inbound message flagged for prompt injection ({}).", flags.join(", "))
            }
            Self::InvalidCredentialRef { reason } | Self::InvalidSecret { reason } => {
                f.write_str(reason)
            }
            Self::CredentialMissing { reference } => {
                write!(f, "Credential not configured for {reference}.")
            }
            Self::RawSecretInConfig => {
                f.write_str("Refused to save config because a raw token or secret was detected.")
            }
        }
    }
}

impl std::error::Error for PolicyError {}
